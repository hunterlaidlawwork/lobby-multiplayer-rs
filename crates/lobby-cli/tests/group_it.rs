//! Integration tests for `lobby group ask`: profile discovery from a throwaway `~/.hermes`,
//! relevance selection, parallel calls, `ASK <profile>` routing with a hop cap, chair synthesis
//! and receipts, all driven through the real binary with a fake `hermes` shell script.
//!
//! The fake is a POSIX shell script, so these integration tests only run on unix.
#![cfg(unix)]

use serde_json::Value as Json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("lobby-group-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_lobby")
}

fn write(path: &Path, content: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn setup_profiles(home: &Path) {
    let h = home.join(".hermes");
    write(
        &h.join("profiles/alpha/SOUL.md"),
        "## Role — Alpha Rust Builder (alpha)\n\nYou are the Alpha Rust Builder agent. Build Rust CLI tools.\n\n### What this agent is for\n- Build Rust CLI tools.\n",
    );
    write(
        &h.join("profiles/alpha/skills/dev/rust-cli/SKILL.md"),
        "---\nname: rust-cli\ndescription: \"Rust command line tooling\"\n---\n# body\n",
    );
    write(
        &h.join("profiles/beta/SOUL.md"),
        "## Role — Beta Go Builder (beta)\n\nYou are the Beta Go Builder agent. Build Go services.\n\n### What this agent is for\n- Build Go services.\n",
    );
    write(
        &h.join("profiles/beta/skills/go-service/SKILL.md"),
        "---\nname: go-service\ndescription: \"Go services and servers\"\n---\n# body\n",
    );
    write(
        &h.join("profiles/gamma/SOUL.md"),
        "## Role — Gamma Writer (gamma)\n\nYou are the Gamma Writer agent. Write docs and stories.\n\n### What this agent is for\n- Write documentation.\n",
    );
    write(
        &h.join("profiles/gamma/skills/humanizer/SKILL.md"),
        "---\nname: humanizer\ndescription: \"Strip AI-isms from prose\"\n---\n# body\n",
    );
    write(
        &h.join("profiles/delta/SOUL.md"),
        "## Role — Delta Gardener (delta)\n\nYou are the Delta Gardener agent. Grow plants.\n\n### What this agent is for\n- Care for gardens.\n",
    );
    // The default profile lives at the Hermes home root when there is no profiles/default dir.
    write(&h.join("SOUL.md"), "# Default soul\n");
}

const FAKE_HERMES: &str = r#"#!/bin/sh
profile=default
prompt=""
while [ $# -gt 0 ]; do
  case "$1" in
    -p) profile="$2"; shift 2 ;;
    chat) shift ;;
    -q) prompt="$2"; shift 2 ;;
    -Q) shift ;;
    *) shift ;;
  esac
done
mkdir -p "$FAKE_LOG_DIR"
printf '%s\n' "$profile" >> "$FAKE_LOG_DIR/calls.log"
{
  printf '===== PROFILE %s =====\n' "$profile"
  printf '%s\n' "$prompt"
} >> "$FAKE_LOG_DIR/prompts.log"
if [ "$profile" != "default" ]; then
  printf 'START %s %s\n' "$profile" "$(date +%s%N)" >> "$FAKE_LOG_DIR/timing.log"
  sleep 0.25
  printf 'END %s %s\n' "$profile" "$(date +%s%N)" >> "$FAKE_LOG_DIR/timing.log"
