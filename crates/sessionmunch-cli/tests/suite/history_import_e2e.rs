//! End-to-end P1 exit condition: "when did we run X on <machine>?" answered
//! from preserved evidence. A real `serve` hub, a real `import sessions` run
//! against a native Claude Code transcript store, and `search-events` over
//! the result — no LLM, no summary in between.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const NATIVE_ID: &str = "4f6e1a52-0000-4000-8000-0000000000e2";
const PROBE: &str = "zebraquokka7731";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_sessionmunch")
}

/// A child process with no inherited sessionmunch environment.
fn child(data_dir: &Path, home: &Path, server_url: &str) -> Command {
    let mut cmd = Command::new(bin());
    for (key, _) in std::env::vars() {
        if key.starts_with("SESSIONMUNCH_") || key.starts_with("AI_MEMORY_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("SESSIONMUNCH_DATA_DIR", data_dir)
        .env("SESSIONMUNCH_SERVER_URL", server_url)
        .env("SESSIONMUNCH_IGNORE_MARKER", "1");
    cmd
}

struct Hub(Child);

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start a hub on a port the kernel picks and read that port from its log.
/// Reserving a port first and handing it to the child lets two parallel tests
/// receive the same one, and then both talk to whichever hub bound it.
fn start_hub(data_dir: &Path, home: &Path) -> (Hub, String) {
    let log = data_dir.with_extension("log");
    let hub = child(data_dir, home, "http://127.0.0.1:1")
        .args(["serve", "--transport", "http", "--bind", "127.0.0.1:0"])
        .env("RUST_LOG", "info")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("create hub log"))
        .spawn()
        .expect("spawn serve");
    let hub = Hub(hub);
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let text = std::fs::read(&log).unwrap_or_default();
        if let Some(port) = listening_port(&String::from_utf8_lossy(&text)) {
            return (hub, format!("http://127.0.0.1:{port}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("hub never started listening; see {}", log.display());
}

/// The port in the hub's complete "server ready" log line, if it is there yet.
fn listening_port(log: &str) -> Option<u16> {
    let line = log
        .split_inclusive('\n')
        .find(|line| line.contains("MCP HTTP server ready") && line.ends_with('\n'))?;
    let port = line.split("127.0.0.1:").nth(1)?;
    let end = port.find(|c: char| !c.is_ascii_digit())?;
    port[..end].parse().ok()
}

fn write_claude_transcript(home: &Path) {
    let dir = home.join(".claude/projects/-work-probe-repo");
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
        serde_json::json!({
            "type": "user", "sessionId": NATIVE_ID, "cwd": "/work/probe-repo",
            "uuid": "u1", "timestamp": "2026-10-19T00:00:00Z",
            "message": { "role": "user", "content": format!("please run the {PROBE} check") }
        }),
        serde_json::json!({
            "type": "assistant", "sessionId": NATIVE_ID, "cwd": "/work/probe-repo",
            "uuid": "a1", "timestamp": "2026-10-19T00:00:01Z",
            "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": "toolu_1", "name": "Bash",
                  "input": { "command": format!("cargo nextest run {PROBE}") } }
            ]}
        }),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(dir.join(format!("{NATIVE_ID}.jsonl")), body).unwrap();
}

fn run_json(cmd: &mut Command) -> serde_json::Value {
    let output = cmd.output().expect("run sessionmunch");
    assert!(
        output.status.success(),
        "command failed: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "non-JSON stdout ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn imported_transcript_answers_when_did_we_run_x() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_claude_transcript(&home);
    let (_hub, url) = start_hub(&hub_data, &home);

    let dry = run_json(
        child(&node_data, &home, &url)
            .args([
                "import",
                "sessions",
                "--since",
                "all",
                "--harness",
                "claude",
            ])
            .args(["--dry-run", "--json"]),
    );
    assert_eq!(dry["harnesses"][0]["sessions_found"], 1, "{dry}");
    assert_eq!(dry["events_delivered"], 0, "a dry run sends nothing: {dry}");

    let first = run_json(child(&node_data, &home, &url).args([
        "import",
        "sessions",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ]));
    let queued = first["harnesses"][0]["events_queued"].as_u64().unwrap();
    assert!(queued >= 2, "{first}");
    assert_eq!(first["events_delivered"].as_u64(), Some(queued), "{first}");
    assert_eq!(first["batches_pending"], 0, "{first}");
    let machine = first["machine"].as_str().unwrap().to_owned();

    // The local cursor skips the tail already delivered.
    let second = run_json(child(&node_data, &home, &url).args([
        "import",
        "sessions",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ]));
    assert_eq!(second["harnesses"][0]["events_queued"], 0, "{second}");

    // Losing the cursor re-sends everything; the hub keeps one copy.
    std::fs::remove_file(node_data.join("history-import/cursors.json")).unwrap();
    let replay = run_json(child(&node_data, &home, &url).args([
        "import",
        "sessions",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ]));
    assert_eq!(replay["events_delivered"], 0, "{replay}");
    assert_eq!(
        replay["events_already_known"].as_u64(),
        Some(queued),
        "{replay}"
    );

    let hits = run_json(child(&node_data, &home, &url).args([
        "search-events",
        PROBE,
        "--machine",
        &machine,
        "--json",
    ]));
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), queued as usize, "{hits:?}");
    for hit in hits {
        assert_eq!(hit["machine_id"], machine.as_str());
        assert_eq!(hit["harness"], "claude-code");
        assert_eq!(hit["project"], "probe-repo");
        assert_eq!(
            hit["session_id"], NATIVE_ID,
            "imports share the hook session id"
        );
        assert_eq!(hit["source"], "import");
    }
    assert!(
        hits.iter().any(|hit| hit["content"]
            .as_str()
            .unwrap()
            .contains("cargo nextest run")),
        "the command itself is searchable: {hits:?}"
    );

    let elsewhere = run_json(child(&node_data, &home, &url).args([
        "search-events",
        PROBE,
        "--machine",
        "some-other-node",
        "--json",
    ]));
    assert_eq!(elsewhere.as_array().unwrap().len(), 0);
}

