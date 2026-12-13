//! Session-owned event ledger and provenance store operations.
//!
//! Unlike the managed `workstream_events` (keyed by a workstream id and driven
//! only through `sessionmunch run`), the rows here belong to a real `sessions`
//! row so hook capture, transcript import, and managed runs converge on one
//! session identity. Event insertion is idempotent on the stable
//! source-derived `event_id`, and provenance is written best-effort.

use std::str::FromStr as _;

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use sessionmunch_core::{
    NewObservation, NewSession, NewSessionEvent, ObservationId, ObservationKind, OwnerFilter,
    ProjectId, SessionEvent, SessionEventHit, SessionEventSearch, SessionId, SessionProvenance,
    SessionSource, WorkspaceId, WorkstreamEventKind,
};

use crate::StoreResult;

/// Store-boundary bound on a session event's free-text `content` (16 KiB,
/// matching the observation and workstream-event caps). Defense in depth: the
/// capture layer is expected to bound tighter, but the store is the last gate
/// before durable persistence.
const SESSION_EVENT_CONTENT_MAX_BYTES: usize = 16 * 1024;

/// Navigation-only derived metadata; identity and content remain untouched.
fn with_error_fingerprint(metadata: &serde_json::Value, content: &str) -> serde_json::Value {
    if metadata.is_null() && !sessionmunch_core::error_fingerprint::is_error_like(content) {
        return metadata.clone();
    }
    let mut metadata = if metadata.is_null() {
        serde_json::json!({})
    } else {
        metadata.clone()
    };
    if let (Some(object), Some(fingerprint)) = (
        metadata.as_object_mut(),
        sessionmunch_core::error_fingerprint::error_fingerprint(content),
    ) {
        object.insert(
            "error_fingerprint".into(),
            serde_json::Value::String(fingerprint),
        );
    }
    metadata
}

/// Begin a session row, writing harness (the `agent_kind` free-text column)
/// and any optional provenance the caller can supply.
///
/// This is the promoted begin path: it accepts the same idempotent session
/// identity as `ops::begin_session` but populates the provenance columns the
/// V65 migration added. A second call with the same id leaves the row as-is
/// (same idempotency contract). The base row is ensured in the same
/// transaction so global/import sessions converge on one identity.
pub(crate) fn begin_session_with_provenance(
    conn: &mut Connection,
    session: &NewSession,
    provenance: &SessionProvenance,
) -> StoreResult<()> {
    let tx = conn.transaction()?;
    type ExistingSession = (String, Option<String>, Option<Vec<u8>>, Option<Vec<u8>>);
    let existing: Option<ExistingSession> = tx
        .query_row(
            "SELECT agent_kind, actor_user, workspace_id, project_id FROM sessions WHERE id = ?1",
            params![session.id.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let created = existing.is_none();
    match existing {
        // Scope is not identity: an import that guessed a different project
        // for a session the hooks already recorded attaches to that session
        // (where its hook history lives) instead of failing the batch. The
        // harness and a named owner are identity; a mismatch is a collision.
        Some((agent, owner, workspace, project)) => {
            // Hosted chat imports have an explicit operator-selected scope,
            // not a cwd guess. Never append private history into a prior
            // destination just because the account/session identity matches.
            if matches!(
                session.agent_kind,
                sessionmunch_core::AgentKind::ChatGpt | sessionmunch_core::AgentKind::ClaudeChat
            ) && (workspace.as_deref() != Some(&session.workspace_id.as_bytes()[..])
                || project.as_deref() != Some(&session.project_id.as_bytes()[..])
                || owner != session.actor_user)
            {
                return Err(crate::StoreError::SessionCollision);
            }
            let owner_conflicts = session
                .actor_user
                .as_deref()
                .is_some_and(|wanted| owner.as_deref() != Some(wanted));
            if agent != session.agent_kind.as_str() || owner_conflicts {
                return Err(crate::StoreError::SessionCollision);
            }
        }
        // Ensure the base session row exists first (idempotent, carries the
        // purge/sanitize guards on the existing path).
        None => crate::ops::begin_session_in_transaction(&tx, session)?,
    }
    ensure_provenance_in_transaction(&tx, session.id.as_bytes(), provenance, created)?;
    tx.commit()?;
    Ok(())
}

/// Append events to a session-owned ledger, idempotently skipping any whose
/// stable `event_id` already exists for that session. Returns the number of
/// newly inserted rows.
pub(crate) fn append_session_events(
    conn: &mut Connection,
    session_id: &SessionId,
    events: &[NewSessionEvent],
) -> StoreResult<usize> {
    let mut appended = 0;
    let tx = conn.transaction()?;
    for event in events {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_events \
             WHERE session_id = ?1 AND event_id = ?2)",
            params![session_id.as_bytes(), event.event_id],
            |row| row.get(0),
        )?;
        if exists {
            continue;
        }
        let next_sequence: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1 FROM session_events \
             WHERE session_id = ?1",
            params![session_id.as_bytes()],
            |row| row.get(0),
        )?;
        let content =
            sessionmunch_core::truncate_utf8_bytes(&event.content, SESSION_EVENT_CONTENT_MAX_BYTES);
        tx.execute(
            "INSERT INTO session_events( \
                 session_id, sequence, event_id, kind, role, content, \
                 occurred_at, metadata_json, source, created_at \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                session_id.as_bytes(),
                next_sequence,
                event.event_id,
                event.kind.as_str(),
                event.role,
                content,
                event.occurred_at,
                serde_json::to_string(&with_error_fingerprint(&event.metadata, &content))?,
                event.source.as_str(),
                Timestamp::now().as_microsecond(),
            ],
        )?;
        appended += 1;
    }
    tx.commit()?;
    Ok(appended)
}

