//! Single-writer SQLite actor.
//!
//! Every mutating SQL statement flows through one dedicated OS thread that
//! owns the writer [`rusqlite::Connection`]. Each [`WriterHandle`] method
//! sends that thread a closure over an mpsc channel and gets the result back
//! through a `oneshot`. This eliminates the `database is locked` failure mode
//! that bit cognee (#2717): there is exactly one writer at all times, by
//! construction.

use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use rusqlite::Connection;
use sessionmunch_core::{
    AgentKind, ApiCredentialId, HandoffAcceptance, HandoffId, IdentityKey, ManagedRunId,
    NewHandoff, NewObservation, NewPage, NewSession, NewSessionEvent, NewUser, ObservationId,
    OwnerFilter, PageId, PagePath, ProjectId, Sanitized, SessionId, SessionProvenance, UserId,
    UserRole, WorkspaceId,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::api_credentials;
use crate::auto_improve::{
    ApproveAutoImproveProposal, ApproveAutoImproveProposalResult, FailAutoImproveProposal,
    RejectAutoImproveProposal, StageAutoImproveRun, StagedAutoImproveRun,
    StagedAutoImproveRunReport,
};
use crate::error::{StoreError, StoreResult};
use crate::ops::{
    self, AdmittedSession, DeleteWorkspaceSummary, EmbeddingWrite, HookSessionAdmission,
    IngestObservationOutcome, LifecycleOnlyEndOutcome, MoveSessionSummary, MoveSummary,
    ObservationPruneOutcome, PagesMode, PassageEmbeddingWrite, PurgeSummary, ReorgSummary,
};
use crate::session_consolidation::SessionConsolidationJob;
use crate::users::{self, TOKEN_HASH_LEN};
use crate::web_sessions::{self, WebSession};
use crate::workstream::{
    FinishWorkstreamRun, FinishedWorkstreamRun, PrepareWorkstreamRun, PreparedWorkstreamRun,
    RenameWorkstream, RenamedWorkstream,
};

/// Result of atomically claiming the startup context assembled for one hook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartupContextAcceptance {
    /// The requested single-use handoff changed from open to accepted.
    pub handoff_accepted: bool,
    /// The requested managed synchronization packet changed to delivered.
    pub managed_context_accepted: bool,
}

/// One write, run on the writer thread with exclusive use of the connection.
type Write = Box<dyn FnOnce(&mut Connection) + Send>;

enum WriteCmd {
    Run(Write),
    Shutdown,
}

/// Cheap, cloneable handle that submits commands to the writer.
#[derive(Clone)]
pub struct WriterHandle {
    inner: Arc<WriterInner>,
}

struct WriterInner {
    tx: mpsc::Sender<WriteCmd>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl WriterHandle {
    /// Take ownership of `conn` and spawn the writer thread.
    pub(crate) fn spawn(conn: Connection) -> Self {
        let (tx, rx) = mpsc::channel(1024);
        let handle = thread::Builder::new()
            .name("sessionmunch-writer".into())
            .spawn(move || writer_loop(conn, rx))
            .expect("spawn writer thread");

        Self {
            inner: Arc::new(WriterInner {
                tx,
                join: Mutex::new(Some(handle)),
            }),
        }
    }

    /// Resolve a workspace by name, creating it atomically if missing.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from [`ops::get_or_create_workspace`].
    pub async fn get_or_create_workspace(
        &self,
        name: impl Into<String>,
    ) -> StoreResult<WorkspaceId> {
        let name = name.into();
        self.run("get_or_create_workspace", move |conn| {
            ops::get_or_create_workspace(conn, &name)
        })
        .await
    }

    /// Resolve a project by `(workspace_id, name)`, creating it atomically
    /// if missing.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from [`ops::get_or_create_project`].
    pub async fn get_or_create_project(
        &self,
        workspace_id: WorkspaceId,
        name: impl Into<String>,
        repo_path: Option<String>,
    ) -> StoreResult<ProjectId> {
        let name = name.into();
        self.run("get_or_create_project", move |conn| {
            ops::get_or_create_project(conn, &workspace_id, &name, repo_path.as_deref())
        })
        .await
    }

    /// Assert that a project still belongs to the supplied workspace.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the `(workspace_id, project_id)`
    /// pair is stale, [`StoreError::WriterClosed`] if the actor has shut down,
    /// or propagates the SQL error.
    pub async fn ensure_project_workspace(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
    ) -> StoreResult<()> {
        self.run("ensure_project_workspace", move |conn| {
            ops::ensure_project_workspace(conn, &workspace_id, &project_id)
        })
        .await
    }

    /// Insert a workspace with an **explicit id** (idempotent). Used by
    /// `reindex` to recreate a scope under the id recovered from the wiki
    /// directory name. See [`ops::ensure_workspace_with_id`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn ensure_workspace_with_id(
        &self,
        id: WorkspaceId,
        name: impl Into<String>,
    ) -> StoreResult<()> {
        let name = name.into();
        self.run("ensure_workspace_with_id", move |conn| {
            ops::ensure_workspace_with_id(conn, id, &name)
        })
        .await
    }

