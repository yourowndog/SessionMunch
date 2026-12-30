//! Global historical import of native harness transcripts (North Star §5,
//! P1 "implement global historical import by time range").
//!
//! Unlike `sessionmunch run`'s checkout-local adapters, discovery here is
//! independent of the current working directory: every session a harness
//! store holds that changed since a cutoff is enumerated, read through the
//! same read-only transcript readers, and turned into session-ledger events.
//! Stores that cannot be enumerated globally are reported, never skipped
//! silently (North Star invariant 4).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use sessionmunch_core::{NewSessionEvent, NewWorkstreamEvent, Sanitizer, SessionSource};
use sha2::{Digest as _, Sha256};

use crate::harness::ManagedHarness;
use crate::transcript::{
    ExportedTranscript, collect_history_session_files, export_jsonl, export_opencode,
    export_opencode2, opencode_db, session_header, valid_native_session_id,
};

/// Every harness with a native transcript adapter, in report order.
pub const IMPORTABLE_HARNESSES: &[ManagedHarness] = &[
    ManagedHarness::Claude,
    ManagedHarness::Codex,
    ManagedHarness::OpenCode,
    ManagedHarness::OpenCode2,
    ManagedHarness::Pi,
    ManagedHarness::Omp,
    ManagedHarness::Kimi,
    ManagedHarness::CommandCode,
    ManagedHarness::Kiro,
    ManagedHarness::KiroV3,
    ManagedHarness::Grok,
    ManagedHarness::Crush,
    ManagedHarness::Antigravity,
];

/// Inline content cap for one ledger event; larger payloads keep a head and
/// tail inline and ship whole as a content-addressed artifact. Matches the
/// store-boundary cap so the inline excerpt is never truncated again there.
pub const INLINE_EVENT_BYTES: usize = 16 * 1024;
const EXCERPT_HEAD_BYTES: usize = 8 * 1024;
const EXCERPT_TAIL_BYTES: usize = 6 * 1024;

/// What discovery found for one harness store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", content = "detail", rename_all = "snake_case")]
pub enum StoreStatus {
    /// The store exists and was enumerated.
    Found,
    /// No store exists on this machine.
    Missing,
    /// The store exists but cannot be enumerated or decoded globally.
    Unsupported(String),
    /// The store exists but could not be read.
    Unreadable(String),
}

/// Where one discovered session's transcript lives.
#[derive(Clone, Debug)]
enum SessionLocation {
    File(PathBuf),
    OpenCodeDb,
}

/// One native session changed since the cutoff.
#[derive(Clone, Debug)]
pub struct DiscoveredSession {
    /// Harness that owns the store.
    pub harness: ManagedHarness,
    /// Harness-native session id.
    pub native_session_id: String,
    /// Recorded working directory, when the store carries one.
    pub cwd: Option<PathBuf>,
    /// Last native-store update.
    pub updated_at: SystemTime,
    location: SessionLocation,
}

impl DiscoveredSession {
    /// Export a staged snapshot. File cursors normally include the absolute
    /// path, but every snapshot import gets a different temporary home.
    /// Only skip an exact repeat. A changed blob is replayed from the start
    /// so an in-place rewrite cannot hide records behind an old byte offset.
    ///
    /// # Errors
    /// Returns an error when the staged source cannot be read or decoded.
    pub fn export_snapshot(&self, home: &Path, cursor: Option<&str>) -> Result<ExportedTranscript> {
        let SessionLocation::File(path) = &self.location else {
            return export_discovered(self, home, cursor);
        };
        let mut digest = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut digest)?;
        let key = format!("snapshot-v1:{:x}", digest.finalize());
        if cursor == Some(key.as_str()) {
            return Ok(ExportedTranscript {
                native_session_id: self.native_session_id.clone(),
                source_cursor: Some(key),
                ..Default::default()
            });
        }
        let mut export = export_discovered(self, home, None)?;
        if export.losses.is_empty() && export.source_cursor.is_some() {
            export.source_cursor = Some(key);
        }
        Ok(export)
    }
}

