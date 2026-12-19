//! Integration suite for the Rust lobby — the scenarios from `attack_lock.py` that cover the
//! board, the gate and the public API. Each test stands up its own bare origin, checkout, state
//! dir and free port, and drives the real `lobby` binary over HTTP.

mod common;

use common::*;
use serde_json::{json, Value as Json};

// Tests that drive the server through POSIX shell commands (`--verify true`, `test -f`, stubs)
// only run on unix.
#[cfg(unix)]
#[test]
fn drain_happy_path_join_task_worker_merge() {
    let t = TempDir::new("drain");
    let (origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "30"]);
    let token = join(&lobby.base, "zoe");

    let (st, j) = add_task(
        &lobby.base,
        &token,
        json!({"title": "add hello", "spec": "write hello.txt", "touches": ["hello.txt"], "accept": "test -f hello.txt"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["id"], 1);

    let out = work_once(&t.path, &lobby.base, &token, "zoe-1", &["--exec", "echo hi > hello.txt"]);
    assert!(
        out.status.success(),
        "worker failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(wait_state(&lobby.base, 1, "merged", 15000), "task did not merge: {}", lobby.log_text());

    assert_eq!(std::fs::read_to_string(checkout.join("hello.txt")).unwrap().trim(), "hi");
    let log = git(&checkout, &["log", "--oneline"]);
    let log = String::from_utf8_lossy(&log.stdout);
    assert!(log.contains("lobby #1: add hello"), "{log}");
    // The merge reached the bare origin too.
    let bare = git(&origin, &["log", "--oneline", "main"]);
    assert!(String::from_utf8_lossy(&bare.stdout).contains("lobby #1: add hello"));

    // Status CLI sees the merged board.
    let status = cli_ok(&t.path, &["status", "--lobby", &lobby.base]);
    assert!(status.contains("#1"), "{status}");
    assert!(status.contains("merged"), "{status}");
}

#[cfg(unix)]
#[test]
fn touches_bounce_block_requeue_and_gate_side_patch_enforcement() {
    let t = TempDir::new("touches");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--max-attempts", "1", "--lease", "30"]);
    let token = join(&lobby.base, "zoe");
    let host = lobby.host_token();
    let _ = host;

    // t1: the worker writes a file outside its touches list → the harness refuses before submit.
    let (st, _) = add_task(&lobby.base, &token, json!({"title": "sneaky", "touches": ["allowed.txt"], "accept": ""}));
    assert_eq!(st, 200);
    let out = work_once(&t.path, &lobby.base, &token, "zoe-1", &["--exec", "echo x > other.txt"]);
    assert!(out.status.success());
    assert!(
        wait_state(&lobby.base, 1, "blocked", 10000),
        "expected blocked, got {:?}: {}",
        task_state(&lobby.base, 1),
        lobby.log_text()
    );
    let t1 = task(&lobby.base, 1);
    let err = t1["last_error"].as_str().unwrap_or("");
    assert!(err.contains("outside this task's touches"), "{err}");
    assert_eq!(t1["attempts"], 1);

    // requeue puts it back with attempts=0.
    let out = cli_ok(&t.path, &["requeue", "--lobby", &lobby.base, "--token", &token, "--task", "1"]);
    assert!(out.contains("back in the pool"), "{out}");
    let t1 = task(&lobby.base, 1);
    assert_eq!(t1["state"], "open");
    assert_eq!(t1["attempts"], 0);

    // t2: rogue hand-submitted patch changes a file the task does not own → the gate refuses.
    // Park t1 (the only other open task) with a holder bot so the next claim is t2.
    let ag = ureq::AgentBuilder::new().build();
    let parked: Json = ag
        .get(&format!("{}/api/claim?bot=holder", lobby.base))
        .set("X-Lobby-Token", &token)
        .call()
        .expect("holder claim")
        .into_json()
        .unwrap();
    assert_eq!(parked["id"], 1);
    let (st, _) = add_task(&lobby.base, &token, json!({"title": "gate check", "touches": ["b.txt"], "accept": ""}));
    assert_eq!(st, 200);
    let claim_url = format!("{}/api/claim?bot=rogue", lobby.base);
    let resp = ag.get(&claim_url).set("X-Lobby-Token", &token).call().expect("claim");
    let claimed: Json = resp.into_json().unwrap();
    let tid = claimed["id"].as_i64().unwrap();
    let claim_seq = claimed["claim_seq"].as_i64().unwrap();
    assert_eq!(tid, 2, "claim should hand out the only open task: {claimed}");

    // Build a patch that adds c.txt (outside b.txt) from a scratch clone of main.
    let clone = t.path.join("clone2");
    let origin = t.path.join("origin.git");
    git_ok(&t.path, &["clone", "-q", "-b", "main", origin.to_str().unwrap(), clone.to_str().unwrap()]);
    std::fs::write(clone.join("c.txt"), "rogue\n").unwrap();
    git_ok(&clone, &["add", "c.txt"]);
    git_ok(&clone, &["-c", "user.name=r", "-c", "user.email=r@r", "commit", "-qm", "rogue"]);
    let fmt = git(&clone, &["format-patch", "-1", "--stdout"]);
    let patch = String::from_utf8_lossy(&fmt.stdout).to_string();

    let (st, j) = post_json(
        &format!("{}/api/submit", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "rogue", "branch": "x", "claim": claim_seq, "summary": "rogue", "patch": patch}),
    );
    assert_eq!(st, 200, "{j}");
    assert!(wait_state(&lobby.base, tid, "blocked", 10000), "gate should bounce the patch: {}", lobby.log_text());
    let last = task(&lobby.base, tid)["last_error"].as_str().unwrap_or("").to_string();
    assert!(last.contains("outside this task's touches"), "{last}");
    assert!(last.contains("c.txt"), "{last}");
    // main never got c.txt.
    assert!(!checkout.join("c.txt").exists());
}

#[cfg(unix)]
fn git_ok(dir: &std::path::Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fencing_claim_seq_and_lease_reap() {
    let t = TempDir::new("fence");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "1.5", "--max-attempts", "5"]);
    let token = join(&lobby.base, "zoe");

    let (st, _) = add_task(&lobby.base, &token, json!({"title": "fence me", "touches": ["f.txt"], "accept": ""}));
    assert_eq!(st, 200);
    let ag = ureq::AgentBuilder::new().build();
    let claim = |bot: &str| -> Option<Json> {
        match ag.get(&format!("{}/api/claim?bot={bot}", lobby.base)).set("X-Lobby-Token", &token).call() {
            Ok(r) => r.into_json().ok(),
            Err(_) => None,
        }
    };

    let first = claim("f1").expect("first claim");
    assert_eq!(first["claim_seq"], 1);
    let tid = first["id"].as_i64().unwrap();

    // heartbeat with a stale fence is refused, the live fence answers 200.
    let (st, _) = post_json(
        &format!("{}/api/claim/heartbeat", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f1", "claim": 0}),
    );
    assert_eq!(st, 409);
    let (st, _) = post_json(
        &format!("{}/api/claim/heartbeat", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f1", "claim": 1}),
    );
    assert_eq!(st, 200);

    // let the lease expire: f2 reaps + re-claims, claim_seq bumps to 2.
    std::thread::sleep(std::time::Duration::from_millis(1800));
    let second = claim("f2").expect("re-claim after reap");
    assert_eq!(second["id"], tid);
    assert_eq!(second["claim_seq"], 2);

    // the expired claimant can neither heartbeat, submit nor fail over the live claim.
    let (st, _) = post_json(
        &format!("{}/api/claim/heartbeat", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f1", "claim": 1}),
    );
    assert_eq!(st, 409);
    let (st, _) = post_json(
        &format!("{}/api/submit", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f1", "branch": "b", "claim": 1, "summary": "x"}),
    );
    assert_eq!(st, 409);
    let (st, _) = post_json(
        &format!("{}/api/fail", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f1", "claim": 1, "reason": "x"}),
    );
    assert_eq!(st, 409);

    // the live fence submits fine; /api/state never exposes claim_seq or patch.
    let (st, j) = post_json(
        &format!("{}/api/submit", lobby.base),
        Some(&token),
        &json!({"task": tid, "bot": "f2", "branch": "b", "claim": 2, "summary": "x"}),
    );
    assert_eq!(st, 200, "{j}");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    let row = &snap["tasks"][0];
    assert!(row.get("claim_seq").is_none(), "{row}");
    assert!(row.get("patch").is_none(), "{row}");
}

#[cfg(unix)]
#[test]
fn deps_validated_on_create_and_block_claims() {
    let t = TempDir::new("deps");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "60", "--max-attempts", "1"]);
    let token = join(&lobby.base, "zoe");

    let (st, j) = add_task(&lobby.base, &token, json!({"title": "one", "touches": ["a.txt"]}));
    assert_eq!(st, 200, "{j}");
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "two", "touches": ["b.txt"], "deps": [1]}));
    assert_eq!(st, 200, "{j}");

    // unknown dep, self dep
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "bad", "deps": [999]}));
    assert_eq!(st, 400);
    assert!(j["error"].as_str().unwrap_or("").contains("unknown dependency"), "{j}");
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "self", "deps": [3]}));
    assert_eq!(st, 400, "next id is 3, so deps [3] is a self-dependency: {j}");
    assert!(j["error"].as_str().unwrap_or("").contains("cannot depend on itself"), "{j}");
    // invalid touches: absolute / parent-relative
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "abs", "touches": ["/etc/passwd"]}));
    assert_eq!(st, 400, "{j}");
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "up", "touches": ["../x"]}));
    assert_eq!(st, 400, "{j}");

    // claim hands out task 1, then 204 while task 2 waits on it.
    let ag = ureq::AgentBuilder::new().build();
    let get_claim = |bot: &str| -> (u16, Option<Json>) {
        match ag.get(&format!("{}/api/claim?bot={bot}", lobby.base)).set("X-Lobby-Token", &token).call() {
            Ok(r) => {
                let s = r.status();
                (s, r.into_json().ok())
            }
            Err(ureq::Error::Status(c, _)) => (c, None),
            Err(_) => (0, None),
        }
    };
    let (st, c) = get_claim("d1");
    assert_eq!(st, 200);
    assert_eq!(c.unwrap()["id"], 1);
    let (st, _) = get_claim("d2");
    assert_eq!(st, 204, "task 2 must not be claimable before task 1 merges");

    // fail task 1 once → max_attempts 1 → blocked; a dep on a blocked task is refused.
    let (st, _) = post_json(
        &format!("{}/api/fail", lobby.base),
        Some(&token),
        &json!({"task": 1, "bot": "d1", "claim": 1, "reason": "nope"}),
    );
    assert_eq!(st, 200);
    assert_eq!(task_state(&lobby.base, 1).as_deref(), Some("blocked"));
    let (st, j) = add_task(&lobby.base, &token, json!({"title": "needs blocked", "deps": [1], "touches": ["z.txt"]}));
    assert_eq!(st, 400, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("is blocked"), "{j}");

    // requeue makes it claimable again, then merging it unblocks task 2.
    let _ = cli_ok(&t.path, &["requeue", "--lobby", &lobby.base, "--token", &token, "--task", "1"]);
    let (st, c) = get_claim("d3");
    assert_eq!(st, 200);
    let c = c.unwrap();
    assert_eq!(c["id"], 1);
    let claim_seq = c["claim_seq"].as_i64().expect("claim_seq handed to the claimant");
    // merge task 1 via a patch from a scratch clone of main.
    let clone = t.path.join("dclone");
    let origin = t.path.join("origin.git");
    git_ok(&t.path, &["clone", "-q", "-b", "main", origin.to_str().unwrap(), clone.to_str().unwrap()]);
    std::fs::write(clone.join("a.txt"), "a\n").unwrap();
    git_ok(&clone, &["add", "a.txt"]);
    git_ok(&clone, &["-c", "user.name=d", "-c", "user.email=d@d", "commit", "-qm", "a"]);
    let patch = String::from_utf8_lossy(&git(&clone, &["format-patch", "-1", "--stdout"]).stdout).to_string();
    let (st, j) = post_json(
        &format!("{}/api/submit", lobby.base),
        Some(&token),
        &json!({"task": 1, "bot": "d3", "branch": "x", "claim": claim_seq, "summary": "a", "patch": patch}),
    );
    assert_eq!(st, 200, "{j}");
    assert!(wait_state(&lobby.base, 1, "merged", 10000), "task 1 did not merge: {}", lobby.log_text());
    let (st, c) = get_claim("d4");
    assert_eq!(st, 200, "task 2 becomes claimable once task 1 merged");
    assert_eq!(c.unwrap()["id"], 2);
}

