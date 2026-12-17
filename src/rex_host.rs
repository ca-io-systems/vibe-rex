//! Rex as the terminal host. Each terminal tab is a block in a Rex session
//! (labelled `vibe`), so its shell lives in the Rex server: it survives gx
//! quitting, a reboot or a Rex update, and shows up in Rex for Mac and iOS and
//! in the `rex` CLI. gx still draws the terminal itself.
//!
//! It plugs in under `pty_host`'s client side. `connect_shell` hands back the
//! same pair of streams the Vibe Host would: one carrying the shell's output,
//! one taking `INPUT` and `RESIZE` frames. Two threads per tab bridge them to
//! the Rex server:
//!
//! * the data thread reads the block's `rex.data.terminal.v1` stream and writes
//!   the raw VT output to the tab, repainting from the server's copy of the
//!   screen (`format`) whenever the server sends a snapshot;
//! * the input thread turns frames from the tab into the terminal's `write` and
//!   `resize` methods on a control connection.
//!
//! Set `GX_TERMINAL_HOST=vibe` to use the Vibe Host instead. If the Rex server
//! can't be reached, gx falls back to the Vibe Host on its own.
//!
//! The data stream's handshake isn't documented by Rex. It was worked out by
//! rexa (github.com/Clete2/rexattach, MIT): a binary HELLO of `0x01` and the
//! 16 ticket bytes from `data.connect`, a WELCOME starting `0x81`, then a
//! `GHOSTSNP` snapshot frame and raw VT output after it.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{
    collections::HashMap,
    io::{self, ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use base64::Engine;
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, client::IntoClientRequest, http::HeaderValue};

use crate::pty_host::Spawn;

const SESSION_LABEL: &str = "vibe";
const LABEL_PREFIX: &str = "vibe-";
const API_REVISION: u64 = 31;
const SHELL_FLAVOR: &str = "com.superlogical.terminal.shell";
const DATA_SUBPROTOCOL: &str = "rex.data.terminal.v1";
const OP_HELLO: u8 = 0x01;
const OP_WELCOME: u8 = 0x81;
const SNAPSHOT_MAGIC: &[u8] = b"GHOSTSNP";
const FORMAT_MAX_BYTES: u64 = 983_040;
/// A full reset, sent before each repaint so it lands on a clean terminal.
const RESET: &[u8] = b"\x1bc";

// Frame kinds, as `pty_host` writes them to the input stream.
const INPUT: u8 = 3;
const RESIZE: u8 = 4;

type Ws = WebSocket<UnixStream>;

/// Whether gx should host terminals in Rex: unless told not to, whenever a Rex
/// server's socket is there.
pub fn active() -> bool {
    static ACTIVE: OnceLock<bool> = OnceLock::new();
    *ACTIVE.get_or_init(|| {
        if std::env::var("GX_TERMINAL_HOST").is_ok_and(|v| v.eq_ignore_ascii_case("vibe")) {
            return false;
        }
        socket_path().is_some_and(|p| UnixStream::connect(p).is_ok())
    })
}

/// The Rex server's socket: `REX_SERVER` when it names one (Rex sets it in its
/// own terminals), or this machine's server.
fn socket_path() -> Option<PathBuf> {
    if let Ok(s) = std::env::var("REX_SERVER") {
        let s = s.strip_prefix("unix://").unwrap_or(&s);
        if s.starts_with('/') {
            return Some(PathBuf::from(percent_decode(s)));
        }
    }
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| h.join("Library/Application Support/rex/server.sock"))
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("rex/server.sock"))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn label(id: u64) -> String {
    format!("{LABEL_PREFIX}{id}")
}

// ---------- the control connection ----------

struct Control {
    ws: Ws,
    next: u64,
}

fn ws_connect(path: &str, subprotocol: &str) -> io::Result<Ws> {
    let sock = socket_path().ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no Rex server socket"))?;
    let stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    // The host is never resolved: the request goes over the socket above.
    let mut req = format!("ws://rex{path}").into_client_request().map_err(io::Error::other)?;
    req.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static(subprotocol_static(subprotocol)));
    let (ws, _) = tungstenite::client(req, stream).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(ws)
}

fn subprotocol_static(s: &str) -> &'static str {
    match s {
        DATA_SUBPROTOCOL => DATA_SUBPROTOCOL,
        _ => "rex.control.v1",
    }
}

