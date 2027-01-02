//! Promoted session-owned event ledger and provenance (North Star P1).
//!
//! The portable workstream-event concept is promoted to a session-owned
//! source ledger: hook, import, and managed events converge on one `sessions`
//! row via `begin_session_with_provenance` + `append_session_events`, insertion
//! is idempotent on the stable `event_id`, and provenance (machine, harness,
//! native session, git detail, source) is written best-effort.

use sessionmunch_core::{
    AgentKind, NewSession, NewSessionEvent, ProjectId, SessionId, SessionProvenance, SessionSource,
    WorkspaceId, WorkstreamEventKind,
};
use sessionmunch_store::Store;

async fn scope(store: &Store) -> (WorkspaceId, ProjectId) {
    let ws = store
        .writer
        .get_or_create_workspace("acme".to_string())
        .await
        .unwrap();
    let proj = store
        .writer
        .get_or_create_project(ws, "shared-app".to_string(), None)
        .await
        .unwrap();
    (ws, proj)
}

fn new_session(ws: WorkspaceId, proj: ProjectId, id: SessionId) -> NewSession {
    NewSession {
        id,
        workspace_id: ws,
        project_id: proj,
        agent_kind: AgentKind::Hermes,
        cwd: Some("/repo".into()),
        actor_user: Some("user:alice".into()),
    }
}

fn event(id: &str, kind: WorkstreamEventKind, content: &str) -> NewSessionEvent {
    NewSessionEvent {
        event_id: id.to_string(),
        kind,
        role: None,
        content: content.to_string(),
        occurred_at: Some("2026-10-02T00:00:00Z".into()),
        source: SessionSource::Hook,
        metadata: serde_json::json!({
            "model": "deepseek-v4",
            "provider": "openrouter",
        }),
    }
}