fi
scenario="${FAKE_SCENARIO:-basic}"
case "$scenario" in
  basic)
    case "$profile" in
      alpha) printf 'Alpha answer: Rust ships one static binary.\nASK beta: How does Go compare?\n' ;;
      beta)
        case "$prompt" in
          *"PEER QUESTION from"*) printf 'Beta peer: Go has goroutines and a GC.\n' ;;
          *) printf 'Beta initial: Go has a garbage collector.\n' ;;
        esac ;;
      gamma) printf 'Gamma initial: docs matter.\n' ;;
      default) printf 'Chair synthesis: Rust for CLIs, Go for services.\n' ;;
    esac ;;
  chain)
    case "$profile" in
      alpha) printf 'Alpha initial.\nASK beta: q1\n' ;;
      beta)
        case "$prompt" in
          *"PEER QUESTION from"*) printf 'Beta peer.\nASK gamma: q2\n' ;;
          *) printf 'Beta initial.\n' ;;
        esac ;;
      gamma)
        case "$prompt" in
          *"PEER QUESTION from"*) printf 'Gamma peer.\nASK delta: q3\n' ;;
          *) printf 'Gamma initial.\n' ;;
        esac ;;
      delta) printf 'Delta peer.\n' ;;
      default) printf 'Chair synthesis.\n' ;;
    esac ;;
  unknown)
    case "$profile" in
      alpha) printf 'Alpha initial.\nASK ghost: what is the secret?\n' ;;
      beta) printf 'Beta initial.\n' ;;
      default) printf 'Chair synthesis.\n' ;;
    esac ;;
  loop)
    case "$profile" in
      alpha) printf 'Alpha initial.\nASK beta: q1\n' ;;
      beta)
        case "$prompt" in
          *"PEER QUESTION from"*) printf 'Beta peer.\nASK alpha: q2\n' ;;
          *) printf 'Beta initial.\n' ;;
        esac ;;
      default) printf 'Chair synthesis.\n' ;;
    esac ;;
  loopdone)
    case "$profile" in
      alpha)
        case "$prompt" in
          *"ROUND 2/"*) printf 'Alpha round2: closes the gap with measured numbers.\nASK beta: confirm round2 detail?\n' ;;
          *) printf 'Alpha round1: Rust CLI loop analysis. xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx ALPHA-FULL-SENTINEL-AT-END\n' ;;
        esac ;;
      beta)
        case "$prompt" in
          *"PEER QUESTION from"*) printf 'Beta peer: confirmed round2 detail.\n' ;;
          *) printf 'Beta round1: Go services comparison.\n' ;;
        esac ;;
      default)
        case "$prompt" in
          *"ROUND 2/"*) printf 'Final synthesis: Rust for CLIs, Go for services, measured.\n\nVERDICT: DONE\nGAPS: none\nNEXT: none\n' ;;
          *"VERDICT:"*) printf 'Round 1 synthesis: partial answer.\n\nVERDICT: CONTINUE\nGAPS:\n- missing measured details\nNEXT:\n- alpha: measure round 2 details\n' ;;
          *) printf 'Chair synthesis.\n' ;;
        esac ;;
    esac ;;
  loopforever)
    case "$profile" in
      alpha) printf 'Alpha follow-up answer with enough detail to keep going.\n' ;;
      beta) printf 'Beta initial.\n' ;;
      default) printf 'Draft synthesis.\n\nVERDICT: CONTINUE\nGAPS:\n- still missing proof\nNEXT:\n- alpha: prove it again\n' ;;
    esac ;;
  slow)
    sleep 2
    printf 'Slow answer.\n' ;;
esac
"#;