fn ws_err(e: tungstenite::Error) -> io::Error {
    match e {
        tungstenite::Error::Io(e) => e,
        e => io::Error::other(e.to_string()),
    }
}

fn timed_out(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

impl Control {
    fn connect() -> io::Result<Self> {
        let mut ws = ws_connect("/api/control", "rex.control.v1")?;
        let hello = json!({
            "type": "hello",
            "client": { "kind": "cli", "platform": std::env::consts::OS, "name": "vibe", "version": env!("CARGO_PKG_VERSION") },
            "api_revision": API_REVISION,
        });
        ws.send(Message::Text(hello.to_string().into())).map_err(ws_err)?;
        loop {
            if let Message::Text(t) = ws.read().map_err(ws_err)? {
                let v: Value = serde_json::from_str(&t).map_err(io::Error::other)?;
                if v["type"] == "welcome" {
                    break;
                }
                return Err(io::Error::other(format!("Rex refused the connection: {t}")));
            }
        }
        Ok(Self { ws, next: 1 })
    }

    fn send(&mut self, method: &str, payload: Value) -> io::Result<String> {
        let id = format!("vibe-{}", self.next);
        self.next += 1;
        let req = json!({ "type": "request", "id": id, "method": method, "payload": payload });
        self.ws.send(Message::Text(req.to_string().into())).map_err(ws_err)?;
        Ok(id)
    }

    /// Call a method and wait for its reply, passing over events.
    fn call(&mut self, method: &str, payload: Value) -> io::Result<Value> {
        let id = self.send(method, payload)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let msg = match self.ws.read() {
                Ok(m) => m,
                Err(tungstenite::Error::Io(e)) if timed_out(&e) && Instant::now() < deadline => continue,
                Err(e) => return Err(ws_err(e)),
            };
            let Message::Text(t) = msg else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
            if v["id"].as_str() != Some(id.as_str()) {
                continue;
            }
            if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                return Err(io::Error::other(format!("{method}: {err}")));
            }
            return Ok(v["payload"].clone());
        }
    }

    fn block_method(&mut self, sid: &str, bid: &str, method: &str, args: Value) -> io::Result<Value> {
        self.call("block.method", json!({ "session_id": sid, "block_id": bid, "method": method, "args": args }))
    }

    /// Read whatever the server has sent (events, replies to requests sent
    /// without waiting) so it doesn't pile up.
    fn drain(&mut self) -> io::Result<()> {
        let s = self.ws.get_ref();
        s.set_nonblocking(true)?;
        let r = loop {
            match self.ws.read() {
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e)) if timed_out(&e) => break Ok(()),
                Err(e) => break Err(ws_err(e)),
            }
        };
        self.ws.get_ref().set_nonblocking(false)?;
        r
    }

    /// The `vibe` session, made if there isn't one, with this connection
    /// attached to it (most session methods need that).
    fn session(&mut self) -> io::Result<String> {
        let list = self.call("session.list", json!({}))?;
        let found = list["sessions"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["label"] == SESSION_LABEL))
            .and_then(|s| s["session_id"].as_str())
            .map(str::to_string);
        let sid = match found {
            Some(sid) => sid,
            None => {
                let made = self.call("session.create", json!({ "label": SESSION_LABEL }))?;
                made["session_id"].as_str().map(str::to_string).ok_or_else(|| io::Error::other("session.create gave no id"))?
            }
        };
        self.attach(&sid)?;
        Ok(sid)
    }

    fn attach(&mut self, sid: &str) -> io::Result<()> {
        self.call("session.attach", json!({ "session_id": sid })).map(drop)
    }

    /// The block labelled for tab `id`, if it's still running.
    fn find_block(&mut self, sid: &str, id: u64) -> io::Result<Option<String>> {
        let want = label(id);
        let blocks = self.call("session.list_blocks", json!({ "session_id": sid }))?;
        Ok(blocks["blocks"]
            .as_array()
            .and_then(|a| a.iter().find(|b| b["label"] == want.as_str()))
            .and_then(|b| b["block_id"].as_str())
            .map(str::to_string))
    }

    fn vibe_blocks(&mut self, sid: &str) -> io::Result<Vec<(u64, String)>> {
        let blocks = self.call("session.list_blocks", json!({ "session_id": sid }))?;
        Ok(blocks["blocks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| {
                let id = b["label"].as_str()?.strip_prefix(LABEL_PREFIX)?.parse().ok()?;
                Some((id, b["block_id"].as_str()?.to_string()))
            })
            .collect())
    }

    /// Start tab `spawn.id`'s program in a new window of the session.
    fn new_block(&mut self, sid: &str, spawn: &Spawn) -> io::Result<String> {
        let mut command = vec![spawn.program.clone()];
        command.extend(spawn.args.iter().cloned());
        // Rex sets TERM itself and drops other terminals' variables.
        let env: serde_json::Map<String, Value> =
            spawn.env.iter().filter(|(k, _)| k != "TERM").map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect();
        let mut options = json!({
            "shell": "none",
            "command": command,
            "env": env,
            "size": size_args(spawn.cols, spawn.rows, spawn.cell_w, spawn.cell_h),
            "exit": { "on_completion": true },
        });
        if let Some(cwd) = &spawn.cwd {
            options["cwd"] = json!(cwd.to_string_lossy());
        }
        let title = std::path::Path::new(&spawn.program).file_name().map(|n| n.to_string_lossy().into_owned());
        let made = self.call(
            "session.new_window",
            json!({
                "session_id": sid,
                "focus": false,
                "window_label": title.unwrap_or_else(|| label(spawn.id)),
                "layout": { "block": { "flavor": SHELL_FLAVOR, "label": label(spawn.id), "options": options } },
            }),
        )?;
        made["block_ids"][0].as_str().map(str::to_string).ok_or_else(|| io::Error::other("new_window gave no block"))
    }

    fn format_vt(&mut self, sid: &str, bid: &str) -> io::Result<String> {
        let args = json!({
            "format": "vt", "max_bytes": FORMAT_MAX_BYTES,
            "extra_charsets": true, "extra_cursor": true, "extra_hyperlink": true, "extra_keyboard": true,
            "extra_kitty_keyboard": true, "extra_modes": true, "extra_protection": true, "extra_pwd": true,
            "extra_scrolling_region": true, "extra_style": true, "extra_tabstops": true,
        });
        let r = self.block_method(sid, bid, "format", args)?;
        let mut content = r["content"].as_str().unwrap_or_default().to_owned();
        if let Some(id) = r["id"].as_u64() {
            loop {
                let part = self.block_method(
                    sid,
                    bid,
                    "blob_read",
                    json!({ "id": id, "offset": content.len(), "max_bytes": FORMAT_MAX_BYTES }),
                )?;
                let data = part["data"].as_str().unwrap_or_default();
                content.push_str(data);
                if part["eof"].as_bool().unwrap_or(true) || data.is_empty() {
                    break;
                }
            }
        }
        Ok(content)
    }
}