    /// Insert a project with an **explicit id** under `workspace_id`
    /// (idempotent). See [`ops::ensure_project_with_id`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn ensure_project_with_id(
        &self,
        id: ProjectId,
        workspace_id: WorkspaceId,
        name: impl Into<String>,
        repo_path: Option<String>,
    ) -> StoreResult<()> {
        let name = name.into();
        self.run("ensure_project_with_id", move |conn| {
            ops::ensure_project_with_id(conn, id, workspace_id, &name, repo_path.as_deref())
        })
        .await
    }

    /// Whether the scope was purged by `purge_project` / `delete_workspace` and
    /// tombstoned. `reindex` consults this before recreating a scope from
    /// on-disk `_meta.md` so a purge that crashed before its files were removed
    /// cannot be silently undone (#607). Routed through the writer actor
    /// because it owns the connection and is always present.
    pub async fn scope_is_purged(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
    ) -> StoreResult<bool> {
        self.run("scope_is_purged", move |conn| {
            ops::scope_is_purged(conn, &workspace_id, &project_id)
        })
        .await
    }

    /// Session ids tombstoned by `purge_session` in this scope. The wiki
    /// reindex consults these so a purge whose page-file removal did not
    /// complete cannot be undone by the next pass (#701). Loaded once per
    /// directory per pass, not once per page. Routed through the writer actor
    /// for the same reason [`Self::scope_is_purged`] is.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn purged_session_ids(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
    ) -> StoreResult<Vec<SessionId>> {
        self.run("purged_session_ids", move |conn| {
            ops::purged_session_ids(conn, &workspace_id, &project_id)
        })
        .await
    }

    /// Durably record one completed bootstrap chunk's output, keyed by a
    /// fingerprint of the run's inputs (#621). See
    /// [`crate::ops::record_bootstrap_chunk`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn record_bootstrap_chunk(
        &self,
        fingerprint: String,
        chunk_index: u32,
        pages_json: String,
        rationale: String,
    ) -> StoreResult<()> {
        self.run("record_bootstrap_chunk", move |conn| {
            ops::record_bootstrap_chunk(conn, &fingerprint, chunk_index, &pages_json, &rationale)
        })
        .await
    }

    /// Load every recorded chunk for `fingerprint`, ordered by chunk index.
    /// See [`crate::ops::load_bootstrap_progress`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn load_bootstrap_progress(
        &self,
        fingerprint: String,
    ) -> StoreResult<Vec<ops::BootstrapChunkRecord>> {
        self.run("load_bootstrap_progress", move |conn| {
            ops::load_bootstrap_progress(conn, &fingerprint)
        })
        .await
    }

    /// Delete every recorded chunk for `fingerprint`. Call once a bootstrap
    /// run completes successfully. See [`crate::ops::clear_bootstrap_progress`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn clear_bootstrap_progress(&self, fingerprint: String) -> StoreResult<()> {
        self.run("clear_bootstrap_progress", move |conn| {
            ops::clear_bootstrap_progress(conn, &fingerprint)
        })
        .await
    }

    /// Begin a session (idempotent on the supplied id).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn begin_session(&self, session: NewSession) -> StoreResult<()> {
        self.run("begin_session", move |conn| {
            ops::begin_session(conn, &session)
        })
        .await
    }

    /// Begin a session with promoted provenance written best-effort.
    ///
    /// Idempotent on the supplied id; a second call with the same id keeps the
    /// row as-is while writing any provenance the caller supplies.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn begin_session_with_provenance(
        &self,
        session: NewSession,
        provenance: SessionProvenance,
    ) -> StoreResult<()> {
        self.run("begin_session_with_provenance", move |conn| {
            crate::session_events::begin_session_with_provenance(conn, &session, &provenance)
        })
        .await
    }

    /// Replace the cached AI summary-job answers of one session with `jobs`
    /// (`(job_id, model, fields_json)`), in one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn replace_session_summary_jobs(
        &self,
        session_id: SessionId,
        jobs: Vec<(String, String, String)>,
    ) -> StoreResult<()> {
        self.run("replace_session_summary_jobs", move |conn| {
            crate::session_events::replace_summary_jobs(conn, &session_id, &jobs)
        })
        .await
    }

    /// Save one accepted AI summary-job answer (`(job_id, model,
    /// fields_json)`) for a session, replacing any earlier answer to the same
    /// job, so a restart resumes a long session instead of re-asking it.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn save_session_summary_job(
        &self,
        session_id: SessionId,
        job: (String, String, String),
    ) -> StoreResult<()> {
        self.run("save_session_summary_job", move |conn| {
            crate::session_events::save_summary_job(conn, &session_id, &job)
        })
        .await
    }

    /// Append promoted session-owned events idempotently (by stable
    /// `event_id`), returning how many rows were newly inserted.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn append_session_events(
        &self,
        session_id: SessionId,
        events: Vec<NewSessionEvent>,
    ) -> StoreResult<usize> {
        self.run("append_session_events", move |conn| {
            crate::session_events::append_session_events(conn, &session_id, &events)
        })
        .await
    }

    /// Best-effort fill of a session's provenance columns, returning whether
    /// the row existed and was updated.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn update_session_provenance(
        &self,
        session_id: SessionId,
        provenance: SessionProvenance,
    ) -> StoreResult<bool> {
        self.run("update_session_provenance", move |conn| {
            crate::session_events::update_session_provenance(conn, &session_id, &provenance)
        })
        .await
    }

    /// Mark a session ended, optionally linking its summary page, and persist
    /// the observation generation covered by this end.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn end_session(
        &self,
        session_id: SessionId,
        summary_page_id: Option<PageId>,
    ) -> StoreResult<()> {
        self.run("end_session", move |conn| {
            ops::end_session(conn, &session_id, summary_page_id.as_ref())
        })
        .await
    }

    /// Atomically end a session and insert its automatic handoff.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL/state errors.
    pub async fn end_session_with_handoff(
        &self,
        session_id: SessionId,
        summary_page_id: Option<PageId>,
        handoff: NewHandoff,
    ) -> StoreResult<HandoffId> {
        self.run("end_session_with_handoff", move |conn| {
            ops::end_session_with_handoff(conn, &session_id, summary_page_id.as_ref(), &handoff)
        })
        .await
    }

    /// Atomically end a lifecycle-only session and reopen the handoff claimed
    /// by that exact receiver, if one exists.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL/state errors.
    pub async fn end_lifecycle_only_session(
        &self,
        session_id: SessionId,
    ) -> StoreResult<LifecycleOnlyEndOutcome> {
        self.run("end_lifecycle_only_session", move |conn| {
            ops::end_lifecycle_only_session(conn, &session_id)
        })
        .await
    }

    /// Delete hollow project rows (no data of any kind) older than
    /// `min_age_days`; returns the deleted names. See
    /// [`ops::sweep_hollow_projects`].
    ///
    /// # Errors
    /// Propagates store failures.
    pub async fn sweep_hollow_projects(&self, min_age_days: u32) -> StoreResult<Vec<String>> {
        self.run("sweep_hollow_projects", move |conn| {
            ops::sweep_hollow_projects(conn, min_age_days)
        })
        .await
    }

    /// Append an observation row.
    ///
    /// Takes [`Sanitized<NewObservation>`] — the privacy strip is enforced by
    /// the type system at the store boundary, so an unsanitized observation
    /// cannot reach disk by construction ([`Sanitized::new`] is the single
    /// constructor and applies the scrub).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn insert_observation(
        &self,
        obs: Sanitized<NewObservation>,
    ) -> StoreResult<ObservationId> {
        let obs = obs.into_inner();
        self.run("insert_observation", move |conn| {
            ops::insert_observation(conn, &obs)
        })
        .await
    }

    /// Claim a keyed hook event and append its observation atomically.
    ///
    /// The outcome tells the hook router whether it inserted a new observation,
    /// must resume incomplete downstream effects, or can skip a fully completed
    /// replay. Keys are scoped to the observation's project.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn insert_observation_ingest(
        &self,
        obs: Sanitized<NewObservation>,
        ingest_key: String,
    ) -> StoreResult<IngestObservationOutcome> {
        let obs = obs.into_inner();
        self.run("insert_observation_ingest", move |conn| {
            ops::insert_observation_keyed(conn, &obs, &ingest_key)
        })
        .await
    }

    /// Atomically validate/admit a hook session and insert its observation.
    /// `captured_at` (Unix µs) is when the client captured the event; the
    /// ledger records it as the event time when plausible, else arrival time.
    pub async fn admit_hook_session_event(
        &self,
        session: NewSession,
        obs: Sanitized<NewObservation>,
        owner_filter: OwnerFilter,
        ingest_key: Option<String>,
        machine_id: Option<String>,
        captured_at: Option<i64>,
    ) -> StoreResult<HookSessionAdmission> {
        let obs = obs.into_inner();
        self.run("admit_hook_session_event", move |conn| {
            ops::admit_hook_session_event_at(
                conn,
                &session,
                &obs,
                &owner_filter,
                ingest_key.as_deref(),
                machine_id.as_deref(),
                captured_at,
            )
        })
        .await
    }

    /// Guarded hook end.
    pub async fn end_admitted_session(
        &self,
        admitted: AdmittedSession,
        summary_page_id: Option<PageId>,
    ) -> StoreResult<()> {
        self.run("end_admitted_session", move |conn| {
            ops::end_admitted_session(conn, &admitted, summary_page_id.as_ref())
        })
        .await
    }

    /// Guarded hook end plus automatic handoff.
    pub async fn end_admitted_session_with_handoff(
        &self,
        admitted: AdmittedSession,
        summary_page_id: Option<PageId>,
        handoff: NewHandoff,
    ) -> StoreResult<HandoffId> {
        self.run("end_admitted_session_with_handoff", move |conn| {
            ops::end_admitted_session_with_handoff(
                conn,
                &admitted,
                summary_page_id.as_ref(),
                &handoff,
            )
        })
        .await
    }

    /// Guarded hook lifecycle-only end.
    pub async fn end_admitted_lifecycle_only_session(
        &self,
        admitted: AdmittedSession,
    ) -> StoreResult<LifecycleOnlyEndOutcome> {
        self.run("end_admitted_lifecycle_only_session", move |conn| {
            ops::end_admitted_lifecycle_only_session(conn, &admitted)
        })
        .await
    }

    /// Mark a keyed hook event complete after all downstream effects finish.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL/state errors.
    pub async fn complete_observation_ingest(
        &self,
        project_id: ProjectId,
        ingest_key: String,
    ) -> StoreResult<()> {
        self.run("complete_observation_ingest", move |conn| {
            ops::complete_observation_ingest(conn, &project_id, &ingest_key)
        })
        .await
    }

    /// Mark a keyed hook event complete if its observation claim exists.
    ///
    /// Returns `false` for an unkeyed or unrelated duplicate recovery attempt.
    pub async fn complete_observation_ingest_if_claimed(
        &self,
        project_id: ProjectId,
        ingest_key: String,
    ) -> StoreResult<bool> {
        self.run("complete_observation_ingest_if_claimed", move |conn| {
            ops::complete_observation_ingest_if_claimed(conn, &project_id, &ingest_key)
        })
        .await
    }

    /// Persist one opt-in SessionEnd consolidation job for the current
    /// observation generation. Duplicate generations are idempotent.
    pub async fn enqueue_session_consolidation(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        session_id: SessionId,
    ) -> StoreResult<bool> {
        self.run("enqueue_session_consolidation", move |conn| {
            crate::session_consolidation::enqueue(conn, workspace_id, project_id, session_id)
        })
        .await
    }

    /// Atomically claim the oldest due SessionEnd consolidation job.
    pub async fn claim_session_consolidation(
        &self,
        now: i64,
        stale_before: i64,
    ) -> StoreResult<Option<SessionConsolidationJob>> {
        self.run("claim_session_consolidation", move |conn| {
            crate::session_consolidation::claim_next(conn, now, stale_before)
        })
        .await
    }

    /// Mark a claimed SessionEnd consolidation job complete.
    pub async fn complete_session_consolidation(
        &self,
        job: SessionConsolidationJob,
    ) -> StoreResult<()> {
        self.run("complete_session_consolidation", move |conn| {
            crate::session_consolidation::complete(conn, &job)
        })
        .await
    }

    /// Record a failed SessionEnd consolidation attempt.
    pub async fn fail_session_consolidation(
        &self,
        job: SessionConsolidationJob,
        error: String,
        retry_at: Option<i64>,
    ) -> StoreResult<()> {
        self.run("fail_session_consolidation", move |conn| {
            crate::session_consolidation::fail(conn, &job, &error, retry_at)
        })
        .await
    }

    /// Return an in-flight SessionEnd consolidation job to the durable queue.
    pub async fn release_session_consolidation(
        &self,
        job: SessionConsolidationJob,
    ) -> StoreResult<()> {
        self.run("release_session_consolidation", move |conn| {
            crate::session_consolidation::release(conn, &job)
        })
        .await
    }

    /// Insert a new handoff in `open` state.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn insert_handoff(&self, handoff: NewHandoff) -> StoreResult<HandoffId> {
        self.run("insert_handoff", move |conn| {
            ops::insert_handoff(conn, &handoff)
        })
        .await
    }

    /// Mark a handoff accepted by the given agent / session.
    ///
    /// Returns whether this call is the one that claimed it; `false` means the
    /// row was already taken, does not belong to the expected workspace and
    /// project, or its owner does not admit this caller. The body must not reach
    /// the agent on `false`. `receiving_cwd` is where the claiming session is
    /// starting, and bounds the sweep of superseded automatic handoffs.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn accept_handoff(&self, acceptance: HandoffAcceptance) -> StoreResult<bool> {
        self.run("accept_handoff", move |conn| {
            ops::accept_handoff(conn, &acceptance)
        })
        .await
    }

    /// Expire every open handoff in one scope, optionally only those older
    /// than `older_than_us`. Returns how many changed.
    ///
    /// Unlike the automatic sweep this does not spare manual or
    /// different-directory handoffs: those are precisely what a leftover
    /// backlog is made of. It is a state change, not a delete — the summary
    /// and provenance survive.
    ///
    /// # Errors
    /// [`StoreError::WriterClosed`], or a propagated SQL error.
    pub async fn expire_open_handoffs(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        owner_filter: OwnerFilter,
        older_than_us: Option<i64>,
        author_id: Option<sessionmunch_core::UserId>,
    ) -> StoreResult<u64> {
        self.run("expire_open_handoffs", move |conn| {
            ops::expire_open_handoffs(
                conn,
                &workspace_id,
                &project_id,
                &owner_filter,
                older_than_us,
                author_id,
            )
        })
        .await
    }

    /// Record that an embed attempt on `page_id` did not produce an
    /// embedding, so a failed or skipped page is attributable afterwards
    /// rather than only in container logs (#528).
    ///
    /// Success records nothing — that is already implied by a
    /// `page_embeddings` row — so the common path pays no extra write.
    ///
    /// # Errors
    /// [`StoreError::WriterClosed`], or a propagated SQL error.
    pub async fn record_embed_failure(
        &self,
        page_id: PageId,
        outcome: crate::ops::EmbedOutcome,
        detail: Option<String>,
    ) -> StoreResult<()> {
        self.run("record_embed_failure", move |conn| {
            ops::record_embed_failure(conn, &page_id, outcome, detail.as_deref())
        })
        .await
    }

    /// Mark an open handoff expired so it will no longer be consumed.
    ///
    /// Returns `true` when an open handoff was changed, `false` when the id was
    /// already accepted/expired, outside the expected workspace and project,
    /// or missing.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn cancel_handoff(
        &self,
        handoff_id: HandoffId,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        owner_filter: OwnerFilter,
    ) -> StoreResult<bool> {
        self.run("cancel_handoff", move |conn| {
            ops::cancel_handoff(conn, &handoff_id, &workspace_id, &project_id, &owner_filter)
        })
        .await
    }

    /// Store (or replace) the embedding for one page (M9).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn store_embedding(
        &self,
        page_id: PageId,
        vector_bytes: Vec<u8>,
        provider: String,
        model: String,
        dim: u32,
    ) -> StoreResult<()> {
        self.run("store_embedding", move |conn| {
            ops::store_embedding(conn, &page_id, &vector_bytes, &provider, &model, dim)
        })
        .await
    }

    /// Store or replace a batch of embeddings in one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn store_embeddings(&self, embeddings: Vec<EmbeddingWrite>) -> StoreResult<()> {
        self.run("store_embeddings", move |conn| {
            ops::store_embeddings(conn, &embeddings)
        })
        .await
    }

    /// Store or replace a batch of L0 abstract embeddings
    /// (`page_abstract_embeddings`) in one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn store_abstract_embeddings(
        &self,
        embeddings: Vec<EmbeddingWrite>,
    ) -> StoreResult<()> {
        self.run("store_abstract_embeddings", move |conn| {
            ops::store_abstract_embeddings(conn, &embeddings)
        })
        .await
    }

    /// Store or replace a batch of passage embeddings in one SQLite transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn store_passage_embeddings(
        &self,
        embeddings: Vec<PassageEmbeddingWrite>,
    ) -> StoreResult<()> {
        self.run("store_passage_embeddings", move |conn| {
            ops::store_passage_embeddings(conn, &embeddings)
        })
        .await
    }

    /// Remove a page's L0 abstract embedding row (`page_abstract_embeddings`),
    /// if any. Called when a page is rewritten without its frontmatter
    /// `abstract:` so the abstract stream never ranks a line the page no
    /// longer carries.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn delete_abstract_embedding(&self, page_id: PageId) -> StoreResult<()> {
        self.run("delete_abstract_embedding", move |conn| {
            ops::delete_abstract_embedding(conn, &page_id)
        })
        .await
    }

    /// Remove embedding rows in a workspace/project scope whose triple does not match the configured provider/model/dim.
    ///
    /// Used when re-embedding after a model migration (e.g. Gemini → OpenRouter).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn delete_stale_page_embeddings(
        &self,
        workspace_id: WorkspaceId,
        project_id: Option<ProjectId>,
        provider: String,
        model: String,
        dim: u32,
    ) -> StoreResult<u64> {
        self.run("delete_stale_page_embeddings", move |conn| {
            ops::delete_stale_page_embeddings(
                conn,
                &workspace_id,
                project_id.as_ref(),
                &provider,
                &model,
                dim,
            )
        })
        .await
    }

    /// Bump access counters for a set of pages (M8 reinforcement term).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn bump_access(&self, page_ids: Vec<PageId>) -> StoreResult<()> {
        self.bump_access_for_actor(page_ids, None).await
    }

    /// Bump shared access counters and record each identified operator once per
    /// page for the optional access-breadth retention term.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn bump_access_for_actor(
        &self,
        page_ids: Vec<PageId>,
        actor: Option<IdentityKey>,
    ) -> StoreResult<()> {
        self.run("bump_access_for_pages", move |conn| {
            ops::bump_access_for_pages_for_actor(conn, &page_ids, actor.as_ref())
        })
        .await
    }

    /// Fold buffered per-client MCP tool-call counts into their
    /// `(client, day)` buckets. Entries are deltas, not totals. Labels must
    /// already be normalized; each UTC day retains a bounded number of named
    /// clients and folds later names into the stable overflow bucket.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`], rejects malformed labels with
    /// [`StoreError::InvalidState`], or propagates SQL errors.
    pub async fn bump_client_activity(
        &self,
        entries: Vec<(String, i64, u32, u32)>,
    ) -> StoreResult<()> {
        self.run("bump_client_activity", move |conn| {
            ops::bump_client_activity(conn, &entries)
        })
        .await
    }

    /// Rebuild the section/passage index for all latest pages in a
    /// scope in bounded batches. Returns the number of pages processed.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn backfill_sections(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        batch_size: usize,
    ) -> StoreResult<u64> {
        self.run("backfill_sections", move |conn| {
            ops::backfill_sections(conn, &workspace_id, &project_id, batch_size)
        })
        .await
    }

    /// Record one explicit feedback signal for a page and update its
    /// derived salience. Returns `None` when the path has no latest
    /// version in that scope.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_page_feedback(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        path: PagePath,
        kind: sessionmunch_core::FeedbackKind,
        reason: Option<String>,
        author_id: Option<sessionmunch_core::UserId>,
        params: crate::decay::DecayParams,
    ) -> StoreResult<Option<(PageId, f64)>> {
        self.run("record_page_feedback", move |conn| {
            ops::record_page_feedback(
                conn,
                workspace_id,
                project_id,
                &path,
                kind,
                reason.as_deref(),
                author_id,
                &params,
            )
        })
        .await
    }

    /// Tombstone the expected latest page identified by the forget sweep.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn soft_delete_for_decay_if_latest(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        path: PagePath,
        expected_latest_id: PageId,
    ) -> StoreResult<bool> {
        self.run("soft_delete_for_decay_if_latest", move |conn| {
            ops::soft_delete_for_decay_if_latest(
                conn,
                workspace_id,
                project_id,
                &path,
                expected_latest_id,
            )
        })
        .await
    }

    /// Permanently delete one eligible decay tombstone and its ancestry chain.
    /// The expected latest-page state is checked in the same transaction so a
    /// page recreated at the same path cannot be removed accidentally.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    #[allow(clippy::too_many_arguments)]
    pub async fn hard_delete_decayed_page_chain(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        path: PagePath,
        tombstone_id: PageId,
        expected_latest_id: Option<PageId>,
        cutoff_us: i64,
    ) -> StoreResult<usize> {
        self.run("hard_delete_decayed_page_chain", move |conn| {
            ops::hard_delete_decayed_page_chain(
                conn,
                workspace_id,
                project_id,
                &path,
                tombstone_id,
                expected_latest_id,
                cutoff_us,
            )
        })
        .await
    }

    /// Delete one bounded batch of raw observations whose session was already
    /// consolidated into a live summary page, repairing the session end
    /// watermark in the same transaction.
    ///
    /// One batch is one transaction and one mailbox message, so a multi-million
    /// row prune never holds the write lock across the whole run — every other
    /// pending write interleaves between batches.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn prune_consolidated_observations(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        cutoff_us: i64,
        batch: usize,
    ) -> StoreResult<ObservationPruneOutcome> {
        self.run("prune_consolidated_observations", move |conn| {
            ops::prune_consolidated_observations(conn, workspace_id, project_id, cutoff_us, batch)
        })
        .await
    }

    /// NULL out catch-all project `repo_path` rows so existing installs
    /// self-heal on upgrade: the broad sentinels (`$HOME` and the filesystem
    /// root) plus any path that exists locally but is not a git work-tree
    /// root. Idempotent; returns the number of rows healed.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] or propagates SQL errors.
    pub async fn heal_catch_all_repo_paths(&self, home: Option<String>) -> StoreResult<u64> {
        self.run("heal_catch_all_repo_paths", move |conn| {
            ops::heal_catch_all_repo_paths(conn, home.as_deref())
        })
        .await
    }

    /// Delete a project's rows in one atomic transaction. Logical unless
    /// `compaction` is [`ops::Compaction::Reclaim`].
    ///
    /// ON DELETE CASCADE propagates the delete through pages, sessions,
    /// observations, handoffs, and page_embeddings automatically. The
    /// returned [`PurgeSummary`] includes pre-delete row counts and
    /// the distinct page paths that the caller must remove from disk.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from the purge transaction.
    pub async fn purge_project(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        label: impl Into<String>,
        author_id: Option<sessionmunch_core::UserId>,
        force: bool,
        compaction: crate::ops::Compaction,
    ) -> StoreResult<PurgeSummary> {
        let label = label.into();
        self.run("purge_project", move |conn| {
            ops::purge_project(
                conn,
                &workspace_id,
                &project_id,
                &label,
                author_id,
                force,
                compaction,
            )
        })
        .await
    }

    /// Delete one session by id, with everything derived from it, inside a
    /// single `(workspace, project)` scope.
    ///
    /// Scope is enforced in the store: a session that does not belong to the
    /// named workspace and project is [`StoreError::NotFound`] and nothing is
    /// deleted. See [`ops::purge_session`] for what is and is not removed —
    /// in particular, handoffs this session *accepted* are left alone.
    ///
    /// Server callers must go through `Wiki::purge_session` instead, which
    /// holds the wiki mutation guard across this deletion and the page-file
    /// cleanup. Calling this directly commits the rows with no guard, so a
    /// watcher reindex can reinsert the page before the file is removed (#653).
    ///
    /// # Errors
    /// [`StoreError::NotFound`] when the session is absent from that scope,
    /// [`StoreError::WriterClosed`], or a propagated SQL error.
    pub async fn purge_session(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        session_id: SessionId,
        author_id: Option<sessionmunch_core::UserId>,
        compaction: crate::ops::Compaction,
    ) -> StoreResult<crate::ops::PurgeSessionSummary> {
        self.run("purge_session", move |conn| {
            ops::purge_session(
                conn,
                workspace_id,
                project_id,
                session_id,
                author_id,
                compaction,
            )
        })
        .await
    }

    /// Delete a workspace and, via the `workspace_id` cascade, every project /
    /// page / session under it. Refuses a non-empty workspace unless `force`.
    ///
    /// # Errors
    /// [`StoreError::WorkspaceNotEmpty`] when it still holds projects and
    /// `force` is false; [`StoreError::NotFound`] when the workspace is absent;
    /// [`StoreError::WriterClosed`] if the actor has shut down.
    pub async fn delete_workspace(
        &self,
        workspace_id: WorkspaceId,
        force: bool,
        compaction: crate::ops::Compaction,
    ) -> StoreResult<DeleteWorkspaceSummary> {
        self.run("delete_workspace", move |conn| {
            ops::delete_workspace(conn, &workspace_id, force, compaction)
        })
        .await
    }

    /// Reclaim free pages on demand, deleting nothing.
    ///
    /// Runs through the writer actor like every other exclusive operation, so
    /// it cannot overlap a write: `VACUUM` takes an exclusive lock and would
    /// otherwise contend with one.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from the rebuild or `VACUUM`.
    pub async fn compact(&self) -> StoreResult<crate::ops::CompactSummary> {
        self.run("compact", ops::compact).await
    }

    /// Rename a workspace (column-only; the on-disk dir is UUID-keyed).
    ///
    /// # Errors
    /// [`StoreError::WorkspaceNameTaken`] / [`StoreError::InvalidWorkspaceName`]
    /// / [`StoreError::NotFound`] / [`StoreError::WriterClosed`].
    pub async fn rename_workspace(
        &self,
        workspace_id: WorkspaceId,
        new_name: impl Into<String>,
    ) -> StoreResult<()> {
        let new_name = new_name.into();
        self.run("rename_workspace", move |conn| {
            ops::rename_workspace(conn, &workspace_id, &new_name)
        })
        .await
    }

    /// Re-stamp a project's `workspace_id` to `to_workspace` across every
    /// domain table in one transaction, keeping the same `project_id`. This is
    /// the lossless cross-workspace move: pages, sessions, observations and
    /// supersession history all follow. The destination workspace row must
    /// already exist; the caller renames the on-disk dir afterwards.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down,
    /// [`StoreError::NotFound`] if the project is absent from the source
    /// workspace, or propagates the SQL error (e.g. a
    /// `UNIQUE(workspace_id, name)` collision when the destination already
    /// holds a same-named project — the caller routes that merge case to
    /// copy+purge instead).
    pub async fn move_project_workspace(
        &self,
        project_id: ProjectId,
        from_workspace: WorkspaceId,
        to_workspace: WorkspaceId,
    ) -> StoreResult<MoveSummary> {
        self.run("move_project_workspace", move |conn| {
            ops::move_project_workspace(conn, &project_id, &from_workspace, &to_workspace)
        })
        .await
    }

    /// Re-stamp one session, its observations, the handoffs it produced, its
    /// consolidation jobs, auto-improve runs and scheduler claim, and its
    /// `sessions/<id>.md` page (per `pages`) into
    /// `(target_workspace, target_project)` in one transaction. With
    /// `commit = false` the transaction is rolled back after counting, so the
    /// summary is an exact dry run. The target project must already exist;
    /// the caller moves the on-disk page file afterwards. `author_id` is the
    /// operator recorded on the audit row. A target equal to the session
    /// row's own scope re-homes only the rows still lying elsewhere
    /// (`session_moved = false`); see [`ops::move_session`].
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down,
    /// [`StoreError::NotFound`] if the session or the target project is
    /// absent, [`StoreError::PagePathTaken`] when [`PagesMode::Move`] would
    /// collide with a latest page in the target scope, or propagates the SQL
    /// error.
    pub async fn move_session(
        &self,
        session_id: SessionId,
        target_workspace: WorkspaceId,
        target_project: ProjectId,
        pages: PagesMode,
        author_id: Option<UserId>,
        commit: bool,
    ) -> StoreResult<MoveSessionSummary> {
        self.run("move_session", move |conn| {
            ops::move_session(
                conn,
                session_id,
                target_workspace,
                target_project,
                pages,
                author_id,
                commit,
            )
        })
        .await
    }

    /// Rename a project within its workspace (column-only; no file moves).
    ///
    /// # Errors
    /// Returns [`crate::error::StoreError::WriterClosed`] if the actor has
    /// shut down, [`crate::error::StoreError::ProjectNameTaken`] if
    /// `new_name` is already in use in the same workspace, or
    /// [`crate::error::StoreError::InvalidProjectName`] for invalid names.
    pub async fn rename_project(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        new_name: impl Into<String>,
        author_id: Option<sessionmunch_core::UserId>,
    ) -> StoreResult<()> {
        let new_name = new_name.into();
        self.run("rename_project", move |conn| {
            ops::rename_project(conn, &workspace_id, &project_id, &new_name, author_id)
        })
        .await
    }

    /// Conform every latest page row to OKF in place (docs/okf.md);
    /// returns the rewritten pages so the wiki layer can align files.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error.
    pub async fn okf_migrate_latest_pages(&self) -> StoreResult<Vec<ops::OkfMigratedPage>> {
        self.run("okf_migrate_latest_pages", move |conn| {
            ops::okf_migrate_latest_pages(conn)
        })
        .await
    }

    /// Instantaneous write-queue depth as `(queued, capacity)`. A queue
    /// pinned near capacity means writers are being backpressured — the
    /// wedged-writer signal `status` surfaces (2.0 item 7).
    #[must_use]
    pub fn queue_depth(&self) -> (usize, usize) {
        let max = self.inner.tx.max_capacity();
        (max.saturating_sub(self.inner.tx.capacity()), max)
    }

    /// Record a completed cross-session ("experience") pass for a scope.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error.
    pub async fn mark_experience_pass_run(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
    ) -> StoreResult<()> {
        self.run("mark_experience_pass_run", move |conn| {
            crate::auto_improve::mark_experience_pass_run(conn, workspace_id, project_id)
        })
        .await
    }

    /// Count latest page rows still lacking OKF conformance (read-only).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error.
    pub async fn okf_nonconformant_count(&self) -> StoreResult<u64> {
        self.run("okf_nonconformant_count", move |conn| {
            ops::okf_nonconformant_latest_pages(conn)
        })
        .await
    }

    /// Record a wiki-structure migration as successfully applied.
    ///
    /// Called by the wiki migration runner immediately after [`WikiMigration::up`]
    /// returns `Ok`. `applied_at` is unix microseconds UTC. If the name is
    /// already present the call is a no-op (idempotent insert-or-ignore).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error.
    pub async fn insert_wiki_migration(&self, name: String, applied_at: i64) -> StoreResult<()> {
        self.run("insert_wiki_migration", move |conn| {
            ops::insert_wiki_migration(conn, &name, applied_at)
        })
        .await
    }

    /// Retro-fit sessions and their observations to per-cwd projects and
    /// graveyard any mash-up pages. The `plan` slice contains
    /// `(session_id, new_project_id)` pairs. Everything runs in one
    /// SQLite transaction — either fully committed or fully rolled back.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from the reorg transaction.
    pub async fn reorg_sessions(
        &self,
        workspace_id: WorkspaceId,
        plan: Vec<(SessionId, ProjectId)>,
    ) -> StoreResult<ReorgSummary> {
        self.run("reorg_sessions", move |conn| {
            ops::reorg_sessions(conn, &workspace_id, &plan)
        })
        .await
    }

    /// Upsert a batch of pages atomically (one SQL transaction).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down,
    /// or propagates the SQL error from [`ops::upsert_pages_batch`].
    pub async fn upsert_pages_batch(&self, pages: Vec<NewPage>) -> StoreResult<Vec<PageId>> {
        self.run("upsert_pages_batch", move |conn| {
            ops::upsert_pages_batch(conn, &pages)
        })
        .await
    }

    /// Upsert a page (creating it or superseding the existing latest
    /// version when the body has changed).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or
    /// propagates the SQL error from [`ops::upsert_page`].
    pub async fn upsert_page(&self, page: NewPage) -> StoreResult<PageId> {
        self.run("upsert_page", move |conn| ops::upsert_page(conn, &page))
            .await
    }

    /// Delete every version of a page (by path) from the index. The wiki file
    /// removal is the caller's concern; this drops the derived rows so the
    /// page stops appearing in search/recent (the watcher does NOT reconcile
    /// file deletions — it only handles create/modify events).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or a
    /// SQL error from the delete.
    pub async fn delete_page(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        path: PagePath,
        author_id: Option<sessionmunch_core::UserId>,
    ) -> StoreResult<()> {
        self.run("delete_page", move |conn| {
            ops::delete_page(conn, workspace_id, project_id, &path, author_id)
        })
        .await
    }

    /// Delete every version of `path` only if `expected_latest_id` is still
    /// the latest version. Returns `false` without mutation when the page was
    /// refreshed or removed after the caller selected it.
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] if the actor has shut down, or a
    /// SQL error from the conditional delete.
    pub async fn delete_page_if_latest(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        path: PagePath,
        expected_latest_id: PageId,
    ) -> StoreResult<bool> {
        self.run("delete_page_if_latest", move |conn| {
            ops::delete_page_if_latest(
                conn,
                workspace_id,
                project_id,
                &path,
                expected_latest_id,
                None,
            )
        })
        .await
    }

    /// One-shot root bootstrap. `password_hash` is already Argon2id PHC.
    ///
    /// # Errors
    /// Writer closed, duplicate identity, already completed, SQL.
    pub async fn bootstrap_root(
        &self,
        username: String,
        name: Option<String>,
        email: Option<String>,
        password_hash: String,
    ) -> StoreResult<UserId> {
        self.run("bootstrap_root", move |conn| {
            users::bootstrap_root(
                conn,
                &username,
                name.as_deref(),
                email.as_deref(),
                &password_hash,
            )
        })
        .await
    }

    /// Break-glass root reset. Does not touch API credentials.
    ///
    /// # Errors
    /// Writer closed, duplicate, SQL.
    pub async fn recover_root(
        &self,
        username: String,
        name: Option<String>,
        email: Option<String>,
        password_hash: String,
    ) -> StoreResult<UserId> {
        self.run("recover_root", move |conn| {
            users::recover_root(
                conn,
                &username,
                name.as_deref(),
                email.as_deref(),
                &password_hash,
            )
        })
        .await
    }

    /// Insert a token-only compatibility identity.
    ///
    /// # Errors
    /// Writer closed, duplicate username/email/token, SQL.
    pub async fn create_user(
        &self,
        new_user: NewUser,
        token_hash: [u8; TOKEN_HASH_LEN],
    ) -> StoreResult<UserId> {
        self.run("create_user", move |conn| {
            users::insert_user(conn, &new_user, &token_hash)
        })
        .await
    }

    /// Rotate and reactivate a user's deprecated single-token credential.
    ///
    /// # Errors
    /// Writer closed or SQL.
    pub async fn rotate_user_token(
        &self,
        user_id: UserId,
        token_hash: [u8; TOKEN_HASH_LEN],
    ) -> StoreResult<bool> {
        self.run("rotate_user_token", move |conn| {
            users::rotate_user_token(conn, user_id, &token_hash)
        })
        .await
    }

    /// Revoke a user's deprecated single-token credential.
    ///
    /// # Errors
    /// Writer closed or SQL.
    pub async fn expire_user_token(&self, user_id: UserId) -> StoreResult<bool> {
        self.run("expire_user_token", move |conn| {
            users::expire_user_token(conn, user_id)
        })
        .await
    }

    /// Reactivate a user's deprecated single-token credential.
    ///
    /// # Errors
    /// Writer closed or SQL.
    pub async fn revive_user_token(&self, user_id: UserId) -> StoreResult<bool> {
        self.run("revive_user_token", move |conn| {
            users::revive_user_token(conn, user_id)
        })
        .await
    }

    /// Insert a human identity. `new_user` MUST already have been validated.
    /// No API credential is created.
    ///
    /// # Errors
    /// Writer closed, duplicate username/email, SQL.
    pub async fn create_human_user(
        &self,
        new_user: NewUser,
        role: UserRole,
        password_hash: Option<String>,
        must_change_password: bool,
    ) -> StoreResult<UserId> {
        self.run("create_human_user", move |conn| {
            users::insert_human_user(
                conn,
                &new_user,
                role,
                password_hash.as_deref(),
                must_change_password,
            )
        })
        .await
    }

    /// Admin password reset. Revokes web sessions.
    ///
    /// # Errors
    /// Writer closed / SQL.
    pub async fn reset_human_password(
        &self,
        user_id: UserId,
        password_hash: String,
        must_change_password: bool,
    ) -> StoreResult<bool> {
        self.run("reset_human_password", move |conn| {
            users::reset_human_password(conn, user_id, &password_hash, must_change_password)
        })
        .await
    }

    /// Enable or disable human login. Disable revokes sessions.
    ///
    /// # Errors
    /// Last recoverable root, writer closed, SQL.
    pub async fn set_user_disabled(&self, user_id: UserId, disabled: bool) -> StoreResult<bool> {
        self.run("set_user_disabled", move |conn| {
            users::set_user_disabled(conn, user_id, disabled)
        })
        .await
    }

    /// Patch name/email/role. `Some(None)` clears an optional field.
    ///
    /// # Errors
    /// Last recoverable root, duplicate email, writer closed, SQL.
    pub async fn patch_user(
        &self,
        user_id: UserId,
        name: Option<Option<String>>,
        email: Option<Option<String>>,
        role: Option<UserRole>,
    ) -> StoreResult<bool> {
        self.run("patch_user", move |conn| {
            users::patch_user(conn, user_id, name, email, role)
        })
        .await
    }

    /// Change password for the current session and rotate its cookies.
    ///
    /// # Errors
    /// Concurrent password change, writer closed, SQL.
    pub async fn change_password(
        &self,
        user_id: UserId,
        expected_password_hash: String,
        new_password_hash: String,
        session_id: Uuid,
        new_session_hash: [u8; TOKEN_HASH_LEN],
        new_csrf_hash: [u8; TOKEN_HASH_LEN],
    ) -> StoreResult<bool> {
        self.run("change_password", move |conn| {
            users::change_password(
                conn,
                user_id,
                &expected_password_hash,
                &new_password_hash,
                session_id,
                &new_session_hash,
                &new_csrf_hash,
            )
        })
        .await
    }

    /// Recheck PHC, role, disabled state, and must-change state, then insert
    /// a web session.
    ///
    /// # Errors
    /// Credentials no longer valid, writer closed, SQL.
    pub async fn issue_web_session(
        &self,
        user_id: UserId,
        expected_password_hash: String,
        expected_role: UserRole,
        expected_must_change: bool,
        session_hash: [u8; TOKEN_HASH_LEN],
        csrf_hash: [u8; TOKEN_HASH_LEN],
    ) -> StoreResult<WebSession> {
        self.run("issue_web_session", move |conn| {
            users::issue_web_session(
                conn,
                user_id,
                &expected_password_hash,
                expected_role,
                expected_must_change,
                &session_hash,
                &csrf_hash,
            )
        })
        .await
    }

    /// Logout: revoke one session by secret hash.
    ///
    /// # Errors
    /// Writer closed / SQL.
    pub async fn revoke_web_session(
        &self,
        session_hash: [u8; TOKEN_HASH_LEN],
    ) -> StoreResult<bool> {
        self.run("revoke_web_session", move |conn| {
            web_sessions::revoke_session_by_hash(conn, &session_hash)
        })
        .await
    }

    /// Touch `web_sessions.last_used_at` at most once per minute.
    ///
    /// # Errors
    /// Writer closed / SQL.
    pub async fn touch_web_session(
        &self,
        session_id: Uuid,
        last_used_at: i64,
    ) -> StoreResult<bool> {
        self.run("touch_web_session", move |conn| {
            web_sessions::touch_web_session(conn, session_id, last_used_at)
        })
        .await
    }

    /// Insert a native API credential. `id` is caller-chosen.
    ///
    /// # Errors
    /// Duplicate hash, writer closed, SQL.
    pub async fn create_api_credential(
        &self,
        id: ApiCredentialId,
        user_id: UserId,
        label: String,
        token_hash: [u8; TOKEN_HASH_LEN],
        preview: Option<String>,
    ) -> StoreResult<ApiCredentialId> {
        self.run("create_api_credential", move |conn| {
            api_credentials::insert_api_credential(
                conn,
                id,
                user_id,
                &label,
                &token_hash,
                preview.as_deref(),
            )
        })
        .await
    }

    /// Rotate a native API credential hash and un-revoke it.
    ///
    /// # Errors
    /// Duplicate hash, writer closed, SQL.
    pub async fn rotate_api_credential(
        &self,
        id: ApiCredentialId,
        new_token_hash: [u8; TOKEN_HASH_LEN],
        preview: Option<String>,
    ) -> StoreResult<bool> {
        self.run("rotate_api_credential", move |conn| {
            api_credentials::rotate_api_credential(conn, id, &new_token_hash, preview.as_deref())
        })
        .await
    }

    /// Revoke a native API credential. Idempotent.
    ///
    /// # Errors
    /// Writer closed / SQL.
    pub async fn revoke_api_credential(&self, id: ApiCredentialId) -> StoreResult<bool> {
        self.run("revoke_api_credential", move |conn| {
            api_credentials::revoke_api_credential(conn, id)
        })
        .await
    }

    /// Touch `api_credentials.last_used_at`.
    ///
    /// # Errors
    /// Writer closed / SQL.
    pub async fn touch_api_credential(&self, id: ApiCredentialId) -> StoreResult<bool> {
        self.run("touch_api_credential", move |conn| {
            api_credentials::touch_api_credential(conn, id)
        })
        .await
    }

    /// Update `last_seen_at = now()` for the user. Called fire-and-forget
    /// by the auth middleware on every authenticated request. Returns
    /// `false` when the user doesn't exist (caller authenticated against
    /// a token whose user vanished mid-request — already a logic error
    /// elsewhere).
    ///
    /// # Errors
    /// Returns [`StoreError::WriterClosed`] / [`StoreError::Sqlite`].
    pub async fn touch_user_last_seen(&self, user_id: UserId) -> StoreResult<bool> {
        self.run("touch_user_last_seen", move |conn| {
            users::touch_user_last_seen(conn, user_id)
        })
        .await
    }

    /// Stage one auto-improvement run and all proposals in one SQL transaction.
    pub async fn stage_auto_improve_run(
        &self,
        input: StageAutoImproveRun,
    ) -> StoreResult<StagedAutoImproveRun> {
        self.run("stage_auto_improve_run", move |conn| {
            crate::auto_improve::stage_run(conn, &input)
        })
        .await
    }

    /// Stage an auto-improvement run in an optional typed operator bucket,
    /// reporting target collisions without discarding sibling proposals.
    pub async fn stage_auto_improve_run_for_owner(
        &self,
        input: StageAutoImproveRun,
        owner: Option<IdentityKey>,
    ) -> StoreResult<StagedAutoImproveRunReport> {
        self.run("stage_auto_improve_run_for_owner", move |conn| {
            crate::auto_improve::stage_run_for_owner(conn, &input, owner.as_ref())
        })
        .await
    }

    /// Reject a pending auto-improvement proposal and append an event.
    pub async fn reject_auto_improve_proposal(
        &self,
        input: RejectAutoImproveProposal,
    ) -> StoreResult<()> {
        self.run("reject_auto_improve_proposal", move |conn| {
            crate::auto_improve::reject_proposal(conn, &input)
        })
        .await
    }

    /// Mark a pending auto-improvement proposal failed and append an event.
    pub async fn fail_auto_improve_proposal(
        &self,
        input: FailAutoImproveProposal,
    ) -> StoreResult<()> {
        self.run("fail_auto_improve_proposal", move |conn| {
            crate::auto_improve::fail_proposal(conn, &input)
        })
        .await
    }

    /// Approve a pending auto-improvement proposal in a DB-only transaction.
    pub async fn approve_auto_improve_proposal(
        &self,
        input: ApproveAutoImproveProposal,
    ) -> StoreResult<ApproveAutoImproveProposalResult> {
        self.run("approve_auto_improve_proposal", move |conn| {
            crate::auto_improve::approve_proposal(conn, &input)
        })
        .await
    }

    /// Initialise background auto-improvement scheduler state without resetting
    /// an existing watermark.
    pub async fn ensure_auto_improve_scheduler_state(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
    ) -> StoreResult<()> {
        self.run("ensure_auto_improve_scheduler_state", move |conn| {
            crate::auto_improve::ensure_scheduler_state(conn, workspace_id, project_id)
        })
        .await
    }

    /// Atomically claim a completed session for scheduled auto-improvement
    /// before any LLM work runs. Returns `false` if another scheduler/manual run
    /// already claimed or reviewed the session.
    pub async fn claim_auto_improve_scheduler_session(
        &self,
        workspace_id: WorkspaceId,
        project_id: ProjectId,
        session_id: SessionId,
        ended_at: i64,
    ) -> StoreResult<bool> {
        self.run("claim_auto_improve_scheduler_session", move |conn| {
            crate::auto_improve::claim_scheduler_session(
                conn,
                workspace_id,
                project_id,
                session_id,
                ended_at,
            )
        })
        .await
    }

    /// Persist a global maintenance job's successful completion time.
    pub async fn record_maintenance_job_success(
        &self,
        job: crate::maintenance::MaintenanceJob,
    ) -> StoreResult<()> {
        self.run("record_maintenance_job_success", move |conn| {
            crate::maintenance::record_success(conn, job)
        })
        .await
    }

    /// Select a workstream and open its single active managed-run lease.
    pub async fn prepare_workstream_run(
        &self,
        input: PrepareWorkstreamRun,
    ) -> StoreResult<PreparedWorkstreamRun> {
        self.run("prepare_workstream_run", move |conn| {
            crate::workstream::prepare_run(conn, &input)
        })
        .await
    }

    /// Extend a managed-run lease. Returns false for missing/stale runs.
    pub async fn heartbeat_managed_run(&self, run_id: ManagedRunId) -> StoreResult<bool> {
        self.run("heartbeat_managed_run", move |conn| {
            crate::workstream::heartbeat(conn, run_id)
        })
        .await
    }

    /// Release a managed-run lease after a handled launcher failure.
    pub async fn cancel_managed_run(&self, run_id: ManagedRunId) -> StoreResult<bool> {
        self.run("cancel_managed_run", move |conn| {
            crate::workstream::cancel_run(conn, run_id)
        })
        .await
    }

    /// Attach the harness-native session observed by a managed SessionStart.
    pub async fn link_managed_run_session(
        &self,
        run_id: ManagedRunId,
        agent: AgentKind,
        native_session_id: impl Into<String>,
    ) -> StoreResult<bool> {
        let native_session_id = native_session_id.into();
        self.run("link_managed_run_session", move |conn| {
            crate::workstream::link_native_session(conn, run_id, agent, &native_session_id)
        })
        .await
    }

    /// Acknowledge successful SessionStart delivery for a managed run.
    pub async fn accept_managed_run_context(&self, run_id: ManagedRunId) -> StoreResult<bool> {
        self.run("accept_managed_run_context", move |conn| {
            crate::workstream::accept_context(conn, run_id)
        })
        .await
    }

    /// Atomically claim the handoff and managed ledger selected for one
    /// SessionStart response.
    ///
    /// When a managed run was requested but is no longer claimable, the
    /// handoff remains open and both result fields are false.
    pub async fn accept_startup_context(
        &self,
        handoff: Option<HandoffAcceptance>,
        managed_run_id: Option<ManagedRunId>,
        receiving_session: Option<NewSession>,
    ) -> StoreResult<StartupContextAcceptance> {
        self.run("accept_startup_context", move |conn| {
            (|| {
                let tx = conn.transaction()?;
                if let Some(session) = &receiving_session {
                    let matching_acceptance = handoff.as_ref().is_some_and(|acceptance| {
                        acceptance.accepting_session == Some(session.id)
                            && acceptance.workspace_id == session.workspace_id
                            && acceptance.project_id == session.project_id
                            && acceptance.accepting_agent == session.agent_kind
                    });
                    if !matching_acceptance {
                        return Err(StoreError::InvalidState(
                            "startup receiver session does not match its handoff claim".into(),
                        ));
                    }
                    ops::begin_session_in_transaction(&tx, session)?;
                }
                let managed_context_accepted = match managed_run_id {
                    Some(run_id) => crate::workstream::claim_context_in_transaction(&tx, run_id)?,
                    None => false,
                };
                if managed_run_id.is_some() && !managed_context_accepted {
                    return Ok(StartupContextAcceptance::default());
                }
                let handoff_accepted = match handoff {
                    Some(acceptance) => ops::accept_handoff_in_transaction(&tx, &acceptance)?,
                    None => false,
                };
                tx.commit()?;
                Ok(StartupContextAcceptance {
                    handoff_accepted,
                    managed_context_accepted,
                })
            })()
        })
        .await
    }

    /// Index an immutable transcript segment and release the run lease.
    pub async fn finish_workstream_run(
        &self,
        input: FinishWorkstreamRun,
    ) -> StoreResult<FinishedWorkstreamRun> {
        self.run("finish_workstream_run", move |conn| {
            crate::workstream::finish_run(conn, &input)
        })
        .await
    }

    /// Retitle one checkout-local workstream, leaving its selection and
    /// activity timestamps untouched.
    pub async fn rename_workstream(
        &self,
        input: RenameWorkstream,
    ) -> StoreResult<RenamedWorkstream> {
        self.run("rename_workstream", move |conn| {
            crate::workstream::rename(conn, &input)
        })
        .await
    }

    /// Run `write` on the writer thread and wait for its result.
    async fn run<T: Send + 'static>(
        &self,
        op: &'static str,
        write: impl FnOnce(&mut Connection) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        let result = self.enqueue(op, write).await?;
        result.await.map_err(|_| StoreError::WriterClosed)?
    }

    /// Queue `write` behind every earlier one. `op` names the operation in the
    /// log when the caller has gone away by the time it finishes.
    async fn enqueue<T: Send + 'static>(
        &self,
        op: &'static str,
        write: impl FnOnce(&mut Connection) -> T + Send + 'static,
    ) -> StoreResult<oneshot::Receiver<T>> {
        let (reply, result) = oneshot::channel();
        let write = move |conn: &mut Connection| {
            if reply.send(write(conn)).is_err() {
                tracing::warn!(
                    op,
                    "writer reply dropped — caller cancelled or oneshot receiver closed"
                );
            }
        };
        self.inner
            .tx
            .send(WriteCmd::Run(Box::new(write)))
            .await
            .map_err(|_| StoreError::WriterClosed)?;
        Ok(result)
    }
}

