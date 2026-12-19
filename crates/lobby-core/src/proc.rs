//! Subprocess helpers with a hard timeout. The Python used `subprocess.run(..., timeout=…)`
//! everywhere; `std::process` has no timeout, so this spawns the child, drains both pipes on
//! threads (a full pipe would deadlock the child), and kills the process group's child when the
//! deadline passes.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Out {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl Out {
    pub fn ok(&self) -> bool {
        !self.timed_out && self.code == 0
    }
    /// Python `_tail((stdout + "\n" + stderr), n)`.
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

/// Run `prog args…` in `cwd`. `stdin` is written then closed. `git_env` adds the env git needs
/// so it can never stop to prompt (a prompt in a daemon hangs until the lease dies).
pub fn run_program(
    prog: &str,
    args: &[String],
    cwd: &Path,
    stdin: Option<&str>,
    envs: &[(String, String)],
    timeout_secs: u64,
    git_env: bool,
) -> std::io::Result<Out> {
    let mut cmd = Command::new(prog);
    // cmd.exe does not understand the `\"` escaping std applies to arguments, so hand it the
    // command line verbatim: `/S /C "<line>"` strips exactly the outer quotes.
    #[cfg(windows)]
    match args {
        [flag, line] if prog == "cmd" && flag == "/C" => {
            use std::os::windows::process::CommandExt;
            cmd.args(["/S", "/C"]).raw_arg(format!("\"{line}\""));
        }
        _ => {
            cmd.args(args);
        }
    }
    #[cfg(not(windows))]
    cmd.args(args);
    cmd.current_dir(cwd)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if git_env {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        // `/bin/true` does not exist on Windows; GIT_TERMINAL_PROMPT=0 alone still stops the prompt.
        #[cfg(unix)]
        cmd.env("GIT_ASKPASS", "/bin/true");
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    if let Some(input) = stdin {
        if let Some(mut si) = child.stdin.take() {
            let data = input.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = si.write_all(&data);
            });
        }
    }
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(s) => break Some(s),
            None => {
                if timeout_secs != 0 && start.elapsed() >= Duration::from_secs(timeout_secs) {
                    // On Windows `child.kill()` only ends the direct child (e.g. cmd.exe); take
                    // down the whole tree it spawned so the pipes close.
                    #[cfg(windows)]
                    kill_tree(child.id());
                    let _ = child.kill();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    let code = status.and_then(|s| s.code()).map(|c| c as i64).unwrap_or(if timed_out { 124 } else { -1 });
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    Ok(Out { code, stdout, stderr, timed_out })
}

/// Force-kill a process and everything it spawned (`taskkill /T`). Windows only: the Unix path
/// relies on `child.kill()` of the direct child, as before.
#[cfg(windows)]
fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `bash -lc <cmd>` in `cwd` (how the Python runs accept / verify / exec / agent hooks).
/// Windows has no guaranteed `bash` on PATH, so it runs `cmd /C <cmd>` instead: plain commands
/// work natively, while bash-only syntax (`&&` besides cmd's, `$(...)`, `2>/dev/null`, quoting)
/// is not interpreted — the callers' commands (verify / accept / exec / planner) are plain
/// command lines, so they run unchanged.
#[cfg(not(windows))]
pub fn run_shell(
    cmd: &str,
    cwd: &Path,
    stdin: Option<&str>,
    envs: &[(String, String)],
    timeout_secs: u64,
) -> std::io::Result<Out> {
    run_program("bash", &["-lc".to_string(), cmd.to_string()], cwd, stdin, envs, timeout_secs, false)
}

#[cfg(windows)]
pub fn run_shell(
    cmd: &str,
    cwd: &Path,
    stdin: Option<&str>,
    envs: &[(String, String)],
    timeout_secs: u64,
) -> std::io::Result<Out> {
    run_program("cmd", &["/C".to_string(), cmd.to_string()], cwd, stdin, envs, timeout_secs, false)
}

#[cfg(all(test, windows))]
mod windows_tests {
    #[test]
    fn run_shell_keeps_quotes() {
        let out = super::run_shell(r#"echo "a b""#, &std::env::temp_dir(), None, &[], 30).unwrap();
        assert_eq!(out.stdout.trim(), r#""a b""#);
    }
}