fn size_args(cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> Value {
    let mut a = json!({ "columns": cols.max(1), "rows": rows.max(1) });
    if cell_w > 0 && cell_h > 0 {
        a["cell_width_px"] = json!(cell_w);
        a["cell_height_px"] = json!(cell_h);
    }
    a
}

// ---------- what each tab knows ----------

#[derive(Clone)]
struct Tab {
    sid: String,
    bid: String,
    /// The block's own program, once asked.
    pid: Option<i32>,
    ended: bool,
}

/// Whether tab `id` is hosted in Rex (rather than the Vibe Host).
pub fn knows(id: u64) -> bool {
    tabs().lock().unwrap().contains_key(&id)
}

fn tabs() -> &'static Mutex<HashMap<u64, Tab>> {
    static TABS: OnceLock<Mutex<HashMap<u64, Tab>>> = OnceLock::new();
    TABS.get_or_init(Default::default)
}

// ---------- the tab's side ----------

/// Start tab `spawn.id` in Rex, or connect back to its block if it's running.
/// Returns the shell's output (from a repaint of its screen on) and where its
/// input frames go, like `pty_host::connect_shell`.
pub fn connect_shell(spawn: &Spawn) -> io::Result<(UnixStream, UnixStream)> {
    let mut ctl = Control::connect()?;
    let sid = ctl.session()?;
    let bid = match ctl.find_block(&sid, spawn.id)? {
        Some(bid) => bid,
        None => ctl.new_block(&sid, spawn)?,
    };
    // Take the block so it follows this tab's size.
    let _ = ctl.call("session.own_block", json!({ "session_id": sid, "block_ids": [bid], "mode": "take" }));
    let _ = ctl.block_method(&sid, &bid, "resize", size_args(spawn.cols, spawn.rows, spawn.cell_w, spawn.cell_h));
    let ticket = ctl.call(
        "data.connect",
        json!({ "session_id": sid, "block_id": bid, "data_ref_id": "terminal", "subprotocol": DATA_SUBPROTOCOL }),
    )?;
    let ticket = ticket["ticket"].as_str().ok_or_else(|| io::Error::other("data.connect gave no ticket"))?;
    let data = open_data(ticket)?;

    tabs().lock().unwrap().insert(spawn.id, Tab { sid: sid.clone(), bid: bid.clone(), pid: None, ended: false });

    let (out_tab, out_ours) = UnixStream::pair()?;
    let (in_tab, in_ours) = UnixStream::pair()?;
    let id = spawn.id;
    {
        let (sid, bid) = (sid.clone(), bid.clone());
        std::thread::Builder::new()
            .name("gx-rex-data".into())
            .spawn(move || {
                let mut out = out_ours;
                let _ = data_loop(data, &mut out, &sid, &bid);
                // Marked before the tab sees the end of its output, so it
                // finds the program ended when it asks.
                if let Some(t) = tabs().lock().unwrap().get_mut(&id) {
                    t.ended = true;
                }
                drop(out);
            })?;
    }
    std::thread::Builder::new()
        .name("gx-rex-input".into())
        .spawn(move || {
            let _ = input_loop(ctl, in_ours, &sid, &bid);
        })?;
    Ok((out_tab, in_tab))
}

