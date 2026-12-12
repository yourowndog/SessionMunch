//! Independent adversarial regression tests for `bt-capture` (`capture_host.rs`
//! and `hosted_chat_history.rs`) covering the 4 High and 3 Medium findings from
//! the Slice 1 Rust review (`c127088f` / `d7128eac`).
//!
//! Expected behavior against unmodified `c127088f` / `d7128eac`:
//! - 7 adversarial tests FAIL RED for the exact documented defects.
//! - 1 companion control test (`reconcile_rejects_within_epoch_duplicate_ambiguity`)
//!   PASSES GREEN (and must remain GREEN after fixes).
use crate::{
    CAPTURE_PROTOCOL, CaptureHost, HostedChat, HostedChatExport, HostedChatProvider,
    MAX_FRAME_BYTES, Outbound, ProvisionalRecord, ReconcileCounts, enroll, enroll_with_provisional,
    read_hosted_chat_export, read_observed_visible_turns, read_provisional, reconcile, write_frame,
};
use serde_json::json;
use sessionmunch_core::{AgentKind, NewWorkstreamEvent, Sanitizer, SessionId, WorkstreamEventKind};
use std::fs;
use std::path::Path;
use uuid::Uuid;

const CONV: &str = "11111111-1111-4111-8111-111111111111";
const CONV_2: &str = "11111111-1111-4111-8111-111111111122";
const MSG_1: &str = "22222222-2222-4222-8222-222222222201";
const EPOCH_1: &str = "33333333-3333-4333-8333-333333333301";
const EPOCH_2: &str = "33333333-3333-4333-8333-333333333302";

fn open_greeted_host(root: &Path, conv: &str) -> CaptureHost {
    enroll_with_provisional(root, "claude", conv, true).expect("enroll");
    let mut host = CaptureHost::open(root, Sanitizer::default(), 1 << 20).expect("open host");
    let ready = host.handle_frame(
        json!({ "type": "hello", "protocol": CAPTURE_PROTOCOL })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(
        ready,
        Outbound::Ready {
            protocol: CAPTURE_PROTOCOL.into()
        }
    );
    host
}

fn send_provisional(
    host: &mut CaptureHost,
    seq: u64,
    epoch: &str,
    obs: &str,
    role: &str,
    text: &str,
) {
    let frame = json!({
        "type": "provisional",
        "seq": seq,
        "record": {
            "provider": "claude",
            "surface": "web",
            "conversation_id": CONV,
            "observation_id": obs,
            "session_epoch": epoch,
            "role": role,
            "finality": "final",
            "text": text,
            "observed_at": "2026-11-30T22:00:00Z"
        }
    })
    .to_string();
    assert_eq!(
        host.handle_frame(frame.as_bytes()),
        Outbound::Ack {
            seq,
            lane: "provisional".into(),
        }
    );
}

fn export_for_conv(turns: &[(&str, &str)]) -> HostedChatExport {
    let sanitizer = Sanitizer::default();
    let events = turns
        .iter()
        .enumerate()
        .map(|(i, (role, text))| NewWorkstreamEvent {
            event_id: format!("export-{i}"),
            agent: AgentKind::ClaudeChat,
            native_session_id: CONV.into(),
            source_record_id: Some(format!("msg-{i}")),
            kind: WorkstreamEventKind::Message,
            role: Some((*role).into()),
            content: sanitizer.scrub(text),
            occurred_at: None,
            metadata: json!({}),
        })
        .collect();
    HostedChatExport {
        chats: vec![HostedChat {
            session_id: SessionId(Uuid::nil()),
            transcript: crate::ExportedTranscript {
                native_session_id: CONV.into(),
                events,
                ..Default::default()
            },
        }],
        ..Default::default()
    }
}

/// [HIGH-1] Re-observing the same finalized turns across browser reloads
/// (`session_epoch` changes, fresh `observation_id`s minted) must reconcile
/// cleanly per epoch instead of marking 100% of records `ambiguous`.
#[test]
fn reconcile_survives_browser_restart_across_session_epochs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let mut host = open_greeted_host(&root, CONV);

    let turns = [
        ("user", "What is Rust ownership?"),
        ("assistant", "Ownership tracks resource lifetimes."),
    ];

    // Browser session epoch 1 observes both turns.
    send_provisional(
        &mut host,
        1,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        turns[0].0,
        turns[0].1,
    );
    send_provisional(
        &mut host,
        2,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        turns[1].0,
        turns[1].1,
    );

    // Browser reloads / restarts (session epoch 2) and re-observes the same
    // 2 turns with freshly minted random observation_ids.
    send_provisional(
        &mut host,
        3,
        EPOCH_2,
        &Uuid::new_v4().to_string(),
        turns[0].0,
        turns[0].1,
    );
    send_provisional(
        &mut host,
        4,
        EPOCH_2,
        &Uuid::new_v4().to_string(),
        turns[1].0,
        turns[1].1,
    );

    let recs: Vec<ProvisionalRecord> =
        read_provisional(&host.lane_file("provisional", "claude")).expect("read provisional");
    assert_eq!(recs.len(), 4);

    let export = export_for_conv(&turns);
    let report = reconcile(&recs, &export);
    let counts: &ReconcileCounts = report.get(CONV).expect("conversation entry in report");

    assert_eq!(
        counts.ambiguous, 0,
        "browser restart across session_epoch must not cause false ambiguity: {counts:?}"
    );
    assert_eq!(counts.unmatched_provisional, 0, "{counts:?}");
    assert_eq!(counts.export, 2, "{counts:?}");
    assert!(
        counts.matched >= 2,
        "expected >= 2 matched turns across epochs, got {counts:?}"
    );
}