#[test]
fn corrupt_codex_archive_reports_machine_harness_and_loss() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let sessions = home.join(".codex/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("corrupt.jsonl.zst"), b"bad frame").unwrap();
    let report = run_json(
        child(&tmp.path().join("data"), &home, "http://127.0.0.1:1").args([
            "import",
            "sessions",
            "--since",
            "all",
            "--harness",
            "codex",
            "--dry-run",
            "--json",
        ]),
    );
    assert!(!report["machine"].as_str().unwrap().is_empty());
    let source = &report["harnesses"][0];
    assert_eq!(source["harness"], "codex");
    assert_eq!(source["events_queued"], 0);
    let losses = source["losses"].as_array().unwrap();
    assert_eq!(losses.len(), 1);
    assert!(losses[0].as_str().unwrap().contains("corrupt.jsonl.zst"));
}

/// A snapshot outlives its live store: once the native transcript is gone,
/// `import sessions --from-snapshots` still delivers it, and the payload the
/// import cut to a head and tail comes back whole from `artifact get`.
#[test]
fn snapshot_imports_after_the_live_store_is_gone_and_artifacts_read_back() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_claude_transcript(&home);
    let big_output = format!("{PROBE} {}", "x".repeat(40 * 1024));
    let transcript = home.join(format!(
        ".claude/projects/-work-probe-repo/{NATIVE_ID}.jsonl"
    ));
    let mut body = std::fs::read_to_string(&transcript).unwrap();
    body.push_str(&format!(
        "{}\n",
        serde_json::json!({
            "type": "user", "sessionId": NATIVE_ID, "cwd": "/work/probe-repo",
            "uuid": "u2", "timestamp": "2026-10-19T00:00:02Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_1", "content": big_output }
            ]}
        })
    ));
    std::fs::write(&transcript, body).unwrap();
    let (_hub, url) = start_hub(&hub_data, &home);

    run_json(child(&node_data, &home, &url).args([
        "snapshot-harness-history",
        "--harness",
        "claude",
        "--json",
    ]));
    std::fs::remove_dir_all(home.join(".claude")).unwrap();

    let imported = run_json(child(&node_data, &home, &url).args([
        "import",
        "sessions",
        "--from-snapshots",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ]));
    assert_eq!(imported["harnesses"][0]["sessions_found"], 1, "{imported}");
    assert_eq!(
        imported["harnesses"][0]["artifacts_uploaded"], 1,
        "{imported}"
    );
    let repeat = run_json(child(&node_data, &home, &url).args([
        "import",
        "sessions",
        "--from-snapshots",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ]));
    let source = &repeat["harnesses"][0];
    assert_eq!(source["sessions_found"], 1, "{repeat}");
    assert_eq!(source["sessions_with_new_events"], 0, "{repeat}");
    assert_eq!(source["events_queued"], 0, "{repeat}");
    assert_eq!(source["artifacts_uploaded"], 0, "{repeat}");
    assert_eq!(repeat["events_delivered"], 0, "{repeat}");
    let leftovers: Vec<_> = std::fs::read_dir(node_data.join("history-import"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("snapshot-home")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "the staged home is removed: {leftovers:?}"
    );

    let hits = run_json(child(&node_data, &home, &url).args(["search-events", PROBE, "--json"]));
    let digest = hits
        .as_array()
        .unwrap()
        .iter()
        .find_map(|hit| hit["metadata"]["artifact_sha256"].as_str())
        .unwrap_or_else(|| panic!("the cut event names its artifact: {hits}"))
        .to_owned();
    let output = child(&node_data, &home, &url)
        .args(["artifact", "get", &digest])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), big_output);
}

