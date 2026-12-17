//! Vibe Host's PTY service. A desktop tab attaches by ID, replays recent
//! output, then streams new bytes. The host owns each shell until it exits or
//! a client explicitly closes it.

use std::{
    io::{self, Read, Write},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};

/// Set as gx quits: tabs going away then keep their shells.
static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn quitting() {
    QUITTING.store(true, Ordering::SeqCst);
}

pub fn is_quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}

const OPEN: u8 = 1;
const WRITER: u8 = 2;
const INPUT: u8 = 3;
const RESIZE: u8 = 4;
const KILL: u8 = 5;
const RETAIN: u8 = 6;
const STATUS: u8 = 7;
const PID: u8 = 8;

/// Output kept per shell to replay when a tab connects again.
const REPLAY: usize = 1 << 20;

/// What to run, and the id it's known by.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Spawn {
    pub id: u64,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub drain_on_exit: bool,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
    pub cell_w: u16,
    pub cell_h: u16,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn socket_path() -> io::Result<PathBuf> {
    Ok(crate::host::host_dir().map_err(io::Error::other)?.join("pty-v1.sock"))
}

pub fn enabled() -> bool {
    // Unit tests run in Cargo's test binary, which has no host subcommand.
    cfg!(all(not(test), any(target_os = "macos", target_os = "linux")))
}

fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > 16 << 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