/// [HIGH-1 Companion Control] Equal-text turns with distinct `observation_id`s
/// within the SAME `session_epoch` whose count disagrees with the export must
/// remain fail-closed `ambiguous`.
#[test]
fn reconcile_rejects_within_epoch_duplicate_ambiguity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let mut host = open_greeted_host(&root, CONV);

    send_provisional(
        &mut host,
        1,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        "user",
        "continue",
    );
    send_provisional(
        &mut host,
        2,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        "assistant",
        "ok",
    );
    send_provisional(
        &mut host,
        3,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        "user",
        "continue",
    );

    let recs =
        read_provisional(&host.lane_file("provisional", "claude")).expect("read provisional");
    // Export has only 1 "continue", while the single epoch observed 2 distinct "continue"s.
    let export = export_for_conv(&[("user", "continue"), ("assistant", "ok")]);
    let report = reconcile(&recs, &export);
    let counts = &report[CONV];

    assert_eq!(counts.matched, 1, "{counts:?}");
    assert_eq!(counts.ambiguous, 2, "{counts:?}");
}

/// [HIGH-2] Export messages containing CRLF or trailing whitespace (`\n`, spaces)
/// must converge on the exact same sanitized content, canonical `event_id`, and
/// `reconcile` `text_sha256` as `collector.js`'s `.trim_end()` visible text.
#[test]
fn export_and_observed_trailing_whitespace_and_crlf_converge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let export_path = dir.path().join("claude-export.json");

    // Raw exported assistant text has CRLF + trailing spaces + trailing newlines.
    let export_json = json!({
        "uuid": CONV,
        "name": "Whitespace parity",
        "chat_messages": [
            {
                "uuid": MSG_1,
                "sender": "assistant",
                "text": "line one\r\nline two  \n\n",
                "created_at": "2026-11-30T22:00:00Z"
            }
        ]
    });
    fs::write(
        &export_path,
        serde_json::to_vec(&export_json).expect("serialize export"),
    )
    .expect("write export");

    let sanitizer = Sanitizer::default();
    let export =
        read_hosted_chat_export(&export_path, HostedChatProvider::Claude, "acct", &sanitizer)
            .expect("read hosted export");
    assert_eq!(export.chats.len(), 1);
    let export_event = &export.chats[0].transcript.events[0];

    // collector.js:74 produces innerText with `\n` and `.replace(/\s+$/u, "")`.
    let collector_text = "line one\nline two";
    let mut host = open_greeted_host(&root, CONV);

    let canonical_frame = json!({
        "type": "turn",
        "seq": 1,
        "record": {
            "provider": "claude",
            "surface": "web",
            "conversation_id": CONV,
            "message_id": MSG_1,
            "role": "assistant",
            "final": true,
            "text": collector_text,
            "occurred_at": "2026-11-30T22:00:00Z",
            "observed_at": "2026-11-30T22:00:01Z"
        }
    })
    .to_string();
    assert_eq!(
        host.handle_frame(canonical_frame.as_bytes()),
        Outbound::Ack {
            seq: 1,
            lane: "canonical".into(),
        }
    );

    let observed = read_observed_visible_turns(
        &host.lane_file("canonical", "claude"),
        HostedChatProvider::Claude,
        "acct",
        &sanitizer,
    )
    .expect("read observed");
    assert_eq!(observed.chats.len(), 1);
    let observed_event = &observed.chats[0].transcript.events[0];

    assert_eq!(
        observed_event.content, export_event.content,
        "export vs observed content diverged on CRLF / trailing whitespace"
    );
    assert_eq!(
        observed_event.event_id, export_event.event_id,
        "export vs observed canonical event_id diverged on CRLF / trailing whitespace"
    );

    // Also verify provisional reconcile converges for the same turn.
    send_provisional(
        &mut host,
        2,
        EPOCH_1,
        &Uuid::new_v4().to_string(),
        "assistant",
        collector_text,
    );
    let recs =
        read_provisional(&host.lane_file("provisional", "claude")).expect("read provisional");
    let report = reconcile(&recs, &export);
    let counts = &report[CONV];
    assert_eq!(counts.unmatched_provisional, 0, "{counts:?}");
    assert_eq!(counts.matched, 1, "{counts:?}");
}