/// Ledger shape of a hook observation: the event family, the message role
/// where one applies, and the stable event id `obs:<observation id>`.
pub(crate) fn observation_event_kind(
    kind: ObservationKind,
) -> (WorkstreamEventKind, Option<&'static str>) {
    match kind {
        ObservationKind::UserPrompt => (WorkstreamEventKind::Message, Some("user")),
        ObservationKind::Stop => (WorkstreamEventKind::Message, Some("assistant")),
        ObservationKind::PreToolUse => (WorkstreamEventKind::ToolCall, None),
        ObservationKind::PostToolUse => (WorkstreamEventKind::ToolResult, None),
        ObservationKind::PreCompact | ObservationKind::PostCompaction => {
            (WorkstreamEventKind::Compaction, None)
        }
        ObservationKind::SessionStart
        | ObservationKind::SessionEnd
        | ObservationKind::Notification
        | ObservationKind::Other => (WorkstreamEventKind::Annotation, None),
    }
}

/// Mirror one just-inserted hook observation into its session's event
/// ledger, so hook capture is searchable history and not only consolidation
/// input. Runs on the caller's transaction (index-with-data), and is
/// idempotent on `obs:<id>` like every other ledger append. `occurred_at`
/// is when the event happened (the client's capture time when known);
/// `created_at` is when this server stored it.
pub(crate) fn mirror_observation(
    conn: &Connection,
    id: &ObservationId,
    obs: &NewObservation,
    occurred_at_micros: i64,
    created_at_micros: i64,
) -> StoreResult<()> {
    let (kind, role) = observation_event_kind(obs.kind);
    // Prompt hooks title the observation with the prompt itself; keep one copy.
    let content = match (obs.title.trim(), obs.body.trim()) {
        (title, "") => title.to_owned(),
        (title, body) if title.is_empty() || body.starts_with(title) => body.to_owned(),
        (title, body) => format!("{title}\n{body}"),
    };
    let content = sessionmunch_core::truncate_utf8_bytes(&content, SESSION_EVENT_CONTENT_MAX_BYTES);
    let occurred_at = Timestamp::from_microsecond(occurred_at_micros)
        .ok()
        .map(|at| at.to_string());
    let metadata = serde_json::json!({
        "observation_kind": obs.kind.as_str(),
        "extension": obs.extension,
        "source_event": obs.source_event,
    });
    let metadata = with_error_fingerprint(&metadata, &content);
    conn.execute(
        "INSERT OR IGNORE INTO session_events( \
             session_id, sequence, event_id, kind, role, content, \
             occurred_at, metadata_json, source, created_at \
         ) VALUES ( \
             ?1, \
             (SELECT COALESCE(MAX(sequence), 0) + 1 FROM session_events WHERE session_id = ?1), \
             ?2, ?3, ?4, ?5, ?6, ?7, 'hook', ?8 \
         )",
        params![
            obs.session_id.as_bytes(),
            format!("obs:{id}"),
            kind.as_str(),
            role,
            content,
            occurred_at,
            serde_json::to_string(&metadata)?,
            created_at_micros,
        ],
    )?;
    Ok(())
}

