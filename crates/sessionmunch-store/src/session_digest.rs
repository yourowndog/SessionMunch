//! Deterministic, navigation-only digest of a session's stored evidence.
//! No model calls, writes, or unbounded history materialization.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;
use sessionmunch_core::SessionId;

use crate::StoreResult;

const MAX_SCAN: i64 = 512;
const MAX_ITEMS: usize = 12;
const MAX_TEXT: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
/// Bounded session navigation evidence, never a generated summary.
pub struct SessionDigest {
    /// Owning session identifier.
    pub session_id: SessionId,
    /// Session start in UTC.
    pub started_at: String,
    /// Session end in UTC, if complete.
    pub ended_at: Option<String>,
    /// Harness name.
    pub harness: String,
    /// Machine id when recorded.
    pub machine: Option<String>,
    /// Distinct models in capture order.
    pub models: Vec<String>,
    /// First user message.
    pub first_prompt: Option<String>,
    /// Distinct explicit commands.
    pub commands: Vec<String>,
    /// Distinct explicit file paths.
    pub files: Vec<String>,
    /// Distinct error excerpts.
    pub errors: Vec<String>,
    /// Last assistant message.
    pub final_assistant: Option<String>,
    /// True when the bounded scan did not include every event.
    pub partial: bool,
}

fn bounded(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| sessionmunch_core::truncate_utf8_bytes(value, MAX_TEXT))
}

fn add_unique(target: &mut Vec<String>, text: &str) {
    if target.len() < MAX_ITEMS
        && let Some(text) = bounded(text)
        && !target.contains(&text)
    {
        target.push(text);
    }
}

fn edge(
    conn: &Connection,
    session_id: &SessionId,
    role: &str,
    order: &str,
) -> StoreResult<Option<String>> {
    let sql = format!(
        "SELECT content FROM session_events WHERE session_id = ?1 AND kind = 'message' \
         AND role = ?2 AND trim(content) != '' ORDER BY sequence {order} LIMIT 1"
    );
    Ok(conn
        .query_row(&sql, params![session_id.as_bytes(), role], |row| {
            row.get::<_, String>(0)
        })
        .optional()?
        .and_then(|text| bounded(&text)))
}

