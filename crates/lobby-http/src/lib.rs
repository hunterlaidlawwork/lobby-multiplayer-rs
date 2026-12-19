//! HTTP + SSE server for the lobby: the same routes as `lobby.py`'s `make_handler` (lines
//! 1337–1852). Thread-per-connection on `tiny_http`, state under `App`.

use base64::Engine;
use lobby_brain::{apply_plan, new_invite_code, norm_code, run_planner_as};
use lobby_core::store::{now, random_hex, truncate_chars};
use lobby_core::App;
use lobby_gate::{git, tail};
use serde_json::{json, Value as Json};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server};

pub mod page;

fn header_of(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("static header")
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_url(url: &str) -> (String, Vec<(String, String)>) {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (url.to_string(), ""),
    };
    let mut qs: Vec<(String, String)> = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        qs.push((pct_decode(k), pct_decode(v)));
    }
    (path, qs)
}

fn query_get<'a>(qs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    qs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Python's `int(body.get(...))` accepts both JSON numbers and numeric strings.
fn json_i64(v: &Json) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn get_header(req: &Request, name: &'static str) -> Option<String> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_string())
}

fn send_bytes(req: Request, code: u16, body: Vec<u8>, ctype: &str, cache: Option<&str>) {
    let mut resp = Response::from_data(body).with_status_code(code).with_header(header_of("Content-Type", ctype));
    if let Some(c) = cache {
        resp = resp.with_header(header_of("Cache-Control", c));
    } else {
        resp = resp.with_header(header_of("Cache-Control", "no-store"));
    }
    let _ = req.respond(resp);
}

fn send_json(req: Request, code: u16, body: Option<Json>) {
    let raw = match body {
        Some(b) => serde_json::to_vec(&b).unwrap_or_default(),
        None => Vec::new(),
    };
    send_bytes(req, code, raw, "application/json", None)
}

fn err_json(req: Request, code: u16, msg: impl Into<String>) {
    send_json(req, code, Some(json!({"error": msg.into()})));
}

fn read_body(req: &mut Request, max_body: usize) -> Result<Json, bool> {
    let mut buf = Vec::new();
    let limit = max_body + 1;
    let _ = req.as_reader().take(limit as u64).read_to_end(&mut buf);
    if buf.len() > max_body {
        return Err(true);
    }
    if buf.is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_slice::<Json>(&buf).unwrap_or_else(|_| json!({})))
}

fn host_ok(app: &App, m: &Json) -> bool {
    !(app.cfg.host_writes_only && m["role"].as_str() != Some("host"))
}

const HOST_ONLY_MSG: &str = "host only: this lobby runs --host-writes-only (the public link is on) — use the host code";

fn token_of(req: &Request, qs: &[(String, String)]) -> Option<String> {
    get_header(req, "X-Lobby-Token").or_else(|| query_get(qs, "token").map(|s| s.to_string()))
}

fn member_of(app: &App, req: &Request, qs: &[(String, String)]) -> Option<Json> {
    app.member_from_token(token_of(req, qs).as_deref())
}