/// Read the newest `limit` events for a session, newest first.
pub(crate) fn list_session_events(
    conn: &Connection,
    session_id: &SessionId,
    limit: usize,
) -> StoreResult<Vec<SessionEvent>> {
    query_session_events(conn, session_id, limit.clamp(1, 1000), false)
}

/// Most ledger rows one ascending visible-turn page scans.
pub const MAX_VISIBLE_TURN_SCAN: usize = 1_000;

/// One finalized visible message returned by [`VisibleTurnPage`]. Only the
/// sanitized text and the capture kind leave the store: no tool payloads, raw
/// metadata or hook mirrors.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VisibleTurn {
    /// Insertion sequence within the session (the replay cursor axis).
    pub sequence: i64,
    /// Stable source-derived event id (native message id plus revision).
    pub event_id: String,
    /// `user` or `assistant`.
    pub role: String,
    /// Sanitized visible text.
    pub content: String,
    /// Original source occurrence when known (never used as a cursor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    /// `export`, `observed` or another importer label when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
}

/// Whether the caller's cursor still names the same ledger row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisibleTurnPageStatus {
    /// The cursor anchor matched; `turns` continue strictly after it.
    Ok,
    /// The anchor row is gone or now holds a different event (purge, restore
    /// or sequence reuse). Nothing is returned and nothing may be skipped:
    /// the consumer must stop and record an explicit reset/gap.
    Reset,
}

/// One bounded ascending page of a session's finalized visible turns after a
/// `(sequence, event_id)` cursor. Ineligible rows (tool calls, hook mirrors,
/// system records) advance `scanned_through` without being returned, so a
/// consumer checkpoints the scan position, never the newest returned row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VisibleTurnPage {
    /// Session read.
    pub session_id: SessionId,
    /// Cursor validation result.
    pub status: VisibleTurnPageStatus,
    /// Eligible visible turns in ascending insertion order.
    pub turns: Vec<VisibleTurn>,
    /// Last sequence examined; the next cursor's sequence.
    pub scanned_through: i64,
    /// Event id at `scanned_through`; the next cursor's anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scanned_event_id: Option<String>,
    /// Highest sequence currently stored for the session.
    pub high_water: i64,
    /// Lowest sequence currently stored (0 when empty).
    pub oldest_available: i64,
    /// Starting without a cursor while earlier rows are no longer stored.
    pub gap_before_oldest: bool,
    /// Missing sequence numbers inside the scanned range (deleted rows).
    pub missing_in_range: i64,
    /// `scanned_through` reached `high_water`.
    pub complete: bool,
}

/// Scoped session metadata returned by [`list_scoped_sessions`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopedSessionEntry {
    /// Portable ledger session id.
    pub session_id: SessionId,
    /// Native provider/harness session id when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Harness / provider identifier (e.g. `chatgpt`, `claude-chat`).
    pub agent_kind: String,
    /// Epoch-microsecond start timestamp.
    pub started_at: i64,
    /// Epoch-microsecond end timestamp when closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// Highest ledger sequence recorded for this session (0 when empty).
    pub max_sequence: i64,
}