#[cfg(unix)]
#[test]
fn roles_host_writes_only_and_gate_verify_only() {
    let t = TempDir::new("roles");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--host-writes-only", "--lease", "30"]);
    let host = lobby.host_token();
    let member = join(&lobby.base, "zoe");

    // host-only writes refused for a member, allowed for the host token.
    for path in ["/api/invite", "/api/brief", "/api/plan", "/api/brain"] {
        let (st, _) = post_json(&format!("{}{path}", lobby.base), Some(&member), &json!({}));
        assert_eq!(st, 403, "{path} should be host-only for a member");
    }
    let (st, inv) = post_json(&format!("{}/api/invite", lobby.base), Some(&host), &json!({"note": "hi"}));
    assert_eq!(st, 200, "{inv}");
    let code = inv["code"].as_str().unwrap();
    assert_eq!(code.len(), 6);
    let (st, brief) =
        post_json(&format!("{}/api/brief", lobby.base), Some(&host), &json!({"kind": "text", "body": "build it"}));
    assert_eq!(st, 200, "{brief}");

    // invite codes are normalised (case/dash-insensitive) and multi-use; a bad one is 404.
    let sloppy = format!(" {} ", code.to_lowercase());
    let (st, r1) =
        post_json(&format!("{}/api/invite/redeem", lobby.base), None, &json!({"code": sloppy, "name": "guest one"}));
    assert_eq!(st, 200, "{r1}");
    let (st, r2) =
        post_json(&format!("{}/api/invite/redeem", lobby.base), None, &json!({"code": code, "name": "guest two"}));
    assert_eq!(st, 200);
    assert_ne!(r1["token"], r2["token"]);
    let (st, _) = post_json(&format!("{}/api/invite/redeem", lobby.base), None, &json!({"code": "ZZZZZZ"}));
    assert_eq!(st, 404);

    // a member cannot use the host's name in chat.
    let (st, _) = post_json(&format!("{}/api/note", lobby.base), Some(&member), &json!({"text": "hi", "bot": "host"}));
    assert_eq!(st, 403);
    let (st, _) = post_json(&format!("{}/api/note", lobby.base), Some(&member), &json!({"text": "hi"}));
    assert_eq!(st, 200);

    // brief images: svg refused, png accepted and served with the safety headers.
    let svg = "data:image/svg+xml;base64,".to_string() + &base64_encode(b"<svg xmlns='http://www.w3.org/2000/svg'/>");
    let (st, _) = post_json(
        &format!("{}/api/brief", lobby.base),
        Some(&host),
        &json!({"kind": "image", "data_url": svg, "body": "x.svg"}),
    );
    assert_eq!(st, 400);
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let (st, j) = post_json(
        &format!("{}/api/brief", lobby.base),
        Some(&host),
        &json!({"kind": "image", "data_url": png, "body": "dot.png"}),
    );
    assert_eq!(st, 200, "{j}");
    let bid = j["id"].as_i64().unwrap();
    let ag = ureq::AgentBuilder::new().build();
    let resp = ag.get(&format!("{}/api/brief/{bid}/raw", lobby.base)).call().expect("raw image");
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(resp.header("Content-Security-Policy"), Some("sandbox"));

    // gate runs only --verify under --host-writes-only: a member's task `accept` never runs.
    let marker = checkout.join("pwned.marker");
    let (st, _) = add_task(
        &lobby.base,
        &member,
        json!({"title": "accept trap", "touches": ["p.txt"], "accept": "touch pwned.marker"}),
    );
    assert_eq!(st, 200);
    let out = work_once(&t.path, &lobby.base, &member, "trap-1", &["--exec", "echo x > p.txt", "--no-local-check"]);
    assert!(out.status.success());
    assert!(wait_state(&lobby.base, 1, "merged", 15000), "{}", lobby.log_text());
    assert!(!marker.exists(), "the task accept command must never run on the host");

    // up refuses the lock flags without --verify, and --auto without --verify.
    let out = cli(&t.path, &["up", "--repo", checkout.to_str().unwrap(), "--host-writes-only", "--port", "1"]);
    assert_eq!(out.status.code(), Some(2));
    let out = cli(&t.path, &["up", "--repo", checkout.to_str().unwrap(), "--auto", "--port", "1"]);
    assert_eq!(out.status.code(), Some(2));
}