/// [HIGH-3] Production code in `capture_host.rs` must guard `std::os::unix`
/// imports and Unix-only `.mode(...)` / `from_mode(...)` APIs with `#[cfg(unix)]`
/// so Windows builds compile cleanly.
#[test]
fn windows_portability_guards_unix_only_apis() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("capture_host.rs");
    let src = fs::read_to_string(&path).expect("read capture_host.rs");
    let prod = src.split("\n#[cfg(test)]").next().unwrap_or(&src);

    let mut brace_depth: usize = 0;
    let mut cfg_unix_pending = false;
    let mut cfg_unix_brace_stack: Vec<usize> = Vec::new();
    let mut unguarded = Vec::new();

    for (idx, raw_line) in prod.lines().enumerate() {
        let line_no = idx + 1;
        let code = raw_line.split("//").next().unwrap_or("");
        let trimmed = code.trim();

        if trimmed.contains("#[cfg(unix)]")
            || (trimmed.contains("#[cfg(all(") && trimmed.contains("unix"))
        {
            cfg_unix_pending = true;
        }

        let in_cfg_unix = cfg_unix_pending || !cfg_unix_brace_stack.is_empty();
        let uses_unix_api = trimmed.contains("std::os::unix")
            || trimmed.contains(".mode(0o")
            || trimmed.contains("from_mode(")
            || trimmed.contains(".permissions().mode()");

        if uses_unix_api && !in_cfg_unix {
            unguarded.push(format!("line {line_no}: {trimmed}"));
        }

        for ch in code.chars() {
            match ch {
                '{' => {
                    if cfg_unix_pending {
                        cfg_unix_brace_stack.push(brace_depth);
                        cfg_unix_pending = false;
                    }
                    brace_depth += 1;
                }
                '}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    if cfg_unix_brace_stack.last().copied() == Some(brace_depth) {
                        cfg_unix_brace_stack.pop();
                    }
                }
                ';' if cfg_unix_pending && cfg_unix_brace_stack.is_empty() => {
                    cfg_unix_pending = false;
                }
                _ => {}
            }
        }
    }

    assert!(
        unguarded.is_empty(),
        "unguarded Unix-only APIs found in production capture_host.rs:\n{}",
        unguarded.join("\n")
    );
}