/// Discovery result for one harness.
#[derive(Clone, Debug)]
pub struct HarnessDiscovery {
    /// Harness that was scanned.
    pub harness: ManagedHarness,
    /// Store-level outcome.
    pub status: StoreStatus,
    /// Sessions changed since the cutoff.
    pub sessions: Vec<DiscoveredSession>,
    /// Transcript files whose header could not be read (named, not dropped).
    pub unreadable: Vec<String>,
}

/// Enumerate every session `harness` stores under `home` that changed at or
/// after `since`, independent of any working directory.
#[must_use]
pub fn discover_harness_history(
    harness: ManagedHarness,
    home: &Path,
    since: SystemTime,
) -> HarnessDiscovery {
    let mut discovery = HarnessDiscovery {
        harness,
        status: StoreStatus::Found,
        sessions: Vec::new(),
        unreadable: Vec::new(),
    };
    match harness {
        ManagedHarness::Antigravity => {
            discovery.status = StoreStatus::Unsupported(
                "conversation steps are undocumented protobuf; events come from hook capture"
                    .into(),
            );
        }
        ManagedHarness::Crush => {
            discovery.status = StoreStatus::Unsupported(
                "crush keeps one database per project directory; import it from that checkout with `sessionmunch run`"
                    .into(),
            );
        }
        ManagedHarness::OpenCode | ManagedHarness::OpenCode2 => {
            let db = opencode_db(home, None);
            if !db.is_file() {
                discovery.status = StoreStatus::Missing;
                return discovery;
            }
            let table = if harness == ManagedHarness::OpenCode {
                "session"
            } else {
                "session_v2"
            };
            match list_opencode_since(&db, table, since) {
                Ok(rows) => {
                    discovery.sessions = rows
                        .into_iter()
                        .map(|(id, directory, updated_at)| DiscoveredSession {
                            harness,
                            native_session_id: id,
                            cwd: directory.map(PathBuf::from),
                            updated_at,
                            location: SessionLocation::OpenCodeDb,
                        })
                        .collect();
                }
                // OpenCode 1.x stores have no `session_v2` table; that is an
                // absent store for the 2.0 adapter, not a failure.
                Err(error)
                    if harness == ManagedHarness::OpenCode2
                        && error.to_string().contains("no such table") =>
                {
                    discovery.status = StoreStatus::Missing;
                }
                Err(error) => discovery.status = StoreStatus::Unreadable(format!("{error:#}")),
            }
        }
        _ => {
            let files = match collect_history_session_files(harness, home, None) {
                Ok(files) => files,
                Err(error) => {
                    discovery.status = StoreStatus::Unreadable(format!("{error:#}"));
                    return discovery;
                }
            };
            if files.is_empty() {
                discovery.status = StoreStatus::Missing;
                return discovery;
            }
            for path in files {
                let Some(updated_at) = std::fs::metadata(&path).and_then(|m| m.modified()).ok()
                else {
                    discovery.unreadable.push(path.display().to_string());
                    continue;
                };
                if updated_at < since {
                    continue;
                }
                match session_header(harness, &path) {
                    Ok(Some((id, cwd))) if valid_native_session_id(&id) => {
                        discovery.sessions.push(DiscoveredSession {
                            harness,
                            native_session_id: id,
                            cwd: (!cwd.as_os_str().is_empty()).then_some(cwd),
                            updated_at,
                            location: SessionLocation::File(path),
                        });
                    }
                    // A file with no session header is a sidecar or an
                    // in-progress journal, not a lost session.
                    Ok(_) if crate::transcript::is_compressed_codex(harness, &path) => {
                        discovery.unreadable.push(path.display().to_string());
                    }
                    Ok(_) => {}
                    Err(_) => discovery.unreadable.push(path.display().to_string()),
                }
            }
        }
    }
    discovery.sessions.sort_by_key(|session| session.updated_at);
    discovery
}

