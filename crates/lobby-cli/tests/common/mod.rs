//! Shared harness for the integration suite: a throwaway bare origin + checkout, a spawned
//! `lobby up` server on a free port, and tiny HTTP helpers. Each test gets its own temp dir.

use serde_json::Value as Json;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lobby")
}

pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("lobby-it-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git").args(args).current_dir(dir).env("GIT_TERMINAL_PROMPT", "0").output().expect("git")
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Bare origin (main) + a seed commit pushed + a clean checkout whose origin is the bare repo.
pub fn seed_repo(root: &Path) -> (PathBuf, PathBuf) {
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    let checkout = root.join("checkout");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    git_ok(root, &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
    git_ok(&seed, &["init", "-q", "-b", "main"]);
    std::fs::write(seed.join("README.md"), "seed\n").unwrap();
    git_ok(&seed, &["add", "README.md"]);
    git_ok(&seed, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "seed"]);
    git_ok(&seed, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git_ok(&seed, &["push", "-q", "origin", "main"]);
    git_ok(root, &["clone", "-q", "-b", "main", origin.to_str().unwrap(), checkout.to_str().unwrap()]);
    (origin, checkout)
}

pub fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let p = l.local_addr().unwrap().port();
    drop(l);
    p
}

pub struct Lobby {
    pub child: Child,
    pub base: String,
    pub state: PathBuf,
    pub log: PathBuf,
}