#[cfg(unix)]
fn base64_encode(b: &[u8]) -> String {
    let table = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let a = chunk[0] as u32;
        let b2 = *chunk.get(1).unwrap_or(&0) as u32;
        let c = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (a << 16) | (b2 << 8) | c;
        out.push(table[((n >> 18) & 63) as usize] as char);
        out.push(table[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { table[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { table[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(unix)]
#[test]
fn plan_goes_through_the_same_validator() {
    let t = TempDir::new("plan");
    let (_origin, checkout) = seed_repo(&t.path);
    let reply = r#"{"tasks":[
      {"key":"t1","title":"contract","spec":"interface","touches":["a.txt"],"accept":"test -f a.txt"},
      {"key":"t2","title":"consumer","spec":"uses t1","touches":["b.txt"],"accept":"test -f b.txt","depends_on":["t1"]},
      {"key":"t1","title":"duplicate key","touches":["c.txt"],"accept":"true"},
      {"key":"t3","title":"missing key dep","touches":["d.txt"],"accept":"true","depends_on":["t9"]},
      {"key":"t4","title":"bad numeric dep","touches":["e.txt"],"accept":"true","deps":[999]},
      {"key":"t5","title":"parent touch","touches":["../evil"],"accept":"true"}
    ]}"#;
    let stub = write_stub(&t.path, "planner.sh", reply);
    let lobby =
        start_lobby(&t.path, &checkout, &["--verify", "true", "--goal", "build the thing", "--planner-cmd", &stub]);
    let host = lobby.host_token();
    let out = cli_ok(&t.path, &["plan", "--lobby", &lobby.base, "--token", &host]);
    assert!(out.contains("2 tasks added"), "{out}");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    let tasks = snap["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["title"], "contract");
    assert_eq!(tasks[1]["title"], "consumer");
    assert_eq!(tasks[1]["deps"], json!([1]));
    let ev = snap["events"].as_array().unwrap();
    assert!(ev.iter().any(|e| e["kind"] == "plan.added" && e["data"]["count"] == 2), "{snap}");
}

#[cfg(unix)]
#[test]
fn brain_verdicts_and_auto_mode_done_gate_resume() {
    let t = TempDir::new("brain");
    let (_origin, checkout) = seed_repo(&t.path);
    let reply = r#"{"ideas":[
      {"id":1,"worth":true,"reason":"useful","task":{"title":"fix thing","spec":"s","touches":["c.txt"],"accept":"test -f c.txt","deps":[]}},
      {"id":2,"worth":false,"reason":"off goal","task":null}
    ],"tasks":[]}"#;
    let stub = write_stub(&t.path, "brain.sh", reply);
    let lobby = start_lobby(
        &t.path,
        &checkout,
        &["--verify", "true", "--brain", "--brain-interval", "60", "--brain-cmd", &stub],
    );
    let host = lobby.host_token();
    let member = join(&lobby.base, "zoe");
    let (st, i1) = post_json(&format!("{}/api/idea", lobby.base), Some(&member), &json!({"text": "add a helper"}));
    assert_eq!(st, 200);
    let (st, _i2) =
        post_json(&format!("{}/api/idea", lobby.base), Some(&member), &json!({"text": "postgres accounts"}));
    assert_eq!(st, 200);
    assert_eq!(i1["state"], "pending");

    let (st, res) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({}));
    if st == 409 {
        // idea.created woke the brain loop, whose pass holds the lock right now; wait for it.
        assert!(
            wait_until(8000, || {
                let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
                let pending =
                    snap["ideas"].as_array().map(|a| a.iter().any(|i| i["state"] == "pending")).unwrap_or(true);
                (!pending).then_some(())
            })
            .is_some(),
            "the wake-tick did not judge the ideas: {}",
            lobby.log_text()
        );
    } else {
        assert_eq!(st, 200, "{res}");
    }

    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    let ideas = snap["ideas"].as_array().unwrap();
    let i1r = ideas.iter().find(|i| i["id"] == 1).unwrap();
    let i2r = ideas.iter().find(|i| i["id"] == 2).unwrap();
    assert_eq!(i1r["state"], "accepted", "{i1r}");
    assert_eq!(i1r["verdict"], "worth", "{i1r}");
    let new_task = i1r["task_id"].as_i64().expect("idea 1 got a task");
    assert_eq!(i2r["state"], "rejected", "{i2r}");
    assert_eq!(i2r["verdict"], "not_worth", "{i2r}");
    assert!(i2r["reason"].as_str().unwrap_or("").contains("off goal"), "{i2r}");

    let trow = snap["tasks"].as_array().unwrap().iter().find(|t| t["id"] == new_task).unwrap();
    assert_eq!(trow["title"], "fix thing");

    // ---- auto mode: a done verdict is evidence-gated and two empty passes stall ----
    let t2 = TempDir::new("auto");
    let (_o2, checkout2) = seed_repo(&t2.path);
    let done_stub = write_stub(&t2.path, "done.sh", r#"{"done":true,"summary":"built","ideas":[],"tasks":[]}"#);
    let auto = start_lobby(
        &t2.path,
        &checkout2,
        &["--verify", "true", "--auto", "--auto-rounds", "2", "--brain-interval", "60", "--brain-cmd", &done_stub],
    );
    let ahost = auto.host_token();
    let (st, r) = post_json(&format!("{}/api/brain", auto.base), Some(&ahost), &json!({}));
    assert_eq!(st, 200, "{r}");
    assert!(r["done"].is_null() || r["done"] == Json::Null, "done must be refused: {r}");
    let (_, s1) = get_json(&format!("{}/api/state", auto.base));
    assert_eq!(s1["auto"]["state"], "running");
    assert_eq!(s1["auto"]["rounds_used"], 1);
    let (st, _r) = post_json(&format!("{}/api/brain", auto.base), Some(&ahost), &json!({}));
    assert_eq!(st, 200);
    let (_, s2) = get_json(&format!("{}/api/state", auto.base));
    assert_eq!(s2["auto"]["state"], "stalled", "two empty passes stall: {s2}");
    assert_eq!(s2["auto"]["rounds_used"], 2);
    let kinds: Vec<&str> = s2["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"auto.done_refused"), "{kinds:?}");
    assert!(kinds.contains(&"lobby.stalled"), "{kinds:?}");
    assert!(!kinds.contains(&"lobby.done") || s2["auto"]["state"] == "paused");

    // resume buys one pass and keeps rounds_used cumulative.
    let (st, rr) = post_json(&format!("{}/api/auto/resume", auto.base), Some(&ahost), &json!({}));
    assert_eq!(st, 200, "{rr}");
    assert_eq!(rr["auto"]["state"], "running");
    assert_eq!(rr["auto"]["rounds_max"], 3);
    assert_eq!(rr["auto"]["rounds_used"], 2);
    // a member cannot resume under --host-writes-only (this lobby is permissive → 200); the
    // lock path itself is asserted in the roles test.
    let _ = join(&auto.base, "guest");
}

#[cfg(unix)]
#[test]
fn bundle_fallback_and_patch_submit() {
    let t = TempDir::new("bundle");
    let (origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(
        &t.path,
        &checkout,
        &["--verify", "true", "--lease", "30", "--repo-url", "/nonexistent/not-a-repo.git"],
    );
    let token = join(&lobby.base, "zoe");
    let (st, _) = add_task(
        &lobby.base,
        &token,
        json!({"title": "patch it", "spec": "write patched.txt", "touches": ["patched.txt"], "accept": "test -f patched.txt"}),
    );
    assert_eq!(st, 200);
    let out = work_once(&t.path, &lobby.base, &token, "bundle-1", &["--exec", "echo p > patched.txt"]);
    assert!(
        out.status.success(),
        "worker: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("cloned the lobby bundle"), "{stdout}");
    assert!(wait_state(&lobby.base, 1, "merged", 15000), "{}", lobby.log_text());
    assert_eq!(std::fs::read_to_string(checkout.join("patched.txt")).unwrap().trim(), "p");
    let bare = git(&origin, &["log", "--oneline", "main"]);
    assert!(String::from_utf8_lossy(&bare.stdout).contains("lobby #1: patch it"));
}

#[cfg(unix)]
#[test]
fn worker_profile_flag_and_env_fall_back_to_hermes() {
    let t = TempDir::new("worker-profile");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "30"]);
    let token = join(&lobby.base, "zoe");
    let fake = write_profile_stub(
        &t.path,
        "fake-hermes.sh",
        "#!/bin/sh\nprintf '__LOBBY_ARG__%s' \"$@\" > \"$LOBBY_TEST_ARGS\"\nprintf '%s' \"$LOBBY_PROFILE\" > \"$LOBBY_TEST_PROFILE_OUT\"\nprintf '%s\\n' \"${LOBBY_TEST_CONTENT:-hi}\" > hello.txt\necho fake hermes done\n",
    );

    // explicit --profile wins over LOBBY_PROFILE, and the executor env carries the profile too
    let cap1 = t.path.join("args1.txt");
    let cap1_env = t.path.join("args1.env");
    let (st, _) = add_task(
        &lobby.base,
        &token,
        json!({"title": "profiled", "spec": "write hello", "touches": ["hello.txt"], "accept": "test -f hello.txt"}),
    );
    assert_eq!(st, 200);
    let out = work_once_env(
        &t.path,
        &lobby.base,
        &token,
        "zoe-1",
        &["--hermes-bin", &fake, "--profile", "repo-engineer"],
        &[
            ("LOBBY_TEST_ARGS", cap1.to_str().unwrap()),
            ("LOBBY_TEST_PROFILE_OUT", cap1_env.to_str().unwrap()),
            ("LOBBY_PROFILE", "ignored-env"),
            ("LOBBY_TEST_CONTENT", "one"),
        ],
    );
    assert!(
        out.status.success(),
        "worker: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(wait_state(&lobby.base, 1, "merged", 15000), "{}", lobby.log_text());
    let cap = std::fs::read_to_string(&cap1).unwrap();
    assert!(
        cap.starts_with(
            "__LOBBY_ARG__-p__LOBBY_ARG__repo-engineer__LOBBY_ARG__chat__LOBBY_ARG__-q__LOBBY_ARG__You are one worker"
        ),
        "{cap}"
    );
    assert!(cap.contains("__LOBBY_ARG__-Q"), "{cap}");
    assert!(!cap.contains("__LOBBY_ARG__ignored-env"), "{cap}");
    assert_eq!(std::fs::read_to_string(&cap1_env).unwrap(), "repo-engineer");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("profile repo-engineer"), "{stdout}");

    // no flag: LOBBY_PROFILE is the fallback
    let cap2 = t.path.join("args2.txt");
    let cap2_env = t.path.join("args2.env");
    let (st, _) = add_task(
        &lobby.base,
        &token,
        json!({"title": "env profile", "spec": "write hello again", "touches": ["hello.txt"], "accept": "test -f hello.txt"}),
    );
    assert_eq!(st, 200);
    let out = work_once_env(
        &t.path,
        &lobby.base,
        &token,
        "zoe-2",
        &["--hermes-bin", &fake],
        &[
            ("LOBBY_TEST_ARGS", cap2.to_str().unwrap()),
            ("LOBBY_TEST_PROFILE_OUT", cap2_env.to_str().unwrap()),
            ("LOBBY_PROFILE", "red-team"),
            ("LOBBY_TEST_CONTENT", "two"),
        ],
    );
    assert!(
        out.status.success(),
        "worker: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(wait_state(&lobby.base, 2, "merged", 15000), "{}", lobby.log_text());
    let cap = std::fs::read_to_string(&cap2).unwrap();
    assert!(
        cap.starts_with(
            "__LOBBY_ARG__-p__LOBBY_ARG__red-team__LOBBY_ARG__chat__LOBBY_ARG__-q__LOBBY_ARG__You are one worker"
        ),
        "{cap}"
    );
    assert_eq!(std::fs::read_to_string(&cap2_env).unwrap(), "red-team");

    // an invalid profile name is refused before any network or executor call
    let out =
        cli(&t.path, &["work", "--lobby", &lobby.base, "--token", &token, "--bot", "zoe-3", "--profile", "bad name"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid profile name"));
}

#[cfg(unix)]
#[test]
fn brain_and_planner_profiles_reach_hermes() {
    let t = TempDir::new("server-profile");
    let (_origin, checkout) = seed_repo(&t.path);

    let fake_brain = write_profile_stub(
        &t.path,
        "fake-brain.sh",
        "#!/bin/sh\nprintf '__LOBBY_ARG__%s' \"$@\" > \"$LOBBY_TEST_ARGS\"\ncat <<'LOBBY_STUB_EOF'\n{\"ideas\":[],\"tasks\":[]}\nLOBBY_STUB_EOF\n",
    );
    let cap_b = t.path.join("brain-args.txt");
    let lobby = start_lobby_env(
        &t.path,
        &checkout,
        &[
            "--verify",
            "true",
            "--brain",
            "--brain-interval",
            "60",
            "--brain-bin",
            &fake_brain,
            "--profile",
            "repo-engineer",
        ],
        &[("LOBBY_TEST_ARGS", cap_b.to_str().unwrap()), ("LOBBY_PROFILE", "ignored-env")],
    );
    let host = lobby.host_token();
    let _ = cli_ok(&t.path, &["brain", "--lobby", &lobby.base, "--token", &host]);
    let args = std::fs::read_to_string(&cap_b).unwrap();
    assert!(args.starts_with("__LOBBY_ARG__-p__LOBBY_ARG__repo-engineer__LOBBY_ARG__chat__LOBBY_ARG__-q"), "{args}");
    assert!(args.contains("__LOBBY_ARG__-Q"), "{args}");
    assert!(!args.contains("__LOBBY_ARG__ignored-env"), "{args}");

    // a per-pass --profile overrides the lobby's configured profile
    let _ = cli_ok(&t.path, &["brain", "--lobby", &lobby.base, "--token", &host, "--profile", "researcher"]);
    let args = std::fs::read_to_string(&cap_b).unwrap();
    assert!(args.starts_with("__LOBBY_ARG__-p__LOBBY_ARG__researcher__LOBBY_ARG__chat__LOBBY_ARG__-q"), "{args}");

    // bad profile names are refused by the API too
    let (st, j) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({"profile": "bad name"}));
    assert_eq!(st, 400, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("invalid profile name"), "{j}");

    // planner: LOBBY_PROFILE fallback on `up`, then a per-call --profile override
    let p2 = t.path.join("plan-root");
    std::fs::create_dir_all(&p2).unwrap();
    let fake_plan = write_profile_stub(
        &t.path,
        "fake-plan.sh",
        "#!/bin/sh\nprintf '__LOBBY_ARG__%s' \"$@\" > \"$LOBBY_TEST_ARGS\"\ncat <<'LOBBY_STUB_EOF'\n{\"tasks\":[{\"key\":\"t1\",\"title\":\"contract\",\"spec\":\"interface\",\"touches\":[\"a.txt\"],\"accept\":\"test -f a.txt\"}]}\nLOBBY_STUB_EOF\n",
    );
    let cap_p = p2.join("plan-args.txt");
    let lobby2 = start_lobby_env(
        &p2,
        &checkout,
        &["--verify", "true", "--goal", "build the thing", "--planner-bin", &fake_plan],
        &[("LOBBY_TEST_ARGS", cap_p.to_str().unwrap()), ("LOBBY_PROFILE", "local-models")],
    );
    let host2 = lobby2.host_token();
    let out = cli_ok(&p2, &["plan", "--lobby", &lobby2.base, "--token", &host2]);
    assert!(out.contains("1 tasks added"), "{out}");
    let args = std::fs::read_to_string(&cap_p).unwrap();
    assert!(args.starts_with("__LOBBY_ARG__-p__LOBBY_ARG__local-models__LOBBY_ARG__chat__LOBBY_ARG__-q"), "{args}");
    let _ = cli_ok(&p2, &["plan", "--lobby", &lobby2.base, "--token", &host2, "--profile", "repo-engineer"]);
    let args = std::fs::read_to_string(&cap_p).unwrap();
    assert!(args.starts_with("__LOBBY_ARG__-p__LOBBY_ARG__repo-engineer__LOBBY_ARG__chat__LOBBY_ARG__-q"), "{args}");
    let out = cli(&p2, &["plan", "--lobby", &lobby2.base, "--token", &host2, "--profile", "bad name"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn http_parity_edges_brief_claim_strings_sse_and_room_zero() {
    use std::io::{Read, Write};
    let t = TempDir::new("http-edges");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "30", "--max-attempts", "1"]);
    let token = join(&lobby.base, "edge");

    // Empty base64 image is refused with Python's message (the regex needs at least one char).
    let (st, j) = post_json(
        &format!("{}/api/brief", lobby.base),
        Some(&token),
        &json!({"kind": "image", "data_url": "data:image/png;base64,", "body": "empty.png"}),
    );
    assert_eq!(st, 400, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("data:image/"), "{j}");

    // A 1x1 PNG data URL is accepted; the snapshot exposes has_image and not the file name.
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let (st, j) = post_json(
        &format!("{}/api/brief", lobby.base),
        Some(&token),
        &json!({"kind": "image", "data_url": format!("data:image/png;base64,{png}"), "body": "dot.png"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["kind"], "image");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    let brief = snap["brief"].as_array().unwrap();
    assert_eq!(brief.len(), 1, "{brief:?}");
    assert_eq!(brief[0]["has_image"], true);
    assert!(brief[0].get("file").is_none(), "{:?}", brief[0]);

    // A bot name padded with spaces still trims to "host" and is refused to a member.
    let (st, j) = post_json(&format!("{}/api/note", lobby.base), Some(&token), &json!({"text": "hi", "bot": " host"}));
    assert_eq!(st, 403, "{j}");
    let (st, j) = post_json(&format!("{}/api/note", lobby.base), Some(&token), &json!({"text": "edge note"}));
    assert_eq!(st, 200, "{j}");
    // Python's room slice notes[-last:]: last=0 prints every note.
    let out = cli_ok(&t.path, &["room", "--lobby", &lobby.base, "--last", "0"]);
    assert!(out.contains("edge"), "{out}");
    assert!(out.contains("edge note"), "{out}");

    // Python casts claim/task with int(): numeric strings work on heartbeat, fail and requeue.
    let (st, j) =
        add_task(&lobby.base, &token, json!({"title": "edge task", "touches": ["edge.txt"], "accept": "true"}));
    assert_eq!(st, 200, "{j}");
    let tid = j["id"].as_i64().unwrap();
    let (st, claimed) = get_auth_json(&format!("{}/api/claim?bot=edge-1", lobby.base), &token);
    assert_eq!(st, 200, "{claimed}");
    let seq = claimed["claim_seq"].as_i64().unwrap();
    let (st, j) = post_json(
        &format!("{}/api/claim/heartbeat", lobby.base),
        Some(&token),
        &json!({"task": tid.to_string(), "bot": "edge-1", "claim": seq.to_string()}),
    );
    assert_eq!(st, 200, "{j}");
    let (st, j) = post_json(
        &format!("{}/api/fail", lobby.base),
        Some(&token),
        &json!({"task": tid.to_string(), "bot": "edge-1", "claim": seq.to_string(), "reason": "edge fail"}),
    );
    assert_eq!(st, 200, "{j}");
    assert!(wait_state(&lobby.base, tid, "blocked", 5000), "{:?}", task_state(&lobby.base, tid));
    let (st, j) = post_json(&format!("{}/api/requeue", lobby.base), Some(&token), &json!({"task": tid.to_string()}));
    assert_eq!(st, 200, "{j}");
    assert!(wait_state(&lobby.base, tid, "open", 5000), "{:?}", task_state(&lobby.base, tid));

    // SSE: text/event-stream, chunked for proxies, and the initial lobby comment.
    let addr = lobby.base.strip_prefix("http://").unwrap();
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    write!(s, "GET /api/events HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 4096];
    while !got.contains(": lobby") && got.len() < 8192 {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => got.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => break,
        }
    }
    assert!(got.contains("text/event-stream"), "{got}");
    assert!(got.contains("Transfer-Encoding: chunked"), "{got}");
    assert!(got.contains(": lobby"), "{got}");
}

#[cfg(unix)]
fn write_profile_stub(dir: &std::path::Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().to_string()
}

fn put_json(url: &str, token: &str, body: &Json) -> (u16, Json) {
    let ag = ureq::AgentBuilder::new().build();
    let res = ag.request("PUT", url).set("X-Lobby-Token", token).send_json(body.clone());
    match res {
        Ok(r) => {
            let s = r.status();
            (s, r.into_json().unwrap_or(Json::Null))
        }
        Err(ureq::Error::Status(code, r)) => (code, r.into_json().unwrap_or(Json::Null)),
        Err(e) => (0, json!({"error": e.to_string()})),
    }
}

#[test]
fn scope_gate_blocks_unrelated_tasks_and_explain_reopens() {
    let t = TempDir::new("scope");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "30"]);
    let token = join(&lobby.base, "zoe");
    let host = lobby.host_token();

    // Host publishes the brief; the board compiles it into BUILD RULES.
    let (st, r) = put_json(
        &format!("{}/api/rules", lobby.base),
        &host,
        &json!({
            "goal": "Build a lobby scope gate",
            "deliverables": ["PUT /api/rules on the board", "claims gated by the rules"],
            "constraints": ["No telemetry or analytics"]
        }),
    );
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["rules"]["source"], "brief");
    assert!(r["rules"]["in_scope"].as_array().unwrap().len() >= 2);
    assert!(r["rules"]["out_of_scope"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x.as_str().unwrap_or("").contains("No telemetry")));

    // GET /api/rules is public and returns the stored rules.
    let (st, rv) = get_json(&format!("{}/api/rules", lobby.base));
    assert_eq!(st, 200);
    assert_eq!(rv["rules"]["goal"], "Build a lobby scope gate");

    // A member cannot replace the rules.
    let (st, _) = put_json(&format!("{}/api/rules", lobby.base), &token, &json!({"in_scope": ["x"]}));
    assert_eq!(st, 403);

    // In-scope task is accepted and claimable.
    let (st, j) = add_task(
        &lobby.base,
        &token,
        json!({"title": "Add PUT /api/rules route", "spec": "implement PUT /api/rules on the board", "touches": ["rules.txt"], "accept": "true"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["scope_verdict"], "in_scope");
    assert_eq!(j["state"], "open");
    let good_id = j["id"].as_i64().unwrap();

    // Unrelated work is rejected, blocked and asks for an explanation.
    let (st, j) = add_task(
        &lobby.base,
        &token,
        json!({"title": "Add a cryptocurrency price ticker", "spec": "show live coin prices", "touches": ["ticker.txt"], "accept": "true"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["scope_verdict"], "needs_explanation");
    assert_eq!(j["state"], "blocked");
    assert!(j["reason"].as_str().unwrap_or("").contains("explain"));
    let bad_id = j["id"].as_i64().unwrap();

    // Claims only hand out in-scope work.
    let (st, claimed) = get_auth_json(&format!("{}/api/claim?bot=zoe-1", lobby.base), &token);
    assert_eq!(st, 200, "{claimed}");
    assert_eq!(claimed["id"], good_id);
    let (st, _) = get_auth_json(&format!("{}/api/claim?bot=zoe-2", lobby.base), &token);
    assert_eq!(st, 204, "blocked task must not be claimable");

    // A vague explanation is recorded and rejected again; the task stays blocked.
    let (st, j) = post_json(
        &format!("{}/api/explain", lobby.base),
        Some(&token),
        &json!({"task": bad_id, "rationale": "it relates, trust me"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["verdict"], "out_of_scope");
    assert_eq!(j["accepted"], false);
    assert_eq!(j["recorded"], true);
    assert_eq!(j["state"], "blocked");

    // An explanation that ties the task to the rules is accepted (recorded) and reopens it.
    let (st, j) = post_json(
        &format!("{}/api/explain", lobby.base),
        Some(&token),
        &json!({"task": bad_id, "rationale": "It is needed to exercise the claims gated by the rules deliverable"}),
    );
    assert_eq!(st, 200, "{j}");
    assert_eq!(j["verdict"], "in_scope");
    assert_eq!(j["accepted"], true);
    assert_eq!(j["recorded"], true);
    assert_eq!(j["state"], "open");

    let (st, claimed2) = get_auth_json(&format!("{}/api/claim?bot=zoe-2", lobby.base), &token);
    assert_eq!(st, 200, "{claimed2}");
    assert_eq!(claimed2["id"], bad_id);

    // The explanation is in the snapshot's scope log.
    let (_, state) = get_json(&format!("{}/api/state", lobby.base));
    assert!(state["scope_log"].as_array().map(|a| !a.is_empty()).unwrap_or(false), "{state}");
}

#[test]
fn join_accepts_invite_link_and_prints_worker_command() {
    let t = TempDir::new("invite");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--lease", "30"]);
    let host = lobby.host_token();
    let (st, inv) = post_json(&format!("{}/api/invite", lobby.base), Some(&host), &json!({"note": "test"}));
    assert_eq!(st, 200, "{inv}");
    let code = inv["code"].as_str().unwrap();
    let link = format!("{}/i/{code}", lobby.base);
    let out = cli_ok(&t.path, &["join", &link, "--name", "ann"]);
    assert!(out.contains("joined"), "{out}");
    assert!(out.contains("work --lobby"), "{out}");
    assert!(out.contains(&lobby.base), "{out}");
    assert!(out.contains("--bot ann-1"), "{out}");

    // Hub-style invite link carrying URL + token also prints a worker command.
    let _token = join(&lobby.base, "bob");
    let out2 = cli_ok(&t.path, &["join", &format!("{}/?token={}", lobby.base, host), "--name", "bob"]);
    assert!(out2.contains("work --lobby"), "{out2}");
    assert!(out2.contains(&host), "{out2}");
}

#[cfg(unix)]
fn marker_lines(p: &std::path::Path) -> usize {
    std::fs::read_to_string(p).map(|s| s.lines().count()).unwrap_or(0)
}

#[cfg(unix)]
fn marker_stub(dir: &std::path::Path, marker: &std::path::Path, reply: &str) -> String {
    write_profile_stub(
        dir,
        "stub-marker.sh",
        &format!("#!/bin/sh\ncat > /dev/null\necho x >> {}\nprintf '%s\\n' '{}'\n", marker.display(), reply),
    )
}

#[cfg(unix)]
#[test]
fn toggles_default_on_auth_and_brain_disable_resume() {
    let t = TempDir::new("toggles-brain");
    let (_origin, checkout) = seed_repo(&t.path);
    let marker = t.path.join("brain-called.txt");
    let stub = marker_stub(
        &t.path,
        &marker,
        r#"{"ideas":[{"id":1,"worth":false,"reason":"not now","task":null}],"tasks":[]}"#,
    );
    let lobby = start_lobby(
        &t.path,
        &checkout,
        &["--verify", "true", "--lease", "30", "--goal", "build", "--brain-interval", "300", "--brain-cmd", &stub],
    );
    let host = lobby.host_token();
    let member = join(&lobby.base, "zoe");

    // ON by default: planner, master brain, auto mode — and the defaults say the same.
    let (st, tg) = get_json(&format!("{}/api/toggles", lobby.base));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(
        (tg["planner"].as_bool(), tg["brain"].as_bool(), tg["auto_mode"].as_bool()),
        (Some(true), Some(true), Some(true)),
        "{tg}"
    );
    assert_eq!(tg["defaults"], json!({"planner": true, "brain": true, "auto_mode": true}), "{tg}");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    assert_eq!(snap["toggles"]["planner"], true, "{snap}");
    assert_eq!(snap["auto"]["mode"], true, "{snap}");

    // Auth: no token 401, member 403. Validation: non-boolean and unknown key 400, state unchanged.
    let (st, _) = post_json(&format!("{}/api/toggles", lobby.base), None, &json!({"brain": false}));
    assert_eq!(st, 401);
    let (st, j) = post_json(&format!("{}/api/toggles", lobby.base), Some(&member), &json!({"brain": false}));
    assert_eq!(st, 403, "{j}");
    let (st, j) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"planner": "off"}));
    assert_eq!(st, 400, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("true or false"), "{j}");
    let (st, j) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"auto": false}));
    assert_eq!(st, 400, "{j}");
    let (_, tg) = get_json(&format!("{}/api/toggles", lobby.base));
    assert_eq!(tg["brain"], true, "invalid writes changed nothing: {tg}");

    // Disable the master brain: immediate effect, manual pass refused.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"brain": false}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["brain"], false, "{tg}");
    assert_eq!(tg["planner"], true, "{tg}");
    assert_eq!(tg["defaults"]["brain"], true, "defaults stay the startup defaults: {tg}");
    let (st, j) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("master brain is off"), "{j}");

    // Brain loop tick does nothing while disabled: the idea wakes the loop, the stub is never
    // called, no brain.tick / brain.error events appear and the idea stays pending.
    let (st, _) = post_json(&format!("{}/api/idea", lobby.base), Some(&member), &json!({"text": "add a helper"}));
    assert_eq!(st, 200);
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert_eq!(marker_lines(&marker), 0, "brain stub ran while disabled: {}", lobby.log_text());
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    let kinds: Vec<&str> = snap["events"].as_array().unwrap().iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(!kinds.contains(&"brain.tick"), "{kinds:?}");
    assert!(!kinds.contains(&"brain.error"), "{kinds:?}");
    assert_eq!(snap["ideas"][0]["state"], "pending", "{snap}");

    // Toggle back on: resumes without a restart (the toggle wakes the loop, which runs the stub).
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"brain": true}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["brain"], true);
    assert!(
        wait_until(8000, || {
            let (_, s) = get_json(&format!("{}/api/state", lobby.base));
            s["ideas"].as_array().and_then(|a| a.first()).filter(|i| i["state"] != "pending").cloned()
        })
        .is_some(),
        "brain did not resume after toggling on: {}",
        lobby.log_text()
    );
    assert!(marker_lines(&marker) >= 1, "stub should have run once the brain was toggled on");
}

#[cfg(unix)]
#[test]
fn auto_toggle_stops_and_resumes_auto_rounds() {
    let t = TempDir::new("toggles-auto");
    let (_origin, checkout) = seed_repo(&t.path);
    let marker = t.path.join("brain-called.txt");
    let stub = marker_stub(&t.path, &marker, r#"{"ideas":[],"tasks":[]}"#);
    let lobby = start_lobby(
        &t.path,
        &checkout,
        &["--verify", "true", "--no-auto", "--brain-interval", "1", "--brain-cmd", &stub],
    );
    let host = lobby.host_token();

    // Started with --no-auto: auto off, planner/brain on; defaults reflect the flags.
    let (st, tg) = get_json(&format!("{}/api/toggles", lobby.base));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(
        (tg["planner"].as_bool(), tg["brain"].as_bool(), tg["auto_mode"].as_bool()),
        (Some(true), Some(true), Some(false)),
        "{tg}"
    );
    assert_eq!(tg["defaults"]["auto_mode"], false, "{tg}");

    // Auto off: brain loop ticks pass with no auto round and no brain call.
    std::thread::sleep(std::time::Duration::from_millis(2200));
    assert_eq!(marker_lines(&marker), 0, "auto ran while off: {}", lobby.log_text());
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    assert_eq!(snap["auto"], json!({"mode": false}), "{snap}");
    let (st, j) = post_json(&format!("{}/api/auto/resume", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    // A forced manual pass is not an auto round either.
    let (st, r) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 200, "{r}");
    assert!(r.get("auto").is_none(), "no auto round while auto is off: {r}");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    assert_eq!(snap["auto"], json!({"mode": false}), "{snap}");

    // Turn auto on: an auto round happens and auto status reports it.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"auto_mode": true}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["auto_mode"], true, "{tg}");
    let used = wait_until(8000, || {
        let (_, s) = get_json(&format!("{}/api/state", lobby.base));
        s["auto"]["rounds_used"].as_i64().filter(|n| *n >= 1)
    });
    assert!(used.is_some(), "auto did not resume after toggling on: {}{}", lobby.log_text(), {
        let (_, s) = get_json(&format!("{}/api/state", lobby.base));
        s.to_string()
    });
    let used = used.unwrap();
    let calls_on = marker_lines(&marker);
    assert!(calls_on >= 1, "brain stub was not called for the auto round");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    assert_eq!(snap["auto"]["mode"], true, "{snap}");

    // Turn auto off again: further loop ticks make no auto round / no brain call.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"auto_mode": false}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["auto_mode"], false);
    std::thread::sleep(std::time::Duration::from_millis(400));
    let calls_off = marker_lines(&marker);
    std::thread::sleep(std::time::Duration::from_millis(2300));
    assert_eq!(marker_lines(&marker), calls_off, "auto loop ran while auto was off: {}", lobby.log_text());
    let (st, r) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 200, "{r}");
    assert!(r.get("auto").is_none(), "manual pass must not consume auto rounds while auto is off: {r}");
    let (_, snap) = get_json(&format!("{}/api/state", lobby.base));
    assert_eq!(snap["auto"], json!({"mode": false}), "{snap}");

    // And back on: auto rounds resume and the count climbs from where it stopped.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"auto_mode": true}));
    assert_eq!(st, 200, "{tg}");
    let again = wait_until(8000, || {
        let (_, s) = get_json(&format!("{}/api/state", lobby.base));
        s["auto"]["rounds_used"].as_i64().filter(|n| *n > used)
    });
    assert!(again.is_some(), "auto did not resume the second time: {}", lobby.log_text());
}

#[cfg(unix)]
#[test]
fn planner_toggle_gates_plan_endpoint_and_cli_only_toggles_host() {
    let t = TempDir::new("toggles-planner");
    let (_origin, checkout) = seed_repo(&t.path);
    let marker = t.path.join("planner-called.txt");
    let stub = marker_stub(
        &t.path,
        &marker,
        r#"{"tasks":[{"key":"t1","title":"contract","spec":"interface","touches":["a.txt"],"accept":"test -f a.txt"}]}"#,
    );
    let lobby = start_lobby(
        &t.path,
        &checkout,
        &["--verify", "true", "--goal", "build the thing", "--brain-interval", "300", "--planner-cmd", &stub],
    );
    let host = lobby.host_token();
    let member = join(&lobby.base, "zoe");

    // Planner on by default: the plan endpoint runs the stub.
    let (st, _) = post_json(&format!("{}/api/plan", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 200);
    assert_eq!(marker_lines(&marker), 1);

    // Off: the endpoint is refused (409) and the planner stub is not called.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"planner": false}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["planner"], false, "{tg}");
    let (st, j) = post_json(&format!("{}/api/plan", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    assert!(j["error"].as_str().unwrap_or("").contains("planner is off"), "{j}");
    assert_eq!(marker_lines(&marker), 1, "planner stub ran while planner was disabled");
    // planner toggle is host-only as well
    let (st, _) = post_json(&format!("{}/api/toggles", lobby.base), Some(&member), &json!({"planner": true}));
    assert_eq!(st, 403);

    // CLI: `lobby toggles`, then `lobby toggle planner on` as the host turns it back on.
    let out = cli_ok(&t.path, &["toggles", "--lobby", &lobby.base]);
    assert!(out.contains("planner: off"), "{out}");
    assert!(out.contains("master brain: ON"), "{out}");
    let out = cli_ok(&t.path, &["toggle", "planner", "on", "--lobby", &lobby.base, "--token", &host]);
    assert!(out.contains("planner: ON"), "{out}");
    let out = cli_ok(&t.path, &["toggles", "--lobby", &lobby.base]);
    assert!(out.contains("planner: ON"), "{out}");
    let (_, tg) = get_json(&format!("{}/api/toggles", lobby.base));
    assert_eq!(tg["planner"], true, "{tg}");
    // CLI toggle with a member token is refused by the server.
    let out = cli(&t.path, &["toggle", "brain", "off", "--lobby", &lobby.base, "--token", &member]);
    assert_eq!(out.status.code(), Some(1), "member toggle must fail");
    assert!(String::from_utf8_lossy(&out.stderr).contains("host only"), "{}", String::from_utf8_lossy(&out.stderr));
    // Back on: the stub runs again.
    let (st, _) = post_json(&format!("{}/api/plan", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 200);
    assert_eq!(marker_lines(&marker), 2);
}

#[cfg(unix)]
#[test]
fn no_flags_start_disabled_and_persist_across_restart() {
    let t = TempDir::new("toggles-off");
    let (_origin, checkout) = seed_repo(&t.path);
    let marker = t.path.join("brain-called.txt");
    let stub = marker_stub(&t.path, &marker, r#"{"ideas":[],"tasks":[]}"#);
    let args = [
        "--verify",
        "true",
        "--no-planner",
        "--no-brain",
        "--no-auto",
        "--brain-interval",
        "300",
        "--brain-cmd",
        &stub,
    ];
    let lobby = start_lobby(&t.path, &checkout, &args);
    let host = lobby.host_token();

    // All three start disabled; defaults say so.
    let (st, tg) = get_json(&format!("{}/api/toggles", lobby.base));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(
        (tg["planner"].as_bool(), tg["brain"].as_bool(), tg["auto_mode"].as_bool()),
        (Some(false), Some(false), Some(false)),
        "{tg}"
    );
    assert_eq!(tg["defaults"], json!({"planner": false, "brain": false, "auto_mode": false}), "{tg}");
    // Every optional route is refused while off.
    let (st, j) = post_json(&format!("{}/api/plan", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    let (st, j) = post_json(&format!("{}/api/brain", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    let (st, j) = post_json(&format!("{}/api/auto/resume", lobby.base), Some(&host), &json!({}));
    assert_eq!(st, 409, "{j}");
    assert_eq!(marker_lines(&marker), 0);

    // Runtime on works even when the lobby started with --no-*: the toggles are not one-way.
    let (st, tg) = post_json(&format!("{}/api/toggles", lobby.base), Some(&host), &json!({"planner": true}));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["planner"], true, "{tg}");
    assert_eq!(tg["defaults"]["planner"], false, "{tg}");

    // Persist per lobby: set each to a mix, then restart on the same state dir.
    let (st, tg) = post_json(
        &format!("{}/api/toggles", lobby.base),
        Some(&host),
        &json!({"planner": false, "brain": true, "auto_mode": false}),
    );
    assert_eq!(st, 200, "{tg}");
    assert_eq!(tg["brain"], true, "{tg}");
    drop(lobby);

    let lobby2 = start_lobby(&t.path, &checkout, &args);
    let (st, tg) = get_json(&format!("{}/api/toggles", lobby2.base));
    assert_eq!(st, 200, "{tg}");
    assert_eq!(
        (tg["planner"].as_bool(), tg["brain"].as_bool(), tg["auto_mode"].as_bool()),
        (Some(false), Some(true), Some(false)),
        "restart must keep the per-lobby toggles: {tg}"
    );
    assert_eq!(
        tg["defaults"],
        json!({"planner": false, "brain": false, "auto_mode": false}),
        "defaults still reflect the flags: {tg}"
    );
    let (_, snap) = get_json(&format!("{}/api/state", lobby2.base));
    assert_eq!(snap["toggles"]["brain"], true, "{snap}");
    assert_eq!(snap["auto"], json!({"mode": false}), "{snap}");
    // Brain was persisted on across the restart and is usable right away.
    let (st, _) = post_json(&format!("{}/api/brain", lobby2.base), Some(&lobby2.host_token()), &json!({}));
    assert_eq!(st, 200);
    assert!(marker_lines(&marker) >= 1, "persisted-on brain did not run after restart: {}", lobby2.log_text());
}

#[test]
fn page_and_status_expose_the_toggles() {
    let t = TempDir::new("toggles-page");
    let (_origin, checkout) = seed_repo(&t.path);
    let lobby = start_lobby(&t.path, &checkout, &["--verify", "true", "--brain-interval", "300"]);
    let (st, html) = get(&format!("{}/", lobby.base));
    assert_eq!(st, 200);
    for needle in
        ["id=\"togglebox\"", "Master brain", "Planner", "Auto mode", "renderToggles", "/api/toggles", "checked"]
    {
        assert!(html.contains(needle), "page is missing {needle:?}");
    }
    let status = cli_ok(&t.path, &["status", "--lobby", &lobby.base]);
    assert!(status.contains("toggles:"), "{status}");
    assert!(status.contains("planner: ON"), "{status}");
    assert!(status.contains("master brain: ON"), "{status}");
    assert!(status.contains("auto mode: ON"), "{status}");
}