fn list_opencode_since(
    db: &Path,
    table: &str,
    since: SystemTime,
) -> Result<Vec<(String, Option<String>, SystemTime)>> {
    let connection = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {} read-only", db.display()))?;
    let since_millis = since.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
    });
    let mut statement = connection.prepare(&format!(
        "SELECT id, directory, time_updated FROM {table} \
         WHERE time_updated >= ?1 ORDER BY time_updated"
    ))?;
    let rows = statement.query_map(params![since_millis], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut sessions = Vec::new();
    for row in rows {
        let (id, directory, updated_millis) = row?;
        let Ok(updated_millis) = u64::try_from(updated_millis) else {
            continue;
        };
        if !valid_native_session_id(&id) {
            continue;
        }
        let updated_at = UNIX_EPOCH + Duration::from_millis(updated_millis);
        sessions.push((id, directory, updated_at));
    }
    Ok(sessions)
}

/// Read the visible events of one discovered session after `cursor`.
///
/// # Errors
/// Propagates a read or decode failure of the native store.
pub fn export_discovered(
    session: &DiscoveredSession,
    home: &Path,
    cursor: Option<&str>,
) -> Result<ExportedTranscript> {
    match (&session.location, session.harness) {
        (SessionLocation::File(path), harness) => {
            export_jsonl(harness, path, &session.native_session_id, cursor)
        }
        (SessionLocation::OpenCodeDb, ManagedHarness::OpenCode2) => {
            export_opencode2(home, None, &session.native_session_id, cursor)
        }
        (SessionLocation::OpenCodeDb, _) => {
            export_opencode(home, None, &session.native_session_id, cursor)
        }
    }
}

/// A payload too large to keep inline: the whole sanitized bytes and the
/// event they belong to.
#[derive(Clone, Debug)]
pub struct OversizedPayload {
    /// Event the payload belongs to.
    pub event_id: String,
    /// Lower-hex SHA-256 of `content`.
    pub sha256: String,
    /// Complete sanitized payload.
    pub content: Vec<u8>,
}

/// Convert exported transcript records into ledger events. Content is
/// sanitized here, before anything is hashed or leaves the machine (North
/// Star invariant 7); the hub sanitizes inline content again on ingest.
/// Oversized payloads keep a head and tail inline with their length and
/// digest, and are returned for artifact upload.
#[must_use]
pub fn to_session_events(
    events: &[NewWorkstreamEvent],
    sanitizer: &Sanitizer,
) -> (Vec<NewSessionEvent>, Vec<OversizedPayload>) {
    let mut ledger = Vec::with_capacity(events.len());
    let mut oversized = Vec::new();
    for event in events {
        let content = sanitizer.scrub(&event.content);
        let mut metadata = match &event.metadata {
            serde_json::Value::Object(map) => map.clone(),
            serde_json::Value::Null => serde_json::Map::new(),
            other => {
                let mut map = serde_json::Map::new();
                map.insert("native".into(), other.clone());
                map
            }
        };
        // Adapter metadata is untrusted. Only this converter may link an
        // oversized payload to an artifact; legacy unmarked rows fail closed.
        metadata.remove("artifact_sha256");
        metadata.remove("byte_len");
        metadata.remove("artifact_import_v1");
        if let Some(record) = &event.source_record_id {
            metadata.insert("source_record_id".into(), record.clone().into());
        }
        let inline = if content.len() > INLINE_EVENT_BYTES {
            let sha256 = hex_sha256(content.as_bytes());
            metadata.insert("artifact_sha256".into(), sha256.clone().into());
            metadata.insert("artifact_import_v1".into(), true.into());
            metadata.insert("byte_len".into(), content.len().into());
            let excerpt = head_tail_excerpt(&content, EXCERPT_HEAD_BYTES, EXCERPT_TAIL_BYTES);
            oversized.push(OversizedPayload {
                event_id: event.event_id.clone(),
                sha256,
                content: content.into_bytes(),
            });
            excerpt
        } else {
            content
        };
        ledger.push(NewSessionEvent {
            event_id: event.event_id.clone(),
            kind: event.kind,
            role: event.role.clone(),
            content: inline,
            occurred_at: event.occurred_at.clone(),
            source: SessionSource::Import,
            metadata: serde_json::Value::Object(metadata),
        });
    }
    (ledger, oversized)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `head … [N bytes omitted; full payload in artifact] … tail`, cut on char
/// boundaries.
fn head_tail_excerpt(content: &str, head: usize, tail: usize) -> String {
    let mut head_end = head.min(content.len());
    while !content.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = content.len().saturating_sub(tail).max(head_end);
    while !content.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start - head_end;
    format!(
        "{}\n… [{omitted} bytes omitted; full payload in artifact] …\n{}",
        &content[..head_end],
        &content[tail_start..]
    )
}

/// Events a strict historical cutoff withheld, by reason.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CutoffExclusions {
    /// Original source occurrence strictly before the cutoff.
    pub before_cutoff: usize,
    /// No original source occurrence, or one that is not an RFC 3339
    /// instant with an offset. Never inferred from neighbours, file times,
    /// import time or ledger insertion.
    pub unknown_time: usize,
}