/// A scheduled and a manual import on one machine share the same on-disk
/// queue. A second writer must refuse before opening the spool, but a
/// read-only preview remains available while the first holds the lock.
#[test]
fn history_import_lock_refuses_concurrent_writer_but_allows_dry_run() {
    let tmp = tempfile::tempdir().unwrap();
    let node_data = tmp.path().join("node");
    let import_dir = node_data.join("history-import");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&import_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    write_claude_transcript(&home);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(import_dir.join(".import.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    let url = "http://127.0.0.1:1";
    let args = [
        "import",
        "sessions",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ];
    let refused = child(&node_data, &home, url).args(args).output().unwrap();
    assert!(!refused.status.success(), "second writer must be refused");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("history import lock"),
        "{refused:?}"
    );
    assert!(!import_dir.join("spool").exists());
    assert!(!import_dir.join("cursors.json").exists());
    let dry = run_json(child(&node_data, &home, url).args(args).arg("--dry-run"));
    assert_eq!(dry["harnesses"][0]["sessions_found"], 1, "{dry}");
    assert_eq!(dry["events_delivered"], 0, "{dry}");
    assert!(!import_dir.join("spool").exists());
    assert!(!import_dir.join("cursors.json").exists());
}

/// Hosted chat files enter the same real ledger and artifact pipeline as native
/// transcripts. Replay from another machine's local state remains idempotent.
#[test]
fn hosted_chat_exports_are_searchable_and_account_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let second_data = tmp.path().join("second-node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (hub, url) = start_hub(&hub_data, &home);
    let file = tmp.path().join("conversations.json");
    let user = "22222222-2222-4222-8222-222222222222";
    let assistant = "33333333-3333-4333-8333-333333333333";
    let cid = "11111111-1111-4111-8111-111111111111";
    let visible = format!("hostedchatcanary {} tail", "z".repeat(40 * 1024));
    std::fs::write(&file, serde_json::to_vec(&serde_json::json!([{
        "id":cid, "title":"synthetic chat", "current_node":assistant,
        "mapping":{
            (user):{"parent":null,"message":{"id":user,"author":{"role":"user"},"content":{"content_type":"text","parts":["private fixture question"]}}},
            (assistant):{"parent":user,"message":{"id":assistant,"author":{"role":"assistant"},"recipient":"all","content":{"content_type":"text","parts":[visible]}}}
        }
    }])).unwrap()).unwrap();
    let import = |data: &Path, account: &str, dry: bool| {
        let mut cmd = child(data, &home, &url);
        cmd.args([
            "import",
            "chats",
            "--provider",
            "chatgpt",
            "--account",
            account,
            "--workspace",
            "private-history",
            "--project",
            "hosted",
            "--json",
        ])
        .arg(&file);
        if dry {
            cmd.arg("--dry-run");
        }
        run_json(&mut cmd)
    };
    let dry = import(&node_data, "fixture", true);
    assert_eq!(dry["harnesses"][0]["events_queued"], 2, "{dry}");
    assert_eq!(dry["events_delivered"], 0, "{dry}");
    assert!(!node_data.join("history-import").exists());
    let first = import(&node_data, "fixture", false);
    assert_eq!(first["events_delivered"], 2, "{first}");
    assert_eq!(first["harnesses"][0]["artifacts_uploaded"], 1, "{first}");
    let replay = import(&second_data, "fixture", false);
    assert_eq!(replay["events_delivered"], 0, "{replay}");
    assert_eq!(replay["events_already_known"], 2, "{replay}");
    let same = import(&node_data, "fixture", false);
    assert_eq!(same["harnesses"][0]["events_queued"], 0, "{same}");
    let separate = import(&node_data, "other-account", false);
    assert_eq!(separate["events_delivered"], 2, "{separate}");
    let hits = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "hostedchatcanary",
        "--harness",
        "chatgpt",
        "--json",
    ]));
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert_ne!(hits[0]["session_id"], hits[1]["session_id"]);
    let digest = hits[0]["metadata"]["artifact_sha256"].as_str().unwrap();
    let output = child(&node_data, &home, &url)
        .args(["artifact", "get", digest])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), visible);

    let claude = tmp.path().join("claude-conversations.json");
    std::fs::write(&claude,serde_json::to_vec(&serde_json::json!([{
        "uuid":cid,"name":"synthetic Claude","chat_messages":[
            {"uuid":user,"sender":"human","text":"claudehostedcanary"},
            {"uuid":assistant,"sender":"assistant","content":[{"type":"text","text":"claudehostedcanary response"},{"type":"thinking","thinking":"hiddenreasoningcanary"}]}
        ]
    }])).unwrap()).unwrap();
    let claude_result = run_json(
        child(&node_data, &home, &url)
            .args([
                "import",
                "chats",
                "--provider",
                "claude",
                "--account",
                "fixture",
                "--workspace",
                "private-history",
                "--project",
                "hosted",
                "--json",
            ])
            .arg(claude),
    );
    assert_eq!(claude_result["events_delivered"], 2, "{claude_result}");
    let hits = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "claudehostedcanary",
        "--harness",
        "claude-chat",
        "--json",
    ]));
    assert_eq!(hits.as_array().unwrap().len(), 2, "{hits}");
    let hidden = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "hiddenreasoningcanary",
        "--json",
    ]));
    assert_eq!(hidden.as_array().unwrap().len(), 0, "{hidden}");

    let gemini = tmp.path().join("MyActivity.json");
    std::fs::write(
        &gemini,
        serde_json::to_vec(&serde_json::json!([{
            "header":"Gemini Apps","title":"Prompted geminihostedcanary",
            "time":"2026-12-01T10:00:00.123Z",
            "details":[{"name":"link","url":"https://gemini.google.com/app/0123456789abcdef"}],
            "safeHtmlItem":[{"html":"<p>geminihostedcanary <strong>reply</strong></p>"}]
        }]))
        .unwrap(),
    )
    .unwrap();
    let import_gemini = |data: &Path, project: &str| {
        let mut cmd = child(data, &home, &url);
        cmd.args([
            "import",
            "chats",
            "--provider",
            "gemini",
            "--account",
            "fixture",
            "--workspace",
            "private-history",
            "--project",
            project,
            "--json",
        ])
        .arg(&gemini);
        cmd
    };
    let first = run_json(&mut import_gemini(&node_data, "hosted"));
    assert_eq!(first["events_delivered"], 2, "{first}");
    let replay = run_json(&mut import_gemini(&second_data, "hosted"));
    assert_eq!(replay["events_already_known"], 2, "{replay}");
    // The same exchange captured live is skipped only when its file is named.
    let live = tmp.path().join("observed-gemini.ndjson");
    let line = |role: &str, text: &str| {
        serde_json::json!({"schema":"sessionmunch.observed-visible-turn.v1","provider":"gemini",
            "conversation_id":"0123456789abcdef","message_id":"r_00000000000000aa","role":role,
            "final":true,"text":text,"observed_at":"2026-12-01T10:00:20Z"})
    };
    std::fs::write(
        &live,
        format!(
            "{}\n{}\n",
            line("user", "geminihostedcanary"),
            line("assistant", "reply")
        ),
    )
    .unwrap();
    let skipped = run_json(
        import_gemini(&second_data, "hosted")
            .arg("--dry-run")
            .arg("--skip-observed")
            .arg(&live),
    );
    assert_eq!(skipped["harnesses"][0]["events_queued"], 0, "{skipped}");
    // A damaged live file stops the import instead of storing duplicates.
    std::fs::write(&live, "{").unwrap();
    let damaged = import_gemini(&second_data, "hosted")
        .arg("--dry-run")
        .arg("--skip-observed")
        .arg(&live)
        .output()
        .unwrap();
    assert!(!damaged.status.success());
    // Private history never follows the chat identity into another scope.
    let moved = import_gemini(&second_data, "elsewhere").output().unwrap();
    assert!(!moved.status.success());
    let moved: serde_json::Value = serde_json::from_slice(&moved.stdout).unwrap();
    assert_eq!(moved["events_delivered"], 0, "{moved}");
    let problem = moved["delivery_problem"].as_str().unwrap();
    assert!(problem.contains("hub rejected"), "{moved}");
    let hits = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "geminihostedcanary",
        "--harness",
        "gemini-chat",
        "--json",
    ]));
    assert_eq!(hits.as_array().unwrap().len(), 2, "{hits}");
    drop(hub);
}

const WINDOW_ID: &str = "4f6e1a52-0000-4000-8000-0000000000e3";

