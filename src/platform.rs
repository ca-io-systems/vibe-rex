//! OS integration shared by the browser, agents, terminal and workspace.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command},
};

/// Keep existing ~/.gx installations in place on every OS.
pub fn home_dir() -> Option<PathBuf> {
    // HOME overrides are useful on Unix; Windows' native profile is authoritative.
    dirs::home_dir()
}

pub fn gx_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".gx"))
}

pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| path.into()),
        None => path.into(),
    }
}

/// Resolve executable extensions on Windows, and common GUI-launch PATH omissions.
pub fn executable(program: impl AsRef<std::ffi::OsStr>) -> Option<PathBuf> {
    let program = program.as_ref();
    if let Ok(path) = which::which(program) {
        return Some(path);
    }
    let mut paths: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = home_dir() {
        paths.extend([
            home.join(".local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            home.join(".opencode/bin"),
        ]);
    }
    #[cfg(unix)]
    paths.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        paths.push(PathBuf::from(appdata).join("npm"));
    }
    which::which_in(
        program,
        std::env::join_paths(paths).ok(),
        std::env::current_dir().ok()?,
    )
    .ok()
}

pub const MONO_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "DejaVu Sans Mono"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    Posix,
    Fish,
    PowerShell,
    Cmd,
}

#[derive(Debug)]
pub struct Shell {
    pub program: PathBuf,
    kind: ShellKind,
}

impl Shell {
    fn from_path(program: PathBuf) -> Self {
        let name = program
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let kind = match name.as_str() {
            "pwsh" | "powershell" => ShellKind::PowerShell,
            "cmd" => ShellKind::Cmd,
            "fish" => ShellKind::Fish,
            _ => ShellKind::Posix,
        };
        Self { program, kind }
    }

    pub fn detect() -> Self {
        if let Some(path) = std::env::var_os("GX_SHELL").filter(|p| !p.is_empty()) {
            return Self::from_path(path.into());
        }
        #[cfg(windows)]
        {
            // Windows PowerShell ships with supported Windows versions.
            let path = executable("pwsh")
                .or_else(|| executable("powershell"))
                .or_else(|| std::env::var_os("COMSPEC").map(PathBuf::from))
                .unwrap_or_else(|| "cmd.exe".into());
            Self::from_path(path)
        }
        #[cfg(not(windows))]
        {
            let path = std::env::var_os("SHELL")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .or_else(|| executable("bash"))
                .unwrap_or_else(|| "/bin/sh".into());
            Self::from_path(path)
        }
    }

    pub fn args(&self, command: Option<&str>) -> Vec<String> {
        match (self.kind, command) {
            (ShellKind::PowerShell, Some(command)) => vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-Command".into(),
                command.into(),
            ],
            (ShellKind::PowerShell, None) => vec!["-NoLogo".into()],
            (ShellKind::Cmd, Some(command)) => vec![
                "/D".into(),
                "/S".into(),
                "/C".into(),
                format!("\"{command}\""),
            ],
            (ShellKind::Cmd, None) => vec!["/D".into()],
            // Load the user's interactive PATH setup for project commands.
            (_, Some(command)) => vec!["-l".into(), "-i".into(), "-c".into(), command.into()],
            (_, None) => vec!["-l".into()],
        }
    }

    pub fn tty_program(&self) -> String {
        let program = self.program.to_string_lossy();
        // Alacritty quotes arguments, but inserts the program verbatim into CreateProcessW.
        if cfg!(windows) {
            format!("\"{program}\"")
        } else {
            program.into_owned()
        }
    }

    #[cfg(windows)]
    pub fn escape_args(&self) -> bool {
        self.kind != ShellKind::Cmd
    }

    pub fn command_line(
        &self,
        program: &Path,
        args: &[String],
        env: &[(String, String)],
    ) -> String {
        let words =
            std::iter::once(program.to_string_lossy().into_owned()).chain(args.iter().cloned());
        match self.kind {
            ShellKind::PowerShell => {
                let quote = |s: &str| format!("'{}'", s.replace('\'', "''"));
                // Environment names come from agent configuration, so quote them too.
                let mut result = env
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "[Environment]::SetEnvironmentVariable({}, {}, 'Process'); ",
                            quote(k),
                            quote(v)
                        )
                    })
                    .collect::<String>();
                result.push_str("& ");
                result.push_str(&words.map(|s| quote(&s)).collect::<Vec<_>>().join(" "));
                result
            }
            ShellKind::Cmd => {
                // Run literal argv through PowerShell rather than interpolating it into cmd syntax.
                let powershell = Self {
                    program: PathBuf::new(),
                    kind: ShellKind::PowerShell,
                };
                let script = powershell.command_line(program, args, env);
                use base64::Engine;
                let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
                format!(
                    "powershell.exe -NoLogo -NoProfile -EncodedCommand {}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            }
            ShellKind::Posix | ShellKind::Fish => {
                let mut result: Vec<String> = env
                    .iter()
                    .map(|(k, v)| format!("{}={}", quote_posix(k), quote_posix(v)))
                    .collect();
                if !result.is_empty() {
                    result.insert(0, "env".into());
                }
                result.extend(words.map(|s| quote_posix(&s)));
                result.join(" ")
            }
        }
    }
}