fn id_bytes(payload: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(payload.get(..8)?.try_into().ok()?))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use unix::*;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod fallback {
    use super::*;

    pub fn kill(_: u64) {}
    pub fn retain(_: &[u64]) {}
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use fallback::*;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod unix {
    use std::{
        collections::{HashMap, VecDeque},
        fs::File,
        os::unix::net::{UnixListener, UnixStream},
        sync::{Arc, Mutex, OnceLock},
        time::{Duration, Instant},
    };

    use alacritty_terminal::{
        event::{OnResize, WindowSize},
        tty,
    };

    use super::*;

    // ---------- in gx: the tab's end ----------

    /// Connect to the host, starting it if it isn't running.
    fn connect() -> io::Result<UnixStream> {
        let path = socket_path()?;
        if let Ok(stream) = UnixStream::connect(&path) { return Ok(stream); }
        crate::host::ipc::connect_host()?;
        UnixStream::connect(path)
    }

    /// End a shell (its tab was closed).
    pub fn kill(id: u64) {
        if crate::rex_host::knows(id) || crate::rex_host::active() {
            crate::rex_host::kill(id);
        }
        if let Ok(path) = socket_path() {
            if let Ok(mut s) = UnixStream::connect(path) {
                let _ = write_frame(&mut s, KILL, &id.to_le_bytes());
            }
        }
    }

    /// End every shell but these (the ones gx reopened).
    pub fn retain(ids: &[u64]) {
        if crate::rex_host::active() {
            crate::rex_host::retain(ids);
        }
        if let Ok(path) = socket_path() {
            if let Ok(mut s) = UnixStream::connect(path) {
                let _ = write_frame(&mut s, RETAIN, &serde_json::to_vec(ids).unwrap_or_default());
            }
        }
    }

    /// Start the shell in the host, or connect back to it if it's running.
    /// Returns its output (from the replay on) and where its input goes.
    pub fn connect_shell(spawn: &Spawn) -> io::Result<(UnixStream, UnixStream)> {
        if crate::rex_host::active() {
            match crate::rex_host::connect_shell(spawn) {
                Ok(streams) => return Ok(streams),
                Err(error) => eprintln!("gx: couldn't host the terminal in Rex, using Vibe Host: {error}"),
            }
        }
        let mut out = connect()?;
        write_frame(&mut out, OPEN, &serde_json::to_vec(spawn).map_err(io::Error::other)?)?;
        let mut input = connect()?;
        write_frame(&mut input, WRITER, &spawn.id.to_le_bytes())?;
        Ok((out, input))
    }

    pub fn send_input(input: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
        write_frame(input, INPUT, bytes)
    }

    pub fn send_resize(input: &mut UnixStream, ws: WindowSize) -> io::Result<()> {
        let mut p = Vec::with_capacity(8);
        for v in [ws.num_cols, ws.num_lines, ws.cell_width, ws.cell_height] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        write_frame(input, RESIZE, &p)
    }

    // ---------- the host ----------

    struct Shell {
        /// Taken (and so hung up) by `KILL`.
        pty: Mutex<Option<tty::Pty>>,
        /// Writes go straight to the terminal.
        master: File,
        /// Recent output, and the tab watching, under one lock so a tab
        /// that connects gets every byte exactly once.
        out: Mutex<(VecDeque<u8>, Option<UnixStream>)>,
    }

    fn shells() -> &'static Mutex<HashMap<u64, Arc<Shell>>> {
        static SHELLS: OnceLock<Mutex<HashMap<u64, Arc<Shell>>>> = OnceLock::new();
        SHELLS.get_or_init(Default::default)
    }

    pub(crate) fn listen(dir: &std::path::Path) -> io::Result<()> {
        let path = dir.join("pty-v1.sock");
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                std::thread::spawn(move || { let _ = handle(conn); });
            }
        });
        Ok(())
    }

    fn exits() -> &'static Mutex<VecDeque<(u64, i32)>> {
        static EXITS: OnceLock<Mutex<VecDeque<(u64, i32)>>> = OnceLock::new();
        EXITS.get_or_init(Default::default)
    }

    pub(crate) fn exit_status(id: u64) -> Option<std::process::ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        if crate::rex_host::knows(id) {
            return crate::rex_host::exit_status(id);
        }
        let mut conn = UnixStream::connect(socket_path().ok()?).ok()?;
        conn.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        write_frame(&mut conn, STATUS, &id.to_le_bytes()).ok()?;
        let (_, payload) = read_frame(&mut conn).ok()?;
        Some(std::process::ExitStatus::from_raw(i32::from_le_bytes(payload.try_into().ok()?)))
    }

    /// The process id of shell `id`'s own program (the shell), once it's started.
    /// None from a host too old to know the request.
    pub(crate) fn shell_pid(id: u64) -> Option<i32> {
        if crate::rex_host::knows(id) {
            return crate::rex_host::shell_pid(id);
        }
        let mut conn = UnixStream::connect(socket_path().ok()?).ok()?;
        conn.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        write_frame(&mut conn, PID, &id.to_le_bytes()).ok()?;
        let (_, payload) = read_frame(&mut conn).ok()?;
        let pid = u32::from_le_bytes(payload.get(..4)?.try_into().ok()?);
        (pid > 0).then_some(pid as i32)
    }

    fn handle(mut conn: UnixStream) -> io::Result<()> {
        let (kind, payload) = read_frame(&mut conn)?;
        match kind {
            OPEN => {
                let spawn: Spawn = serde_json::from_slice(&payload).map_err(io::Error::other)?;
                attach(spawn, conn)
            }
            WRITER => {
                let id = id_bytes(&payload).ok_or_else(|| io::Error::other("bad id"))?;
                loop {
                    let (kind, payload) = read_frame(&mut conn)?;
                    // The shell may still be starting: OPEN came on another connection.
                    let shell = wait_for(id);
                    let Some(shell) = shell else { return Ok(()) };
                    match kind {
                        INPUT => {
                            let _ = (&shell.master).write_all(&payload);
                        }
                        RESIZE if payload.len() >= 8 => {
                            let v = |i: usize| u16::from_le_bytes([payload[i], payload[i + 1]]);
                            let ws = WindowSize { num_cols: v(0), num_lines: v(2), cell_width: v(4), cell_height: v(6) };
                            if let Some(pty) = shell.pty.lock().unwrap().as_mut() {
                                pty.on_resize(ws);
                            }
                        }
                        _ => {}
                    }
                }
            }
            STATUS => {
                let id = id_bytes(&payload).ok_or_else(|| io::Error::other("bad id"))?;
                let code = exits().lock().unwrap().iter().rev().find(|(key, _)| *key == id).map(|(_, status)| *status);
                write_frame(&mut conn, STATUS, &code.map(i32::to_le_bytes).map(|bytes| bytes.to_vec()).unwrap_or_default())
            }
            PID => {
                let id = id_bytes(&payload).ok_or_else(|| io::Error::other("bad id"))?;
                let pid = wait_for(id).and_then(|s| s.pty.lock().unwrap().as_ref().map(|p| p.child().id())).unwrap_or(0);
                write_frame(&mut conn, PID, &pid.to_le_bytes())
            }
            KILL => {
                if let Some(id) = id_bytes(&payload) {
                    end(id);
                }
                Ok(())
            }
            RETAIN => {
                // Only shells no tab is showing: another gx running at the
                // same time keeps its own.
                let keep: Vec<u64> = serde_json::from_slice(&payload).unwrap_or_default();
                let gone: Vec<u64> = shells()
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, s)| !keep.contains(id) && s.out.lock().unwrap().1.is_none())
                    .map(|(id, _)| *id)
                    .collect();
                for id in gone {
                    end(id);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn wait_for(id: u64) -> Option<Arc<Shell>> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(s) = shells().lock().unwrap().get(&id).cloned() {
                return Some(s);
            }
            if Instant::now() > deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Hang up a shell and forget it.
    fn end(id: u64) {
        let shell = shells().lock().unwrap().remove(&id);
        if let Some(shell) = shell {
            if let Some(tab) = shell.out.lock().unwrap().1.take() {
                let _ = tab.shutdown(std::net::Shutdown::Both);
            }
            // Dropping the PTY sends SIGHUP and reaps the child.
            let pty = shell.pty.lock().unwrap().take();
            drop(pty);
        }
    }

    /// Point `conn` at shell `spawn.id`, starting it first if need be.
    fn attach(spawn: Spawn, mut conn: UnixStream) -> io::Result<()> {
        let existing = shells().lock().unwrap().get(&spawn.id).cloned();
        let ws = WindowSize { num_cols: spawn.cols, num_lines: spawn.rows, cell_width: spawn.cell_w, cell_height: spawn.cell_h };
        let shell = match existing {
            Some(shell) => {
                let mut out = shell.out.lock().unwrap();
                conn.set_write_timeout(Some(Duration::from_secs(2)))?;
                let (a, b) = out.0.as_slices();
                conn.write_all(a)?;
                conn.write_all(b)?;
                let full_screen = in_alt_screen(&out.0);
                out.1 = Some(conn);
                drop(out);
                if let Some(pty) = shell.pty.lock().unwrap().as_mut() {
                    // A full-screen program redraws on a size change; a
                    // replay cut short might otherwise leave it garbled.
                    if full_screen {
                        pty.on_resize(WindowSize { num_lines: ws.num_lines.saturating_sub(1).max(1), ..ws });
                    }
                    pty.on_resize(ws);
                }
                return Ok(());
            }
            None => {
                exits().lock().unwrap().retain(|(id, _)| *id != spawn.id);
                let opts = tty::Options {
                    shell: Some(tty::Shell::new(spawn.program.clone(), spawn.args.clone())),
                    working_directory: spawn.cwd.clone(),
                    drain_on_exit: spawn.drain_on_exit,
                    env: spawn.env.iter().cloned().collect(),
                    ..Default::default()
                };
                let pty = match tty::new(&opts, ws, spawn.id) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = conn.write_all(format!("\r\nVibe couldn't start {}: {e}\r\n", spawn.program).as_bytes());
                        return Err(e);
                    }
                };
                let master = pty.file().try_clone()?;
                // alacritty leaves the terminal non-blocking for its poller;
                // the host reads it on a thread of its own.
                let flags = rustix::fs::fcntl_getfl(&master)?;
                rustix::fs::fcntl_setfl(&master, flags - rustix::fs::OFlags::NONBLOCK)?;
                conn.set_write_timeout(Some(Duration::from_secs(2)))?;
                let shell = Arc::new(Shell {
                    pty: Mutex::new(Some(pty)),
                    master,
                    out: Mutex::new((VecDeque::new(), Some(conn))),
                });
                shells().lock().unwrap().insert(spawn.id, shell.clone());
                shell
            }
        };
        // Copy the shell's output to the tab (when one is connected) and the replay.
        let mut reader = shell.master.try_clone()?;
        let id = spawn.id;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let mut out = shell.out.lock().unwrap();
            out.0.extend(&buf[..n]);
            let over = out.0.len().saturating_sub(REPLAY);
            out.0.drain(..over);
            if let Some(tab) = out.1.as_mut() {
                if tab.write_all(&buf[..n]).is_err() {
                    // The tab went (gx quit): keep going without it.
                    out.1 = None;
                }
            }
        }
        // The shell exited: the tab's connection closing tells gx.
        let same = shells().lock().unwrap().get(&id).is_some_and(|s| Arc::ptr_eq(s, &shell));
        if same {
            use std::os::unix::process::ExitStatusExt;
            use alacritty_terminal::tty::{ChildEvent, EventedPty};
            let deadline = Instant::now() + Duration::from_millis(100);
            loop {
                let event = shell.pty.lock().unwrap().as_mut().and_then(EventedPty::next_child_event);
                if let Some(ChildEvent::Exited(Some(status))) = event {
                    let mut exits = exits().lock().unwrap();
                    if exits.len() >= 512 { exits.pop_front(); }
                    exits.push_back((id, status.into_raw()));
                    break;
                }
                if Instant::now() >= deadline { break; }
                std::thread::sleep(Duration::from_millis(5));
            }
            end(id);
        }
        Ok(())
    }

    /// Whether the last switch in `out` was into the alternate screen.
    fn in_alt_screen(out: &VecDeque<u8>) -> bool {
        let tail: Vec<u8> = out.iter().rev().take(256 * 1024).rev().copied().collect();
        let on = b"\x1b[?1049h";
        let off = b"\x1b[?1049l";
        let last = |pat: &[u8]| tail.windows(pat.len()).rposition(|w| w == pat);
        match (last(on), last(off)) {
            (Some(a), Some(b)) => a > b,
            (Some(_), None) => true,
            _ => false,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn frames_round_trip() {
            let mut buf = Vec::new();
            write_frame(&mut buf, INPUT, b"ls\r").unwrap();
            write_frame(&mut buf, KILL, &7u64.to_le_bytes()).unwrap();
            let mut r = &buf[..];
            assert_eq!(read_frame(&mut r).unwrap(), (INPUT, b"ls\r".to_vec()));
            let (k, p) = read_frame(&mut r).unwrap();
            assert_eq!((k, id_bytes(&p)), (KILL, Some(7)));
        }

        #[test]
        fn alt_screen_detection() {
            let q = |s: &[u8]| in_alt_screen(&s.iter().copied().collect());
            assert!(q(b"$ vim\x1b[?1049h~"));
            assert!(!q(b"\x1b[?1049h~\x1b[?1049l$ "));
            assert!(!q(b"plain"));
        }
    }
}