fn open_data(ticket: &str) -> io::Result<Ws> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(ticket.trim_end_matches('='))
        .map_err(io::Error::other)?;
    let mut hello = Vec::with_capacity(1 + bytes.len());
    hello.push(OP_HELLO);
    hello.extend_from_slice(&bytes);
    let mut ws = ws_connect("/api/data", DATA_SUBPROTOCOL)?;
    ws.send(Message::Binary(hello.into())).map_err(ws_err)?;
    loop {
        match ws.read().map_err(ws_err)? {
            Message::Binary(b) if b.first() == Some(&OP_WELCOME) => break,
            Message::Binary(_) | Message::Text(_) => return Err(io::Error::other("Rex refused the data stream")),
            Message::Close(_) => return Err(io::Error::other("Rex closed the data stream")),
            _ => continue,
        }
    }
    ws.get_ref().set_read_timeout(None)?;
    Ok(ws)
}

/// Copy the block's output to the tab. On each snapshot, repaint the tab from
/// the server's copy of the screen and scrollback, and drop the output that
/// arrived while that was read (the repaint already has it).
fn data_loop(mut ws: Ws, out: &mut UnixStream, sid: &str, bid: &str) -> io::Result<()> {
    loop {
        match ws.read() {
            Ok(Message::Binary(b)) if b.starts_with(SNAPSHOT_MAGIC) => {
                // A control connection just for this read, so events don't
                // pile up on one that's idle between snapshots.
                let Ok(mut c) = Control::connect() else { continue };
                c.attach(sid)?;
                let screen = c.format_vt(sid, bid)?;
                out.write_all(RESET)?;
                out.write_all(screen.as_bytes())?;
                skip_ready(&mut ws)?;
            }
            Ok(Message::Binary(b)) => out.write_all(&b)?,
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Ok(()),
            Err(e) => return Err(ws_err(e)),
        }
    }
}

/// Drop data frames already waiting.
fn skip_ready(ws: &mut Ws) -> io::Result<()> {
    ws.get_ref().set_nonblocking(true)?;
    let r = loop {
        match ws.read() {
            Ok(Message::Binary(b)) if b.starts_with(SNAPSHOT_MAGIC) => continue,
            Ok(_) => continue,
            Err(tungstenite::Error::Io(e)) if timed_out(&e) => break Ok(()),
            Err(e) => break Err(ws_err(e)),
        }
    };
    ws.get_ref().set_nonblocking(false)?;
    r
}