fn days_ago(days: i64) -> jiff::Timestamp {
    jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * days)
}

/// One recent, one 40-day-old and one untimestamped visible user message in
/// a transcript whose file was modified now (so `--since` selects it).
fn write_mixed_age_transcript(home: &Path) {
    let dir = home.join(".claude/projects/-work-window-repo");
    std::fs::create_dir_all(&dir).unwrap();
    let line = |uuid: &str, timestamp: Option<String>, text: &str| {
        let mut value = serde_json::json!({
            "type": "user", "sessionId": WINDOW_ID, "cwd": "/work/window-repo",
            "uuid": uuid, "message": { "role": "user", "content": text }
        });
        if let Some(timestamp) = timestamp {
            value["timestamp"] = timestamp.into();
        }
        format!("{value}\n")
    };
    let body = [
        line("old", Some(days_ago(40).to_string()), "windowold canary"),
        line("unknown", None, "windowunknown canary"),
        line(
            "recent",
            Some(days_ago(1).to_string()),
            "windowrecent canary",
        ),
    ]
    .concat();
    std::fs::write(dir.join(format!("{WINDOW_ID}.jsonl")), body).unwrap();
}

fn search_count(data: &Path, home: &Path, url: &str, query: &str) -> usize {
    run_json(child(data, home, url).args(["search-events", query, "--json"]))
        .as_array()
        .unwrap()
        .len()
}

/// Gate 4: a bounded `--since` filters each event by its original source
/// time against one fixed invocation cutoff, never by file activity. Old and
/// untimestamped events are counted and withheld, the session cursor is held
/// so a later wider window can still import them, and replays add no
/// duplicate ledger rows.
#[test]
fn bounded_since_is_a_strict_per_event_cutoff() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_mixed_age_transcript(&home);
    let (_hub, url) = start_hub(&hub_data, &home);
    let import = |since: &str, dry: bool| {
        let mut cmd = child(&node_data, &home, &url);
        cmd.args([
            "import",
            "sessions",
            "--since",
            since,
            "--harness",
            "claude",
            "--json",
        ]);
        if dry {
            cmd.arg("--dry-run");
        }
        run_json(&mut cmd)
    };

    let dry = import("5w", true);
    let harness = &dry["harnesses"][0];
    assert_eq!(harness["sessions_found"], 1, "{dry}");
    assert_eq!(harness["events_queued"], 1, "{dry}");
    assert_eq!(harness["cutoff_excluded"]["before_cutoff"], 1, "{dry}");
    assert_eq!(harness["cutoff_excluded"]["unknown_time"], 1, "{dry}");
    let cutoff: jiff::Timestamp = dry["cutoff"].as_str().unwrap().parse().unwrap();
    let expected = days_ago(35);
    assert!(
        cutoff.duration_since(expected).abs() < jiff::SignedDuration::from_mins(5),
        "cutoff {cutoff} is the fixed invocation instant minus 35 days"
    );
    assert!(!node_data.join("history-import/spool").exists());

    let first = import("5w", false);
    assert_eq!(first["events_delivered"], 1, "{first}");
    assert_eq!(first["harnesses"][0]["cursors_held"], 1, "{first}");
    assert_eq!(search_count(&node_data, &home, &url, "windowrecent"), 1);
    assert_eq!(search_count(&node_data, &home, &url, "windowold"), 0);
    assert_eq!(search_count(&node_data, &home, &url, "windowunknown"), 0);
    let cursors = std::fs::read_to_string(node_data.join("history-import/cursors.json")).unwrap();
    assert!(
        !cursors.contains(WINDOW_ID),
        "a straddling session keeps its prior cursor: {cursors}"
    );

    // Same window again: same selection, the hub already holds it.
    let replay = import("5w", false);
    assert_eq!(replay["harnesses"][0]["events_queued"], 1, "{replay}");
    assert_eq!(replay["events_delivered"], 0, "{replay}");
    assert_eq!(replay["events_already_known"], 1, "{replay}");
    assert_eq!(search_count(&node_data, &home, &url, "windowrecent"), 1);

    // The withheld originals stay importable by an explicit wider window.
    let all = import("all", false);
    assert_eq!(all["events_delivered"], 2, "{all}");
    assert!(all.get("cutoff").is_none(), "{all}");
    assert_eq!(search_count(&node_data, &home, &url, "windowold"), 1);
    assert_eq!(search_count(&node_data, &home, &url, "windowunknown"), 1);
    assert_eq!(search_count(&node_data, &home, &url, "windowrecent"), 1);
}

fn queue_batch(node_data: &Path, occurred_at: Option<String>, text: &str) -> u64 {
    let spool = sessionmunch_workstream::Spool::open(&sessionmunch_workstream::SpoolConfig {
        dir: node_data.join("history-import/spool"),
        max_spool_bytes: 0,
    })
    .unwrap();
    let event = sessionmunch_core::NewSessionEvent {
        event_id: format!("queued:{text}"),
        kind: sessionmunch_core::WorkstreamEventKind::Message,
        role: Some("user".into()),
        content: text.into(),
        occurred_at,
        source: sessionmunch_core::SessionSource::Import,
        metadata: serde_json::json!({}),
    };
    let batch = sessionmunch_workstream::SpoolBatch::new(
        "default",
        "queued-repo",
        "4f6e1a52-0000-4000-8000-0000000000e4",
        "claude-code",
        vec![event],
    );
    spool.enqueue(&batch).unwrap()
}