/// List sessions inside `(workspace_id, project_id)` admitted by `owner`.
pub(crate) fn list_scoped_sessions(
    conn: &Connection,
    workspace_id: &WorkspaceId,
    project_id: &ProjectId,
    owner: &OwnerFilter,
    harness: Option<&str>,
    native_session_id: Option<&str>,
    limit: usize,
) -> StoreResult<Vec<ScopedSessionEntry>> {
    let cap = i64::try_from(limit.clamp(1, 500)).unwrap_or(100);
    let mut stmt = conn.prepare(
        "SELECT s.id, s.native_session_id, s.agent_kind, s.started_at, s.ended_at, s.actor_user,                 COALESCE((SELECT MAX(se.sequence) FROM session_events se WHERE se.session_id = s.id), 0) AS max_seq          FROM sessions s          WHERE s.workspace_id = ?1 AND s.project_id = ?2            AND (?3 IS NULL OR s.agent_kind = ?3)            AND (?4 IS NULL OR s.native_session_id = ?4)          ORDER BY s.started_at DESC, s.id ASC          LIMIT ?5",
    )?;
    let rows = stmt.query_map(
        params![
            workspace_id.as_bytes(),
            project_id.as_bytes(),
            harness,
            native_session_id,
            cap
        ],
        |row| {
            let id_bytes: Vec<u8> = row.get(0)?;
            let sid = SessionId::from_slice(&id_bytes).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(e))
            })?;
            Ok((
                ScopedSessionEntry {
                    session_id: sid,
                    native_session_id: row.get(1)?,
                    agent_kind: row.get(2)?,
                    started_at: row.get(3)?,
                    ended_at: row.get(4)?,
                    max_sequence: row.get(6)?,
                },
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (entry, actor) = row?;
        if owner.admits(actor.as_deref()) {
            out.push(entry);
        }
    }
    Ok(out)
}