/// [HIGH-4] `CaptureHost::open` and `enroll` must fail closed on permissive
/// (`0644`) `enrolled.json`, permissive pre-existing lane files, and symlinks
/// at `enrolled.json` or `.enrolled.json.tmp`.
#[cfg(unix)]
#[test]
fn open_rejects_permissive_enrolled_and_existing_lane_files_and_symlinks() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn make_private_tree(root: &Path) {
        fs::create_dir_all(root.join("canonical")).expect("create canonical");
        fs::create_dir_all(root.join("provisional")).expect("create provisional");
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).expect("chmod root");
        fs::set_permissions(root.join("canonical"), fs::Permissions::from_mode(0o700))
            .expect("chmod canonical");
        fs::set_permissions(root.join("provisional"), fs::Permissions::from_mode(0o700))
            .expect("chmod provisional");
    }

    // 1. Permissive 0644 enrolled.json inside 0700 root must be refused on open.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("cap-enrolled-0644");
        make_private_tree(&root);
        let enrolled = root.join("enrolled.json");
        fs::write(&enrolled, "[]").expect("write enrolled");
        fs::set_permissions(&enrolled, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        assert!(
            CaptureHost::open(&root, Sanitizer::default(), 1 << 20).is_err(),
            "CaptureHost::open must reject 0644 enrolled.json"
        );
    }

    // 2. Permissive 0644 pre-existing provisional-claude.ndjson must be refused on open.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("cap-prov-0644");
        make_private_tree(&root);
        let prov = root.join("provisional").join("provisional-claude.ndjson");
        fs::write(&prov, "").expect("write prov");
        fs::set_permissions(&prov, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        assert!(
            CaptureHost::open(&root, Sanitizer::default(), 1 << 20).is_err(),
            "CaptureHost::open must reject 0644 pre-existing provisional lane file"
        );
    }

    // 3. Symlink at enrolled.json must be refused by both open and enroll.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("cap-enrolled-symlink");
        make_private_tree(&root);
        let victim = dir.path().join("victim-enrolled.txt");
        fs::write(&victim, "[]").expect("write victim");
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).expect("chmod victim");
        symlink(&victim, root.join("enrolled.json")).expect("symlink enrolled.json");
        assert!(
            CaptureHost::open(&root, Sanitizer::default(), 1 << 20).is_err(),
            "CaptureHost::open must reject symlinked enrolled.json"
        );
        assert!(
            enroll(&root, "claude", CONV).is_err(),
            "enroll must reject symlinked enrolled.json"
        );
    }

    // 4. Pre-existing symlink at .enrolled.json.tmp must never overwrite target.
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("cap-tmp-symlink");
        make_private_tree(&root);
        let victim = dir.path().join("victim-tmp.txt");
        fs::write(&victim, "DO_NOT_OVERWRITE").expect("write victim");
        symlink(&victim, root.join(".enrolled.json.tmp")).expect("symlink .enrolled.json.tmp");
        let _res = enroll(&root, "claude", CONV);
        assert_eq!(
            fs::read_to_string(&victim).expect("read victim"),
            "DO_NOT_OVERWRITE",
            "enroll followed .enrolled.json.tmp symlink and overwrote victim file"
        );
    }
}