impl CutoffExclusions {
    /// Total withheld events.
    #[must_use]
    pub const fn total(self) -> usize {
        self.before_cutoff + self.unknown_time
    }

    /// Accumulate another session's exclusions.
    pub fn add(&mut self, other: Self) {
        self.before_cutoff += other.before_cutoff;
        self.unknown_time += other.unknown_time;
    }
}

/// Why an event is outside a strict historical window, if it is.
#[must_use]
pub fn cutoff_exclusion(
    occurred_at: Option<&str>,
    cutoff: jiff::Timestamp,
) -> Option<CutoffExclusionReason> {
    match occurred_at.and_then(|raw| raw.trim().parse::<jiff::Timestamp>().ok()) {
        None => Some(CutoffExclusionReason::UnknownTime),
        Some(at) if at < cutoff => Some(CutoffExclusionReason::BeforeCutoff),
        Some(_) => None,
    }
}

/// Reason [`cutoff_exclusion`] withheld an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutoffExclusionReason {
    /// Original occurrence strictly before the cutoff.
    BeforeCutoff,
    /// Missing or unparseable original occurrence.
    UnknownTime,
}

/// Keep only events whose original source occurrence is at or after
/// `cutoff`. The cutoff is one fixed UTC instant chosen at invocation, so
/// dry run, retry and import of the same source select the same events.
pub fn retain_within_cutoff(
    events: &mut Vec<NewWorkstreamEvent>,
    cutoff: jiff::Timestamp,
) -> CutoffExclusions {
    let mut excluded = CutoffExclusions::default();
    events.retain(
        |event| match cutoff_exclusion(event.occurred_at.as_deref(), cutoff) {
            None => true,
            Some(CutoffExclusionReason::BeforeCutoff) => {
                excluded.before_cutoff += 1;
                false
            }
            Some(CutoffExclusionReason::UnknownTime) => {
                excluded.unknown_time += 1;
                false
            }
        },
    );
    excluded
}

#[cfg(test)]
mod tests {
    use super::*;
    use sessionmunch_core::{AgentKind, WorkstreamEventKind};

    fn at(id: &str, occurred_at: Option<&str>) -> NewWorkstreamEvent {
        NewWorkstreamEvent {
            occurred_at: occurred_at.map(str::to_owned),
            ..event(id, id)
        }
    }