pub(crate) fn session_digest(
    conn: &Connection,
    session_id: &SessionId,
) -> StoreResult<Option<SessionDigest>> {
    let session = conn
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', started_at / 1000000.0, 'unixepoch'), \
                strftime('%Y-%m-%dT%H:%M:%fZ', ended_at / 1000000.0, 'unixepoch'), \
                agent_kind, machine_id FROM sessions WHERE id = ?1",
            params![session_id.as_bytes()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((started_at, ended_at, harness, machine)) = session else {
        return Ok(None);
    };
    let first_prompt = edge(conn, session_id, "user", "ASC")?;
    let final_assistant = edge(conn, session_id, "assistant", "DESC")?;
    let mut digest = SessionDigest {
        session_id: *session_id,
        started_at,
        ended_at,
        harness: bounded(&harness).unwrap_or_default(),
        machine: machine.as_deref().and_then(bounded),
        models: Vec::new(),
        first_prompt,
        commands: Vec::new(),
        files: Vec::new(),
        errors: Vec::new(),
        final_assistant,
        partial: false,
    };
    let mut statement = conn.prepare(
        "SELECT kind, content, metadata_json FROM session_events WHERE session_id = ?1 \
         ORDER BY sequence ASC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![session_id.as_bytes(), MAX_SCAN + 1], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for (index, row) in rows.enumerate() {
        let (kind, content, raw_metadata) = row?;
        if index >= MAX_SCAN as usize {
            digest.partial = true;
            break;
        }
        let metadata: serde_json::Value = serde_json::from_str(&raw_metadata)?;
        if let Some(model) = metadata.get("model").and_then(serde_json::Value::as_str) {
            add_unique(&mut digest.models, model);
        }
        if kind == "tool_call" {
            if let Some(command) = metadata.get("command").and_then(serde_json::Value::as_str) {
                add_unique(&mut digest.commands, command);
            } else if content.trim_start().starts_with('$') {
                add_unique(&mut digest.commands, &content);
            }
        }
        for key in ["file_path", "path"] {
            if let Some(path) = metadata.get(key).and_then(serde_json::Value::as_str) {
                add_unique(&mut digest.files, path);
            }
        }
        if metadata.get("error_fingerprint").is_some()
            || metadata
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            || (kind == "tool_result"
                && sessionmunch_core::error_fingerprint::is_error_like(&content))
        {
            add_unique(&mut digest.errors, &content);
        }
    }
    // Before ledger mirroring, hook-only sessions have observation rows but no events.
    if digest.first_prompt.is_none() && digest.final_assistant.is_none() {
        let mut stmt = conn.prepare("SELECT kind, title, body FROM observations WHERE session_id = ?1 ORDER BY created_at, id LIMIT ?2")?;
        let rows = stmt.query_map(params![session_id.as_bytes(), MAX_SCAN + 1], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for (index, row) in rows.enumerate() {
            let (kind, title, body) = row?;
            if index >= MAX_SCAN as usize {
                digest.partial = true;
                break;
            }
            let text = if body.trim().is_empty() {
                &title
            } else {
                &body
            };
            match kind.as_str() {
                "user-prompt" if digest.first_prompt.is_none() => {
                    digest.first_prompt = bounded(text);
                }
                "stop" => {
                    if let Some(text) = bounded(text) {
                        digest.final_assistant = Some(text);
                    }
                }
                "pre-tool-use" if text.trim_start().starts_with("$") => {
                    add_unique(&mut digest.commands, text)
                }
                "post-tool-use" if sessionmunch_core::error_fingerprint::is_error_like(text) => {
                    add_unique(&mut digest.errors, text)
                }
                _ => {}
            }
        }
    }
    Ok(Some(digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Connection, SessionId) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE sessions (id BLOB PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, agent_kind TEXT NOT NULL, machine_id TEXT); CREATE TABLE session_events (session_id BLOB, sequence INTEGER, kind TEXT, role TEXT, content TEXT, metadata_json TEXT); CREATE TABLE observations (id BLOB, session_id BLOB, created_at INTEGER, kind TEXT, title TEXT, body TEXT);").unwrap();
        let id = SessionId::new();
        conn.execute(
            "INSERT INTO sessions VALUES (?1, 1000000, NULL, 'hermes', NULL)",
            params![id.as_bytes()],
        )
        .unwrap();
        (conn, id)
    }

    fn event(
        conn: &Connection,
        id: SessionId,
        sequence: i64,
        kind: &str,
        role: Option<&str>,
        content: &str,
        metadata: &str,
    ) {
        conn.execute(
            "INSERT INTO session_events VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id.as_bytes(), sequence, kind, role, content, metadata],
        )
        .unwrap();
    }

    #[test]
    fn digest_reproducible_distinct_and_missing_fields() {
        let (conn, id) = fixture();
        event(
            &conn,
            id,
            3,
            "message",
            Some("assistant"),
            "done",
            r#"{"model":"m2"}"#,
        );
        event(
            &conn,
            id,
            1,
            "message",
            Some("user"),
            " task ",
            r#"{"model":"m1"}"#,
        );
        event(
            &conn,
            id,
            2,
            "tool_call",
            None,
            "",
            r#"{"command":"cargo test","file_path":"src/main.rs"}"#,
        );
        event(
            &conn,
            id,
            4,
            "tool_result",
            None,
            "error: distinct failure",
            "{}",
        );
        let digest = session_digest(&conn, &id).unwrap().unwrap();
        assert_eq!(digest, session_digest(&conn, &id).unwrap().unwrap());
        assert_eq!(digest.started_at, "1970-01-01T00:00:01.000Z");
        assert_eq!(digest.ended_at, None);
        assert_eq!(digest.machine, None);
        assert_eq!(digest.first_prompt.as_deref(), Some("task"));
        assert_eq!(digest.final_assistant.as_deref(), Some("done"));
        assert_eq!(digest.models, ["m1", "m2"]);
        assert_eq!(digest.commands, ["cargo test"]);
        assert_eq!(digest.files, ["src/main.rs"]);
        assert_eq!(digest.errors, ["error: distinct failure"]);
        assert!(session_digest(&conn, &SessionId::new()).unwrap().is_none());
        event(
            &conn,
            id,
            5,
            "tool_result",
            None,
            "error: another failure",
            "{}",
        );
        assert_ne!(
            digest.errors,
            session_digest(&conn, &id).unwrap().unwrap().errors
        );
    }

    #[test]
    fn legacy_observations_are_read_without_events() {
        let (conn, id) = fixture();
        conn.execute(
            "INSERT INTO observations VALUES (?1, ?2, 1, 'user-prompt', 'prompt', 'hello')",
            params![SessionId::new().as_bytes(), id.as_bytes()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO observations VALUES (?1, ?2, 2, 'stop', 'answer', 'done')",
            params![SessionId::new().as_bytes(), id.as_bytes()],
        )
        .unwrap();
        let digest = session_digest(&conn, &id).unwrap().unwrap();
        assert_eq!(digest.first_prompt.as_deref(), Some("hello"));
        assert_eq!(digest.final_assistant.as_deref(), Some("done"));
        assert!(!digest.partial);
    }

    #[test]
    fn digest_bounds_scan_items_and_utf8() {
        let (conn, id) = fixture();
        for i in 0..520 {
            event(
                &conn,
                id,
                i,
                "tool_call",
                None,
                "",
                &format!(r#"{{"command":"cmd-{i}-{}"}}"#, "é".repeat(300)),
            );
        }
        event(&conn, id, 521, "message", Some("assistant"), "last", "{}");
        let digest = session_digest(&conn, &id).unwrap().unwrap();
        assert!(digest.partial);
        assert_eq!(digest.commands.len(), MAX_ITEMS);
        assert!(digest.commands.iter().all(|item| item.len() <= MAX_TEXT));
        assert_eq!(digest.final_assistant.as_deref(), Some("last"));
        assert_eq!(digest.first_prompt, None);
    }
}