fn write_fake_hermes(root: &Path) -> PathBuf {
    let p = root.join("fake-hermes.sh");
    write(&p, FAKE_HERMES);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

fn run_cli(home: &Path, log_dir: &Path, scenario: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env("HOME", home)
        .env("FAKE_LOG_DIR", log_dir)
        .env("FAKE_SCENARIO", scenario)
        .env_remove("LOBBY_PROFILE");
    cmd.output().expect("lobby group cli")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn receipts(home: &Path) -> Vec<PathBuf> {
    let dir = home.join(".local/share/lobby/group-receipts");
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

fn read_receipt(home: &Path) -> Json {
    let files = receipts(home);
    assert_eq!(files.len(), 1, "expected one receipt, got {files:?}");
    serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap()
}

fn calls(log_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(log_dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse `START <profile> <ns>` / `END <profile> <ns>` lines into per-profile intervals.
fn timing(log_dir: &Path) -> Vec<(String, u64, u64)> {
    let text = std::fs::read_to_string(log_dir.join("timing.log")).unwrap_or_default();
    let mut starts: Vec<(String, u64)> = Vec::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 3 {
            continue;
        }
        let ns: u64 = parts[2].parse().unwrap_or(0);
        if parts[0] == "START" {
            starts.push((parts[1].to_string(), ns));
        } else if parts[0] == "END" {
            if let Some(idx) = starts.iter().position(|(p, _)| p == parts[1]) {
                let (p, s) = starts.remove(idx);
                out.push((p, s, ns));
            }
        }
    }
    out
}

#[test]
fn group_ask_selects_parallel_profiles_routes_ask_and_writes_receipt() {
    let t = TempDir::new("basic");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);

    let out = run_cli(
        &home,
        &log_dir,
        "basic",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--users",
            "1",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "exit {:?}\nstdout:\n{so}\nstderr:\n{}", out.status.code(), stderr(&out));
    assert!(so.contains("group plan: users=1 global_effort=medium"), "{so}");
    assert!(so.contains("alpha") && so.contains("beta"), "{so}");
    assert!(so.contains("group: users=1 selected=2/2 global_effort=medium chair=default"), "{so}");
    assert!(so.contains("CHAIR default"), "{so}");
    assert!(so.contains("Chair synthesis: Rust for CLIs, Go for services."), "{so}");
    assert!(so.contains("ASK -> beta"), "{so}");
    assert!(so.contains("Beta peer: Go has goroutines"), "{so}");
    assert!(so.contains("receipt: "), "{so}");

    // Only the two relevant profiles and the chair ran; unrelated profiles stayed home.
    let called = calls(&log_dir);
    assert!(called.contains(&"alpha".to_string()), "{called:?}");
    assert!(called.contains(&"beta".to_string()), "{called:?}");
    assert!(called.contains(&"default".to_string()), "{called:?}");
    assert!(!called.contains(&"gamma".to_string()), "{called:?}");
    assert!(!called.contains(&"delta".to_string()), "{called:?}");
    assert_eq!(called.iter().filter(|c| *c == "default").count(), 1);

    // Prompt header shape: effort, roster line and the ASK convention.
    let prompts = std::fs::read_to_string(log_dir.join("prompts.log")).unwrap();
    assert!(prompts.contains("GROUP EFFORT: medium."), "{prompts}");
    assert!(prompts.contains("Other profiles:"), "{prompts}");
    assert!(prompts.contains("end with one line: ASK <profile>: <question>"), "{prompts}");
    assert!(prompts.contains("gamma: Write docs and stories."), "{prompts}");
    assert!(prompts.contains("GROUP EFFORT: high. Peer question from alpha."), "{prompts}");
    assert!(prompts.contains("PEER QUESTION from alpha"), "{prompts}");

    // Parallel: the initial alpha and beta calls overlap in time.
    let times = timing(&log_dir);
    let a = times.iter().find(|(p, _, _)| p == "alpha").expect("alpha timing");
    let b = times.iter().find(|(p, _, _)| p == "beta").expect("beta timing");
    assert!(a.2 > a.1 + 150_000_000, "alpha should have slept: {a:?}");
    assert!(b.2 > b.1 + 150_000_000, "beta should have slept: {b:?}");
    assert!(a.1 < b.2 && b.1 < a.2, "profile calls did not overlap: alpha={a:?} beta={b:?}");

    let r = read_receipt(&home);
    assert_eq!(r["question"], "Compare Rust and Go for CLIs");
    assert_eq!(r["users"], 1);
    assert_eq!(r["effort_plan"]["global_effort"], "medium");
    assert_eq!(r["effort_plan"]["k"], 2);
    let sel = r["selected"].as_array().unwrap();
    assert_eq!(sel.len(), 2);
    let names: Vec<&str> = sel.iter().filter_map(|s| s["profile"].as_str()).collect();
    assert!(names.contains(&"alpha") && names.contains(&"beta"), "{names:?}");
    for s in sel {
        for key in ["profile", "score", "effort", "ok", "ms", "answer_excerpt"] {
            assert!(s.get(key).is_some(), "missing {key} in {s}");
        }
        assert_eq!(s["ok"], true);
        assert!(s["answer_excerpt"].as_str().unwrap().chars().count() <= 403);
    }
    let asks = r["peer_asks"].as_array().unwrap();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0]["from"], "alpha");
    assert_eq!(asks[0]["to"], "beta");
    assert_eq!(asks[0]["ok"], true);
    assert!(asks[0]["excerpt"].as_str().unwrap().contains("goroutines"));
    assert_eq!(r["chair"]["profile"], "default");
    assert_eq!(r["chair"]["ok"], true);
    assert_eq!(r["errors"], serde_json::json!([]));
    let text = std::fs::read_to_string(&receipts(&home)[0]).unwrap();
    assert!(!text.contains("api_key") && !text.contains("API_KEY"), "receipt must not carry keys");
}

#[test]
fn peer_asks_cap_at_two_hops_and_two_asks_per_answer() {
    let t = TempDir::new("chain");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);

    let out = run_cli(
        &home,
        &log_dir,
        "chain",
        &[
            "group",
            "ask",
            "--question",
            "Explain the pipeline",
            "--profiles",
            "alpha,beta,gamma",
            "--no-chair",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "exit {:?}\nstdout:\n{so}\nstderr:\n{}", out.status.code(), stderr(&out));
    assert!(so.contains("NO-CHAIR (merged, no consensus claimed)"), "{so}");
    let called = calls(&log_dir);
    assert!(!called.contains(&"default".to_string()), "no chair with --no-chair: {called:?}");
    assert!(!called.contains(&"delta".to_string()), "third hop must not run: {called:?}");

    let r = read_receipt(&home);
    let asks = r["peer_asks"].as_array().unwrap();
    assert_eq!(asks.len(), 2, "expected exactly two peer asks: {asks:?}");
    assert_eq!(asks[0]["from"], "alpha");
    assert_eq!(asks[0]["to"], "beta");
    assert_eq!(asks[0]["hop"], 1);
    assert_eq!(asks[0]["ok"], true);
    assert_eq!(asks[1]["from"], "beta");
    assert_eq!(asks[1]["to"], "gamma");
    assert_eq!(asks[1]["hop"], 2);
    assert_eq!(asks[1]["ok"], true);
    assert_eq!(r["chair"]["profile"], "");
    assert_eq!(r["chair"]["ok"], false);
}

#[test]
fn unknown_and_repeated_peer_targets_are_recorded_errors_not_crashes() {
    let t = TempDir::new("badtarget");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);

    let out = run_cli(
        &home,
        &log_dir,
        "unknown",
        &[
            "group",
            "ask",
            "--question",
            "Q",
            "--profiles",
            "alpha,beta",
            "--no-chair",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
        ],
    );
    assert!(out.status.success(), "unknown target must not fail the run: {}", stderr(&out));
    let r = read_receipt(&home);
    let asks = r["peer_asks"].as_array().unwrap();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0]["to"], "ghost");
    assert_eq!(asks[0]["ok"], false);
    assert_eq!(asks[0]["error"], "unknown profile");
    let errs = r["errors"].as_array().unwrap();
    assert!(
        errs.iter().any(|e| e.as_str().unwrap_or("").contains("peer ask alpha -> ghost: unknown profile")),
        "{errs:?}"
    );

    // Second run: beta replies with ASK alpha, which already answered in this chain.
    let t2 = TempDir::new("loop");
    let home2 = t2.path.join("home");
    let log_dir2 = t2.path.join("log");
    setup_profiles(&home2);
    let fake2 = write_fake_hermes(&t2.path);
    let out = run_cli(
        &home2,
        &log_dir2,
        "loop",
        &[
            "group",
            "ask",
            "--question",
            "Q",
            "--profiles",
            "alpha,beta",
            "--no-chair",
            "--hermes",
            fake2.to_str().unwrap(),
            "--timeout",
            "15",
        ],
    );
    assert!(out.status.success(), "repeated target must not fail the run: {}", stderr(&out));
    let r = read_receipt(&home2);
    let asks = r["peer_asks"].as_array().unwrap();
    assert_eq!(asks.len(), 2, "{asks:?}");
    assert_eq!(asks[0]["ok"], true);
    assert_eq!(asks[1]["to"], "alpha");
    assert_eq!(asks[1]["ok"], false);
    assert_eq!(asks[1]["error"], "already asked");
    let errs = r["errors"].as_array().unwrap();
    assert!(errs.iter().any(|e| e.as_str().unwrap_or("").contains("already asked")), "{errs:?}");
}