/// Gate 4: a bounded import drains the whole spool, so it must refuse,
/// before queueing or sending anything, when an earlier wider import left
/// out-of-window batches behind. In-window leftovers still drain.
#[test]
fn bounded_since_refuses_to_drain_older_queued_batches() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_mixed_age_transcript(&home);
    let (_hub, url) = start_hub(&hub_data, &home);
    queue_batch(
        &node_data,
        Some(days_ago(60).to_string()),
        "queuedold canary",
    );
    let args = [
        "import",
        "sessions",
        "--since",
        "5w",
        "--harness",
        "claude",
        "--json",
    ];

    let refused = child(&node_data, &home, &url).args(args).output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("outside the --since window"),
        "{refused:?}"
    );
    assert!(!node_data.join("history-import/cursors.json").exists());
    assert_eq!(search_count(&node_data, &home, &url, "queuedold"), 0);
    assert_eq!(search_count(&node_data, &home, &url, "windowrecent"), 0);
    let pending = sessionmunch_workstream::Spool::open(&sessionmunch_workstream::SpoolConfig {
        dir: node_data.join("history-import/spool"),
        max_spool_bytes: 0,
    })
    .unwrap()
    .pending()
    .unwrap();
    assert_eq!(pending.len(), 1, "the older batch stays queued untouched");

    // An untimestamped leftover is refused the same way.
    let other = tmp.path().join("other");
    queue_batch(&other, None, "queuedunknown canary");
    let refused = child(&other, &home, &url).args(args).output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");

    // In-window leftovers are this window's own work and drain normally.
    let fresh = tmp.path().join("fresh");
    queue_batch(&fresh, Some(days_ago(2).to_string()), "queuedfresh canary");
    let ok = run_json(child(&fresh, &home, &url).args(args));
    assert_eq!(ok["events_delivered"], 2, "{ok}");
    assert_eq!(search_count(&fresh, &home, &url, "queuedfresh"), 1);
}

/// Gate 4 for hosted exports: `--since` is the same strict per-message cutoff
/// on the provider's own message time; untimestamped messages are withheld.
#[test]
fn hosted_chat_since_is_a_strict_per_message_cutoff() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (_hub, url) = start_hub(&hub_data, &home);
    let file = tmp.path().join("conversations.json");
    let old = "22222222-2222-4222-8222-222222222222";
    let new = "33333333-3333-4333-8333-333333333333";
    let unknown = "44444444-4444-4444-8444-444444444444";
    let seconds = |at: jiff::Timestamp| at.as_millisecond() as f64 / 1000.0;
    std::fs::write(&file, serde_json::to_vec(&serde_json::json!([{
        "id":"11111111-1111-4111-8111-111111111111", "title":"synthetic", "current_node":unknown,
        "mapping":{
            (old):{"parent":null,"message":{"id":old,"create_time":seconds(days_ago(40)),"author":{"role":"user"},"content":{"content_type":"text","parts":["hostedold canary"]}}},
            (new):{"parent":old,"message":{"id":new,"create_time":seconds(days_ago(1)),"author":{"role":"assistant"},"recipient":"all","content":{"content_type":"text","parts":["hostednew canary"]}}},
            (unknown):{"parent":new,"message":{"id":unknown,"author":{"role":"user"},"content":{"content_type":"text","parts":["hostedunknown canary"]}}}
        }
    }])).unwrap()).unwrap();
    let import = |dry: bool| {
        let mut cmd = child(&node_data, &home, &url);
        cmd.args([
            "import",
            "chats",
            "--provider",
            "chatgpt",
            "--account",
            "fixture",
            "--workspace",
            "private-history",
            "--project",
            "hosted",
            "--since",
            "5w",
            "--json",
        ])
        .arg(&file);
        if dry {
            cmd.arg("--dry-run");
        }
        run_json(&mut cmd)
    };
    let dry = import(true);
    let harness = &dry["harnesses"][0];
    assert_eq!(harness["events_queued"], 1, "{dry}");
    assert_eq!(harness["cutoff_excluded"]["before_cutoff"], 1, "{dry}");
    assert_eq!(harness["cutoff_excluded"]["unknown_time"], 1, "{dry}");
    assert!(dry["cutoff"].is_string(), "{dry}");
    let first = import(false);
    assert_eq!(first["events_delivered"], 1, "{first}");
    assert_eq!(search_count(&node_data, &home, &url, "hostednew"), 1);
    assert_eq!(search_count(&node_data, &home, &url, "hostedold"), 0);
    assert_eq!(search_count(&node_data, &home, &url, "hostedunknown"), 0);
    let replay = import(false);
    assert_eq!(replay["events_delivered"], 0, "{replay}");
    assert_eq!(search_count(&node_data, &home, &url, "hostednew"), 1);
}

/// Gate 3: when a required large-payload artifact is not acknowledged, a
/// native import queues none of that session's events and keeps its cursor,
/// so a later run retries the whole payload instead of committing a
/// truncated head/tail to the ledger.
#[test]
fn native_artifact_failure_queues_nothing_and_retries_the_whole_payload() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    write_claude_transcript(&home);
    let big_output = format!("{PROBE} {}", "y".repeat(40 * 1024));
    let transcript = home.join(format!(
        ".claude/projects/-work-probe-repo/{NATIVE_ID}.jsonl"
    ));
    let mut body = std::fs::read_to_string(&transcript).unwrap();
    body.push_str(&format!(
        "{}\n",
        serde_json::json!({
            "type": "user", "sessionId": NATIVE_ID, "cwd": "/work/probe-repo",
            "uuid": "u2", "timestamp": "2026-10-19T00:00:02Z",
            "message": { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "toolu_1", "content": big_output }
            ]}
        })
    ));
    std::fs::write(&transcript, body).unwrap();
    let args = [
        "import",
        "sessions",
        "--since",
        "all",
        "--harness",
        "claude",
        "--json",
    ];

    // Nothing listens on port 1: the artifact upload cannot be acknowledged.
    let failed = run_json(child(&node_data, &home, "http://127.0.0.1:1").args(args));
    let harness = &failed["harnesses"][0];
    assert_eq!(harness["artifacts_uploaded"], 0, "{failed}");
    assert_eq!(harness["events_queued"], 0, "{failed}");
    assert!(
        harness["losses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|loss| loss.as_str().unwrap().contains("not uploaded")),
        "{failed}"
    );
    assert_eq!(failed["batches_pending"], 0, "{failed}");
    let cursors =
        std::fs::read_to_string(node_data.join("history-import/cursors.json")).unwrap_or_default();
    assert!(!cursors.contains(NATIVE_ID), "cursor held: {cursors}");

    // The hub comes back: the same run delivers the full session and payload.
    let (_hub, url) = start_hub(&hub_data, &home);
    let retried = run_json(child(&node_data, &home, &url).args(args));
    assert_eq!(
        retried["harnesses"][0]["artifacts_uploaded"], 1,
        "{retried}"
    );
    let queued = retried["harnesses"][0]["events_queued"].as_u64().unwrap();
    assert!(queued >= 3, "{retried}");
    assert_eq!(
        retried["events_delivered"].as_u64(),
        Some(queued),
        "{retried}"
    );
    let cursors = std::fs::read_to_string(node_data.join("history-import/cursors.json")).unwrap();
    assert!(
        cursors.contains(NATIVE_ID),
        "cursor advances after ack: {cursors}"
    );
    let hits = run_json(child(&node_data, &home, &url).args(["search-events", PROBE, "--json"]));
    let digest = hits
        .as_array()
        .unwrap()
        .iter()
        .find_map(|hit| hit["metadata"]["artifact_sha256"].as_str())
        .unwrap_or_else(|| panic!("the cut event names its artifact: {hits}"))
        .to_owned();
    let output = child(&node_data, &home, &url)
        .args(["artifact", "get", &digest])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), big_output);
}