impl Lobby {
    pub fn host_token(&self) -> String {
        std::fs::read_to_string(self.state.join("host.token")).unwrap().trim().to_string()
    }
    pub fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Lobby {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn start_lobby(root: &Path, checkout: &Path, extra: &[&str]) -> Lobby {
    start_lobby_env(root, checkout, extra, &[])
}

pub fn start_lobby_env(root: &Path, checkout: &Path, extra: &[&str], envs: &[(&str, &str)]) -> Lobby {
    let port = free_port();
    let state = root.join("state");
    let log = root.join("up.log");
    let logf = std::fs::File::create(&log).unwrap();
    let logf2 = logf.try_clone().unwrap();
    let mut cmd = Command::new(bin());
    cmd.args([
        "up",
        "--repo",
        checkout.to_str().unwrap(),
        "--port",
        &port.to_string(),
        "--state",
        state.to_str().unwrap(),
    ])
    .args(extra)
    .env("LOBBY_HOME", root.join("home"))
    .env_remove("LOBBY_PROFILE")
    .stdout(Stdio::from(logf))
    .stderr(Stdio::from(logf2));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect("spawn lobby up");
    let base = format!("http://127.0.0.1:{port}");
    let lobby = Lobby { child, base, state, log };
    wait_until(8000, || (get(&format!("http://127.0.0.1:{port}/api/state")).0 == 200).then_some(()))
        .unwrap_or_else(|| panic!("lobby did not come up on {port}: {}", lobby.log_text()));
    lobby
}

/// Run a `lobby` CLI subcommand with LOBBY_HOME under `root`.
pub fn cli(root: &Path, args: &[&str]) -> Output {
    cli_env(root, args, &[])
}

/// Run a `lobby` CLI subcommand with explicit environment additions and no inherited
/// `LOBBY_PROFILE`.
pub fn cli_env(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(args).env("LOBBY_HOME", root.join("home")).env("GIT_TERMINAL_PROMPT", "0").env_remove("LOBBY_PROFILE");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("lobby cli")
}

pub fn cli_ok(root: &Path, args: &[&str]) -> String {
    let out = cli(root, args);
    assert!(
        out.status.success(),
        "lobby {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn raw(method: &str, url: &str, token: Option<&str>, body: Option<&Json>) -> (u16, String) {
    let ag = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
    let mut r = ag.request(method, url);
    if let Some(t) = token {
        r = r.set("X-Lobby-Token", t);
    }
    let res = match body {
        Some(b) => r.set("Content-Type", "application/json").send_json(b.clone()),
        None => r.call(),
    };
    match res {
        Ok(resp) => {
            let status = resp.status();
            let mut s = String::new();
            let mut rd = resp.into_reader();
            let _ = rd.read_to_string(&mut s);
            (status, s)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let mut s = String::new();
            let mut rd = resp.into_reader();
            let _ = rd.read_to_string(&mut s);
            (code, s)
        }
        Err(e) => (0, e.to_string()),
    }
}

pub fn get(url: &str) -> (u16, String) {
    raw("GET", url, None, None)
}

pub fn get_json(url: &str) -> (u16, Json) {
    let (st, body) = get(url);
    (st, serde_json::from_str(&body).unwrap_or(Json::Null))
}

pub fn post_json(url: &str, token: Option<&str>, body: &Json) -> (u16, Json) {
    let (st, b) = raw("POST", url, token, Some(body));
    (st, serde_json::from_str(&b).unwrap_or(Json::Null))
}

pub fn get_auth_json(url: &str, token: &str) -> (u16, Json) {
    let (st, b) = raw("GET", url, Some(token), None);
    (st, serde_json::from_str(&b).unwrap_or(Json::Null))
}

pub fn join(base: &str, name: &str) -> String {
    let (st, j) = post_json(&format!("{base}/api/join"), None, &serde_json::json!({"name": name}));
    assert_eq!(st, 200, "join: {j}");
    j["token"].as_str().unwrap().to_string()
}

pub fn add_task(base: &str, token: &str, body: Json) -> (u16, Json) {
    post_json(&format!("{base}/api/task"), Some(token), &body)
}

/// Poll `f` until it returns Some, or panic after `ms`.
pub fn wait_until<T, F: FnMut() -> Option<T>>(ms: u64, mut f: F) -> Option<T> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(ms) {
        if let Some(v) = f() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    None
}

pub fn task_state(base: &str, id: i64) -> Option<String> {
    let (_, j) = get_json(&format!("{base}/api/state"));
    j["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["id"].as_i64() == Some(id))
        .map(|t| t["state"].as_str().unwrap_or("").to_string())
}

pub fn wait_state(base: &str, id: i64, want: &str, ms: u64) -> bool {
    wait_until(ms, || if task_state(base, id).as_deref() == Some(want) { Some(()) } else { None }).is_some()
}

#[cfg(unix)]
pub fn task(base: &str, id: i64) -> Json {
    let (_, j) = get_json(&format!("{base}/api/state"));
    j["tasks"].as_array().unwrap().iter().find(|t| t["id"].as_i64() == Some(id)).cloned().unwrap_or(Json::Null)
}

/// Run a worker for one task; returns its exit status.
#[cfg(unix)]
pub fn work_once(root: &Path, base: &str, token: &str, bot: &str, extra: &[&str]) -> Output {
    work_once_env(root, base, token, bot, extra, &[])
}

/// Run a worker for one task with explicit environment additions.
#[cfg(unix)]
pub fn work_once_env(root: &Path, base: &str, token: &str, bot: &str, extra: &[&str], envs: &[(&str, &str)]) -> Output {
    let dir = root.join(format!("w-{bot}"));
    let mut args: Vec<String> = vec![
        "work".into(),
        "--lobby".into(),
        base.into(),
        "--token".into(),
        token.into(),
        "--bot".into(),
        bot.into(),
        "--dir".into(),
        dir.to_string_lossy().to_string(),
        "--once".into(),
        "--timeout".into(),
        "60".into(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    let argrefs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    cli_env(root, &argrefs, envs)
}

/// A stub command that reads the prompt on stdin and prints `reply` on stdout.
/// A POSIX shell script, so unix-only.
#[cfg(unix)]
pub fn write_stub(dir: &Path, name: &str, reply: &str) -> String {
    let path = dir.join(name);
    let body = format!("#!/bin/sh\ncat > /dev/null\ncat <<'LOBBY_STUB_EOF'\n{reply}\nLOBBY_STUB_EOF\n");
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().to_string()
}