#[test]
fn dry_run_makes_no_calls_and_no_chair_skips_default() {
    let t = TempDir::new("dry");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);

    let out = run_cli(
        &home,
        &log_dir,
        "basic",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--users",
            "2",
            "--json",
            "--dry-run",
            "--hermes",
            fake.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "dry run failed: {}", stderr(&out));
    let j: Json = serde_json::from_str(&stdout(&out)).expect("dry-run JSON");
    assert_eq!(j["dry_run"], true);
    assert_eq!(j["users"], 2);
    assert_eq!(j["effort_plan"]["global_effort"], "high");
    assert_eq!(j["chair"], Json::Null);
    assert_eq!(j["receipt"], Json::Null);
    assert_eq!(j["peer_asks"], serde_json::json!([]));
    let sel = j["selected"].as_array().unwrap();
    assert_eq!(sel.len(), 2, "irrelevant profiles are skipped: {sel:?}");
    let names: Vec<&str> = sel.iter().filter_map(|s| s["profile"].as_str()).collect();
    assert!(names.contains(&"alpha") && names.contains(&"beta"), "{names:?}");
    assert_eq!(sel[0]["profile"], "alpha");
    assert_eq!(sel[0]["effort"], "high");
    assert_eq!(sel[1]["effort"], "medium");
    assert!(!log_dir.join("calls.log").exists(), "dry run must not invoke hermes");
    assert!(receipts(&home).is_empty(), "dry run must not write a receipt");

    // No-chair live run: only the named responder is called, output is labelled NO-CHAIR.
    let t2 = TempDir::new("nochair");
    let home2 = t2.path.join("home");
    let log_dir2 = t2.path.join("log");
    setup_profiles(&home2);
    let fake2 = write_fake_hermes(&t2.path);
    let out = run_cli(
        &home2,
        &log_dir2,
        "basic",
        &[
            "group",
            "ask",
            "--question",
            "Q",
            "--profiles",
            "alpha",
            "--no-chair",
            "--hermes",
            fake2.to_str().unwrap(),
            "--timeout",
            "15",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "no-chair failed: {}\n{so}", stderr(&out));
    assert!(so.contains("NO-CHAIR (merged, no consensus claimed)"), "{so}");
    let called = calls(&log_dir2);
    assert_eq!(called, vec!["alpha".to_string(), "beta".to_string()], "alpha + its one peer ask");
    let r = read_receipt(&home2);
    assert_eq!(r["chair"]["profile"], "");
    assert_eq!(r["chair"]["ok"], false);
}