/// Read finalized visible turns strictly after `after` for a session that
/// belongs to `(workspace_id, project_id)` and is admitted by `owner`.
/// Returns `None` when the session is not visible in that scope, without
/// distinguishing "absent" from "not yours".
pub(crate) fn visible_turns_after(
    conn: &Connection,
    session_id: &SessionId,
    workspace_id: &WorkspaceId,
    project_id: &ProjectId,
    owner: &OwnerFilter,
    after: Option<(i64, String)>,
    scan_limit: usize,
) -> StoreResult<Option<VisibleTurnPage>> {
    let actor: Option<Option<String>> = conn
        .query_row(
            "SELECT actor_user FROM sessions \
             WHERE id = ?1 AND workspace_id = ?2 AND project_id = ?3",
            params![
                session_id.as_bytes(),
                workspace_id.as_bytes(),
                project_id.as_bytes()
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(actor) = actor else {
        return Ok(None);
    };
    if !owner.admits(actor.as_deref()) {
        return Ok(None);
    }
    let (oldest_available, high_water): (i64, i64) = conn.query_row(
        "SELECT COALESCE(MIN(sequence), 0), COALESCE(MAX(sequence), 0) \
         FROM session_events WHERE session_id = ?1",
        params![session_id.as_bytes()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut page = VisibleTurnPage {
        session_id: *session_id,
        status: VisibleTurnPageStatus::Ok,
        turns: Vec::new(),
        scanned_through: 0,
        scanned_event_id: None,
        high_water,
        oldest_available,
        gap_before_oldest: false,
        missing_in_range: 0,
        complete: false,
    };
    let after_seq = match after {
        None => {
            page.gap_before_oldest = oldest_available > 1;
            0
        }
        Some((sequence, event_id)) => {
            let anchor: Option<String> = conn
                .query_row(
                    "SELECT event_id FROM session_events \
                     WHERE session_id = ?1 AND sequence = ?2",
                    params![session_id.as_bytes(), sequence],
                    |row| row.get(0),
                )
                .optional()?;
            page.scanned_through = sequence;
            let matched = anchor.as_deref() == Some(event_id.as_str());
            page.scanned_event_id = Some(event_id);
            if !matched {
                page.status = VisibleTurnPageStatus::Reset;
                return Ok(Some(page));
            }
            sequence
        }
    };
    let limit = i64::try_from(scan_limit.clamp(1, MAX_VISIBLE_TURN_SCAN)).unwrap_or(1);
    let mut statement = conn.prepare(
        "SELECT sequence, event_id, kind, role, content, occurred_at, metadata_json, source \
         FROM session_events WHERE session_id = ?1 AND sequence > ?2 \
         ORDER BY sequence ASC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![session_id.as_bytes(), after_seq, limit], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
        ))
    })?;
    let mut previous = after_seq;
    for row in rows {
        let (sequence, event_id, kind, role, content, occurred_at, metadata, source) = row?;
        page.missing_in_range += (sequence - previous - 1).max(0);
        previous = sequence;
        page.scanned_through = sequence;
        page.scanned_event_id = Some(event_id.clone());
        // Hook mirrors carry observation ids, not native message identity.
        let role = match role.as_deref() {
            Some(r @ ("user" | "assistant")) if kind == "message" && source != "hook" => r,
            _ => continue,
        };
        let capture = serde_json::from_str::<serde_json::Value>(&metadata)
            .ok()
            .and_then(|m| m.get("capture").and_then(|c| c.as_str()).map(str::to_owned));
        page.turns.push(VisibleTurn {
            sequence,
            event_id,
            role: role.to_owned(),
            content,
            occurred_at,
            capture,
        });
    }
    page.complete = page.scanned_through >= high_water;
    Ok(Some(page))
}

/// Most transcript events (imported or managed, not hook mirrors) one read
/// returns. Content is bounded per event, so this bounds the read.
pub const MAX_TRANSCRIPT_EVENTS: usize = 5_000;

/// The session's transcript events, newest first, at most `limit` (capped at
/// [`MAX_TRANSCRIPT_EVENTS`]). Hook mirrors are excluded: they repeat what an
/// imported transcript of the same session already holds.
pub(crate) fn list_transcript_events(
    conn: &Connection,
    session_id: &SessionId,
    limit: usize,
) -> StoreResult<Vec<SessionEvent>> {
    query_session_events(
        conn,
        session_id,
        limit.clamp(1, MAX_TRANSCRIPT_EVENTS),
        true,
    )
}

fn query_session_events(
    conn: &Connection,
    session_id: &SessionId,
    limit: usize,
    transcript_only: bool,
) -> StoreResult<Vec<SessionEvent>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let filter = if transcript_only {
        "AND source != 'hook' "
    } else {
        ""
    };
    let mut statement = conn.prepare(&format!(
        "SELECT sequence, event_id, kind, role, content, occurred_at, metadata_json \
         FROM session_events WHERE session_id = ?1 {filter}\
         ORDER BY sequence DESC LIMIT ?2"
    ))?;
    let rows = statement.query_map(params![session_id.as_bytes(), limit], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (sequence, event_id, kind, role, content, occurred_at, metadata) = row?;
        events.push(SessionEvent {
            sequence,
            event_id,
            kind: WorkstreamEventKind::from_str(&kind)?,
            role,
            content,
            occurred_at,
            metadata: serde_json::from_str(&metadata)?,
        });
    }
    Ok(events)
}

/// Best-effort update of a session's provenance columns.
pub(crate) fn update_session_provenance(
    conn: &mut Connection,
    session_id: &SessionId,
    provenance: &SessionProvenance,
) -> StoreResult<bool> {
    let changed = conn.execute(
        "UPDATE sessions SET \
             native_session_id = COALESCE(?1, native_session_id), \
             machine_id        = COALESCE(?2, machine_id), \
             git_root          = COALESCE(?3, git_root), \
             git_branch        = COALESCE(?4, git_branch), \
             commit_at_start   = COALESCE(?5, commit_at_start), \
             import_cursor     = COALESCE(?6, import_cursor), \
             source            = ?7 \
         WHERE id = ?8",
        params![
            provenance.native_session_id,
            provenance.machine_id,
            provenance.git_root,
            provenance.git_branch,
            provenance.commit_at_start,
            provenance.import_cursor,
            provenance.source.as_str(),
            session_id.as_bytes(),
        ],
    )?;
    Ok(changed > 0)
}

