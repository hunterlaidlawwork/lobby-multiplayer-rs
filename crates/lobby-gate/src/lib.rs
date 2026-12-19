//! The merge gate: run a task's accept command (or the lobby `--verify`) in a throwaway
//! worktree, enforce the touches list, merge to main and push. Direct port of `lobby.py`'s
//! `git`, `_tail`, `gate_check`, `integrate`, `verify_main` and the worktree half of
//! `run_planner` / `_run_agent`.

use lobby_core::proc::{run_program, run_shell, Out};
use lobby_core::tasks::touches_cover;
use lobby_core::App;
use serde_json::Value as Json;
use std::path::{Path, PathBuf};

pub fn tail(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let total = s.chars().count();
        s.chars().skip(total - n).collect()
    }
}

/// `git …` in `cwd`, 180 s timeout, never prompting for credentials.
pub fn git(args: &[&str], cwd: &Path) -> Out {
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    match run_program("git", &owned, cwd, None, &[], 180, true) {
        Ok(o) => o,
        Err(e) => Out { code: 127, stdout: String::new(), stderr: e.to_string(), timed_out: false },
    }
}

pub fn scratch_dir(prefix: &str) -> PathBuf {
    let mut p =
        std::env::temp_dir().join(format!("{prefix}{}-{}", std::process::id(), lobby_core::store::random_hex(4)));
    let _ = std::fs::create_dir_all(&p);
    p = p.canonicalize().unwrap_or(p);
    // Windows canonicalize() returns a verbatim path (`\\?\C:\...`) that git and
    // other child tools reject ("could not create leading directories"); strip it.
    #[cfg(windows)]
    {
        p = strip_verbatim(p);
    }
    p
}

/// Drops the `\\?\` verbatim prefix Windows canonicalize() adds, so child tools (git)
/// accept the path. UNC verbatim paths (`\\?\UNC\server\share`) map back to `\\server\share`.
#[cfg(windows)]
fn strip_verbatim(p: std::path::PathBuf) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest);
    }
    p
}

fn title_of(t: &Json) -> String {
    t["title"].as_str().unwrap_or("").to_string()
}

fn id_of(t: &Json) -> i64 {
    t["id"].as_i64().unwrap_or(0)
}

fn touches_of(t: &Json) -> Vec<String> {
    serde_json::from_value::<Vec<String>>(t["touches"].clone()).unwrap_or_else(|_| vec!["*".into()])
}

/// The merge gate. Runs the task's own accept command (or the lobby `--verify` when the task has
/// none) in the candidate worktree, then ALSO runs the lobby `--verify` whenever the task shipped
/// a different accept — a narrow task check must not land a change that breaks the rest of the
/// repo. Returns "" or the failure message.
pub fn gate_check(app: &App, wt: &Path, t: &Json) -> String {
    let cfg = &app.cfg;
    let verify = cfg.verify.trim().to_string();
    if cfg.gate_verify_only && verify.is_empty() {
        return "gate misconfigured: --gate-verify-only needs --verify".into();
    }
    let cmd = if cfg.gate_verify_only {
        String::new()
    } else {
        let a = t["accept"].as_str().unwrap_or("").trim().to_string();
        if a.is_empty() {
            verify.clone()
        } else {
            a
        }
    };
    if !cmd.is_empty() {
        match run_shell(&cmd, wt, None, &[], cfg.verify_timeout) {
            Ok(p) => {
                if p.timed_out {
                    return format!("acceptance timed out after {}s", cfg.verify_timeout);
                }
                if p.code != 0 {
                    return format!(
                        "acceptance failed (exit {}): {}",
                        p.code,
                        tail(&format!("{}\n{}", p.stdout, p.stderr), 1200)
                    );
                }
            }
            Err(e) => return format!("acceptance failed to start: {e}"),
        }
    }
    if !verify.is_empty() && verify != cmd {
        match run_shell(&verify, wt, None, &[], cfg.verify_timeout) {
            Ok(p) => {
                if p.timed_out {
                    return format!("repo verify timed out after {}s", cfg.verify_timeout);
                }
                if p.code != 0 {
                    return format!(
                        "repo verify failed after task acceptance (exit {}): {}",
                        p.code,
                        tail(&format!("{}\n{}", p.stdout, p.stderr), 1200)
                    );
                }
            }
            Err(e) => return format!("repo verify failed to start: {e}"),
        }
    }
    String::new()
}