#[test]
fn until_done_loops_with_verdict_gaps_next_digest_and_round_two_peer_ask() {
    let t = TempDir::new("until-done");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);

    let out = run_cli(
        &home,
        &log_dir,
        "loopdone",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--until-done",
            "--done",
            "Answer must include measured round 2 details",
            "--max-rounds",
            "4",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "exit {:?}\nstdout:\n{so}\nstderr:\n{}", out.status.code(), stderr(&out));
    let j: Json = serde_json::from_str(&so).expect("json output");
    assert_eq!(j["until_done"], true);
    assert_eq!(j["stopped_reason"], "done");
    assert!(j["final_answer"].as_str().unwrap().contains("Final synthesis: Rust for CLIs"), "{so}");
    let rounds = j["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 2, "round1 CONTINUE then round2 DONE: {so}");
    assert_eq!(rounds[0]["round"], 1);
    let r1_sel = rounds[0]["selected"].as_array().unwrap();
    assert_eq!(r1_sel.len(), 2, "{r1_sel:?}");
    assert_eq!(rounds[0]["chair"]["verdict"], "continue");
    assert_eq!(rounds[0]["chair"]["gaps"][0], "missing measured details");
    assert_eq!(rounds[0]["chair"]["next"][0]["profile"], "alpha");
    assert_eq!(rounds[0]["chair"]["stopped_reason"], Json::Null);
    assert_eq!(rounds[1]["round"], 2);
    let r2_sel = rounds[1]["selected"].as_array().unwrap();
    assert_eq!(r2_sel.len(), 1, "only the NEXT profile runs in round 2: {r2_sel:?}");
    assert_eq!(r2_sel[0]["profile"], "alpha");
    assert_eq!(r2_sel[0]["effort"], "high", "effort escalates in round 2");
    assert_eq!(r2_sel[0]["ok"], true);
    assert!(r2_sel[0]["est_tokens_in"].as_u64().unwrap() > 0);
    assert!(r2_sel[0]["est_tokens_out"].as_u64().unwrap() > 0);
    assert_eq!(rounds[1]["peer_asks"].as_array().unwrap().len(), 1, "peer ASK runs in round 2 too");
    assert_eq!(rounds[1]["peer_asks"][0]["to"], "beta");
    assert_eq!(rounds[1]["peer_asks"][0]["ok"], true);
    assert_eq!(rounds[1]["chair"]["verdict"], "done");
    assert_eq!(rounds[1]["chair"]["stopped_reason"], "done");
    let t_total = j["totals"]["est_tokens"].as_u64().unwrap();
    let r1_t = rounds[0]["totals"]["est_tokens"].as_u64().unwrap();
    let r2_t = rounds[1]["totals"]["est_tokens"].as_u64().unwrap();
    assert_eq!(t_total, r1_t + r2_t);
    assert!(j["savings"]["short_circuited"].as_bool().unwrap());
    assert!(j["savings"]["profiles_skipped"].as_u64().unwrap() >= 1);
    assert_eq!(j["metrics"]["rounds"], 2);

    // Round 2 prompt carries the compact brief + gaps + task, not the full round 1 transcript.
    let prompts = std::fs::read_to_string(log_dir.join("prompts.log")).unwrap();
    assert!(prompts.contains("ROUND 2/4"), "{prompts}");
    assert!(prompts.contains("GAPS TO CLOSE:\n- missing measured details"), "{prompts}");
    assert!(prompts.contains("YOUR TASK: measure round 2 details"), "{prompts}");
    assert!(prompts.contains("SHARED BRIEF:"), "{prompts}");
    assert!(prompts.contains("R1 alpha"), "digest should carry a one-line finding: {prompts}");
    let round2_prompts: Vec<&str> =
        prompts.split("===== PROFILE ").filter(|chunk| chunk.contains("ROUND 2/")).collect();
    assert_eq!(round2_prompts.len(), 2, "round 2 alpha and chair prompts");
    assert!(
        round2_prompts.iter().all(|chunk| !chunk.contains("ALPHA-FULL-SENTINEL-AT-END")),
        "full round 1 answer must not be resent in round 2: {prompts}"
    );
    assert!(prompts.contains("VERDICT: DONE|CONTINUE"), "chair prompt asks for strict verdict: {prompts}");
    let r = read_receipt(&home);
    assert_eq!(r["stopped_reason"], "done");
    assert_eq!(r["rounds"].as_array().unwrap().len(), 2);
}