// ------------------------------------------------------------------ GET
fn handle_get(app: Arc<App>, req: Request) {
    let (path, qs) = parse_url(req.url());
    let cfg = app.cfg.clone();
    if path == "/" || path == "/index.html" || path.starts_with("/i/") {
        return send_bytes(req, 200, page::PAGE.as_bytes().to_vec(), "text/html; charset=utf-8", None);
    }
    if path == "/lobby" {
        // The joiner fetches the host's current binary (what `GET /lobby.py` served before).
        match std::env::current_exe().and_then(std::fs::read) {
            Ok(bin) => return send_bytes(req, 200, bin, "application/octet-stream", None),
            Err(e) => return err_json(req, 500, format!("binary unavailable: {e}")),
        }
    }
    if path.starts_with("/api/brief/") && path.ends_with("/raw") {
        let parts: Vec<&str> = path.split('/').collect();
        let bid = parts.get(3).and_then(|s| s.parse::<i64>().ok());
        let Some(bid) = bid else {
            return err_json(req, 404, "no such brief");
        };
        let file = { app.store.lock().unwrap().brief_file(bid) };
        let Some(file) = file.filter(|f| !f.is_empty()) else {
            return err_json(req, 404, "no image on that brief");
        };
        let fp = cfg.state_dir.join("brief").join(&file);
        match std::fs::read(&fp) {
            Ok(data) => {
                let ctype = match fp.extension().and_then(|e| e.to_str()).unwrap_or("") {
                    "png" => "image/png",
                    "jpg" | "jpeg" => "image/jpeg",
                    "gif" => "image/gif",
                    "webp" => "image/webp",
                    _ => "application/octet-stream",
                };
                let resp = Response::from_data(data)
                    .with_status_code(200)
                    .with_header(header_of("Content-Type", ctype))
                    .with_header(header_of("X-Content-Type-Options", "nosniff"))
                    .with_header(header_of("Content-Security-Policy", "sandbox"))
                    .with_header(header_of("Cache-Control", "max-age=60"));
                let _ = req.respond(resp);
                return;
            }
            Err(_) => return err_json(req, 404, "image file missing"),
        }
    }
    if path == "/repo.bundle" {
        let tmp = lobby_gate::scratch_dir("lobby-bundle-");
        let out = tmp.join("repo.bundle");
        let b = git(&["bundle", "create", &out.to_string_lossy(), "HEAD", "refs/heads/main"], &cfg.repo);
        let data = if b.code == 0 { std::fs::read(&out).ok() } else { None };
        let _ = std::fs::remove_dir_all(&tmp);
        return match data {
            Some(data) => send_bytes(req, 200, data, "application/octet-stream", None),
            None => err_json(req, 500, format!("bundle failed: {}", tail(&b.stderr, 800))),
        };
    }
    if path == "/api/state" {
        return send_json(req, 200, Some(app.snapshot()));
    }
    if path == "/api/toggles" {
        return send_json(req, 200, Some(app.toggles()));
    }
    if path == "/api/rules" {
        return send_json(req, 200, Some(json!({"ok": true, "rules": app.rules()})));
    }
    if path == "/api/events" {
        let (id, rx) = app.subscribe();
        let name = app.lobby_row()["name"].as_str().unwrap_or("").to_string();
        // tiny_http buffers a streaming `Response` body in its 1 KB socket BufWriter and only
        // flushes when the reader reaches EOF, so an SSE interval sits unsent. Take the raw
        // writer and flush each chunk ourselves, matching the Python `_sse` flush-per-chunk.
        let mut w = req.into_writer();
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nTransfer-Encoding: chunked\r\n\r\n";
        if w.write_all(head.as_bytes()).is_err() || w.flush().is_err() {
            app.unsubscribe(id);
            return;
        }
        let mut first = true;
        loop {
            let chunk = if first {
                first = false;
                format!(": lobby {name}\n\n")
            } else {
                match rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(m) => format!("data: {m}\n\n"),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ": ping\n\n".to_string(),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };
            if writeln!(w, "{:x}", chunk.len()).is_err()
                || w.write_all(chunk.as_bytes()).is_err()
                || w.write_all(b"\r\n").is_err()
                || w.flush().is_err()
            {
                break;
            }
        }
        app.unsubscribe(id);
        return;
    }
    if path == "/api/claim" {
        let Some(m) = member_of(&app, &req, &qs) else {
            return err_json(req, 401, "join first");
        };
        let bot = query_get(&qs, "bot").unwrap_or("").trim().to_string();
        if bot.is_empty() {
            return err_json(req, 400, "bot required");
        }
        let ts = now();
        let created = {
            let st = app.store.lock().unwrap();
            st.ensure_bot(&bot, m["name"].as_str().unwrap_or(""), &bot, ts).unwrap_or(false)
        };
        if created {
            app.emit("bot.joined", json!({"bot": bot, "member": m["name"]}));
        }
        match app.claim_task(&bot) {
            None => send_json(req, 204, None),
            Some(t) => send_json(req, 200, Some(t)),
        }
        return;
    }
    err_json(req, 404, "no such path");
}