    #[test]
    fn strict_cutoff_keeps_only_known_events_at_or_after_the_instant() {
        let cutoff: jiff::Timestamp = "2026-10-22T00:00:00Z".parse().unwrap();
        let mut events = vec![
            at("old", Some("2026-10-21T23:59:59.999Z")),
            at("edge", Some("2026-10-22T00:00:00Z")),
            at("offset", Some("2026-10-22T01:00:00+02:00")),
            at("new", Some("2026-11-20T08:00:00Z")),
            at("missing", None),
            at("naive", Some("2026-11-20T08:00:00")),
            at("garbage", Some("yesterday")),
        ];
        let excluded = retain_within_cutoff(&mut events, cutoff);
        let kept: Vec<_> = events.iter().map(|e| e.event_id.as_str()).collect();
        // `offset` is 2026-10-21T23:00Z: before the cutoff despite its
        // local date. Unknown and offset-less instants are never guessed.
        assert_eq!(kept, ["edge", "new"]);
        assert_eq!(
            excluded,
            CutoffExclusions {
                before_cutoff: 2,
                unknown_time: 3
            }
        );
        assert_eq!(excluded.total(), 5);
    }

    #[test]
    fn strict_cutoff_is_deterministic_for_replays() {
        let cutoff: jiff::Timestamp = "2026-10-22T00:00:00Z".parse().unwrap();
        let source = vec![
            at("a", Some("2026-10-01T00:00:00Z")),
            at("b", Some("2026-11-01T00:00:00Z")),
            at("c", None),
        ];
        let mut first = source.clone();
        let mut second = source;
        assert_eq!(
            retain_within_cutoff(&mut first, cutoff),
            retain_within_cutoff(&mut second, cutoff)
        );
        let ids = |events: &[NewWorkstreamEvent]| {
            events
                .iter()
                .map(|e| e.event_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&first), ids(&second));
        assert_eq!(ids(&first), ["b"]);
    }

    fn event(id: &str, content: &str) -> NewWorkstreamEvent {
        NewWorkstreamEvent {
            event_id: id.into(),
            agent: AgentKind::ClaudeCode,
            native_session_id: "native".into(),
            source_record_id: Some("rec-1".into()),
            kind: WorkstreamEventKind::ToolCall,
            role: None,
            content: content.into(),
            occurred_at: Some("2026-10-19T00:00:00Z".into()),
            metadata: serde_json::json!({ "tool": "bash" }),
        }
    }