#[test]
fn until_done_stops_on_max_rounds_and_budget_caps() {
    let t = TempDir::new("maxrounds");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);
    let out = run_cli(
        &home,
        &log_dir,
        "loopforever",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--until-done",
            "--max-rounds",
            "2",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "{so}\n{}", stderr(&out));
    let j: Json = serde_json::from_str(&so).unwrap();
    assert_eq!(j["stopped_reason"], "max_rounds");
    let rounds = j["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 2, "{so}");
    assert_eq!(rounds[1]["chair"]["verdict"], "continue");
    assert_eq!(rounds[1]["chair"]["stopped_reason"], "max_rounds");
    assert_eq!(j["savings"]["profiles_skipped"], 1);

    // Tiny budget stops after round 1 with stopped_reason=budget.
    let t2 = TempDir::new("budget");
    let home2 = t2.path.join("home");
    let log_dir2 = t2.path.join("log");
    setup_profiles(&home2);
    let fake2 = write_fake_hermes(&t2.path);
    let out = run_cli(
        &home2,
        &log_dir2,
        "loopforever",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--until-done",
            "--max-rounds",
            "3",
            "--budget-tokens",
            "100",
            "--hermes",
            fake2.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "{so}\n{}", stderr(&out));
    let j: Json = serde_json::from_str(&so).unwrap();
    assert_eq!(j["stopped_reason"], "budget", "{so}");
    assert_eq!(j["rounds"].as_array().unwrap().len(), 1);
    assert!(j["totals"]["est_tokens"].as_u64().unwrap() >= 100);
    assert_eq!(j["metrics"]["budget_tokens"], 100);
}