/// A batch the same window queued stays this import's own work even after a
/// hub outage ages its events past the cutoff: the hourly timer must keep
/// retrying it rather than fail forever. A batch recorded as queued by
/// `--since all` is still refused.
#[test]
fn bounded_since_retries_its_own_aged_batches_but_refuses_wider_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (_hub, url) = start_hub(&hub_data, &home);
    let args = [
        "import",
        "sessions",
        "--since",
        "2d",
        "--harness",
        "claude",
        "--json",
    ];
    let record = |node: &Path, seq: u64, window: serde_json::Value| {
        std::fs::write(
            node.join("history-import/cursors.json"),
            serde_json::json!({"cursors": {}, "queued_windows": {seq.to_string(): window}})
                .to_string(),
        )
        .unwrap();
    };

    // Queued by an earlier `--since 2d` run three days ago; the hub was down.
    let own = tmp.path().join("own");
    let seq = queue_batch(&own, Some(days_ago(3).to_string()), "agedown canary");
    record(&own, seq, serde_json::json!(2 * 86_400));
    let delivered = run_json(child(&own, &home, &url).args(args));
    assert_eq!(delivered["events_delivered"], 1, "{delivered}");
    assert_eq!(delivered["batches_pending"], 0, "{delivered}");
    assert_eq!(search_count(&own, &home, &url, "agedown"), 1);
    let cursors = std::fs::read_to_string(own.join("history-import/cursors.json")).unwrap();
    assert!(
        !cursors.contains("queued_windows"),
        "delivered records are pruned: {cursors}"
    );

    // Queued by `--since all`: a bounded run must not deliver it.
    let wide = tmp.path().join("wide");
    let seq = queue_batch(&wide, Some(days_ago(1).to_string()), "widequeued canary");
    record(&wide, seq, serde_json::Value::Null);
    let refused = child(&wide, &home, &url).args(args).output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("wider window"),
        "{refused:?}"
    );
    assert_eq!(search_count(&wide, &home, &url, "widequeued"), 0);
}