/// Ensure provenance is present on a session within an existing transaction.
fn ensure_provenance_in_transaction(
    tx: &Transaction<'_>,
    session_id: &[u8],
    provenance: &SessionProvenance,
    created: bool,
) -> StoreResult<()> {
    // Identity provenance is first-writer-wins: a second machine importing a
    // copied transcript store must not relabel where the session ran.
    tx.execute(
        "UPDATE sessions SET \
             native_session_id = COALESCE(native_session_id, ?1), \
             machine_id        = COALESCE(machine_id, ?2), \
             git_root          = COALESCE(git_root, ?3), \
             git_branch        = COALESCE(git_branch, ?4), \
             commit_at_start   = COALESCE(commit_at_start, ?5), \
             import_cursor     = COALESCE(?6, import_cursor), \
             source            = CASE WHEN ?9 THEN ?7 ELSE source END \
         WHERE id = ?8",
        params![
            provenance.native_session_id,
            provenance.machine_id,
            provenance.git_root,
            provenance.git_branch,
            provenance.commit_at_start,
            provenance.import_cursor,
            provenance.source.as_str(),
            session_id,
            created,
        ],
    )?;
    Ok(())
}

/// Lexical search over the session event ledger with optional scope,
/// machine, harness, and time filters. Ordered by BM25 relevance, or newest
/// first when asked ("when did we last run X").
pub(crate) fn search_session_events(
    conn: &Connection,
    search: &SessionEventSearch,
) -> StoreResult<Vec<SessionEventHit>> {
    let fts_query = crate::prepare_fts5_query(&search.query);
    if fts_query.is_empty() || search.limit == 0 {
        return Ok(Vec::new());
    }
    let limit = search.limit.clamp(1, 1000) as i64;
    let (scope_ws, scope_proj) = match &search.scope {
        Some((ws, proj)) => (Some(ws.as_bytes().to_vec()), Some(proj.as_bytes().to_vec())),
        None => (None, None),
    };
    let order = if search.newest_first {
        "session_events.created_at DESC, session_events.sequence DESC"
    } else {
        "session_events_fts.rank"
    };
    let sql = format!(
        "SELECT session_events.session_id, \
                session_events.sequence, \
                session_events.event_id, \
                session_events.kind, \
                session_events.role, \
                session_events.content, \
                snippet(session_events_fts, 0, '<mark>', '</mark>', '…', 24) AS snip, \
                session_events_fts.rank, \
                session_events.occurred_at, \
                session_events.metadata_json, \
                session_events.source, \
                sessions.workspace_id, \
                sessions.project_id, \
                sessions.agent_kind, \
                sessions.machine_id, \
                workspaces.name, \
                projects.name, \
                sessions.cwd, \
                session_events.created_at \
         FROM session_events_fts \
         JOIN session_events ON session_events.rowid = session_events_fts.rowid \
         JOIN sessions ON sessions.id = session_events.session_id \
         LEFT JOIN workspaces ON workspaces.id = sessions.workspace_id \
         LEFT JOIN projects ON projects.id = sessions.project_id \
         WHERE session_events_fts MATCH ?1 \
           AND (?2 IS NULL OR (sessions.workspace_id = ?2 AND sessions.project_id = ?3)) \
           AND (?4 IS NULL OR COALESCE(json_extract(session_events.metadata_json, '$.machine'), \
                sessions.machine_id) = ?4 COLLATE NOCASE) \
           AND (?5 IS NULL OR sessions.agent_kind = ?5 COLLATE NOCASE) \
           AND (?6 IS NULL OR session_events.created_at >= ?6) \
           AND (?7 IS NULL OR session_events.created_at < ?7) \
           AND (?9 = 0 OR sessions.actor_user IS NULL \
                OR (?9 = 1 AND sessions.actor_user = ?10)) \
           AND (?11 IS NULL OR sessions.project_id = ?11) \
         ORDER BY {order} \
         LIMIT ?8"
    );
    let (owner_mode, owner_key): (i64, Option<&str>) = match &search.owner {
        None | Some(OwnerFilter::Any) => (0, None),
        Some(OwnerFilter::User(key)) => (1, Some(key.as_str())),
        Some(OwnerFilter::Unattributed) => (2, None),
    };
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            fts_query,
            scope_ws,
            scope_proj,
            search.machine,
            search.harness,
            search.since_micros,
            search.until_micros,
            limit,
            owner_mode,
            owner_key,
            search.project.as_ref().map(|id| id.as_bytes().to_vec()),
        ],
        |row| {
            Ok(RawHit {
                session_id: row.get(0)?,
                sequence: row.get(1)?,
                event_id: row.get(2)?,
                kind: row.get(3)?,
                role: row.get(4)?,
                content: row.get(5)?,
                snippet: row.get(6)?,
                rank: row.get(7)?,
                occurred_at: row.get(8)?,
                metadata_json: row.get(9)?,
                source: row.get(10)?,
                workspace_id: row.get(11)?,
                project_id: row.get(12)?,
                harness: row.get(13)?,
                machine_id: row.get(14)?,
                workspace: row.get(15)?,
                project: row.get(16)?,
                cwd: row.get(17)?,
                created_at: row.get(18)?,
            })
        },
    )?;
    let mut hits = Vec::new();
    for row in rows {
        let raw = row?;
        hits.push(SessionEventHit {
            handle: None,
            session_id: SessionId::from_slice(&raw.session_id)?,
            sequence: raw.sequence,
            event_id: raw.event_id,
            kind: WorkstreamEventKind::from_str(&raw.kind)?,
            role: raw.role,
            content: raw.content,
            snippet: raw.snippet,
            rank: raw.rank,
            occurred_at: raw.occurred_at,
            metadata: serde_json::from_str(&raw.metadata_json)?,
            source: SessionSource::from_wire(&raw.source),
            workspace_id: raw
                .workspace_id
                .as_deref()
                .map(WorkspaceId::from_slice)
                .transpose()?,
            project_id: raw
                .project_id
                .as_deref()
                .map(ProjectId::from_slice)
                .transpose()?,
            harness: raw.harness,
            machine_id: raw.machine_id,
            workspace: raw.workspace,
            project: raw.project,
            cwd: raw.cwd,
            created_at: raw.created_at,
        });
    }
    Ok(hits)
}