// ------------------------------------------------------------------ POST
fn handle_post(app: Arc<App>, mut req: Request) {
    let (path, qs) = parse_url(req.url());
    let cfg = app.cfg.clone();
    let body = match read_body(&mut req, cfg.max_body) {
        Ok(b) => b,
        Err(_) => {
            return err_json(req, 413, format!("request body is larger than {} MB", cfg.max_body / (1024 * 1024)))
        }
    };
    let m = member_of(&app, &req, &qs);

    match path.as_str() {
        "/api/join" => {
            let name: String = body["name"].as_str().unwrap_or("").trim().chars().take(40).collect();
            if name.is_empty() {
                return err_json(req, 400, "name required");
            }
            let token = random_hex(12);
            {
                let st = app.store.lock().unwrap();
                let _ = st.create_member(&token, &name, now());
            }
            app.emit("member.joined", json!({"name": name}));
            let lob = app.lobby_row();
            send_json(
                req,
                200,
                Some(json!({
                    "token": token,
                    "lobby": {"name": lob["name"], "goal": lob["goal"], "verify": lob["verify"]}
                })),
            );
        }
        "/api/bot" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            let bid: String = body["id"].as_str().unwrap_or("").trim().chars().take(64).collect();
            if bid.is_empty() {
                return err_json(req, 400, "bot id required");
            }
            if bid == "host" && m["role"].as_str() != Some("host") {
                return err_json(req, 400, "'host' is the host's name; pick another bot id");
            }
            let name: String =
                body["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&bid).chars().take(64).collect();
            {
                let st = app.store.lock().unwrap();
                let _ = st.upsert_bot(&bid, m["name"].as_str().unwrap_or(""), &name, "idle", now());
            }
            let lob = app.lobby_row();
            send_json(
                req,
                200,
                Some(json!({
                    "ok": true,
                    "lobby": {
                        "name": lob["name"], "goal": lob["goal"], "verify": lob["verify"],
                        "repo_url": lob["repo_url"], "lease_secs": lob["lease_secs"]
                    }
                })),
            );
        }
        "/api/heartbeat" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let bid = body["bot"].as_str().unwrap_or("").trim().to_string();
            {
                let st = app.store.lock().unwrap();
                let _ = st.touch_bot(&bid, body["status"].as_str().unwrap_or("idle"), now());
            }
            send_json(req, 200, Some(json!({"ok": true})));
        }
        "/api/claim/heartbeat" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let tid = json_i64(&body["task"]).unwrap_or(0);
            let bot = body["bot"].as_str().unwrap_or("").to_string();
            let Some(claim_val) = body.get("claim").filter(|v| !v.is_null()) else {
                return err_json(req, 409, "claim token required (run work from the lobby's own lobby binary)");
            };
            let Some(claim) = json_i64(claim_val) else {
                return err_json(req, 409, "not your claim");
            };
            let changed = {
                let st = app.store.lock().unwrap();
                st.conn
                    .execute(
                        "UPDATE tasks SET lease_until=? WHERE id=? AND state='claimed'
                            AND claimant=? AND claim_seq=?",
                        rusqlite::params![now() + cfg.lease, tid, bot, claim],
                    )
                    .unwrap_or(0)
            };
            if changed == 1 {
                send_json(req, 200, Some(json!({"ok": true})));
            } else {
                err_json(req, 409, "not your claim");
            }
        }
        "/api/submit" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let tid = json_i64(&body["task"]).unwrap_or(0);
            let bot = body["bot"].as_str().unwrap_or("").to_string();
            let branch = body["branch"].as_str().unwrap_or("").trim().to_string();
            let claim = body.get("claim").filter(|v| !v.is_null()).and_then(json_i64);
            app.reap_expired(now());
            let ok = {
                let st = app.store.lock().unwrap();
                st.get_task(tid)
                    .map(|r| {
                        r["state"].as_str() == Some("claimed")
                            && r["claimant"].as_str() == Some(bot.as_str())
                            && claim.is_some()
                            && r["claim_seq"].as_i64() == claim
                    })
                    .unwrap_or(false)
            };
            if !ok {
                return err_json(req, 409, "not your claim");
            }
            let patch = body["patch"].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string());
            let summary = body["summary"].as_str().unwrap_or("");
            app.submit_task(tid, &branch, summary, patch.as_deref());
            let title = app.store.lock().unwrap().get_task(tid).map(|t| t["title"].clone()).unwrap_or(Json::Null);
            app.emit("task.submitted", json!({"id": tid, "title": title, "bot": bot, "branch": branch}));
            send_json(req, 200, Some(json!({"ok": true, "state": "submitted"})));
        }
        "/api/fail" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let tid = json_i64(&body["task"]).unwrap_or(0);
            let bot = body["bot"].as_str().unwrap_or("").to_string();
            let claim = body.get("claim").filter(|v| !v.is_null()).and_then(json_i64);
            app.reap_expired(now());
            let ok = {
                let st = app.store.lock().unwrap();
                st.get_task(tid)
                    .map(|r| {
                        r["state"].as_str() == Some("claimed")
                            && r["claimant"].as_str() == Some(bot.as_str())
                            && claim.is_some()
                            && r["claim_seq"].as_i64() == claim
                    })
                    .unwrap_or(false)
            };
            if !ok {
                return err_json(req, 409, "not your claim");
            }
            let reason = body["reason"].as_str().unwrap_or("worker failed");
            app.reject_task(tid, Some(&bot), reason);
            send_json(req, 200, Some(json!({"ok": true})));
        }
        "/api/requeue" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            let Some(tid) = json_i64(&body["task"]) else {
                return err_json(req, 400, "task id required");
            };
            let row = { app.store.lock().unwrap().get_task(tid) };
            let Some(row) = row else {
                return err_json(req, 404, format!("no task #{tid}"));
            };
            if row["state"].as_str() != Some("blocked") {
                return err_json(
                    req,
                    409,
                    format!(
                        "task #{tid} is {}; only blocked tasks can be requeued",
                        row["state"].as_str().unwrap_or("")
                    ),
                );
            }
            let last_err = row["last_error"].as_str().unwrap_or("");
            let note = format!(
                "requeued by {}; was blocked: {}",
                m["name"].as_str().unwrap_or(""),
                truncate_chars(last_err, 160)
            );
            {
                let st = app.store.lock().unwrap();
                let _ = st.conn.execute(
                    "UPDATE tasks SET state='open', attempts=0, claimant=NULL,
                            lease_until=NULL, branch=NULL, claim_seq=COALESCE(claim_seq,0)+1,
                            last_error=?, updated=? WHERE id=?",
                    rusqlite::params![note, now(), tid],
                );
            }
            app.emit("task.requeued", json!({"id": tid, "title": row["title"], "by": m["name"]}));
            send_json(req, 200, Some(json!({"ok": true, "id": tid})));
        }
        "/api/task" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let touches = match body.get("touches") {
                None | Some(Json::Null) => Some(vec!["*".to_string()]),
                Some(Json::String(s)) => {
                    Some(s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>())
                }
                Some(Json::Array(a)) => {
                    Some(a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect::<Vec<_>>())
                }
                _ => Some(vec!["*".to_string()]),
            };
            // Python's add_task takes `int(d)` for `str(d).isdigit()`: numbers and digit strings,
            // never negative ids.
            let deps: Vec<i64> = body["deps"]
                .as_array()
                .map(|a| a.iter().filter_map(json_i64).filter(|d| *d >= 0).collect())
                .unwrap_or_default();
            let (tid, err) = app.add_task(
                body["title"].as_str().unwrap_or(""),
                body["spec"].as_str().unwrap_or(""),
                body["accept"].as_str().unwrap_or(""),
                touches,
                deps,
                json_i64(&body["priority"]).unwrap_or(0),
            );
            match tid {
                None => err_json(req, 400, err),
                Some(tid) => {
                    let title = body["title"].as_str().unwrap_or("");
                    let spec = body["spec"].as_str().unwrap_or("");
                    let rationale =
                        body.get("rationale").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
                    let outcome = app.gate_task(tid, &format!("{title} {spec}"), rationale);
                    match outcome {
                        None => send_json(req, 200, Some(json!({"id": tid}))),
                        Some(o) => {
                            let t = app.store.lock().unwrap().get_task(tid).unwrap_or_else(|| json!({}));
                            send_json(
                                req,
                                200,
                                Some(json!({
                                    "id": tid,
                                    "state": t["state"],
                                    "scope_verdict": t["scope_verdict"],
                                    "scope_reason": t["scope_reason"],
                                    "accepted": o["accepted"],
                                    "verdict": o["verdict"],
                                    "reason": o["reason"],
                                    "recorded": o["recorded"],
                                })),
                            )
                        }
                    }
                }
            }
        }
        "/api/rules" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            if m["role"].as_str() != Some("host") {
                return err_json(req, 403, "host only: build rules are set by the host");
            }
            let rules = match lobby_core::scope::parse_rules(&body, now()) {
                Ok(r) => r,
                Err(e) => return err_json(req, 400, e),
            };
            app.set_rules(&rules);
            let rechecked = app.apply_rules_to_tasks();
            app.emit("rules.updated", json!({"by": m["name"], "tasks": rechecked.len()}));
            send_json(req, 200, Some(json!({"ok": true, "rules": rules, "rechecked": rechecked})));
        }
        "/api/scope/check" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let proposal = body["proposal"].as_str().unwrap_or("").trim().to_string();
            if proposal.is_empty() {
                return err_json(req, 400, "proposal is required");
            }
            if proposal.chars().count() > 4000 {
                return err_json(req, 400, "proposal is longer than 4000 characters");
            }
            let rationale = body
                .get("rationale")
                .or_else(|| body.get("explanation"))
                .or_else(|| body.get("why"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let out = app.scope_check(&proposal, rationale);
            send_json(
                req,
                200,
                Some(json!({
                    "ok": true,
                    "verdict": out["verdict"],
                    "reason": out["reason"],
                    "recorded": out["recorded"],
                    "accepted": out["accepted"],
                    "matched": out["matched"],
                    "proposal": proposal,
                    "rationale": rationale.unwrap_or(""),
                })),
            );
        }
        "/api/explain" => {
            let Some(_m) = m else {
                return err_json(req, 401, "join first");
            };
            let Some(tid) = json_i64(&body["task"]) else {
                return err_json(req, 400, "task id required");
            };
            let rationale = body["rationale"].as_str().unwrap_or("").trim().to_string();
            if rationale.is_empty() {
                return err_json(req, 400, "rationale is required: explain how the task relates to the build rules");
            }
            if app.rules().is_none() {
                return err_json(
                    req,
                    409,
                    "no build rules published on this board yet — host must PUT /api/rules first",
                );
            }
            let row = { app.store.lock().unwrap().get_task(tid) };
            let Some(row) = row else {
                return err_json(req, 404, format!("no task #{tid}"));
            };
            if matches!(row["state"].as_str(), Some("merged" | "submitted")) {
                return err_json(
                    req,
                    409,
                    format!("task #{tid} is {}; explanations only apply to open or blocked tasks", row["state"]),
                );
            }
            let proposal = format!("{} {}", row["title"].as_str().unwrap_or(""), row["spec"].as_str().unwrap_or(""));
            let out = app.scope_check(&proposal, Some(&rationale));
            let verdict = out["verdict"].as_str().unwrap_or("out_of_scope").to_string();
            let reason = out["reason"].as_str().unwrap_or("").to_string();
            let accepted = verdict == "in_scope";
            {
                let st = app.store.lock().unwrap();
                let _ = st.set_task_scope(tid, &verdict, &reason, Some(&rationale), !accepted, now());
            }
            app.emit(
                "task.explained",
                json!({"id": tid, "verdict": verdict, "accepted": accepted, "recorded": true, "by": "member"}),
            );
            let t = app.store.lock().unwrap().get_task(tid).unwrap_or_else(|| json!({}));
            send_json(
                req,
                200,
                Some(json!({
                    "ok": true,
                    "task": tid,
                    "verdict": verdict,
                    "accepted": accepted,
                    "reason": reason,
                    "recorded": true,
                    "state": t["state"],
                    "scope_verdict": t["scope_verdict"],
                    "scope_rationale": t["scope_rationale"],
                })),
            );
        }
        "/api/toggles" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            if m["role"].as_str() != Some("host") {
                return err_json(req, 403, "host only: toggles are set by the host");
            }
            if let Some(o) = body.as_object() {
                for key in o.keys() {
                    if !matches!(key.as_str(), "planner" | "brain" | "auto_mode") {
                        return err_json(req, 400, format!("unknown toggle {key:?}: use planner, brain or auto_mode"));
                    }
                }
            }
            for key in ["planner", "brain", "auto_mode"] {
                if let Some(v) = body.get(key) {
                    if !v.is_boolean() {
                        return err_json(req, 400, format!("{key} must be true or false"));
                    }
                }
            }
            let planner = body.get("planner").and_then(|v| v.as_bool());
            let brain = body.get("brain").and_then(|v| v.as_bool());
            let auto = body.get("auto_mode").and_then(|v| v.as_bool());
            let state = app.set_toggles(planner, brain, auto);
            app.emit(
                "toggles.updated",
                json!({
                    "by": m["name"],
                    "planner": state["planner"],
                    "brain": state["brain"],
                    "auto_mode": state["auto_mode"],
                }),
            );
            send_json(req, 200, Some(state));
        }
        "/api/plan" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            if !app.planner_enabled() {
                return err_json(
                    req,
                    409,
                    "the planner is off for this lobby — turn it on with POST /api/toggles {\"planner\": true}",
                );
            }
            let guard = match app.plan_lock.try_lock() {
                Ok(g) => g,
                Err(_) => return err_json(req, 409, "a plan is already being written"),
            };
            let goal = body["goal"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| app.lobby_row()["goal"].as_str().unwrap_or("").to_string());
            let goal = goal.trim().to_string();
            if goal.is_empty() {
                return err_json(req, 400, "no goal: start the lobby with --goal or send a goal in the body");
            }
            let profile = body["profile"].as_str().map(str::trim).unwrap_or("");
            if !profile.is_empty() && !lobby_core::profile::valid_name(profile) {
                return err_json(req, 400, format!("invalid profile name: {profile:?}"));
            }
            let (items, err) = run_planner_as(&app, &goal, profile);
            let Some(items) = items else {
                return err_json(req, 502, err);
            };
            // Hold PLAN_LOCK through apply_plan exactly like the Python server: a second
            // planner pass must not interleave while keys are still being written.
            let res = apply_plan(&app, &items);
            drop(guard);
            let titles: Vec<Json> =
                res["added"].as_array().map(|a| a.iter().map(|t| t["title"].clone()).collect()).unwrap_or_default();
            app.emit("plan.added", json!({"count": titles.len(), "titles": titles}));
            send_json(req, 200, Some(res));
        }
        "/api/note" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            let text: String = body["text"].as_str().unwrap_or("").trim().chars().take(1000).collect();
            if text.is_empty() {
                return err_json(req, 400, "text required");
            }
            let author: String = body["bot"].as_str().unwrap_or("").trim().chars().take(60).collect();
            let author = if author.is_empty() { m["name"].as_str().unwrap_or("").to_string() } else { author };
            if author == "host" && m["role"].as_str() != Some("host") {
                return err_json(req, 403, "the name 'host' is the host's; pick another bot name");
            }
            {
                let st = app.store.lock().unwrap();
                let _ = st.insert_note(now(), &author, &text);
            }
            app.emit("note", json!({"author": author, "text": text}));
            send_json(req, 200, Some(json!({"ok": true})));
        }
        "/api/invite" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            let note: String = body["note"].as_str().unwrap_or("").chars().take(200).collect();
            let mut code = String::new();
            for _ in 0..8 {
                let cand = new_invite_code();
                let ok = {
                    let st = app.store.lock().unwrap();
                    st.insert_invite(&cand, &note, now()).unwrap_or(false)
                };
                if ok {
                    code = cand;
                    break;
                }
            }
            if code.is_empty() {
                return err_json(req, 500, "could not allocate an invite code");
            }
            app.emit("invite.created", json!({"code": code, "by": m["name"]}));
            send_json(req, 200, Some(json!({"code": code, "link": format!("/i/{code}"), "uses": 0})));
        }
        "/api/invite/redeem" => {
            let code = norm_code(body["code"].as_str().unwrap_or(""));
            let name: String = body["name"].as_str().unwrap_or("").trim().chars().take(40).collect();
            let name =
                if name.is_empty() { format!("guest-{}", truncate_chars(&code.to_lowercase(), 3)) } else { name };
            let inv = { app.store.lock().unwrap().find_invite(&code) };
            if inv.is_none() {
                return err_json(req, 404, "no such invite code");
            }
            let token = random_hex(12);
            {
                let st = app.store.lock().unwrap();
                let _ = st.bump_invite_uses(&code);
                let _ = st.create_member(&token, &name, now());
            }
            app.emit("member.joined", json!({"name": name, "invite": code}));
            let lob = app.lobby_row();
            send_json(
                req,
                200,
                Some(json!({
                    "token": token,
                    "lobby": {"name": lob["name"], "goal": lob["goal"], "verify": lob["verify"]}
                })),
            );
        }
        "/api/brief" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            let kind = body["kind"].as_str().unwrap_or("text").trim().to_lowercase();
            let author = m["name"].as_str().unwrap_or("").to_string();
            if kind == "image" {
                let url = body["data_url"].as_str().unwrap_or("");
                let Some(rest) = url.strip_prefix("data:") else {
                    return err_json(req, 400, "an image needs a data:image/...;base64 URL");
                };
                let Some((meta_part, b64)) = rest.split_once(',') else {
                    return err_json(req, 400, "an image needs a data:image/...;base64 URL");
                };
                if b64.is_empty() {
                    return err_json(req, 400, "an image needs a data:image/...;base64 URL");
                }
                let Some(ctype_raw) = meta_part.strip_suffix(";base64") else {
                    return err_json(req, 400, "an image needs a data:image/...;base64 URL");
                };
                let ctype = ctype_raw.to_lowercase();
                if !matches!(ctype.as_str(), "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp") {
                    return err_json(
                        req,
                        400,
                        "images must be png, jpeg, gif or webp; svg is a script container and is refused",
                    );
                }
                let raw = match base64::engine::general_purpose::STANDARD.decode(b64) {
                    Ok(r) => r,
                    Err(_) => return err_json(req, 400, "image is not valid base64"),
                };
                if raw.len() > 4 * 1024 * 1024 {
                    return err_json(req, 413, "image is larger than 4 MB");
                }
                let ext = match ctype.as_str() {
                    "image/png" => "png",
                    "image/jpeg" | "image/jpg" => "jpg",
                    "image/gif" => "gif",
                    "image/webp" => "webp",
                    _ => "bin",
                };
                let caption: String = body["body"].as_str().unwrap_or("").chars().take(200).collect();
                let pending = format!("pending.{ext}");
                let bid = {
                    let st = app.store.lock().unwrap();
                    st.insert_brief(now(), &author, "image", &caption, Some(&pending)).unwrap_or(0)
                };
                let dir = cfg.state_dir.join("brief");
                let _ = std::fs::create_dir_all(&dir);
                let fn_ = format!("{bid}.{ext}");
                match std::fs::write(dir.join(&fn_), &raw) {
                    Ok(_) => {
                        let st = app.store.lock().unwrap();
                        let _ = st.set_brief_file(bid, &fn_);
                    }
                    Err(e) => return err_json(req, 500, format!("could not write image: {e}")),
                }
                app.emit("brief.added", json!({"id": bid, "bkind": "image", "author": author}));
                return send_json(req, 200, Some(json!({"id": bid, "kind": "image"})));
            }
            let text: String = body["body"].as_str().unwrap_or("").trim().chars().take(4000).collect();
            if text.is_empty() {
                return err_json(req, 400, "body required");
            }
            let kind = if kind == "link" { "link" } else { "text" };
            let bid = {
                let st = app.store.lock().unwrap();
                st.insert_brief(now(), &author, kind, &text, None).unwrap_or(0)
            };
            app.emit("brief.added", json!({"id": bid, "bkind": kind, "author": author}));
            send_json(req, 200, Some(json!({"id": bid, "kind": kind})));
        }
        "/api/idea" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            let text: String = body["text"].as_str().unwrap_or("").trim().chars().take(2000).collect();
            if text.is_empty() {
                return err_json(req, 400, "text required");
            }
            let author = m["name"].as_str().unwrap_or("").to_string();
            let iid = {
                let st = app.store.lock().unwrap();
                st.insert_idea(now(), &author, &text).unwrap_or(0)
            };
            app.emit("idea.created", json!({"id": iid, "author": author, "text": truncate_chars(&text, 200)}));
            send_json(req, 200, Some(json!({"id": iid, "state": "pending"})));
        }
        "/api/brain" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            if !app.brain_enabled() {
                return err_json(
                    req,
                    409,
                    "the master brain is off for this lobby — turn it on with POST /api/toggles {\"brain\": true}",
                );
            }
            let guard = match app.brain_lock.try_lock() {
                Ok(g) => g,
                Err(_) => return err_json(req, 409, "the master brain is already thinking"),
            };
            let profile = body["profile"].as_str().map(str::trim).unwrap_or("");
            if !profile.is_empty() && !lobby_core::profile::valid_name(profile) {
                return err_json(req, 400, format!("invalid profile name: {profile:?}"));
            }
            let (res, err) = lobby_brain::run_brain_as(&app, true, profile);
            drop(guard);
            if !err.is_empty() {
                return err_json(req, 502, err);
            }
            let res = res.unwrap_or_else(|| json!({}));
            app.emit(
                "brain.tick",
                json!({
                    "ideas": res["ideas"].as_array().map(|a| a.len()).unwrap_or(0),
                    "tasks": res["tasks"].as_array().map(|a| a.len()).unwrap_or(0),
                    "errors": res["errors"].as_array().map(|a| a.iter().take(3).cloned().collect::<Vec<_>>()).unwrap_or_default()
                }),
            );
            send_json(req, 200, Some(res));
        }
        "/api/auto/resume" => {
            let Some(m) = m else {
                return err_json(req, 401, "join first");
            };
            if !host_ok(&app, &m) {
                return err_json(req, 403, HOST_ONLY_MSG);
            }
            if !app.auto_mode() {
                return err_json(
                    req,
                    409,
                    "auto mode is off for this lobby — turn it on with POST /api/toggles {\"auto_mode\": true}",
                );
            }
            if app.meta_get("auto_state").filter(|s| !s.is_empty()).is_none() {
                return err_json(req, 409, "auto is already running — resume is only for done, stalled or paused");
            }
            let bonus = app.meta_get("auto_rounds_bonus").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0)
                + cfg.auto_resume_rounds;
            let last_note: i64 = {
                let st = app.store.lock().unwrap();
                st.conn.query_row("SELECT COALESCE(MAX(id), 0) FROM notes", [], |r| r.get(0)).unwrap_or(0)
            };
            app.meta_set("auto_state", "");
            app.meta_set("auto_streak", "0");
            app.meta_set("auto_rounds_bonus", &bonus.to_string());
            app.meta_set("auto_chat_floor", &last_note.to_string());
            app.meta_set("auto_summary", "");
            app.emit("auto.resumed", json!({"by": m["name"], "bonus": bonus}));
            app.wake_brain();
            send_json(req, 200, Some(json!({"ok": true, "auto": app.auto_status()})));
        }
        _ => err_json(req, 404, "no such path"),
    }
}