    #[test]
    fn small_events_stay_inline_and_are_scrubbed() {
        let sanitizer = Sanitizer::default();
        let (ledger, oversized) = to_session_events(
            &[event("e1", "export TOKEN=sk-abcdef1234567890abcdef1234")],
            &sanitizer,
        );
        assert!(oversized.is_empty());
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger[0].source, SessionSource::Import);
        assert!(!ledger[0].content.contains("sk-abcdef1234567890abcdef1234"));
        assert_eq!(ledger[0].metadata["tool"], "bash");
        assert_eq!(ledger[0].metadata["source_record_id"], "rec-1");
    }

    #[test]
    fn oversized_events_keep_head_tail_and_ship_whole() {
        let sanitizer = Sanitizer::default();
        let body = format!("HEAD{}TAIL", "x".repeat(40 * 1024));
        let (ledger, oversized) = to_session_events(&[event("big", &body)], &sanitizer);
        assert_eq!(oversized.len(), 1);
        assert_eq!(oversized[0].content, body.as_bytes());
        assert_eq!(oversized[0].sha256, hex_sha256(body.as_bytes()));
        let inline = &ledger[0].content;
        assert!(inline.len() <= INLINE_EVENT_BYTES);
        assert!(inline.starts_with("HEAD") && inline.ends_with("TAIL"));
        assert_eq!(ledger[0].metadata["artifact_sha256"], oversized[0].sha256);
        assert_eq!(ledger[0].metadata["byte_len"], body.len());
    }

    #[test]
    fn excerpt_respects_char_boundaries() {
        let text = "é".repeat(10_000);
        let excerpt = head_tail_excerpt(&text, 101, 101);
        assert!(excerpt.contains("bytes omitted"));
    }

    #[test]
    fn compressed_codex_and_archived_journals_keep_native_event_identity() {
        let home = tempfile::tempdir().unwrap();
        let active = home.path().join(".codex/sessions");
        let archive = home.path().join(".codex/archived_sessions");
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let id = "4f6e1a52-0000-4000-8000-000000000001";
        let raw = concat!(
            r#"{"type":"session_meta","payload":{"id":"4f6e1a52-0000-4000-8000-000000000001","cwd":"/elsewhere/repo"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"desktop journal canary"}]}}"#,
            "\n",
        );
        let plain = active.join("rollout.jsonl");
        let packed = archive.join("rollout.jsonl.zst");
        std::fs::write(&plain, raw).unwrap();
        std::fs::write(
            &packed,
            zstd::stream::encode_all(raw.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let corrupt = active.join("corrupt.jsonl.zst");
        std::fs::write(&corrupt, b"not a zstd frame").unwrap();
        let d = discover_harness_history(ManagedHarness::Codex, home.path(), UNIX_EPOCH);
        assert_eq!(d.status, StoreStatus::Found);
        assert_eq!(d.sessions.len(), 2, "{:?}", d.unreadable);
        assert_eq!(d.unreadable, vec![corrupt.display().to_string()]);
        let a = export_jsonl(ManagedHarness::Codex, &plain, id, None).unwrap();
        let b = export_jsonl(ManagedHarness::Codex, &packed, id, None).unwrap();
        assert_eq!(a.events.len(), 1);
        assert_eq!(
            serde_json::to_value(&a.events).unwrap(),
            serde_json::to_value(&b.events).unwrap()
        );
        let cursor = b.source_cursor.as_deref();
        assert!(
            export_jsonl(ManagedHarness::Codex, &packed, id, cursor)
                .unwrap()
                .events
                .is_empty()
        );
        let extra = concat!(
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"new desktop response"}]}}"#,
            "\n"
        );
        let extended = format!("{raw}{extra}");
        std::fs::write(
            &packed,
            zstd::stream::encode_all(extended.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let tail = export_jsonl(ManagedHarness::Codex, &packed, id, cursor).unwrap();
        assert_eq!(tail.events.len(), 1);
        assert_eq!(tail.events[0].content, "new desktop response");
        let rewritten = extended.replace("desktop journal canary", "rewritten");
        std::fs::write(
            &packed,
            zstd::stream::encode_all(rewritten.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let replay = export_jsonl(
            ManagedHarness::Codex,
            &packed,
            id,
            tail.source_cursor.as_deref(),
        )
        .unwrap();
        assert_eq!(replay.events.len(), 2, "changed prefix must replay");
        assert_eq!(replay.events[0].content, "rewritten");
        assert!(export_jsonl(ManagedHarness::Codex, &corrupt, id, None).is_err());
    }

    #[test]
    fn staged_snapshot_skips_identical_bytes_but_replays_rewritten_content() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("test.jsonl");
        let id = "4f6e1a52-0000-4000-8000-000000000001";
        let session = DiscoveredSession {
            harness: ManagedHarness::Claude,
            native_session_id: id.to_owned(),
            cwd: None,
            updated_at: UNIX_EPOCH,
            location: SessionLocation::File(path.clone()),
        };
        let line = r#"{"type":"user","sessionId":"4f6e1a52-0000-4000-8000-000000000001","cwd":"/repo","message":{"role":"user","content":"before"},"uuid":"u1","timestamp":"2026-10-19T00:00:00Z"}"#;
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let first = session.export_snapshot(home.path(), None).unwrap();
        let cursor = first.source_cursor.as_deref();
        assert_eq!(first.events.len(), 1);
        assert!(
            session
                .export_snapshot(home.path(), cursor)
                .unwrap()
                .events
                .is_empty()
        );
        std::fs::write(&path, format!("{}\n", line.replace("before", "edited"))).unwrap();
        let changed = session.export_snapshot(home.path(), cursor).unwrap();
        assert_eq!(changed.events.len(), 1);
        assert_ne!(changed.source_cursor, first.source_cursor);
    }

    #[test]
    fn opencode2_history_distinguishes_legacy_missing_and_corrupt_stores() {
        let home = tempfile::tempdir().unwrap();
        let path = opencode_db(home.path(), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let discover =
            || discover_harness_history(ManagedHarness::OpenCode2, home.path(), UNIX_EPOCH);
        assert_eq!(discover().status, StoreStatus::Missing);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE session(id TEXT, directory TEXT, time_updated INTEGER);
             INSERT INTO session VALUES('ses_old', '/legacy', 100);",
        )
        .unwrap();
        assert_eq!(discover().status, StoreStatus::Missing);
        db.execute_batch(
            "CREATE TABLE session_v2(id TEXT, directory TEXT, time_updated INTEGER);
             INSERT INTO session_v2 VALUES('ses_new', '/current', 200);",
        )
        .unwrap();
        drop(db);
        let found = discover();
        assert_eq!(found.status, StoreStatus::Found);
        assert_eq!(found.sessions.len(), 1);
        assert_eq!(found.sessions[0].native_session_id, "ses_new");
        std::fs::write(path, b"invalid sqlite").unwrap();
        assert!(matches!(discover().status, StoreStatus::Unreadable(_)));
    }

    #[test]
    fn discovery_is_cwd_independent_and_reports_missing_stores() {
        let home = tempfile::tempdir().unwrap();
        let claude = discover_harness_history(ManagedHarness::Claude, home.path(), UNIX_EPOCH);
        assert_eq!(claude.status, StoreStatus::Missing);

        let project_dir = home.path().join(".claude/projects/-elsewhere-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("4f6e1a52-0000-4000-8000-000000000001.jsonl"),
            concat!(
                r#"{"type":"user","sessionId":"4f6e1a52-0000-4000-8000-000000000001","cwd":"/elsewhere/repo","message":{"role":"user","content":"run the probe"},"uuid":"u1","timestamp":"2026-10-19T00:00:00Z"}"#,
                "\n"
            ),
        )
        .unwrap();
        let claude = discover_harness_history(ManagedHarness::Claude, home.path(), UNIX_EPOCH);
        assert_eq!(claude.status, StoreStatus::Found);
        assert_eq!(claude.sessions.len(), 1, "{:?}", claude.unreadable);
        let session = &claude.sessions[0];
        assert_eq!(
            session.native_session_id,
            "4f6e1a52-0000-4000-8000-000000000001"
        );
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/elsewhere/repo")));
        let export = export_discovered(session, home.path(), None).unwrap();
        assert!(
            export
                .events
                .iter()
                .any(|e| e.content.contains("run the probe")),
            "{:?}",
            export.events
        );

        let future = SystemTime::now() + Duration::from_secs(3600);
        let later = discover_harness_history(ManagedHarness::Claude, home.path(), future);
        assert!(later.sessions.is_empty());

        let agy = discover_harness_history(ManagedHarness::Antigravity, home.path(), UNIX_EPOCH);
        assert!(matches!(agy.status, StoreStatus::Unsupported(_)));
    }
}

#[cfg(test)]
mod artifact_provenance_regression {
    use super::*;
    use sessionmunch_core::AgentKind;

    #[test]
    fn untrusted_adapter_artifact_metadata_cannot_survive_short_import() {
        let event = NewWorkstreamEvent {
            event_id: "forged".into(),
            agent: AgentKind::ClaudeCode,
            native_session_id: "native-1".into(),
            kind: sessionmunch_core::WorkstreamEventKind::Message,
            role: Some("user".into()),
            content: "short inline text".into(),
            occurred_at: None,
            source_record_id: None,
            metadata: serde_json::json!({"artifact_sha256":"foreign-digest","byte_len":32768,"artifact_import_v1":true}),
        };
        let (ledger, payloads) = to_session_events(&[event], &Sanitizer::default());
        assert!(payloads.is_empty());
        assert!(ledger[0].metadata.get("artifact_sha256").is_none());
        assert!(ledger[0].metadata.get("byte_len").is_none());
        assert!(ledger[0].metadata.get("artifact_import_v1").is_none());
    }
}