/// One search row before id/enum parsing.
struct RawHit {
    session_id: Vec<u8>,
    sequence: i64,
    event_id: String,
    kind: String,
    role: Option<String>,
    content: String,
    snippet: String,
    rank: f64,
    occurred_at: Option<String>,
    metadata_json: String,
    source: String,
    workspace_id: Option<Vec<u8>>,
    project_id: Option<Vec<u8>>,
    harness: String,
    machine_id: Option<String>,
    workspace: Option<String>,
    project: Option<String>,
    cwd: Option<String>,
    created_at: i64,
}

/// Replace a session's cached summary-job answers with `jobs`
/// (`(job_id, model, fields_json)`): rows for jobs the session no longer
/// uses go, in the same transaction.
pub(crate) fn replace_summary_jobs(
    conn: &mut Connection,
    session_id: &SessionId,
    jobs: &[(String, String, String)],
) -> StoreResult<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM session_summary_jobs WHERE session_id = ?1",
        params![session_id.as_bytes()],
    )?;
    let now = Timestamp::now().as_microsecond();
    for (job_id, model, fields_json) in jobs {
        tx.execute(
            "INSERT INTO session_summary_jobs (session_id, job_id, model, fields_json, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id.as_bytes(), job_id, model, fields_json, now],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Save one summary-job answer (`(job_id, model, fields_json)`), replacing
/// an earlier answer to the same job.
pub(crate) fn save_summary_job(
    conn: &Connection,
    session_id: &SessionId,
    (job_id, model, fields_json): &(String, String, String),
) -> StoreResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO session_summary_jobs \
         (session_id, job_id, model, fields_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            session_id.as_bytes(),
            job_id,
            model,
            fields_json,
            Timestamp::now().as_microsecond()
        ],
    )?;
    Ok(())
}