fn split_paths(s: &str) -> Vec<String> {
    s.split_whitespace().map(|x| x.to_string()).collect()
}

/// Fetch the task branch (or apply its patch), run the gate on it, merge to main if green.
pub fn integrate(app: &App, t: &Json) -> (bool, String) {
    let repo = app.cfg.repo.clone();
    let tmp = scratch_dir("lobby-verify-");
    let wt = tmp.join("wt");
    let result = integrate_inner(app, t, &repo, &tmp, &wt);
    let _ = git(&["worktree", "remove", "--force", &wt.to_string_lossy()], &repo);
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn integrate_inner(app: &App, t: &Json, repo: &Path, tmp: &Path, wt: &Path) -> (bool, String) {
    let tid = id_of(t);
    let title = title_of(t);
    let touches = touches_of(t);
    let merge_msg = format!("lobby #{tid}: {title}");
    let wt_s = wt.to_string_lossy().to_string();

    let patch = t["patch"].as_str().filter(|s| !s.is_empty());
    if let Some(patch) = patch {
        // The worker had no repo credentials: its diff arrived as a git patch. Apply it to
        // current origin main here, on the host that does have push rights.
        let f = git(&["fetch", "origin", "main"], repo);
        if f.code != 0 {
            return (false, format!("fetch main failed: {}", tail(&f.stderr, 800)));
        }
        let add = git(&["worktree", "add", "--detach", &wt_s, "FETCH_HEAD"], repo);
        if add.code != 0 {
            return (false, format!("worktree add failed: {}", tail(&add.stderr, 800)));
        }
        let base = git(&["rev-parse", "HEAD"], wt).stdout.trim().to_string();
        let pf = tmp.join("submission.patch");
        if let Err(e) = std::fs::write(&pf, patch) {
            return (false, format!("could not write patch: {e}"));
        }
        let pf_s = pf.to_string_lossy().to_string();
        let am = git(&["-c", "user.name=lobby", "-c", "user.email=lobby@localhost", "am", "--3way", &pf_s], wt);
        if am.code != 0 {
            let _ = git(&["am", "--abort"], wt);
            return (
                false,
                format!("patch did not apply to main: {}", tail(&format!("{}{}", am.stdout, am.stderr), 1200)),
            );
        }
        let changed = split_paths(&git(&["diff", "--name-only", &base, "HEAD"], wt).stdout);
        let outside = touches_cover(&touches, &changed);
        if !outside.is_empty() {
            return (
                false,
                format!(
                    "changed files outside this task's touches: {}",
                    outside.iter().take(12).cloned().collect::<Vec<_>>().join(", ")
                ),
            );
        }
        let rev = git(&["rev-parse", "HEAD"], wt).stdout.trim().to_string();
        let err = gate_check(app, wt, t);
        if !err.is_empty() {
            return (false, err);
        }
        let _ = git(&["worktree", "remove", "--force", &wt_s], repo);
        let m = git(
            &[
                "-c",
                "user.name=lobby",
                "-c",
                "user.email=lobby@localhost",
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                &merge_msg,
                &rev,
            ],
            repo,
        );
        if m.code != 0 {
            let _ = git(&["merge", "--abort"], repo);
            return (false, format!("merge failed: {}", tail(&format!("{}{}", m.stdout, m.stderr), 1200)));
        }
        let push = git(&["push", "origin", "HEAD:main"], repo);
        if push.code != 0 {
            return (true, format!("merged locally but push failed: {}", tail(&push.stderr, 800)));
        }
        return (true, String::new());
    }

    let branch = t["branch"].as_str().unwrap_or("").to_string();
    let f = git(&["fetch", "origin", &branch], repo);
    if f.code != 0 {
        let l = git(&["fetch", "origin", &format!("+refs/heads/{branch}:refs/lobby/{branch}")], repo);
        if l.code != 0 {
            let msg = if !f.stderr.trim().is_empty() { &f.stderr } else { &l.stderr };
            return (false, format!("fetch failed: {}", tail(msg, 800)));
        }
    }
    let add = git(&["worktree", "add", "--detach", &wt_s, "FETCH_HEAD"], repo);
    if add.code != 0 {
        return (false, format!("worktree add failed: {}", tail(&add.stderr, 800)));
    }
    let base = git(&["merge-base", "FETCH_HEAD", "main"], repo).stdout.trim().to_string();
    let changed = if base.is_empty() {
        Vec::new()
    } else {
        split_paths(&git(&["diff", "--name-only", &base, "FETCH_HEAD"], repo).stdout)
    };
    let outside = touches_cover(&touches, &changed);
    if !outside.is_empty() {
        return (
            false,
            format!(
                "changed files outside this task's touches: {}",
                outside.iter().take(12).cloned().collect::<Vec<_>>().join(", ")
            ),
        );
    }
    let err = gate_check(app, wt, t);
    if !err.is_empty() {
        return (false, err);
    }
    let _ = git(&["worktree", "remove", "--force", &wt_s], repo);
    let m = git(
        &[
            "-c",
            "user.name=lobby",
            "-c",
            "user.email=lobby@localhost",
            "merge",
            "--no-ff",
            "--no-edit",
            "-m",
            &merge_msg,
            "FETCH_HEAD",
        ],
        repo,
    );
    if m.code != 0 {
        let _ = git(&["merge", "--abort"], repo);
        return (false, format!("merge failed: {}", tail(&format!("{}{}", m.stdout, m.stderr), 1200)));
    }
    let push = git(&["push", "origin", "HEAD:main"], repo);
    if push.code != 0 {
        return (true, format!("merged locally but push failed: {}", tail(&push.stderr, 800)));
    }
    (true, String::new())
}

/// Run the lobby `--verify` against current main in a throwaway worktree.
/// `""` = pass or no verify.
pub fn verify_main(app: &App) -> String {
    let v = app.cfg.verify.trim().to_string();
    if v.is_empty() {
        return String::new();
    }
    let repo = &app.cfg.repo;
    let tmp = scratch_dir("lobby-done-");
    let wt = tmp.join("wt");
    let wt_s = wt.to_string_lossy().to_string();
    let add = git(&["worktree", "add", "--detach", &wt_s, "HEAD"], repo);
    let out = if add.code != 0 {
        format!("could not check out main to verify: {}", tail(&add.stderr, 300))
    } else {
        match run_shell(&v, &wt, None, &[], app.cfg.verify_timeout) {
            Ok(p) => {
                if p.timed_out {
                    format!("verify timed out after {}s", app.cfg.verify_timeout)
                } else if p.code != 0 {
                    // Keep the exit code in the message: empty output must not read as a pass.
                    format!("verify exited {}: {}", p.code, tail(&format!("{}\n{}", p.stdout, p.stderr), 600))
                } else {
                    String::new()
                }
            }
            Err(e) => format!("verify failed to start: {e}"),
        }
    };
    let _ = git(&["worktree", "remove", "--force", &wt_s], repo);
    let _ = std::fs::remove_dir_all(&tmp);
    out
}

/// A detached throwaway worktree at HEAD for running an agent (planner / brain). Returns
/// `(root_dir, cwd)` where `cwd` is the worktree, or the repo itself when HEAD has no commit.
pub fn agent_worktree(app: &App, prefix: &str) -> (PathBuf, PathBuf, bool) {
    let repo = app.cfg.repo.clone();
    let tmp = scratch_dir(prefix);
    let wt = tmp.join("wt");
    let add = git(&["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"], &repo);
    if add.code == 0 {
        (tmp, wt, true)
    } else {
        (tmp, repo, false)
    }
}

pub fn agent_worktree_cleanup(app: &App, root: &Path, wt: &Path, had_wt: bool) {
    if had_wt {
        let _ = git(&["worktree", "remove", "--force", &wt.to_string_lossy()], &app.cfg.repo);
    }
    let _ = std::fs::remove_dir_all(root);
}