/// [MEDIUM-1] A live `CaptureHost` session must pick up concurrent CLI
/// `enroll()` updates without requiring a native-host process restart.
#[test]
fn serve_picks_up_concurrent_enrollment_without_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let mut host = open_greeted_host(&root, CONV);

    // Concurrent CLI enrollment of CONV_2 while native host handle stays open.
    enroll(&root, "claude", CONV_2).expect("concurrent enroll");

    let turn = json!({
        "type": "turn",
        "seq": 1,
        "record": {
            "provider": "claude",
            "surface": "web",
            "conversation_id": CONV_2,
            "message_id": MSG_1,
            "role": "user",
            "final": true,
            "text": "hello after concurrent enroll",
            "occurred_at": "2026-11-30T22:00:00Z"
        }
    })
    .to_string();

    assert_eq!(
        host.handle_frame(turn.as_bytes()),
        Outbound::Ack {
            seq: 1,
            lane: "canonical".into(),
        },
        "running host must reload enrollment state rather than failing with stale not_enrolled"
    );
}

/// [MEDIUM-2] Content-free `volatile_gap` inbound messages must be accepted
/// and acknowledged durably rather than rejected as invalid/unknown variant.
#[test]
fn volatile_gap_inbound_message_accepted_and_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let mut host = open_greeted_host(&root, CONV);

    let gap_frame = json!({
        "type": "volatile_gap",
        "seq": 7,
        "provider": "claude",
        "conversation_id": CONV,
        "lost_count": 2,
        "reason": "host_unavailable",
        "observed_at": "2026-11-30T22:00:00Z"
    })
    .to_string();

    let reply = host.handle_frame(gap_frame.as_bytes());
    assert!(
        matches!(reply, Outbound::Ack { seq: 7, .. }),
        "expected Outbound::Ack for volatile_gap, got {reply:?}"
    );
}

/// [MEDIUM-3] Host ingress must reject invalid `surface` values and
/// unparseable timestamps with NACK, and `write_frame` must enforce the 1 MiB
/// outbound frame ceiling (`MAX_FRAME_BYTES`).
#[test]
fn host_rejects_invalid_surface_and_timestamp_and_oversized_outbound_frame() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cap");
    let mut host = open_greeted_host(&root, CONV);

    let bad_surface = json!({
        "type": "turn",
        "seq": 1,
        "record": {
            "provider": "claude",
            "surface": "bogus-surface",
            "conversation_id": CONV,
            "message_id": MSG_1,
            "role": "user",
            "final": true,
            "text": "hello",
            "occurred_at": "2026-11-30T22:00:00Z"
        }
    })
    .to_string();
    let r1 = host.handle_frame(bad_surface.as_bytes());
    assert!(
        matches!(r1, Outbound::Nack { seq: 1, .. }),
        "expected Nack for bogus-surface, got {r1:?}"
    );

    let bad_occurred_at = json!({
        "type": "turn",
        "seq": 2,
        "record": {
            "provider": "claude",
            "surface": "web",
            "conversation_id": CONV,
            "message_id": MSG_1,
            "role": "user",
            "final": true,
            "text": "hello",
            "occurred_at": "not-a-timestamp"
        }
    })
    .to_string();
    let r2 = host.handle_frame(bad_occurred_at.as_bytes());
    assert!(
        matches!(r2, Outbound::Nack { seq: 2, .. }),
        "expected Nack for invalid occurred_at, got {r2:?}"
    );

    let bad_observed_at = json!({
        "type": "turn",
        "seq": 3,
        "record": {
            "provider": "claude",
            "surface": "web",
            "conversation_id": CONV,
            "message_id": MSG_1,
            "role": "user",
            "final": true,
            "text": "hello",
            "observed_at": "not-a-timestamp"
        }
    })
    .to_string();
    let r3 = host.handle_frame(bad_observed_at.as_bytes());
    assert!(
        matches!(r3, Outbound::Nack { seq: 3, .. }),
        "expected Nack for invalid observed_at, got {r3:?}"
    );

    assert!(
        !host.lane_file("canonical", "claude").exists(),
        "rejected turns must not create canonical lane file"
    );

    let mut out = Vec::new();
    let oversized = vec![b'x'; MAX_FRAME_BYTES + 1];
    assert!(
        write_frame(&mut out, &oversized).is_err(),
        "write_frame must reject outbound payloads exceeding MAX_FRAME_BYTES"
    );
    assert!(out.is_empty());
}