#[test]
fn fast_mode_and_overall_time_cap_are_enforced() {
    let t = TempDir::new("fast");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);
    let out = run_cli(
        &home,
        &log_dir,
        "basic",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--users",
            "4",
            "--fast",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    let so = stdout(&out);
    assert!(out.status.success(), "{so}\n{}", stderr(&out));
    let j: Json = serde_json::from_str(&so).unwrap();
    assert_eq!(j["effort_plan"]["fast"], true);
    assert_eq!(j["effort_plan"]["global_effort"], "medium");
    assert!(j["effort_plan"]["k"].as_u64().unwrap() <= 3);
    let rounds = j["rounds"].as_array().unwrap();
    assert_eq!(rounds.len(), 1, "fast without --until-done runs one round");
    assert_eq!(j["stopped_reason"], "done");

    let t2 = TempDir::new("timeout");
    let home2 = t2.path.join("home");
    let log_dir2 = t2.path.join("log");
    setup_profiles(&home2);
    let fake2 = write_fake_hermes(&t2.path);
    let out = run_cli(
        &home2,
        &log_dir2,
        "slow",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--until-done",
            "--profiles",
            "alpha",
            "--max-seconds",
            "1",
            "--timeout",
            "5",
            "--hermes",
            fake2.to_str().unwrap(),
            "--json",
        ],
    );
    let so = stdout(&out);
    assert!(!out.status.success(), "no profile answered before the cap");
    let j: Json = serde_json::from_str(&so).unwrap_or_else(|_| panic!("json: {so}"));
    assert_eq!(j["stopped_reason"], "timeout", "{so}");
    assert_eq!(j["rounds"].as_array().unwrap().len(), 1);
}

#[test]
fn benchmark_fake_hermes_single_round_vs_until_done() {
    let t = TempDir::new("bench-single");
    let home = t.path.join("home");
    let log_dir = t.path.join("log");
    setup_profiles(&home);
    let fake = write_fake_hermes(&t.path);
    let out_single = run_cli(
        &home,
        &log_dir,
        "basic",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--users",
            "1",
            "--hermes",
            fake.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    assert!(out_single.status.success(), "{}", stderr(&out_single));
    let single: Json = serde_json::from_str(&stdout(&out_single)).unwrap();

    let t2 = TempDir::new("bench-loop");
    let home2 = t2.path.join("home");
    let log_dir2 = t2.path.join("log");
    setup_profiles(&home2);
    let fake2 = write_fake_hermes(&t2.path);
    let out_loop = run_cli(
        &home2,
        &log_dir2,
        "loopdone",
        &[
            "group",
            "ask",
            "--question",
            "Compare Rust and Go for CLIs",
            "--users",
            "1",
            "--done",
            "Answer must include measured round 2 details",
            "--max-rounds",
            "4",
            "--hermes",
            fake2.to_str().unwrap(),
            "--timeout",
            "15",
            "--json",
        ],
    );
    assert!(out_loop.status.success(), "{}", stderr(&out_loop));
    let looped: Json = serde_json::from_str(&stdout(&out_loop)).unwrap();

    let s_rounds = single["metrics"]["rounds"].as_u64().unwrap();
    let s_ms = single["metrics"]["ms"].as_u64().unwrap();
    let s_tokens = single["metrics"]["est_tokens"].as_u64().unwrap();
    let l_rounds = looped["metrics"]["rounds"].as_u64().unwrap();
    let l_ms = looped["metrics"]["ms"].as_u64().unwrap();
    let l_tokens = looped["metrics"]["est_tokens"].as_u64().unwrap();
    assert_eq!(s_rounds, 1);
    assert_eq!(l_rounds, 2);
    assert_eq!(single["stopped_reason"], "done");
    assert_eq!(looped["stopped_reason"], "done");
    assert!(s_ms > 0 && l_ms > 0, "wall ms must be measured: single={s_ms} loop={l_ms}");
    assert!(l_tokens > s_tokens, "until-done does more work only on gaps: single={s_tokens} loop={l_tokens}");
    eprintln!(
        "BENCH single_round: rounds={s_rounds} ms={s_ms} est_tokens={s_tokens}; until_done: rounds={l_rounds} ms={l_ms} est_tokens={l_tokens}"
    );
}