impl Drop for WriterInner {
    fn drop(&mut self) {
        let _ = self.tx.try_send(WriteCmd::Shutdown);
        if let Some(handle) = self.join.lock().expect("writer join mutex poisoned").take() {
            let _ = handle.join();
        }
    }
}

/// Dispatch one operation's result back to its caller. Logs a warn
/// when the receiver was dropped (caller cancelled their `.await` or
/// hit a timeout) so the operator sees backpressure / cancellation
/// noise instead of silent loss. The result itself is consumed by
/// the failed `send` and discarded — the caller's await has already
/// returned a JoinError-shaped failure by this point.
fn writer_loop(mut conn: Connection, mut rx: mpsc::Receiver<WriteCmd>) {
    while let Some(WriteCmd::Run(write)) = rx.blocking_recv() {
        write(&mut conn);
    }
    tracing::debug!("writer thread exiting cleanly");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use sessionmunch_core::{NewPage, PagePath, Tier};
    use std::time::Duration;
    use tempfile::TempDir;

    fn sample_page(ws: WorkspaceId, proj: ProjectId, path: &str, body: &str) -> NewPage {
        NewPage {
            workspace_id: ws,
            project_id: proj,
            path: PagePath::new(path).unwrap(),
            title: "test".into(),
            body: body.into(),
            tier: Tier::Semantic,
            frontmatter_json: serde_json::json!({}),
            pinned: false,
            links: Vec::new(),
            author_id: None,
            expires_at: None,
            entities: Vec::new(),
            evidence: Vec::new(),
        }
    }

    /// Enqueue a workspace creation without awaiting the reply, returning
    /// the oneshot receiver so the caller decides when to collect it.
    async fn enqueue_workspace(
        writer: &WriterHandle,
        name: &str,
    ) -> oneshot::Receiver<StoreResult<WorkspaceId>> {
        let name = name.to_owned();
        writer
            .enqueue("get_or_create_workspace", move |conn| {
                ops::get_or_create_workspace(conn, &name)
            })
            .await
            .expect("writer channel closed while enqueueing")
    }

    /// Commands enqueued on the bounded channel run on the writer thread in
    /// FIFO order: insertion rowids must match enqueue order exactly.
    #[tokio::test]
    async fn executes_commands_in_fifo_order() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();

        let mut pending = Vec::new();
        for i in 0..8 {
            pending.push(enqueue_workspace(&store.writer, &format!("fifo-{i:02}")).await);
        }
        for rx in pending {
            rx.await.unwrap().unwrap();
        }

        let conn = Connection::open(store.db_path()).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM workspaces WHERE name LIKE 'fifo-%' ORDER BY rowid")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected: Vec<String> = (0..8).map(|i| format!("fifo-{i:02}")).collect();
        assert_eq!(
            names, expected,
            "single writer thread must apply commands in enqueue order"
        );
    }

    /// A command whose SQL fails returns the error on *its* oneshot only;
    /// the actor keeps processing — the next command succeeds.
    #[tokio::test]
    async fn sql_error_reaches_caller_without_killing_actor() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let ws = store
            .writer
            .get_or_create_workspace("default")
            .await
            .unwrap();
        let proj = store
            .writer
            .get_or_create_project(ws, "app", None)
            .await
            .unwrap();

        // FK violation: no project row exists for this id.
        let err = store
            .writer
            .upsert_page(sample_page(ws, ProjectId::new(), "notes/bogus.md", "x"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "expected the raw SQL failure to reach the caller, got {err:?}"
        );

        // The actor survived: a well-formed write lands afterwards.
        store
            .writer
            .upsert_page(sample_page(ws, proj, "notes/fine.md", "ok"))
            .await
            .unwrap();
        let conn = Connection::open(store.db_path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM pages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "only the post-error write may be present");
    }

    /// A batch command is one transaction: a failure part-way through rolls
    /// back the pages that already succeeded inside the same batch.
    #[tokio::test]
    async fn batch_upsert_rolls_back_on_mid_batch_failure() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let ws = store
            .writer
            .get_or_create_workspace("default")
            .await
            .unwrap();
        let proj = store
            .writer
            .get_or_create_project(ws, "app", None)
            .await
            .unwrap();

        let pages = vec![
            sample_page(ws, proj, "notes/good.md", "good"),
            // Second page references a project that does not exist.
            sample_page(ws, ProjectId::new(), "notes/bad.md", "bad"),
        ];
        let err = store.writer.upsert_pages_batch(pages).await.unwrap_err();
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "expected FK failure from the batch, got {err:?}"
        );

        let conn = Connection::open(store.db_path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM pages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            count, 0,
            "mid-batch failure must roll back the earlier page too"
        );

        // Actor is still alive after the rolled-back batch.
        store
            .writer
            .upsert_page(sample_page(ws, proj, "notes/after.md", "after"))
            .await
            .unwrap();
    }

    /// Dropping the last handle queues `Shutdown` behind the pending
    /// commands and joins the thread: every already-enqueued command is
    /// answered, and the join returning proves the thread exited (no hang).
    #[tokio::test]
    async fn drop_completes_pending_commands_and_joins_thread() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let writer = store.writer.clone();
        let db_path = store.db_path().to_owned();
        drop(store);

        let mut pending = Vec::new();
        for i in 0..8 {
            pending.push(enqueue_workspace(&writer, &format!("drain-{i:02}")).await);
        }
        // Joins the writer thread inside `Drop for WriterInner`; returns
        // only after the queue (including Shutdown) was drained.
        drop(writer);

        for rx in pending {
            let id = tokio::time::timeout(Duration::from_secs(10), rx)
                .await
                .expect("pending command was not answered before the writer stopped")
                .expect("reply oneshot dropped")
                .unwrap();
            let conn = Connection::open(&db_path).unwrap();
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM workspaces WHERE id = ?1",
                    [id.as_bytes()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "pending command must have committed");
        }
    }

    /// The dry run and the real move both go through the actor; only the
    /// latter changes the session row a reader sees.
    #[tokio::test]
    async fn move_session_dry_run_then_commit_through_writer() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let ws = store
            .writer
            .get_or_create_workspace("default")
            .await
            .unwrap();
        let src = store
            .writer
            .get_or_create_project(ws, "src", None)
            .await
            .unwrap();
        let dst = store
            .writer
            .get_or_create_project(ws, "dst", None)
            .await
            .unwrap();
        let sid = SessionId::new();
        store
            .writer
            .begin_session(NewSession {
                id: sid,
                workspace_id: ws,
                project_id: src,
                agent_kind: AgentKind::Codex,
                cwd: None,
                actor_user: None,
            })
            .await
            .unwrap();

        let dry = store
            .writer
            .move_session(sid, ws, dst, PagesMode::Move, None, false)
            .await
            .unwrap();
        assert!(dry.session_moved);
        assert_eq!(
            store.reader.session_project_ids(sid).await.unwrap(),
            Some((ws, src)),
            "dry run must roll back"
        );

        let moved = store
            .writer
            .move_session(sid, ws, dst, PagesMode::Move, None, true)
            .await
            .unwrap();
        assert!(moved.session_moved);
        assert_eq!(
            store.reader.session_project_ids(sid).await.unwrap(),
            Some((ws, dst))
        );
    }

    /// Once the actor has stopped, calls fail fast with
    /// [`StoreError::WriterClosed`] instead of hanging on a dead channel.
    #[tokio::test]
    async fn commands_after_shutdown_return_writer_closed() {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let writer = store.writer.clone();
        drop(store);

        writer
            .inner
            .tx
            .send(WriteCmd::Shutdown)
            .await
            .expect("writer channel closed before Shutdown");

        // FIFO guarantees Shutdown is processed first; whether the send
        // itself fails or the reply oneshot is dropped, the caller sees
        // WriterClosed either way.
        let err = writer
            .get_or_create_workspace("too-late")
            .await
            .unwrap_err();
        assert!(
            matches!(err, StoreError::WriterClosed),
            "expected WriterClosed, got {err:?}"
        );
    }
}