/// MUNCH-022: live finalized visible turns from a user-enrolled collector use
/// the export identity. Restart replay, a second node and a later account
/// export deduplicate; an edit is one new revision; partial, identity-less and
/// pre-cutoff turns are excluded with counts. Synthetic fixture only.
#[test]
fn observed_visible_turns_converge_with_export_and_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let restart_data = tmp.path().join("restart-node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (hub, url) = start_hub(&hub_data, &home);
    let cid = "61616161-6161-4161-8161-616161616161";
    let user = "62626262-6262-4262-8262-626262626262";
    let assistant = "63636363-6363-4363-8363-636363636363";
    let twin = "64646464-6464-4464-8464-646464646464";
    let now = jiff::Timestamp::now();
    let at = |secs: i64| (now - jiff::SignedDuration::from_secs(secs)).to_string();
    let (t0, t1, t2, t3, t4) = (at(3600), at(3590), at(3580), at(3570), at(3560));
    let ancient = at(60 * 86_400);
    let turn = |msg: Option<&str>, role: &str, text: &str, fin: bool, at: Option<&str>| {
        let mut v = serde_json::json!({"schema":"sessionmunch.observed-visible-turn.v1",
            "provider":"claude","surface":"desktop","conversation_id":cid,"role":role,
            "final":fin,"text":text,"observed_at":now.to_string()});
        if let Some(m) = msg {
            v["message_id"] = serde_json::json!(m);
        }
        if let Some(t) = at {
            v["occurred_at"] = serde_json::json!(t);
        }
        format!("{v}\n")
    };
    let live = tmp.path().join("observed.ndjson");
    std::fs::write(
        &live,
        [
            turn(
                Some(user),
                "human",
                "observedlivecanary question",
                true,
                Some(&t0),
            ),
            turn(
                Some(assistant),
                "assistant",
                "observedlivecanary partial",
                false,
                Some(&t1),
            ),
            turn(
                Some(assistant),
                "assistant",
                "observedlivecanary answer",
                true,
                Some(&t2),
            ),
            turn(
                Some(twin),
                "assistant",
                "observedlivecanary answer",
                true,
                Some(&t3),
            ),
            turn(
                None,
                "assistant",
                "observedlivecanary unidentified",
                true,
                Some(&t4),
            ),
            turn(
                Some("65656565-6565-4565-8565-656565656565"),
                "human",
                "observedlivecanary ancient",
                true,
                Some(&ancient),
            ),
        ]
        .concat(),
    )
    .unwrap();
    let import = |data: &Path, format: &str, file: &Path| {
        run_json(
            child(data, &home, &url)
                .args([
                    "import",
                    "chats",
                    "--provider",
                    "claude",
                    "--account",
                    "fixture",
                    "--workspace",
                    "private-history",
                    "--project",
                    "hosted",
                    "--json",
                    "--format",
                    format,
                    "--since",
                    "35d",
                ])
                .arg(file),
        )
    };
    let first = import(&node_data, "observed", &live);
    assert_eq!(first["events_delivered"], 3, "{first}");
    let notes = first["harnesses"][0]["losses"].to_string();
    for expected in ["1 non-final", "1 turns without a native message ID"] {
        assert!(notes.contains(expected), "{expected}: {first}");
    }
    let excluded = &first["harnesses"][0]["cutoff_excluded"];
    assert_eq!(excluded["before_cutoff"], 1, "{first}");
    assert!(first["cutoff"].is_string(), "{first}");
    assert!(!notes.contains("observedlivecanary"), "{first}");
    // Restart on the same node: nothing new reaches the hub (the cutoff holds
    // this session's cursor, so known events may be re-queued and deduplicated).
    let same = import(&node_data, "observed", &live);
    assert_eq!(same["events_delivered"], 0, "{same}");
    // Fresh local state (crash/state loss): hub deduplicates by native identity.
    let replay = import(&restart_data, "observed", &live);
    assert_eq!(replay["events_delivered"], 0, "{replay}");
    assert_eq!(replay["events_already_known"], 3, "{replay}");
    // A later account export of the same conversation converges.
    let export = tmp.path().join("claude-export.json");
    std::fs::write(
        &export,
        serde_json::to_vec(&serde_json::json!([{
        "uuid":cid,"name":"synthetic","chat_messages":[
            {"uuid":user,"sender":"human","text":"observedlivecanary question","created_at":t0},
            {"uuid":assistant,"sender":"assistant","created_at":t2,
             "content":[{"type":"text","text":"observedlivecanary answer"}]},
            {"uuid":twin,"sender":"assistant","created_at":t3,
             "content":[{"type":"text","text":"observedlivecanary answer"}]}
        ]}]))
        .unwrap(),
    )
    .unwrap();
    // Same node: nothing new reaches the hub.
    let converged = import(&node_data, "export", &export);
    assert_eq!(converged["events_delivered"], 0, "{converged}");
    // Another node: the hub recognizes every exported event as already known.
    let other = tmp.path().join("export-node");
    let converged = import(&other, "export", &export);
    assert_eq!(converged["events_delivered"], 0, "{converged}");
    assert_eq!(converged["events_already_known"], 3, "{converged}");
    // An edit of the same native message is exactly one new revision.
    let edit = tmp.path().join("edit.ndjson");
    std::fs::write(
        &edit,
        turn(
            Some(assistant),
            "assistant",
            "observedlivecanary answer revised",
            true,
            Some(&t2),
        ),
    )
    .unwrap();
    let edited = import(&node_data, "observed", &edit);
    assert_eq!(edited["events_delivered"], 1, "{edited}");
    let hits = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "observedlivecanary",
        "--harness",
        "claude-chat",
        "--json",
    ]));
    let hits = hits.as_array().unwrap();
    assert_eq!(hits.len(), 4, "{hits:?}");
    assert!(
        hits.iter()
            .all(|h| h["session_id"] == hits[0]["session_id"])
    );
    let text = serde_json::to_string(hits).unwrap();
    assert!(
        !text.contains("partial") && !text.contains("unidentified") && !text.contains("ancient")
    );
    drop(hub);
}