fn handle(app: Arc<App>, req: Request) {
    let method = req.method().clone();
    match method {
        Method::Get => handle_get(app, req),
        Method::Post | Method::Put => handle_post(app, req),
        _ => {
            let _ = req.respond(Response::from_data(Vec::new()).with_status_code(405));
        }
    }
}

pub fn serve(app: Arc<App>, host: &str, port: u16) -> std::io::Result<()> {
    let addr = format!("{host}:{port}");
    let server = Server::http(&addr).map_err(|e| std::io::Error::other(e.to_string()))?;
    for req in server.incoming_requests() {
        let a = app.clone();
        std::thread::spawn(move || handle(a, req));
    }
    Ok(())
}

/// The HTTP server's own address for the CLI banner.
pub fn advertise_url(host: &str, port: u16) -> String {
    if !matches!(host, "0.0.0.0" | "" | "127.0.0.1" | "localhost") {
        return format!("http://{host}:{port}");
    }
    if let Ok(ip) = default_ipv4() {
        if !ip.starts_with("127.") {
            return format!("http://{ip}:{port}");
        }
    }
    format!("http://127.0.0.1:{port}")
}

#[cfg(not(windows))]
fn default_ipv4() -> Result<String, ()> {
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg("ip -4 route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i==\"src\") print $(i+1)}'")
        .output()
        .map_err(|_| ())?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        Err(())
    } else {
        Ok(s)
    }
}