/// A session's cached summary-job answers as `(job_id, model, fields_json)`.
pub(crate) fn summary_jobs(
    conn: &Connection,
    session_id: &SessionId,
) -> StoreResult<Vec<(String, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT job_id, model, fields_json FROM session_summary_jobs \
         WHERE session_id = ?1 ORDER BY job_id",
    )?;
    let rows = statement.query_map(params![session_id.as_bytes()], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Bounded ascending ledger page after an exclusive sequence cursor.
pub(crate) fn list_session_events_after(
    conn: &Connection,
    session_id: &SessionId,
    after: Option<i64>,
    limit: usize,
) -> StoreResult<Vec<SessionEvent>> {
    let mut statement = conn.prepare("SELECT sequence, event_id, kind, role, content, occurred_at FROM session_events WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence ASC LIMIT ?3")?;
    let rows = statement.query_map(
        params![
            session_id.as_bytes(),
            after.unwrap_or(-1),
            limit.clamp(1, 200) as i64
        ],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )?;
    let mut events = Vec::new();
    for row in rows {
        let (sequence, event_id, kind, role, content, occurred_at) = row?;
        events.push(SessionEvent {
            sequence,
            event_id,
            kind: WorkstreamEventKind::from_str(&kind)?,
            role,
            content,
            occurred_at,
            metadata: serde_json::Value::Null,
        });
    }
    Ok(events)
}

/// Five events on either side of a sequence, with bounded SQL reads.
pub(crate) fn list_session_event_neighbors(
    conn: &Connection,
    session_id: &SessionId,
    center: i64,
) -> StoreResult<Vec<SessionEvent>> {
    let before: Option<i64> = conn.query_row(
        "SELECT MIN(sequence) FROM (SELECT sequence FROM session_events WHERE session_id = ?1 AND sequence < ?2 ORDER BY sequence DESC LIMIT 5)",
        params![session_id.as_bytes(), center],
        |row| row.get(0),
    )?;
    let start = before.unwrap_or(1).saturating_sub(1);
    let mut events = list_session_events_after(conn, session_id, Some(start), 11)?;
    let mut following = 0;
    events.retain(|event| {
        if event.sequence <= center {
            true
        } else {
            following += 1;
            following <= 5
        }
    });
    Ok(events)
}

/// Resolve imported artifact provenance only for the exact event, home and strict owner.
pub(crate) fn scoped_artifact_digest(
    conn: &Connection,
    session_id: &SessionId,
    sequence: i64,
    ws: &WorkspaceId,
    proj: &ProjectId,
    owner: &OwnerFilter,
) -> StoreResult<Option<(String, String)>> {
    let row: Option<(Option<String>, String, String, String, String)> = conn.query_row(
        "SELECT s.actor_user, e.source, e.metadata_json, e.content, e.event_id FROM sessions s JOIN session_events e ON e.session_id = s.id WHERE s.id = ?1 AND s.workspace_id = ?2 AND s.project_id = ?3 AND e.sequence = ?4",
        params![session_id.as_bytes(), ws.as_bytes(), proj.as_bytes(), sequence],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?;
    let Some((actor, source, metadata, content, event_id)) = row else {
        return Ok(None);
    };
    let admitted = match owner {
        OwnerFilter::Any => true,
        OwnerFilter::Unattributed => actor.is_none(),
        OwnerFilter::User(user) => actor.as_deref() == Some(user.as_str()),
    };
    if !admitted || source != "import" {
        return Ok(None);
    }
    let Ok(metadata) = serde_json::from_str::<serde_json::Value>(&metadata) else {
        return Ok(None);
    };
    let Some(digest) = metadata
        .get("artifact_sha256")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(None);
    };
    if metadata.get("artifact_import_v1") != Some(&serde_json::Value::Bool(true))
        || !content.contains("bytes omitted; full payload in artifact]")
        || metadata
            .get("byte_len")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            <= SESSION_EVENT_CONTENT_MAX_BYTES as u64
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || metadata
            .get("byte_len")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            == 0
    {
        return Ok(None);
    }
    Ok(Some((digest.to_owned(), event_id)))
}
