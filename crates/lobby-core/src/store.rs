//! SQLite state for the lobby: the same schema as `lobby.py`'s `SCHEMA`, so `lobby` and
//! `lobby.py` can open the same `lobby.db`.
//!
//! No method here emits events: every state change returns the rows/ids the caller needs and
//! `App::emit` (app.rs) records + broadcasts the event outside the store lock.

use rusqlite::{params, Connection, Row, ToSql};
use serde_json::{json, Map, Value as Json};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS lobby(
  id INTEGER PRIMARY KEY CHECK (id = 1),
  name TEXT, goal TEXT, repo TEXT, repo_url TEXT, verify TEXT,
  lease_secs REAL, created REAL
);
CREATE TABLE IF NOT EXISTS members(
  token TEXT PRIMARY KEY, name TEXT, joined REAL
);
CREATE TABLE IF NOT EXISTS bots(
  id TEXT PRIMARY KEY, member TEXT, name TEXT, status TEXT, last_seen REAL
);
CREATE TABLE IF NOT EXISTS tasks(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  title TEXT, spec TEXT, accept TEXT, touches TEXT, deps TEXT,
  priority INTEGER DEFAULT 0, state TEXT DEFAULT 'open',
  claimant TEXT, lease_until REAL, branch TEXT, attempts INTEGER DEFAULT 0,
  claim_seq INTEGER DEFAULT 0,
  last_error TEXT, note TEXT, patch TEXT, created REAL, updated REAL,
  scope_verdict TEXT, scope_reason TEXT, scope_rationale TEXT
);
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL, kind TEXT, data TEXT
);
CREATE TABLE IF NOT EXISTS notes(
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL, author TEXT, text TEXT
);
CREATE TABLE IF NOT EXISTS invites(
  code TEXT PRIMARY KEY, note TEXT, created REAL, uses INTEGER DEFAULT 0, revoked INTEGER DEFAULT 0
);
CREATE TABLE IF NOT EXISTS brief(
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL, author TEXT, kind TEXT, body TEXT, file TEXT
);
CREATE TABLE IF NOT EXISTS ideas(
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts REAL, author TEXT, text TEXT,
  state TEXT DEFAULT 'pending', verdict TEXT, reason TEXT, task_id INTEGER, handled REAL
);
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
"#;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Hex token from the OS random device, like Python's `secrets.token_hex`.
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    #[cfg(unix)]
    let ok = {
        use std::io::Read;
        std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)).is_ok()
    };
    #[cfg(not(unix))]
    let ok = getrandom::getrandom(&mut buf).is_ok();
    if !ok {
        // Extremely unlikely; mix the clock so we never return a constant token.
        let mut x = (now().to_bits()).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for b in buf.iter_mut() {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *b = (x & 0xff) as u8;
        }
    }
    let mut s = String::with_capacity(bytes * 2);
    for b in buf {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// `lobby.py: row_dict` — parse the `touches` / `deps` JSON columns in place. Idempotent: an
/// already-parsed array is left alone (the app hands some rows through this twice).
pub fn row_dict(mut d: Json) -> Json {
    if let Some(o) = d.as_object_mut() {
        if let Some(v) = o.get("touches").cloned() {
            let parsed = match &v {
                Json::String(s) => serde_json::from_str::<Json>(s).unwrap_or_else(|_| json!(["*"])),
                Json::Array(_) => v.clone(),
                _ => json!(["*"]),
            };
            let parsed = if parsed.is_null() { json!(["*"]) } else { parsed };
            o.insert("touches".into(), parsed);
        }
        if let Some(v) = o.get("deps").cloned() {
            let parsed = match &v {
                Json::String(s) => serde_json::from_str::<Json>(s).unwrap_or_else(|_| json!([])),
                Json::Array(_) => v.clone(),
                _ => json!([]),
            };
            let parsed = if parsed.is_null() { json!([]) } else { parsed };
            o.insert("deps".into(), parsed);
        }
    }
    d
}

fn row_json(row: &Row<'_>, names: &[String]) -> rusqlite::Result<Json> {
    let mut m = Map::new();
    for (i, name) in names.iter().enumerate() {
        let v = row.get::<_, rusqlite::types::Value>(i)?;
        let j = match v {
            rusqlite::types::Value::Null => Json::Null,
            rusqlite::types::Value::Integer(i) => json!(i),
            rusqlite::types::Value::Real(f) => json!(f),
            rusqlite::types::Value::Text(t) => Json::String(t),
            rusqlite::types::Value::Blob(b) => Json::String(String::from_utf8_lossy(&b).into_owned()),
        };
        m.insert(name.clone(), j);
    }
    Ok(Json::Object(m))
}

fn query_rows(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> rusqlite::Result<Vec<Json>> {
    let mut stmt = conn.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let rows = stmt.query_map(params, |r| row_json(r, &names))?;
    rows.collect()
}

pub struct Store {
    pub conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Store> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        // Older state DBs predate the scope-gate columns; add them in place.
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(tasks)")
            .ok()
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(1)).ok().map(|it| it.filter_map(|x| x.ok()).collect())
            })
            .unwrap_or_default();
        for (name, decl) in [("scope_verdict", "TEXT"), ("scope_reason", "TEXT"), ("scope_rationale", "TEXT")] {
            if !cols.iter().any(|c| c == name) {
                let _ = conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {name} {decl}"), []);
            }
        }
        Ok(Store { conn })
    }

    // ------------------------------------------------------------------ lobby row
    pub fn lobby_row(&self) -> Json {
        query_rows(&self.conn, "SELECT * FROM lobby WHERE id=1", &[])
            .ok()
            .and_then(|v| v.into_iter().next())
            .unwrap_or_else(|| json!({}))
    }

    pub fn upsert_lobby(
        &self,
        name: &str,
        goal: Option<&str>,
        repo: &str,
        repo_url: &str,
        verify: &str,
        lease_secs: f64,
    ) -> rusqlite::Result<()> {
        let existing = query_rows(&self.conn, "SELECT * FROM lobby WHERE id=1", &[])?;
        if existing.is_empty() {
            self.conn.execute(
                "INSERT INTO lobby(id, name, goal, repo, repo_url, verify, lease_secs, created)
                 VALUES (1,?,?,?,?,?,?,?)",
                params![name, goal.unwrap_or(""), repo, repo_url, verify, lease_secs, now()],
            )?;
        } else {
            let row = &existing[0];
            let keep_name =
                if name.is_empty() { row["name"].as_str().unwrap_or("lobby").to_string() } else { name.to_string() };
            let keep_goal = match goal {
                Some(g) => g.to_string(),
                None => row["goal"].as_str().unwrap_or("").to_string(),
            };
            self.conn.execute(
                "UPDATE lobby SET name=?, goal=?, repo=?, repo_url=?, verify=?, lease_secs=? WHERE id=1",
                params![keep_name, keep_goal, repo, repo_url, verify, lease_secs],
            )?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ meta
    pub fn meta_get(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT v FROM meta WHERE k=?", params![key], |r| r.get::<_, Option<String>>(0))
            .ok()
            .flatten()
    }

    pub fn meta_set(&self, key: &str, value: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO meta(k, v) VALUES (?, ?) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
            params![key, value],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ events
    pub fn insert_event(&self, ts: f64, kind: &str, data: &str) -> rusqlite::Result<i64> {
        self.conn.execute("INSERT INTO events(ts, kind, data) VALUES (?,?,?)", params![ts, kind, data])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent_events(&self, limit: i64) -> Vec<Json> {
        let rows = query_rows(&self.conn, &format!("SELECT * FROM events ORDER BY id DESC LIMIT {limit}"), &[])
            .unwrap_or_default();
        let mut out: Vec<Json> = rows
            .into_iter()
            .map(|r| {
                let data =
                    r["data"].as_str().and_then(|s| serde_json::from_str::<Json>(s).ok()).unwrap_or_else(|| json!({}));
                json!({"id": r["id"], "ts": r["ts"], "kind": r["kind"], "data": data})
            })
            .collect();
        out.reverse();
        out
    }

    // ------------------------------------------------------------------ members / bots
    pub fn create_member(&self, token: &str, name: &str, ts: f64) -> rusqlite::Result<()> {
        self.conn.execute("INSERT INTO members(token, name, joined) VALUES (?,?,?)", params![token, name, ts])?;
        Ok(())
    }

    pub fn member_row(&self, token: &str) -> Option<Json> {
        query_rows(&self.conn, "SELECT * FROM members WHERE token=?", &[&token])
            .ok()
            .and_then(|mut v| v.drain(..).next())
            .map(|mut d| {
                if let Some(o) = d.as_object_mut() {
                    o.insert("role".into(), json!("member"));
                }
                d
            })
    }

    pub fn members_list(&self) -> Vec<Json> {
        query_rows(&self.conn, "SELECT name, joined FROM members ORDER BY joined", &[]).unwrap_or_default()
    }

    pub fn ensure_bot(&self, id: &str, member: &str, name: &str, ts: f64) -> rusqlite::Result<bool> {
        let exists: bool =
            self.conn.query_row("SELECT 1 FROM bots WHERE id=?", params![id], |_| Ok(true)).unwrap_or(false);
        if !exists {
            self.conn.execute(
                "INSERT INTO bots(id, member, name, status, last_seen) VALUES (?,?,?,?,?)",
                params![id, member, id, "idle", ts],
            )?;
        }
        let _ = name;
        Ok(!exists)
    }

    pub fn upsert_bot(&self, id: &str, member: &str, name: &str, status: &str, ts: f64) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO bots(id, member, name, status, last_seen) VALUES (?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET last_seen=excluded.last_seen",
            params![id, member, name, status, ts],
        )?;
        Ok(())
    }

    pub fn touch_bot(&self, id: &str, status: &str, ts: f64) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE bots SET last_seen=?, status=? WHERE id=?", params![ts, status, id])?;
        Ok(())
    }

    pub fn bots_list(&self, ts: f64) -> Vec<Json> {
        let rows = query_rows(&self.conn, "SELECT * FROM bots ORDER BY name", &[]).unwrap_or_default();
        rows.into_iter()
            .map(|mut d| {
                let last = d["last_seen"].as_f64().unwrap_or(0.0);
                if let Some(o) = d.as_object_mut() {
                    o.insert("online".into(), json!((ts - last) < 45.0));
                }
                d
            })
            .collect()
    }

    // ------------------------------------------------------------------ tasks
    pub fn get_task(&self, id: i64) -> Option<Json> {
        query_rows(&self.conn, "SELECT * FROM tasks WHERE id=?", &[&id])
            .ok()
            .and_then(|mut v| v.drain(..).next())
            .map(row_dict)
    }

    pub fn tasks_list(&self) -> Vec<Json> {
        query_rows(&self.conn, "SELECT * FROM tasks ORDER BY id", &[])
            .unwrap_or_default()
            .into_iter()
            .map(row_dict)
            .collect()
    }

    /// Claim bookkeeping: find a claimable open task, fence it, return (task, reaped events).
    /// The caller emits the events; this only mutates the DB.
    pub fn reap_expired(&self, ts: f64, max_attempts: i64) -> rusqlite::Result<Vec<Json>> {
        let dead = query_rows(&self.conn, "SELECT * FROM tasks WHERE state='claimed' AND lease_until < ?", &[&ts])?;
        let mut events = Vec::new();
        for r in dead {
            let id = r["id"].as_i64().unwrap_or(0);
            let attempts = r["attempts"].as_i64().unwrap_or(0) + 1;
            let state = if attempts >= max_attempts { "blocked" } else { "open" };
            self.conn.execute(
                "UPDATE tasks SET state=?, attempts=?, claimant=NULL, lease_until=NULL,
                        last_error=?, updated=? WHERE id=?",
                params![state, attempts, "lease expired without a heartbeat", ts, id],
            )?;
            events.push(json!({
                "kind": "task.reaped",
                "data": {"id": id, "title": r["title"], "bot": r["claimant"], "state": state}
            }));
        }
        Ok(events)
    }

    /// Try to claim one open task for `bot`. Returns (task, reaped events).
    /// When `require_scope` is true (build rules are published), only tasks whose scope gate
    /// verdict is `in_scope` are claimable — unrelated work is never built.
    pub fn claim_task(
        &self,
        bot: &str,
        ts: f64,
        lease: f64,
        max_attempts: i64,
        require_scope: bool,
    ) -> rusqlite::Result<(Option<Json>, Vec<Json>)> {
        let reaped = self.reap_expired(ts, max_attempts)?;
        let active = query_rows(&self.conn, "SELECT touches FROM tasks WHERE state IN ('claimed','submitted')", &[])?;
        let active_touches: Vec<Vec<String>> = active
            .iter()
            .map(|r| {
                serde_json::from_str::<Vec<String>>(r["touches"].as_str().unwrap_or("[\"*\"]"))
                    .unwrap_or_else(|_| vec!["*".to_string()])
            })
            .collect();
        let open = query_rows(&self.conn, "SELECT * FROM tasks WHERE state='open' ORDER BY priority DESC, id", &[])?;
        for r in open {
            let id = r["id"].as_i64().unwrap_or(0);
            let deps: Vec<i64> =
                serde_json::from_str::<Vec<i64>>(r["deps"].as_str().unwrap_or("[]")).unwrap_or_default();
            if !deps.is_empty() {
                let mut all_merged = true;
                for d in &deps {
                    let st = self
                        .conn
                        .query_row("SELECT state FROM tasks WHERE id=?", params![d], |row| row.get::<_, String>(0))
                        .unwrap_or_else(|_| String::new());
                    if st != "merged" {
                        all_merged = false;
                        break;
                    }
                }
                if !all_merged {
                    continue;
                }
            }
            let tt: Vec<String> = serde_json::from_str::<Vec<String>>(r["touches"].as_str().unwrap_or("[\"*\"]"))
                .unwrap_or_else(|_| vec!["*".to_string()]);
            if require_scope && r["scope_verdict"].as_str() != Some("in_scope") {
                continue;
            }
            if active_touches.iter().any(|at| crate::tasks::task_conflicts(&tt, at)) {
                continue;
            }
            let changed = self.conn.execute(
                "UPDATE tasks SET state='claimed', claimant=?, lease_until=?,
                        branch=NULL, claim_seq=COALESCE(claim_seq,0)+1, updated=?
                        WHERE id=? AND state='open'",
                params![bot, ts + lease, ts, id],
            )?;
            if changed != 1 {
                continue;
            }
            let task = self.get_task(id);
            let events = vec![json!({
                "kind": "task.claimed",
                "data": {"id": id, "title": r["title"], "bot": bot, "touches": tt}
            })];
            return Ok((task, merge_events(reaped, events)));
        }
        Ok((None, reaped))
    }

    /// Reject a claimed/submitted task: strike it, open or block it. Returns the emitted event.
    pub fn reject_task(
        &self,
        tid: i64,
        bot: Option<&str>,
        reason: &str,
        ts: f64,
        max_attempts: i64,
    ) -> rusqlite::Result<Option<Json>> {
        let Some(r) = self.get_task(tid) else {
            return Ok(None);
        };
        let state = r["state"].as_str().unwrap_or("");
        if state != "claimed" && state != "submitted" {
            return Ok(None);
        }
        let attempts = r["attempts"].as_i64().unwrap_or(0) + 1;
        let new_state = if attempts >= max_attempts { "blocked" } else { "open" };
        let err: String = tail_chars(reason, 2000);
        self.conn.execute(
            "UPDATE tasks SET state=?, attempts=?, last_error=?, claimant=NULL,
                    lease_until=NULL, updated=? WHERE id=?",
            params![new_state, attempts, err, ts, tid],
        )?;
        Ok(Some(json!({
            "kind": "task.rejected",
            "data": {
                "id": tid, "title": r["title"],
                "bot": bot.or_else(|| r["claimant"].as_str()),
                "attempts": attempts, "state": new_state,
                "error": tail_chars(reason, 300),
            }
        })))
    }

    /// Validate and insert one task (the Python `add_task`). Returns (id, "") or (None, error).
    #[allow(clippy::too_many_arguments)]
    pub fn add_task(
        &self,
        title: &str,
        spec: &str,
        accept: &str,
        touches: Option<Vec<String>>,
        deps: Vec<i64>,
        priority: i64,
        ts: f64,
    ) -> rusqlite::Result<(Option<i64>, String)> {
        let title = title.trim();
        if title.is_empty() {
            return Ok((None, "title required".into()));
        }
        let mut tt: Vec<String> = touches
            .unwrap_or_else(|| vec!["*".to_string()])
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .map(|s| crate::tasks::norm_touch(&s))
            .collect();
        if tt.is_empty() {
            tt = vec!["*".to_string()];
        }
        let bad: Vec<&String> = tt.iter().filter(|x| x.starts_with('/') || x.starts_with("..")).collect();
        if !bad.is_empty() {
            return Ok((
                None,
                format!(
                    "touches must be repo-relative paths; got {}",
                    bad.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                ),
            ));
        }
        let mut deps = deps;
        deps.sort_unstable();
        deps.dedup();
        let nxt: i64 = self.conn.query_row("SELECT COALESCE(MAX(id),0)+1 FROM tasks", [], |r| r.get(0))?;
        if deps.contains(&nxt) {
            return Ok((None, format!("a task cannot depend on itself (#{nxt})")));
        }
        let rows = query_rows(&self.conn, "SELECT id, deps, state FROM tasks", &[])?;
        let mut graph: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
        let mut states: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
        for r in &rows {
            let id = r["id"].as_i64().unwrap_or(0);
            states.insert(id, r["state"].as_str().unwrap_or("").to_string());
            let d: Vec<i64> = serde_json::from_str::<Vec<i64>>(r["deps"].as_str().unwrap_or("[]")).unwrap_or_default();
            graph.insert(id, d);
        }
        let missing: Vec<i64> = deps.iter().filter(|d| !states.contains_key(d)).copied().collect();
        if !missing.is_empty() {
            return Ok((None, format!("unknown dependency id(s): {missing:?}")));
        }
        if let Some(d) = deps.iter().find(|d| states.get(d).map(|s| s == "blocked").unwrap_or(false)) {
            return Ok((None, format!("dependency #{d} is blocked; requeue it before depending on it")));
        }
        graph.insert(nxt, deps.clone());
        // DFS for cycles exactly like the Python (iterative to keep recursion off the stack).
        let mut color: std::collections::HashMap<i64, u8> = std::collections::HashMap::new();
        for d in &deps {
            if color.get(d).copied().unwrap_or(0) != 2 {
                if let Some(err) = bad_chain(&graph, *d, &mut color) {
                    return Ok((None, format!("cannot add this dependency: {err}")));
                }
            }
        }
        self.conn.execute(
            "INSERT INTO tasks(title, spec, accept, touches, deps, priority,
                    state, created, updated) VALUES (?,?,?,?,?,?,'open',?,?)",
            params![
                truncate_chars(title, 200),
                spec,
                accept,
                serde_json::to_string(&tt).unwrap(),
                serde_json::to_string(&deps).unwrap(),
                priority,
                ts,
                ts
            ],
        )?;
        let tid = self.conn.last_insert_rowid();
        Ok((Some(tid), String::new()))
    }

    /// Record a scope verdict on one task. `blocked=true` parks it as blocked (never claimable)
    /// with the gate reason as last_error; `blocked=false` clears the gate and reopens it.
    pub fn set_task_scope(
        &self,
        tid: i64,
        verdict: &str,
        reason: &str,
        rationale: Option<&str>,
        blocked: bool,
        ts: f64,
    ) -> rusqlite::Result<()> {
        let rat = rationale.unwrap_or("");
        if blocked {
            self.conn.execute(
                "UPDATE tasks SET scope_verdict=?, scope_reason=?, scope_rationale=CASE WHEN ?<>'' THEN ? ELSE scope_rationale END,
                        state=CASE WHEN state IN ('merged','submitted') THEN state ELSE 'blocked' END,
                        last_error=?, updated=? WHERE id=?",
                params![verdict, reason, rat, rat, reason, ts, tid],
            )?;
        } else {
            self.conn.execute(
                "UPDATE tasks SET scope_verdict=?, scope_reason=?, scope_rationale=CASE WHEN ?<>'' THEN ? ELSE scope_rationale END,
                        state=CASE WHEN state='blocked' THEN 'open' ELSE state END,
                        attempts=CASE WHEN state='blocked' THEN 0 ELSE attempts END,
                        last_error=CASE WHEN state='blocked' THEN NULL ELSE last_error END,
                        updated=? WHERE id=?",
                params![verdict, reason, rat, rat, ts, tid],
            )?;
        }
        Ok(())
    }

    pub fn insert_note(&self, ts: f64, author: &str, text: &str) -> rusqlite::Result<()> {
        self.conn.execute("INSERT INTO notes(ts, author, text) VALUES (?,?,?)", params![ts, author, text])?;
        Ok(())
    }

    pub fn notes_tail(&self, limit: i64, floor: i64) -> Vec<Json> {
        let rows = query_rows(
            &self.conn,
            &format!("SELECT * FROM notes WHERE id > ? ORDER BY id DESC LIMIT {limit}"),
            &[&floor],
        )
        .unwrap_or_default();
        let mut out = rows;
        out.reverse();
        out
    }

    pub fn notes_snapshot(&self, limit: i64) -> Vec<Json> {
        self.notes_tail(limit, 0)
    }

    pub fn insert_invite(&self, code: &str, note: &str, ts: f64) -> rusqlite::Result<bool> {
        match self.conn.execute("INSERT INTO invites(code, note, created) VALUES (?,?,?)", params![code, note, ts]) {
            Ok(_) => Ok(true),
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    pub fn find_invite(&self, code: &str) -> Option<Json> {
        query_rows(&self.conn, "SELECT * FROM invites WHERE code=? AND revoked=0", &[&code])
            .ok()
            .and_then(|mut v| v.drain(..).next())
    }

    pub fn bump_invite_uses(&self, code: &str) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE invites SET uses=uses+1 WHERE code=?", params![code])?;
        Ok(())
    }

    pub fn insert_brief(
        &self,
        ts: f64,
        author: &str,
        kind: &str,
        body: &str,
        file: Option<&str>,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO brief(ts, author, kind, body, file) VALUES (?,?,?,?,?)",
            params![ts, author, kind, body, file],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_brief_file(&self, bid: i64, file: &str) -> rusqlite::Result<()> {
        self.conn.execute("UPDATE brief SET file=? WHERE id=?", params![file, bid])?;
        Ok(())
    }

    pub fn brief_file(&self, bid: i64) -> Option<String> {
        self.conn
            .query_row("SELECT file FROM brief WHERE id=?", params![bid], |r| r.get::<_, Option<String>>(0))
            .unwrap_or(None)
    }

    pub fn brief_rows(&self) -> Vec<Json> {
        query_rows(&self.conn, "SELECT kind, body FROM brief ORDER BY id", &[]).unwrap_or_default()
    }

    pub fn brief_snapshot(&self) -> Vec<Json> {
        let rows = query_rows(&self.conn, "SELECT id, ts, author, kind, body, file FROM brief ORDER BY id", &[])
            .unwrap_or_default();
        rows.into_iter()
            .map(|mut b| {
                let has = b["file"].as_str().map(|s| !s.is_empty()).unwrap_or(false);
                if let Some(o) = b.as_object_mut() {
                    o.remove("file");
                    o.insert("has_image".into(), json!(has));
                }
                b
            })
            .collect()
    }

    pub fn insert_idea(&self, ts: f64, author: &str, text: &str) -> rusqlite::Result<i64> {
        self.conn.execute("INSERT INTO ideas(ts, author, text) VALUES (?,?,?)", params![ts, author, text])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn pending_ideas(&self) -> Vec<Json> {
        query_rows(&self.conn, "SELECT id, author, text FROM ideas WHERE state='pending' ORDER BY id", &[])
            .unwrap_or_default()
    }

    pub fn idea_row(&self, id: i64) -> Option<Json> {
        query_rows(&self.conn, "SELECT * FROM ideas WHERE id=?", &[&id]).ok().and_then(|mut v| v.drain(..).next())
    }

    pub fn ideas_snapshot(&self) -> Vec<Json> {
        query_rows(
            &self.conn,
            "SELECT id, ts, author, text, state, verdict, reason, task_id FROM ideas ORDER BY id",
            &[],
        )
        .unwrap_or_default()
    }

    pub fn update_idea_verdict(
        &self,
        iid: i64,
        state: &str,
        verdict: &str,
        reason: &str,
        task_id: Option<i64>,
        handled: f64,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE ideas SET state=?, verdict=?, reason=?, task_id=?, handled=? WHERE id=?",
            params![state, verdict, reason, task_id, handled, iid],
        )?;
        Ok(())
    }

    pub fn task_state_counts(&self) -> std::collections::HashMap<String, i64> {
        let mut out = std::collections::HashMap::new();
        if let Ok(rows) = query_rows(&self.conn, "SELECT state, COUNT(*) AS c FROM tasks GROUP BY state", &[]) {
            for r in rows {
                out.insert(r["state"].as_str().unwrap_or("").to_string(), r["c"].as_i64().unwrap_or(0));
            }
        }
        out
    }

    pub fn merged_recent(&self, limit: i64) -> Vec<Json> {
        query_rows(
            &self.conn,
            &format!(
                "SELECT id, title, note, touches FROM tasks WHERE state='merged' ORDER BY updated DESC LIMIT {limit}"
            ),
            &[],
        )
        .unwrap_or_default()
    }

    pub fn board_lines(&self) -> Vec<String> {
        self.tasks_list()
            .iter()
            .map(|r| {
                let mut line = format!(
                    "#{} [{}] {} touches={}",
                    r["id"],
                    r["state"].as_str().unwrap_or(""),
                    r["title"].as_str().unwrap_or(""),
                    r["touches"].as_str().unwrap_or("")
                );
                if r["state"].as_str() != Some("merged") {
                    if let Some(e) = r["last_error"].as_str() {
                        if !e.is_empty() {
                            line.push_str(&format!(" err={}", truncate_chars(e, 140)));
                        }
                    }
                }
                line
            })
            .collect()
    }

    pub fn task_ids_and_titles(&self) -> Vec<(i64, String)> {
        self.tasks_list()
            .iter()
            .map(|r| (r["id"].as_i64().unwrap_or(0), r["title"].as_str().unwrap_or("").to_string()))
            .collect()
    }

    pub fn existing_titles(&self) -> std::collections::HashSet<String> {
        self.tasks_list().iter().filter_map(|r| r["title"].as_str().map(|s| s.to_string())).collect()
    }
}

fn bad_chain(
    graph: &std::collections::HashMap<i64, Vec<i64>>,
    start: i64,
    color: &mut std::collections::HashMap<i64, u8>,
) -> Option<String> {
    // Iterative DFS with explicit stack to find a back edge (loop) starting at `start`.
    let mut stack: Vec<(i64, usize)> = vec![(start, 0)];
    color.insert(start, 1);
    while let Some(&mut (x, ref mut idx)) = stack.last_mut() {
        let deps = graph.get(&x).cloned().unwrap_or_default();
        if *idx < deps.len() {
            let y = deps[*idx];
            *idx += 1;
            if !graph.contains_key(&y) {
                return Some(format!("unknown dependency id #{y}"));
            }
            match color.get(&y).copied().unwrap_or(0) {
                1 => return Some(format!("dependency loop through #{y}")),
                0 => {
                    color.insert(y, 1);
                    stack.push((y, 0));
                }
                _ => {}
            }
        } else {
            color.insert(x, 2);
            stack.pop();
        }
    }
    None
}

pub fn merge_events(mut a: Vec<Json>, b: Vec<Json>) -> Vec<Json> {
    a.extend(b);
    a
}

pub fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n {
        s.to_string()
    } else {
        s.chars().skip(total - n).collect()
    }
}