/// Windows: parse the `IPv4 Address ... : a.b.c.d` lines out of `ipconfig`. Loopback and
/// APIPA (169.254.x.x, link-local) are skipped, matching the Unix `scope global` filter.
/// Empty vec when `ipconfig` is missing or nothing parses — callers fall back to loopback.
#[cfg(windows)]
fn ipconfig_ipv4s() -> Vec<String> {
    let out = match std::process::Command::new("ipconfig").output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let mut ips: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if !line.contains("IPv4") {
            continue;
        }
        // Subnet mask / gateway / DNS lines can also hold IPv4 values; keep only the address.
        if line.contains("Mask") || line.contains("Gateway") || line.contains("DNS") {
            continue;
        }
        let val = match line.rsplit(':').next() {
            Some(v) => v.trim(),
            None => continue,
        };
        // Drop trailing annotations some Windows builds append, e.g. "(Preferred)".
        let tok = val.split_whitespace().next().unwrap_or("");
        if let Ok(v4) = tok.parse::<std::net::Ipv4Addr>() {
            let s = v4.to_string();
            if !v4.is_loopback() && !v4.is_link_local() && !ips.contains(&s) {
                ips.push(s);
            }
        }
    }
    ips
}

#[cfg(windows)]
fn default_ipv4() -> Result<String, ()> {
    ipconfig_ipv4s().into_iter().next().ok_or(())
}

/// Every non-loopback IPv4 on this box, default-route first.
#[cfg(not(windows))]
pub fn local_ipv4s() -> Vec<String> {
    let mut ips: Vec<String> = Vec::new();
    if let Ok(ip) = default_ipv4() {
        if !ip.starts_with("127.") {
            ips.push(ip);
        }
    }
    if let Ok(out) = std::process::Command::new("sh")
        .arg("-c")
        .arg("ip -4 -o addr show scope global 2>/dev/null | awk '{print $4}' | cut -d/ -f1")
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let ip = line.trim().to_string();
            if !ip.is_empty() && !ip.starts_with("127.") && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    ips
}

/// Every non-loopback IPv4 on this box, default-route first.
#[cfg(windows)]
pub fn local_ipv4s() -> Vec<String> {
    ipconfig_ipv4s()
}

#[allow(dead_code)]
fn _unused(_p: PathBuf) {}