/// Read `pty_host` frames from the tab and pass them on: typing to the
/// terminal's `write`, new sizes to its `resize`.
fn input_loop(mut ctl: Control, mut from_tab: UnixStream, sid: &str, bid: &str) -> io::Result<()> {
    from_tab.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut last_ping = Instant::now();
    let mut pending = Vec::new();
    loop {
        let mut head = [0u8; 5];
        match read_full(&mut from_tab, &mut head, &mut pending) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(e) if timed_out(&e) => {
                ctl.drain()?;
                if last_ping.elapsed() > Duration::from_secs(20) {
                    ctl.ws.send(Message::Ping(Vec::new().into())).map_err(ws_err)?;
                    last_ping = Instant::now();
                }
                continue;
            }
            Err(e) => return Err(e),
        }
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut payload = vec![0u8; len];
        from_tab.set_read_timeout(None)?;
        from_tab.read_exact(&mut payload)?;
        from_tab.set_read_timeout(Some(Duration::from_secs(2)))?;
        match head[0] {
            // Each waits for its reply: Rex runs requests side by side, so
            // keys sent without waiting can reach the program out of order.
            INPUT => {
                let data = String::from_utf8_lossy(&payload).into_owned();
                ctl.block_method(sid, bid, "write", json!({ "data": data }))?;
            }
            RESIZE if payload.len() >= 8 => {
                let v = |i: usize| u16::from_le_bytes([payload[i], payload[i + 1]]);
                ctl.block_method(sid, bid, "resize", size_args(v(0), v(2), v(4), v(6)))?;
            }
            _ => {}
        }
    }
}

/// Fill `buf`, keeping a partly read header across read timeouts. False at
/// the end of the stream.
fn read_full(s: &mut UnixStream, buf: &mut [u8; 5], pending: &mut Vec<u8>) -> io::Result<bool> {
    while pending.len() < buf.len() {
        let mut tmp = [0u8; 5];
        let n = s.read(&mut tmp[..buf.len() - pending.len()])?;
        if n == 0 {
            return Ok(false);
        }
        pending.extend_from_slice(&tmp[..n]);
    }
    buf.copy_from_slice(&pending[..5]);
    pending.clear();
    Ok(true)
}

// ---------- asked by gx ----------

/// End tab `id`'s block (its tab was closed).
pub fn kill(id: u64) {
    let known = tabs().lock().unwrap().remove(&id);
    // Off the UI thread: a tab closing shouldn't wait on the server.
    let _ = std::thread::Builder::new().name("gx-rex-kill".into()).spawn(move || close_block(id, known));
}

fn close_block(id: u64, known: Option<Tab>) {
    let Ok(mut ctl) = Control::connect() else { return };
    let (sid, bid) = match known {
        Some(t) => {
            if ctl.attach(&t.sid).is_err() {
                return;
            }
            (t.sid, Some(t.bid))
        }
        None => match ctl.session() {
            Ok(sid) => {
                let bid = ctl.find_block(&sid, id).ok().flatten();
                (sid, bid)
            }
            Err(_) => return,
        },
    };
    if let Some(bid) = bid {
        let _ = ctl.call("block.close", json!({ "session_id": sid, "block_id": bid }));
    }
}

/// At launch, gx names the tabs it reopened and the Vibe Host ends every
/// other shell. Rex keeps them: a shell is only ended by closing its tab, so a
/// tab gx couldn't bring back (one in a window with no folder, say) stays in
/// the `vibe` session, where Rex for Mac, iOS or `rex` can still reach it.
/// `GX_REX_RETAIN=close` ends them as the Vibe Host would.
pub fn retain(ids: &[u64]) {
    if std::env::var("GX_REX_RETAIN").is_ok_and(|v| v == "close") {
        close_others(ids);
    }
}

fn close_others(ids: &[u64]) {
    let Ok(mut ctl) = Control::connect() else { return };
    let Ok(sid) = ctl.session() else { return };
    let Ok(blocks) = ctl.vibe_blocks(&sid) else { return };
    for (id, bid) in blocks {
        if !ids.contains(&id) {
            let _ = ctl.call("block.close", json!({ "session_id": sid, "block_id": bid }));
        }
    }
}

/// How tab `id`'s program ended. Rex closes a block when its program exits,
/// so all that's known is that it did.
pub fn exit_status(id: u64) -> Option<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt;
    let ended = tabs().lock().unwrap().get(&id).is_some_and(|t| t.ended);
    ended.then(|| std::process::ExitStatus::from_raw(0))
}