#[cfg(unix)]
fn native_frames(messages: &[serde_json::Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for message in messages {
        let body = serde_json::to_vec(message).unwrap();
        out.extend((body.len() as u32).to_ne_bytes());
        out.extend(body);
    }
    out
}

/// Run one `capture-host serve` process (a browser connection) and return the
/// decoded reply frames. Unix-only like the host. Stdout must contain nothing but frames.
#[cfg(unix)]
fn capture_host_session(
    data: &Path,
    home: &Path,
    messages: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    use std::io::Write as _;
    let mut child = child(data, home, "http://127.0.0.1:1")
        .args(["capture-host", "serve", "chrome-extension://synthetic/"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&native_frames(messages))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let mut bytes = output.stdout.as_slice();
    let mut replies = Vec::new();
    while !bytes.is_empty() {
        let len = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize;
        replies.push(serde_json::from_slice(&bytes[4..4 + len]).expect("stdout holds only frames"));
        bytes = &bytes[4 + len..];
    }
    replies
}

/// MUNCH-022 capture host (synthetic only): the Rust host is the sole
/// sanitizer and identity source. Canonical turns (native message UUID) are
/// durable before ACK, survive a host restart with resend, and import with
/// the SAME event ids as a later account export even with a secret and
/// trailing whitespace. Provisional observations stay in their own lane: the
/// importer refuses them, they never reach the hub, and reconciliation is a
/// report only.
#[cfg(unix)]
#[test]
fn capture_host_canonical_converges_with_export_and_provisional_stays_quarantined() {
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let hub_data = tmp.path().join("hub");
    let node_data = tmp.path().join("node");
    let export_node = tmp.path().join("export-node");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (hub, url) = start_hub(&hub_data, &home);
    let cid = "71717171-7171-4171-8171-717171717171";
    let user = "72727272-7272-4272-8272-727272727272";
    let assistant = "73737373-7373-4373-8373-737373737373";
    let epoch = "74747474-7474-4474-8474-747474747474";
    let secret = "capturehostcanary token ghp_FAKEFAKEFAKEFAKE0123456789 ok  ";
    let question = "capturehostcanary question  ";
    let enroll = child(&node_data, &home, &url)
        .args([
            "capture-host",
            "enroll",
            "--provider",
            "claude",
            "--conversation",
            cid,
            "--provisional",
        ])
        .output()
        .unwrap();
    assert!(enroll.status.success(), "{enroll:?}");
    let hello = serde_json::json!({"type":"hello","protocol":"sessionmunch.capture-host.v1"});
    let turn = |seq: u64, msg: Option<&str>, role: &str, text: &str, conv: &str| {
        let mut record = serde_json::json!({"provider":"claude","surface":"web","conversation_id":conv,
            "role":role,"final":true,"text":text,"occurred_at":"2026-11-30T12:00:00Z"});
        if let Some(m) = msg {
            record["message_id"] = serde_json::json!(m);
        }
        serde_json::json!({"type":"turn","seq":seq,"record":record})
    };
    let provisional = |seq: u64, obs: &str, role: &str, text: &str| {
        serde_json::json!({"type":"provisional","seq":seq,"record":{"provider":"claude","surface":"web",
            "conversation_id":cid,"observation_id":obs,"session_epoch":epoch,"role":role,
            "finality":"final","text":text,"position_hint":1}})
    };
    let first = capture_host_session(
        &node_data,
        &home,
        &[
            hello.clone(),
            turn(1, Some(user), "user", question, cid),
            turn(2, Some(assistant), "assistant", secret, cid),
            provisional(3, "75757575-7575-4575-8575-757575757575", "user", question),
            provisional(
                4,
                "76767676-7676-4676-8676-767676767676",
                "assistant",
                "provisionalcanary unmatched",
            ),
            turn(
                5,
                Some(user),
                "user",
                "x",
                "77777777-7777-4777-8777-777777777777",
            ),
            turn(6, None, "user", "no identity", cid),
        ],
    );
    let codes: Vec<String> = first
        .iter()
        .map(|r| {
            format!(
                "{}:{}",
                r["type"].as_str().unwrap(),
                r.get("lane")
                    .or(r.get("reason"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            )
        })
        .collect();
    assert_eq!(
        codes,
        [
            "ready:",
            "ack:canonical",
            "ack:canonical",
            "ack:provisional",
            "ack:provisional",
            "nack:not_enrolled",
            "nack:identity_required"
        ],
        "{first:?}"
    );
    assert!(
        !serde_json::to_string(&first)
            .unwrap()
            .contains("capturehostcanary")
    );

    // Restart: a new browser connection resends what it never saw acked.
    let second = capture_host_session(
        &node_data,
        &home,
        &[hello, turn(2, Some(assistant), "assistant", secret, cid)],
    );
    assert_eq!(second[1]["type"], "ack", "{second:?}");

    let lanes = node_data.join("capture-host");
    let canonical = lanes.join("canonical/observed-claude.ndjson");
    let quarantine = lanes.join("provisional/provisional-claude.ndjson");
    for path in [&canonical, &quarantine] {
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let stored = std::fs::read_to_string(&canonical).unwrap();
    assert!(
        stored.contains("[REDACTED:") && !stored.contains("ghp_FAKE"),
        "host must sanitize"
    );

    let import = |data: &Path, args: &[&str], file: &Path| {
        let mut cmd = child(data, &home, &url);
        cmd.args([
            "import",
            "chats",
            "--provider",
            "claude",
            "--account",
            "fixture",
            "--workspace",
            "private-history",
            "--project",
            "hosted",
            "--json",
        ])
        .args(args)
        .arg(file);
        cmd.output().unwrap()
    };
    let observed = import(&node_data, &["--format", "observed"], &canonical);
    assert!(observed.status.success(), "{observed:?}");
    let observed: serde_json::Value = serde_json::from_slice(&observed.stdout).unwrap();
    assert_eq!(observed["events_delivered"], 2, "{observed}");

    // A later account export of the same turns converges on identical ids.
    let export = tmp.path().join("export.json");
    std::fs::write(&export, serde_json::to_vec(&serde_json::json!([{"uuid":cid,"name":"synthetic","chat_messages":[
        {"uuid":user,"sender":"human","text":question,"created_at":"2026-11-30T12:00:00Z"},
        {"uuid":assistant,"sender":"assistant","created_at":"2026-11-30T12:00:00Z","content":[{"type":"text","text":secret}]}
    ]}])).unwrap()).unwrap();
    let exported = import(&export_node, &[], &export);
    assert!(exported.status.success(), "{exported:?}");
    let exported: serde_json::Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(exported["events_delivered"], 0, "{exported}");
    assert_eq!(exported["events_already_known"], 2, "{exported}");

    // The provisional lane is refused by the canonical importer.
    let refused = import(&node_data, &["--format", "observed"], &quarantine);
    assert!(
        !refused.status.success(),
        "provisional records must never import"
    );
    let refused: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused["harnesses"][0]["events_queued"], 0, "{refused}");
    let leaked = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "provisionalcanary",
        "--json",
    ]));
    assert_eq!(leaked.as_array().unwrap().len(), 0, "{leaked}");

    // Reconciliation is a report: one exact match, one unmatched, nothing promoted.
    let report = run_json(
        child(&node_data, &home, &url)
            .args([
                "capture-host",
                "reconcile",
                "--provider",
                "claude",
                "--account",
                "fixture",
                "--provisional",
            ])
            .arg(&quarantine)
            .arg("--export")
            .arg(&export),
    );
    assert_eq!(report[cid]["matched"], 1, "{report}");
    assert_eq!(report[cid]["unmatched_provisional"], 1, "{report}");
    assert_eq!(report[cid]["ambiguous"], 0, "{report}");
    let after = run_json(child(&node_data, &home, &url).args([
        "search-events",
        "capturehostcanary",
        "--json",
    ]));
    assert_eq!(
        after.as_array().unwrap().len(),
        2,
        "only the two canonical turns: {after}"
    );
    drop(hub);
}

/// A snapshot dry run must not leave import staging in the data directory.
#[test]
fn snapshot_dry_run_does_not_create_import_staging_in_data_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let snapshots = tmp.path().join("snapshots");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&snapshots).unwrap();
    for since in ["all", "2d"] {
        let data = tmp.path().join(format!("data-{since}"));
        assert!(!data.exists(), "data directory starts absent");
        let report = run_json(child(&data, &home, "http://127.0.0.1:1").args([
            "import",
            "sessions",
            "--from-snapshots",
            snapshots.to_str().unwrap(),
            "--since",
            since,
            "--harness",
            "claude",
            "--dry-run",
            "--json",
        ]));
        assert_eq!(report["dry_run"], true, "{report}");
        assert!(
            !data.join("history-import").exists(),
            "snapshot dry run --since {since} created import staging in {}: {report}",
            data.display()
        );
    }
}