pub(crate) fn quote_posix(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=@:+,".contains(c))
    {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Background utilities should never open a console window on Windows.
pub fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

pub fn desktop_command_output(command: &mut Command, input: Option<&[u8]>) -> std::io::Result<std::process::Output> {
    #[cfg(all(unix, not(test)))]
    return crate::host::command::output(command, input);
    #[cfg(any(not(unix), test))]
    {
        use std::{io::Write, process::Stdio};
        let Some(input) = input else { return command.output(); };
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let mut stdin = child.stdin.take().expect("configured pipe");
        std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(input));
            let output = child.wait_with_output();
            let written = writer.join().map_err(|_| std::io::Error::other("Could not write command input."))?;
            let output = output?;
            if output.status.success() { written?; }
            Ok(output)
        })
    }
}

pub fn notify(title: String, body: String) {
    std::thread::spawn(move || {
        // Left unset, mac-notification-sys looks up an app literally named
        // "use_default" via Launch Services, which pops a "Choose Application"
        // dialog. Name the sender explicitly: gx's own bundle when packaged,
        // Terminal for unbundled dev builds.
        #[cfg(target_os = "macos")]
        {
            static SENDER: std::sync::Once = std::sync::Once::new();
            SENDER.call_once(|| {
                let bundled = std::env::current_exe()
                    .is_ok_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"));
                let _ = notify_rust::set_application(if bundled { "dev.gx.rex" } else { "com.apple.Terminal" });
            });
        }
        let mut notification = notify_rust::Notification::new();
        notification.appname("Vibe").summary(&title).body(&body);
        #[cfg(windows)]
        if dirs::data_dir().is_some_and(|path| {
            ["Vibe.lnk", "gx.lnk"].iter().any(|shortcut| {
                path.join("Microsoft/Windows/Start Menu/Programs")
                    .join(shortcut)
                    .is_file()
            })
        }) {
            notification.app_id("dev.gx.rex");
        }
        if let Err(error) = notification.show() {
            eprintln!("gx: couldn't show notification: {error}");
        }
    });
}

/// Own the agent's descendants as well as its immediate adapter process.
#[cfg(windows)]
pub struct ProcessTree(std::os::windows::io::OwnedHandle);

#[cfg(not(windows))]
pub struct ProcessTree;

impl ProcessTree {
    pub fn attach(child: &Child) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            use std::{
                mem::{size_of, zeroed},
                os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            };
            use windows_sys::Win32::System::JobObjects::*;
            // SAFETY: the job handle is owned until drop; all buffers have the API's exact type/size.
            unsafe {
                let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if raw.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let handle = OwnedHandle::from_raw_handle(raw);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    raw,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) == 0
                    || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(Self(handle))
            }
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(Self)
        }
    }

    pub fn terminate(&self, child: &mut Child) {
        #[cfg(unix)]
        {
            // Do not spawn /bin/kill: cleanup must still work when the host
            // has run out of descriptors needed to start another process.
            if let Ok(pid) = i32::try_from(child.id()) {
                unsafe { libc::kill(-pid, libc::SIGTERM); }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: self owns this job for the whole call.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(
                    self.0.as_raw_handle(),
                    1,
                );
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_shell_arguments() {
        assert_eq!(
            Shell::from_path("powershell.exe".into()).args(Some("echo hello")),
            ["-NoLogo", "-NoProfile", "-Command", "echo hello"]
        );
        assert_eq!(
            Shell::from_path("cmd.exe".into()).args(Some("echo hello")),
            ["/D", "/S", "/C", "\"echo hello\""]
        );
        assert_eq!(
            Shell::from_path("/bin/bash".into()).args(Some("echo hello")),
            ["-l", "-i", "-c", "echo hello"]
        );
    }

    #[test]
    fn login_commands_quote_data_for_each_shell() {
        let args = vec!["it's $HOME; echo danger".into()];
        let env = vec![("TOKEN".into(), "a b'c".into())];
        let posix =
            Shell::from_path("bash".into()).command_line(Path::new("/a b/agent"), &args, &env);
        assert_eq!(
            posix,
            "env TOKEN='a b'\\''c' '/a b/agent' 'it'\\''s $HOME; echo danger'"
        );
        let powershell = Shell::from_path("pwsh.exe".into()).command_line(
            Path::new("C:\\a b\\agent.exe"),
            &args,
            &env,
        );
        assert_eq!(
            powershell,
            "[Environment]::SetEnvironmentVariable('TOKEN', 'a b''c', 'Process'); & 'C:\\a b\\agent.exe' 'it''s $HOME; echo danger'"
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolves_and_runs_windows_command_shims() {
        let root = std::env::temp_dir().join(format!("gx shim test {}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("agent.cmd");
        std::fs::write(&script, "@echo off\r\necho %1\r\n").unwrap();
        let program = executable(root.join("agent")).expect("resolve .cmd through PATHEXT");
        let output = background_command(program).arg("one two").output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("one two"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_terminates_agent_process() {
        let mut child = background_command("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-Command",
                "Start-Sleep -Seconds 60",
            ])
            .spawn()
            .unwrap();
        let tree = ProcessTree::attach(&child).unwrap();
        tree.terminate(&mut child);
        assert!(child.try_wait().unwrap().is_some());
    }
}