/// The process id of tab `id`'s shell: the program in front when it started
/// (Rex starts it under `login`).
pub fn shell_pid(id: u64) -> Option<i32> {
    let tab = tabs().lock().unwrap().get(&id).cloned()?;
    if let Some(pid) = tab.pid {
        return Some(pid);
    }
    let mut ctl = Control::connect().ok()?;
    ctl.attach(&tab.sid).ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        let p = ctl.block_method(&tab.sid, &tab.bid, "process", json!({})).ok()?;
        if let Some(pid) = p["foreground"]["pid"].as_i64() {
            break pid as i32;
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if let Some(t) = tabs().lock().unwrap().get_mut(&id) {
        t.pid = Some(pid);
    }
    Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_socket_paths() {
        assert_eq!(
            percent_decode("/Users/a/Library/Application%20Support/rex/server.sock"),
            "/Users/a/Library/Application Support/rex/server.sock"
        );
        assert_eq!(percent_decode("/tmp/x%2"), "/tmp/x%2");
    }

    #[test]
    fn labels_round_trip() {
        assert_eq!(label(42), "vibe-42");
        assert_eq!(label(42).strip_prefix(LABEL_PREFIX).and_then(|s| s.parse::<u64>().ok()), Some(42));
    }

    /// Against a live Rex server: `cargo test rex_host -- --ignored`.
    #[test]
    #[ignore]
    fn round_trip_through_a_live_server() {
        fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
            let mut f = vec![kind];
            f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            f.extend_from_slice(payload);
            f
        }
        fn read_until(out: &mut UnixStream, want: &str) -> String {
            out.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            while !String::from_utf8_lossy(&seen).contains(want) {
                let n = out.read(&mut buf).expect("output");
                assert!(n > 0, "stream ended before {want:?}: {}", String::from_utf8_lossy(&seen));
                seen.extend_from_slice(&buf[..n]);
            }
            String::from_utf8_lossy(&seen).into_owned()
        }
        let id: u64 = rand::random::<u32>() as u64;
        let spawn = Spawn {
            id,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "printf 'READY\\n'; read x; echo \"got:$x\"; read y; echo \"y:$y\"; stty size; sleep 30".into()],
            cwd: Some("/tmp".into()),
            drain_on_exit: true,
            env: vec![("TERM_PROGRAM".into(), "gx".into())],
            cols: 90,
            rows: 25,
            cell_w: 8,
            cell_h: 16,
        };
        let (mut out, mut input) = connect_shell(&spawn).expect("connect");
        read_until(&mut out, "READY");
        assert!(knows(id));
        assert!(shell_pid(id).is_some(), "pid");
        let mut p = Vec::new();
        for v in [100u16, 30, 8, 16] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        input.write_all(&frame(RESIZE, &p)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        input.write_all(&frame(INPUT, b"hello\r")).unwrap();
        // One key per frame, as fast as they come: they must arrive in order.
        let keys = "abcdefghijklmnopqrstuvwxyz0123456789";
        for k in keys.bytes() {
            input.write_all(&frame(INPUT, &[k])).unwrap();
        }
        input.write_all(&frame(INPUT, b"\r")).unwrap();
        let seen = read_until(&mut out, "30 100");
        assert!(seen.contains("got:hello"), "{seen}");
        assert!(seen.contains(&format!("y:{keys}")), "{seen}");
        // A second tab with the same id connects back to the same block.
        drop((out, input));
        let (mut again, _in2) = connect_shell(&spawn).expect("reconnect");
        read_until(&mut again, "got:hello");
        close_block(id, tabs().lock().unwrap().remove(&id));
        let mut ctl = Control::connect().unwrap();
        let sid = ctl.session().unwrap();
        assert_eq!(ctl.find_block(&sid, id).unwrap(), None, "block closed");
    }

    /// Closes every vibe block on the server but one: only with REX_TEST_RETAIN=1.
    #[test]
    #[ignore]
    fn close_others_keeps_only_the_given_tabs() {
        if std::env::var_os("REX_TEST_RETAIN").is_none() {
            return;
        }
        let mut ctl = Control::connect().unwrap();
        let sid = ctl.session().unwrap();
        let before = ctl.vibe_blocks(&sid).unwrap();
        let keep = before.first().map(|(id, _)| *id).into_iter().collect::<Vec<_>>();
        close_others(&keep);
        let after = ctl.vibe_blocks(&sid).unwrap();
        assert_eq!(after.iter().map(|(id, _)| *id).collect::<Vec<_>>(), keep, "before: {before:?}");
    }

    #[test]
    fn size_args_skip_unknown_cells() {
        assert_eq!(size_args(100, 30, 0, 0), json!({ "columns": 100, "rows": 30 }));
        assert_eq!(size_args(100, 30, 8, 16), json!({ "columns": 100, "rows": 30, "cell_width_px": 8, "cell_height_px": 16 }));
    }
}
