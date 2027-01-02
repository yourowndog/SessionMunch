//! Read-only native harness adapters used by `sessionmunch run`.
//!
//! Includes the content-addressed, compressed artifact store
//! ([`artifact`]) used for large sanitized evidence and its provenance
//! linkage.

mod artifact;
mod artifact_client;
mod capture_host;
mod digest;
mod drain;
mod gemini_takeout;
mod harness;
mod hermes_history;
mod history_import;
mod hosted_chat_history;
mod repository;
mod snapshot;
mod spool;
mod transcript;

pub use artifact::{
    ARTIFACTS_PATH, ArtifactError, ArtifactLoss, ArtifactProvenance, ArtifactReceipt,
    ArtifactStore, ArtifactUpload,
};
pub use artifact_client::{ARTIFACT_UPLOAD_BYTE_CAP, ArtifactClient, ArtifactClientError};
pub use digest::{
    CARD_BUILDER_VERSION, DigestEvent, EndState, EventRef, Fact, FactKind, NativeSignals,
    SessionDigest, TerminalSignal, extract_facts, render_card,
};

pub use crate::drain::{
    DeliveryReceipt, DrainReport, EventSink, HttpEventSink, SESSION_EVENTS_PATH, SinkError,
    SpoolDrainer,
};
/// Crash-safe local spooling and idempotent drain for remote session events.
pub use crate::spool::{Spool, SpoolBatch, SpoolConfig, SpoolError, SpoolMetrics, SpooledRecord};
pub use capture_host::{
    CAPTURE_PROTOCOL, CaptureHost, Inbound, MAX_FRAME_BYTES, Outbound, PROVISIONAL_TURN_SCHEMA,
    ProvisionalRecord, ReconcileCounts, enroll, enroll_from_start, enroll_with_provisional,
    enrollment_path, read_frame, read_provisional, reconcile, write_frame,
};
pub use gemini_takeout::drop_live_captured;
pub use harness::{
    LaunchMode, LaunchPlan, ManagedHarness, allows_native_session_adoption, apply_yolo,
    build_launch_plan, has_native_session_selector, kiro_explicit_session_id,
    kiro_selects_non_default_engine, kiro_selects_v2_engine, kiro_selects_v3_engine,
};
pub use hermes_history::{
    HermesDiscovery, HermesSession, discover_hermes_history, export_hermes_session,
};
pub use history_import::{
    CutoffExclusionReason, CutoffExclusions, DiscoveredSession, HarnessDiscovery,
    IMPORTABLE_HARNESSES, INLINE_EVENT_BYTES, OversizedPayload, StoreStatus, cutoff_exclusion,
    discover_harness_history, export_discovered, retain_within_cutoff, to_session_events,
};
pub use hosted_chat_history::{
    HostedChat, HostedChatExport, HostedChatProvider, OBSERVED_TURN_SCHEMA,
    read_hosted_chat_export, read_observed_visible_turns,
};
pub use repository::{RepositoryIdentity, inspect_repository};
pub use snapshot::{
    HarnessSnapshot, SnapshotOutcome, SnapshotReport, SnapshotSource, StagedSnapshots,
    snapshot_all_harnesses, snapshot_store, stage_snapshot_home,
};
pub use transcript::{
    ExportedTranscript, NativeSessionCandidate, discover_native_session, export_transcript,
    kiro_harness_from_source_cursor, kiro_v3_resume_uses_default_store, list_native_sessions,
    native_session_exists, wait_for_transcript_flush,
};

/// HTTP client for hub delivery. Bounded so a dropped connection surfaces as
/// a retryable transport error instead of hanging the drain forever (seen in
/// the first fleet backfill: two importers sat idle with the hub at load 0).
pub(crate) fn bounded_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(120))
        // Never follow redirects with an authenticated artifact bearer.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("bounded HTTP client TLS and redirect policy must initialize")
}

#[cfg(test)]
#[path = "../tests/suite/mod.rs"]
mod integration;