#[tokio::test]
async fn provenance_and_events_converge_on_one_session_idempotently() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();

    let provenance = SessionProvenance {
        native_session_id: Some("native-1".into()),
        machine_id: Some("sleeper".into()),
        cwd: Some("/repo".into()),
        git_root: Some("/repo".into()),
        git_branch: Some("main".into()),
        commit_at_start: Some("abc123".into()),
        source: SessionSource::Import,
        import_cursor: Some("cursor-1".into()),
    };
    store
        .writer
        .begin_session_with_provenance(new_session(ws, proj, session_id), provenance.clone())
        .await
        .unwrap();

    // First append inserts both events.
    let first = store
        .writer
        .append_session_events(
            session_id,
            vec![
                event("evt-1", WorkstreamEventKind::Message, "hello"),
                event("evt-2", WorkstreamEventKind::ToolCall, "ls: /repo"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(first, 2);

    // Re-appending identical event ids is a no-op (idempotent identity).
    let second = store
        .writer
        .append_session_events(
            session_id,
            vec![
                event("evt-1", WorkstreamEventKind::Message, "hello-rewritten"),
                event("evt-3", WorkstreamEventKind::ToolResult, "done"),
            ],
        )
        .await
        .unwrap();
    assert_eq!(second, 1, "only the genuinely new event must insert");

    let events = store.reader.session_events(session_id, 100).await.unwrap();
    assert_eq!(events.len(), 3);
    // Newest first.
    assert_eq!(events[0].event_id, "evt-3");
    // Idempotency meant the original content won the duplicate.
    let evt1 = events.iter().find(|e| e.event_id == "evt-1").unwrap();
    assert_eq!(evt1.content, "hello");
    assert_eq!(evt1.sequence, 1);
    assert_eq!(evt1.metadata["model"], "deepseek-v4");
    // Sequences are dense and ordered.
    let seqs: Vec<i64> = events.iter().map(|e| e.sequence).collect();
    assert_eq!(
        seqs,
        vec![3, 2, 1],
        "session events must be strictly monotonically sequenced"
    );

    // Provenance is readable and refreshes best-effort without clobbering.
    let updated = SessionProvenance {
        source: SessionSource::Managed,
        import_cursor: Some("cursor-2".into()),
        ..Default::default()
    };
    let changed = store
        .writer
        .update_session_provenance(session_id, updated)
        .await
        .unwrap();
    assert!(changed);
    let row: (Option<String>, Option<String>, String, Option<String>) = {
        let conn = rusqlite::Connection::open(store.db_path()).unwrap();
        conn.query_row(
            "SELECT machine_id, native_session_id, source, import_cursor \
             FROM sessions WHERE id = ?1",
            rusqlite::params![session_id.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    };
    assert_eq!(
        row,
        (
            Some("sleeper".into()),
            Some("native-1".into()),
            "managed".into(),
            Some("cursor-2".into())
        )
    );
}

#[tokio::test]
async fn a_global_session_with_no_project_and_free_text_harness_works() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let ws = store
        .writer
        .get_or_create_workspace("acme".to_string())
        .await
        .unwrap();
    let proj = store
        .writer
        .get_or_create_project(ws, "scratch".to_string(), None)
        .await
        .unwrap();
    let session_id = SessionId::new();

    // The promoted path accepts a free-text harness (AgentKind::Other maps to
    // the `other` string here) and provenance; the API requires a project, but
    // the schema permits a NULL one for global/host-wide import rows.
    store
        .writer
        .begin_session_with_provenance(
            NewSession {
                id: session_id,
                workspace_id: ws,
                project_id: proj,
                agent_kind: AgentKind::Other,
                cwd: None,
                actor_user: None,
            },
            SessionProvenance::default(),
        )
        .await
        .unwrap();

    let conn = rusqlite::Connection::open(store.db_path()).unwrap();
    let harness: String = conn
        .query_row(
            "SELECT agent_kind FROM sessions WHERE id = ?1",
            rusqlite::params![session_id.as_bytes()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(harness, "other");
}

#[tokio::test]
async fn search_session_events_fts_global_and_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();

    store
        .writer
        .begin_session_with_provenance(
            new_session(ws, proj, session_id),
            SessionProvenance {
                native_session_id: Some("native-123".into()),
                cwd: Some("/repo".into()),
                git_root: Some("/repo".into()),
                git_branch: Some("main".into()),
                commit_at_start: Some("abc".into()),
                source: SessionSource::Import,
                machine_id: Some("sleeper".into()),
                import_cursor: None,
            },
        )
        .await
        .unwrap();

    store
        .writer
        .append_session_events(
            session_id,
            vec![
                NewSessionEvent {
                    event_id: "evt-1".into(),
                    kind: WorkstreamEventKind::Message,
                    role: Some("user".into()),
                    content: "How do I configure postgres replica failover?\
Some extra context"
                        .into(),
                    occurred_at: Some("2026-10-02T10:00:00Z".into()),
                    source: SessionSource::Import,
                    metadata: serde_json::json!({"model": "claude-3-7-sonnet"}),
                },
                NewSessionEvent {
                    event_id: "evt-2".into(),
                    kind: WorkstreamEventKind::ToolResult,
                    role: None,
                    content: "Executed pg_ctl promote on replica node 2".into(),
                    occurred_at: Some("2026-10-02T10:01:00Z".into()),
                    source: SessionSource::Import,
                    metadata: serde_json::json!({"tool": "bash"}),
                },
            ],
        )
        .await
        .unwrap();

    // Global search
    let hits = store
        .reader
        .search_session_events("postgres failover".into(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, session_id);
    assert_eq!(hits[0].event_id, "evt-1");
    assert!(hits[0].snippet.contains("<mark>postgres</mark>"));
    assert_eq!(hits[0].workspace_id, Some(ws));
    assert_eq!(hits[0].project_id, Some(proj));
    assert_eq!(hits[0].harness, "hermes");

    // Scoped search matching
    let scoped_hits = store
        .reader
        .search_session_events_scoped(ws, proj, "\"replica node\"".into(), 10)
        .await
        .unwrap();
    assert_eq!(scoped_hits.len(), 1);
    assert_eq!(scoped_hits[0].event_id, "evt-2");

    // Scoped search with non-matching project ID returns nothing
    let other_proj = ProjectId::new();
    let empty_hits = store
        .reader
        .search_session_events_scoped(ws, other_proj, "\"replica node\"".into(), 10)
        .await
        .unwrap();
    assert!(empty_hits.is_empty());
}

fn observation(
    session_id: SessionId,
    ws: WorkspaceId,
    proj: ProjectId,
    kind: sessionmunch_core::ObservationKind,
    title: &str,
    body: &str,
) -> sessionmunch_core::Sanitized<sessionmunch_core::NewObservation> {
    sessionmunch_core::Sanitized::new(
        sessionmunch_core::NewObservation {
            session_id,
            workspace_id: ws,
            project_id: proj,
            kind,
            extension: None,
            source_event: None,
            title: title.into(),
            body: body.into(),
            importance: 5,
        },
        &sessionmunch_core::Sanitizer::default(),
    )
}

#[tokio::test]
async fn hook_observations_mirror_into_the_searchable_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();
    store
        .writer
        .begin_session_with_provenance(
            new_session(ws, proj, session_id),
            SessionProvenance {
                machine_id: Some("sleeper".into()),
                ..SessionProvenance::default()
            },
        )
        .await
        .unwrap();
    let prompt = store
        .writer
        .insert_observation(observation(
            session_id,
            ws,
            proj,
            sessionmunch_core::ObservationKind::UserPrompt,
            "prompt",
            "deploy the gryphonlatch service",
        ))
        .await
        .unwrap();
    store
        .writer
        .insert_observation(observation(
            session_id,
            ws,
            proj,
            sessionmunch_core::ObservationKind::PostToolUse,
            "tool non-file",
            "gryphonlatch: connection refused",
        ))
        .await
        .unwrap();

    let events = store.reader.session_events(session_id, 10).await.unwrap();
    assert_eq!(events.len(), 2);
    let first = events.iter().find(|e| e.sequence == 1).unwrap();
    assert_eq!(first.event_id, format!("obs:{prompt}"));
    assert_eq!(first.kind, WorkstreamEventKind::Message);
    assert_eq!(first.role.as_deref(), Some("user"));
    assert_eq!(first.content, "prompt\ndeploy the gryphonlatch service");
    assert_eq!(first.metadata["observation_kind"], "user-prompt");
    let second = events.iter().find(|e| e.sequence == 2).unwrap();
    assert_eq!(second.kind, WorkstreamEventKind::ToolResult);

    let on_sleeper = store
        .reader
        .search_session_events_filtered(sessionmunch_core::SessionEventSearch {
            query: "gryphonlatch".into(),
            limit: 10,
            machine: Some("SLEEPER".into()),
            newest_first: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(on_sleeper.len(), 2, "machine filter is case-insensitive");
    assert_eq!(on_sleeper[0].sequence, 2, "newest first");
    assert_eq!(on_sleeper[0].project.as_deref(), Some("shared-app"));
    assert_eq!(on_sleeper[0].workspace.as_deref(), Some("acme"));
    assert_eq!(on_sleeper[0].cwd.as_deref(), Some("/repo"));
    assert!(on_sleeper[0].created_at > 0);

    let elsewhere = store
        .reader
        .search_session_events_filtered(sessionmunch_core::SessionEventSearch {
            query: "gryphonlatch".into(),
            limit: 10,
            machine: Some("titan".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(elsewhere.is_empty());

    let future = store
        .reader
        .search_session_events_filtered(sessionmunch_core::SessionEventSearch {
            query: "gryphonlatch".into(),
            limit: 10,
            since_micros: Some(i64::MAX - 1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(future.is_empty(), "since filter excludes older events");

    let wrong_harness = store
        .reader
        .search_session_events_filtered(sessionmunch_core::SessionEventSearch {
            query: "gryphonlatch".into(),
            limit: 10,
            harness: Some("codex".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(wrong_harness.is_empty());
}

#[tokio::test]
async fn event_search_applies_the_session_owner_rule() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let alice = SessionId::new();
    store
        .writer
        .begin_session_with_provenance(new_session(ws, proj, alice), SessionProvenance::default())
        .await
        .unwrap();
    store
        .writer
        .append_session_events(
            alice,
            vec![event(
                "a1",
                WorkstreamEventKind::ToolCall,
                "rotate the moonpetal key",
            )],
        )
        .await
        .unwrap();
    let search = |owner| sessionmunch_core::SessionEventSearch {
        query: "moonpetal".into(),
        limit: 10,
        owner,
        ..Default::default()
    };
    let owner_of = |key: &str| Some(sessionmunch_core::OwnerFilter::User(key.into()));
    assert_eq!(
        store
            .reader
            .search_session_events_filtered(search(owner_of("user:alice")))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .reader
            .search_session_events_filtered(search(owner_of("user:bob")))
            .await
            .unwrap()
            .is_empty(),
        "another operator's session events stay private"
    );
    assert!(
        store
            .reader
            .search_session_events_filtered(search(Some(
                sessionmunch_core::OwnerFilter::Unattributed
            )))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .reader
            .search_session_events_filtered(search(None))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_prompt_titled_with_itself_is_stored_once() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();
    store
        .writer
        .begin_session_with_provenance(
            new_session(ws, proj, session_id),
            SessionProvenance::default(),
        )
        .await
        .unwrap();
    store
        .writer
        .insert_observation(observation(
            session_id,
            ws,
            proj,
            sessionmunch_core::ObservationKind::UserPrompt,
            "fix the ledger",
            "fix the ledger please",
        ))
        .await
        .unwrap();
    let events = store.reader.session_events(session_id, 10).await.unwrap();
    assert_eq!(events[0].content, "fix the ledger please");
}

#[tokio::test]
async fn ledger_events_attach_to_an_existing_session_whatever_scope_the_importer_guessed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let other_proj = store
        .writer
        .get_or_create_project(ws, "guessed-elsewhere".to_string(), None)
        .await
        .unwrap();
    let session_id = SessionId::new();
    store
        .writer
        .begin_session_with_provenance(
            new_session(ws, proj, session_id),
            SessionProvenance::default(),
        )
        .await
        .unwrap();

    // Same session, different guessed project, no owner named: attaches.
    let mut guessed = new_session(ws, other_proj, session_id);
    guessed.actor_user = None;
    store
        .writer
        .begin_session_with_provenance(guessed.clone(), SessionProvenance::default())
        .await
        .expect("scope is not identity");
    store
        .writer
        .append_session_events(
            session_id,
            vec![event(
                "late",
                WorkstreamEventKind::ToolCall,
                "imported later",
            )],
        )
        .await
        .unwrap();
    let hits = store
        .reader
        .search_session_events("imported".into(), 10)
        .await
        .unwrap();
    assert_eq!(
        hits[0].project.as_deref(),
        Some("shared-app"),
        "kept its hook scope"
    );

    // A different harness or a different named owner is a real collision.
    let mut other_agent = guessed.clone();
    other_agent.agent_kind = AgentKind::Codex;
    assert!(matches!(
        store
            .writer
            .begin_session_with_provenance(other_agent, SessionProvenance::default())
            .await,
        Err(sessionmunch_store::StoreError::SessionCollision)
    ));
    let mut other_owner = guessed;
    other_owner.actor_user = Some("user:bob".into());
    assert!(matches!(
        store
            .writer
            .begin_session_with_provenance(other_owner, SessionProvenance::default())
            .await,
        Err(sessionmunch_store::StoreError::SessionCollision)
    ));
}

#[tokio::test]
async fn a_second_machine_cannot_relabel_where_a_session_ran() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();
    let from = |machine: &str| SessionProvenance {
        machine_id: Some(machine.into()),
        source: SessionSource::Import,
        ..SessionProvenance::default()
    };
    store
        .writer
        .begin_session_with_provenance(new_session(ws, proj, session_id), from("titan"))
        .await
        .unwrap();
    let mut first = event("e1", WorkstreamEventKind::ToolCall, "lanternmoss build");
    first.metadata = serde_json::json!({ "machine": "titan" });
    store
        .writer
        .append_session_events(session_id, vec![first])
        .await
        .unwrap();
    store
        .writer
        .begin_session_with_provenance(new_session(ws, proj, session_id), from("sleeper"))
        .await
        .unwrap();
    let mut second = event("e2", WorkstreamEventKind::ToolCall, "lanternmoss copied");
    second.metadata = serde_json::json!({ "machine": "sleeper" });
    store
        .writer
        .append_session_events(session_id, vec![second])
        .await
        .unwrap();
    let on = |machine: &str| sessionmunch_core::SessionEventSearch {
        query: "lanternmoss".into(),
        limit: 10,
        machine: Some(machine.into()),
        ..Default::default()
    };
    let titan = store
        .reader
        .search_session_events_filtered(on("titan"))
        .await
        .unwrap();
    assert_eq!(titan.len(), 1);
    assert_eq!(
        titan[0].machine_id.as_deref(),
        Some("titan"),
        "first writer wins"
    );
    let sleeper = store
        .reader
        .search_session_events_filtered(on("sleeper"))
        .await
        .unwrap();
    assert_eq!(
        sleeper.len(),
        1,
        "per-event origin still answers 'on sleeper'"
    );
    assert_eq!(sleeper[0].event_id, "e2");
}

fn visible(id: &str, kind: WorkstreamEventKind, role: &str, text: &str) -> NewSessionEvent {
    NewSessionEvent {
        event_id: id.to_string(),
        kind,
        role: Some(role.into()),
        content: text.to_string(),
        occurred_at: None,
        source: SessionSource::Import,
        metadata: serde_json::json!({"capture": "export"}),
    }
}

/// Wire pagination oracle: 1002 eligible turns plus interleaved ineligible
/// rows after a fixed checkpoint, paged with a 1000-row scan bound, return
/// every eligible turn exactly once in insertion order with a final scanned
/// watermark; never inferred from the newest 1000.
#[tokio::test]
async fn visible_turn_pages_are_lossless_across_the_scan_bound() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();
    let mut session = new_session(ws, proj, session_id);
    session.actor_user = None;
    store
        .writer
        .begin_session_with_provenance(session, SessionProvenance::default())
        .await
        .unwrap();
    let mut events = Vec::new();
    for i in 0..1002 {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        events.push(visible(
            &format!("m{i}"),
            WorkstreamEventKind::Message,
            role,
            "same text",
        ));
        if i == 500 {
            events.push(visible(
                "tool",
                WorkstreamEventKind::ToolResult,
                "tool",
                "x",
            ));
            events.push(visible("sys", WorkstreamEventKind::Message, "system", "x"));
        }
    }
    store
        .writer
        .append_session_events(session_id, events)
        .await
        .unwrap();
    let owner = sessionmunch_core::OwnerFilter::Unattributed;
    let mut cursor: Option<(i64, String)> = None;
    let mut seen = Vec::new();
    let mut pages = 0;
    loop {
        let page = store
            .reader
            .visible_turns_after(session_id, ws, proj, owner.clone(), cursor.clone(), 5_000)
            .await
            .unwrap()
            .unwrap();
        pages += 1;
        assert_eq!(page.status, sessionmunch_store::VisibleTurnPageStatus::Ok);
        assert!(page.scanned_through - cursor.as_ref().map_or(0, |c| c.0) <= 1000);
        seen.extend(page.turns.iter().map(|t| t.event_id.clone()));
        cursor = Some((page.scanned_through, page.scanned_event_id.clone().unwrap()));
        if page.complete {
            assert_eq!(page.high_water, 1004);
            assert_eq!(page.missing_in_range, 0);
            break;
        }
    }
    assert_eq!(pages, 2);
    let expected: Vec<String> = (0..1002).map(|i| format!("m{i}")).collect();
    assert_eq!(seen, expected, "every eligible turn exactly once, in order");
    // Caught up: an empty, complete page at the same watermark.
    let idle = store
        .reader
        .visible_turns_after(session_id, ws, proj, owner, cursor, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(idle.turns.is_empty() && idle.complete);
}

/// Purge and restore are detected: deleting the anchor row resets, deleted
/// rows inside a scanned range are counted, a missing prefix is flagged, and
/// another owner cannot read the session.
#[tokio::test]
async fn visible_turn_cursor_detects_purge_gap_and_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, proj) = scope(&store).await;
    let session_id = SessionId::new();
    store
        .writer
        .begin_session_with_provenance(
            new_session(ws, proj, session_id),
            SessionProvenance::default(),
        )
        .await
        .unwrap();
    let events = (1..=5)
        .map(|i| {
            visible(
                &format!("e{i}"),
                WorkstreamEventKind::Message,
                "assistant",
                "t",
            )
        })
        .collect();
    store
        .writer
        .append_session_events(session_id, events)
        .await
        .unwrap();
    let alice = sessionmunch_core::OwnerFilter::User("user:alice".into());
    let bob = sessionmunch_core::OwnerFilter::User("user:bob".into());
    assert!(
        store
            .reader
            .visible_turns_after(session_id, ws, proj, bob, None, 10)
            .await
            .unwrap()
            .is_none()
    );
    {
        let conn =
            rusqlite::Connection::open(tmp.path().join("db").join(sessionmunch_store::DB_FILENAME))
                .unwrap();
        conn.execute(
            "DELETE FROM session_events WHERE session_id = ?1 AND sequence IN (1, 3)",
            rusqlite::params![session_id.as_bytes()],
        )
        .unwrap();
    }
    let fresh = store
        .reader
        .visible_turns_after(session_id, ws, proj, alice.clone(), None, 10)
        .await
        .unwrap()
        .unwrap();
    assert!(fresh.gap_before_oldest);
    assert_eq!(fresh.oldest_available, 2);
    assert_eq!(fresh.missing_in_range, 2);
    assert_eq!(fresh.turns.len(), 3);
    let reset = store
        .reader
        .visible_turns_after(
            session_id,
            ws,
            proj,
            alice.clone(),
            Some((3, "e3".into())),
            10,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reset.status,
        sessionmunch_store::VisibleTurnPageStatus::Reset
    );
    assert!(reset.turns.is_empty());
    let resumed = store
        .reader
        .visible_turns_after(session_id, ws, proj, alice, Some((2, "e2".into())), 10)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.missing_in_range, 1);
    assert_eq!(
        resumed
            .turns
            .iter()
            .map(|t| t.event_id.as_str())
            .collect::<Vec<_>>(),
        vec!["e4", "e5"]
    );
}

#[tokio::test]
async fn event_search_covers_exactly_the_requested_scopes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    let (ws, first) = scope(&store).await;
    let mut projects = vec![first];
    for name in ["second", "outside"] {
        projects.push(
            store
                .writer
                .get_or_create_project(ws, name, None)
                .await
                .unwrap(),
        );
    }
    for (index, proj) in projects.iter().enumerate() {
        let session = SessionId::new();
        store
            .writer
            .begin_session_with_provenance(
                new_session(ws, *proj, session),
                SessionProvenance::default(),
            )
            .await
            .unwrap();
        // More words dilute the match, so project order is rank order.
        let content = format!("moonpetal{}", " padding".repeat(index * 20));
        store
            .writer
            .append_session_events(
                session,
                vec![event("e1", WorkstreamEventKind::Message, &content)],
            )
            .await
            .unwrap();
    }
    let search = |scopes: Vec<_>, limit| {
        let reader = store.reader.clone();
        async move {
            let hits = reader
                .search_session_events_filtered(sessionmunch_core::SessionEventSearch {
                    query: "moonpetal".into(),
                    limit,
                    scopes,
                    // Every optional filter bound, so a shifted placeholder fails here.
                    harness: Some("hermes".into()),
                    since_micros: Some(0),
                    until_micros: Some(i64::MAX),
                    owner: Some(sessionmunch_core::OwnerFilter::User("user:alice".into())),
                    ..Default::default()
                })
                .await
                .unwrap();
            hits.iter()
                .map(|h| h.project_id.unwrap())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(search(Vec::new(), 10).await, projects);
    assert_eq!(
        search(vec![(ws, projects[1]), (ws, projects[0])], 10).await,
        projects[..2]
    );
    assert_eq!(search(vec![(ws, projects[1])], 10).await, [projects[1]]);
    assert_eq!(
        search(vec![(ws, projects[1]), (ws, projects[0])], 1).await,
        [projects[0]]
    );
}
