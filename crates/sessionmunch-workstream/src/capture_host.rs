//! Native-messaging capture host for user-enrolled web chat observation
//! (MUNCH-022 prototype). The browser sends raw visible turns; this host is
//! the only place they are sanitized, validated and made durable. See
//! `docs/web-capture-host.md`.
//!
//! Two strictly separate lanes:
//! - canonical: `sessionmunch.observed-visible-turn.v1`, only with a native
//!   message UUID; consumed solely by `import chats --format observed`.
//! - provisional: `sessionmunch.provisional-visible-turn.v1`, for surfaces
//!   without native message IDs; never imported, searched, summarized or used
//!   as a cursor. `occurred_at` is always null.
use crate::hosted_chat_history::canonical_visible_text;
use crate::{HostedChatExport, OBSERVED_TURN_SCHEMA};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sessionmunch_core::{Sanitizer, truncate_utf8_bytes};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Wire protocol identifier exchanged in `hello`/`ready`.
pub const CAPTURE_PROTOCOL: &str = "sessionmunch.capture-host.v1";
/// Schema of quarantined observations without native message identity.
pub const PROVISIONAL_TURN_SCHEMA: &str = "sessionmunch.provisional-visible-turn.v1";
/// Largest accepted inbound frame.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
const MAX_TITLE_BYTES: usize = 1024;

/// Read one native-messaging frame (native-endian u32 length + bytes).
/// Returns `Ok(None)` on clean end of input.
///
/// # Errors
/// Fails on a truncated frame or one larger than [`MAX_FRAME_BYTES`].
pub fn read_frame(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match reader.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("frame of {len} bytes exceeds {MAX_FRAME_BYTES}");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).context("truncated frame")?;
    Ok(Some(buf))
}

/// Write one native-messaging frame and flush.
///
/// # Errors
/// Propagates I/O errors.
pub fn write_frame(writer: &mut impl Write, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_FRAME_BYTES {
        bail!(
            "outbound frame of {} bytes exceeds {MAX_FRAME_BYTES}",
            payload.len()
        );
    }
    let len = u32::try_from(payload.len()).context("frame too large")?;
    writer.write_all(&len.to_ne_bytes())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

/// A raw visible turn with native identity, as observed in the page.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawObservedTurn {
    provider: String,
    #[serde(default)]
    surface: Option<String>,
    conversation_id: String,
    #[serde(default)]
    message_id: Option<String>,
    role: String,
    #[serde(rename = "final")]
    is_final: bool,
    text: String,
    #[serde(default)]
    occurred_at: Option<String>,
    #[serde(default)]
    observed_at: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// A raw observation without native message identity.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawProvisionalTurn {
    provider: String,
    #[serde(default)]
    surface: Option<String>,
    conversation_id: String,
    observation_id: String,
    session_epoch: String,
    #[serde(default)]
    supersedes: Option<String>,
    role: String,
    finality: String,
    text: String,
    #[serde(default)]
    observed_at: Option<String>,
    #[serde(default)]
    position_hint: Option<u32>,
}

/// Inbound host messages.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Inbound {
    /// Handshake.
    Hello {
        /// Must equal [`CAPTURE_PROTOCOL`].
        protocol: String,
        /// Optional extension version (accepted, not trusted, not stored).
        #[serde(default)]
        extension_version: Option<String>,
        /// Optional origins the extension currently holds (accepted, ignored).
        #[serde(default)]
        active_origins: Option<Vec<String>>,
    },
    /// A turn carrying a native message UUID (canonical lane).
    Turn {
        /// Sender sequence, echoed in the reply.
        seq: u64,
        /// The raw turn.
        record: RawObservedTurn,
    },
    /// An observation without native message identity (provisional lane).
    Provisional {
        /// Sender sequence, echoed in the reply.
        seq: u64,
        /// The raw observation.
        record: RawProvisionalTurn,
    },
    /// Content-free enrollment check from browser extension before starting DOM observation.
    CheckEnrollment {
        /// Sender sequence, echoed in the reply.
        seq: u64,
        /// `chatgpt` or `claude`.
        provider: String,
        /// Native conversation UUID.
        conversation_id: String,
    },
    /// Content-free list of the finished Gemini exchanges on a page. Gemini
    /// history has no time, so the host answers which ones are new.
    History {
        /// Sender sequence, echoed in the reply.
        seq: u64,
        /// `gemini`.
        provider: String,
        /// Native conversation ID.
        conversation_id: String,
        /// Exchange IDs in page order.
        exchange_ids: Vec<String>,
    },
    /// Content-free notice that the browser lost `lost_count` observations
    /// (never text); recorded durably in the gap lane.
    VolatileGap {
        /// Sender sequence, echoed in the reply.
        seq: u64,
        /// `chatgpt` or `claude`.
        provider: String,
        /// Native conversation UUID.
        conversation_id: String,
        /// How many observations were lost.
        lost_count: u64,
        /// Short reason code (`[a-z_]`, at most 32 bytes).
        reason: String,
        /// When the loss was noticed (RFC 3339).
        #[serde(default)]
        observed_at: Option<String>,
    },
}

/// Outbound host messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outbound {
    /// Handshake accepted.
    Ready {
        /// [`CAPTURE_PROTOCOL`].
        protocol: String,
    },
    /// The record is durable in `lane`; the sender may forget it.
    Ack {
        /// Echoed sequence.
        seq: u64,
        /// `canonical`, `provisional` or `gap`.
        lane: String,
    },
    /// Fail-closed enrollment status for a `(provider, conversation_id)`.
    Enrollment {
        /// Echoed sequence.
        seq: u64,
        /// Whether the conversation is enrolled for canonical capture.
        enrolled: bool,
        /// Whether provisional capture is explicitly opted in for this conversation.
        provisional: bool,
    },
    /// Answer to [`Inbound::History`].
    History {
        /// Echoed sequence.
        seq: u64,
        /// Exchanges that appeared after the chat was first seen and are not
        /// stored yet.
        new: Vec<String>,
    },
    /// Nothing was written. `reason` is a fixed code, never content.
    Nack {
        /// Echoed sequence (0 when unparseable).
        seq: u64,
        /// Fixed reason code.
        reason: String,
    },
}

/// Exchanges of one chat that are never stored, because they were there before
/// capture began. The first line for a chat marks the chat as seen.
#[derive(Serialize, Deserialize)]
struct HistoryLine {
    conversation_id: String,
    exchange_ids: Vec<String>,
}

/// The identity part of a stored canonical line.
#[derive(Deserialize)]
struct StoredTurn {
    conversation_id: String,
    message_id: String,
    role: String,
}

#[derive(Serialize)]
struct CanonicalLine<'a> {
    schema: &'a str,
    provider: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    surface: Option<&'a str>,
    conversation_id: String,
    message_id: String,
    role: &'a str,
    #[serde(rename = "final")]
    is_final: bool,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurred_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

/// One durable provisional record (also read back by `reconcile`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProvisionalRecord {
    /// [`PROVISIONAL_TURN_SCHEMA`].
    pub schema: String,
    /// `chatgpt` or `claude`.
    pub provider: String,
    /// `web`, …
    #[serde(default)]
    pub surface: Option<String>,
    /// Native conversation UUID (from the page URL).
    pub conversation_id: String,
    /// Random per-observation UUID minted in the page.
    pub observation_id: String,
    /// Random per-page-load UUID.
    pub session_epoch: String,
    /// Earlier observation of the same element this revision replaces.
    #[serde(default)]
    pub supersedes: Option<String>,
    /// `user` or `assistant`.
    pub role: String,
    /// `final` or `unknown`.
    pub finality: String,
    /// Sanitized visible text.
    pub text: String,
    /// sha256 of the sanitized text.
    pub text_sha256: String,
    /// When the page observed it.
    #[serde(default)]
    pub observed_at: Option<String>,
    /// Always null: provisional observations carry no source time.
    pub occurred_at: Option<String>,
    /// Informational only; never identity.
    #[serde(default)]
    pub position_hint: Option<u32>,
}

/// Durable two-lane store plus enrollment.
pub struct CaptureHost {
    root: PathBuf,
    sanitizer: Sanitizer,
    enrolled: HashMap<(String, String), bool>,
    lane_cap_bytes: u64,
    greeted: bool,
}

fn uuid(value: &str) -> Option<String> {
    Uuid::parse_str(value).ok().map(|u| u.to_string())
}

pub(crate) fn conversation_id_for_provider(provider: &str, value: &str) -> Option<String> {
    if provider == "gemini" {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return None;
        }
        return Some(value.to_string());
    }
    if matches!(provider, "chatgpt" | "claude") {
        return uuid(value);
    }
    None
}

/// Native message identity: a UUID, or for Gemini the server's exchange ID
/// (`r_` and 16 lowercase hex digits). A Gemini prompt and its reply share the
/// exchange ID, so it identifies a message only together with the role.
pub(crate) fn message_id_for_provider(provider: &str, value: &str) -> Option<String> {
    if provider != "gemini" {
        return uuid(value);
    }
    let hex = value.strip_prefix("r_")?;
    (hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .then(|| value.to_owned())
}

fn provider_ok(p: &str) -> bool {
    matches!(p, "chatgpt" | "claude" | "gemini")
}

fn role(r: &str) -> Option<&'static str> {
    match r {
        "user" | "human" => Some("user"),
        "assistant" => Some("assistant"),
        _ => None,
    }
}

/// Private-storage primitives. Lane privacy relies on POSIX permissions, so
/// the host is Unix-only and fails closed elsewhere.
#[cfg(unix)]
mod private_fs {
    use anyhow::{Result, bail};
    use std::fs::{self, File, OpenOptions};
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::path::Path;

    /// Create `dir` 0700, or require an existing real directory without
    /// group/world bits (symlinks refused).
    pub(super) fn ensure_private_dir(dir: &Path) -> Result<()> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
                    bail!("{} must be a private (0700) directory", dir.display());
                }
            }
            Err(_) => {
                fs::create_dir_all(dir)?;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }

    /// `Some(len)` for an existing private regular file, `None` if absent;
    /// an error for symlinks, non-files or group/world-accessible files.
    pub(super) fn private_file_len(path: &Path) -> Result<Option<u64>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.file_type().is_file() || meta.permissions().mode() & 0o077 != 0 {
                    bail!("{} must be a private (0600) regular file", path.display());
                }
                Ok(Some(meta.len()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Create a new 0600 file; never follows or replaces an existing path.
    pub(super) fn create_new_private(path: &Path) -> Result<File> {
        Ok(OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?)
    }

    /// Open an existing private file for append (checked by the caller).
    pub(super) fn open_append(path: &Path) -> Result<File> {
        Ok(OpenOptions::new().append(true).open(path)?)
    }

    pub(super) fn sync_dir(dir: &Path) -> Result<()> {
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod private_fs {
    use anyhow::{Result, bail};
    use std::fs::File;
    use std::path::Path;

    const UNSUPPORTED: &str = "capture-host requires a Unix platform (private file permissions)";

    pub(super) fn ensure_private_dir(_: &Path) -> Result<()> {
        bail!(UNSUPPORTED)
    }
    pub(super) fn private_file_len(_: &Path) -> Result<Option<u64>> {
        bail!(UNSUPPORTED)
    }
    pub(super) fn create_new_private(_: &Path) -> Result<File> {
        bail!(UNSUPPORTED)
    }
    pub(super) fn open_append(_: &Path) -> Result<File> {
        bail!(UNSUPPORTED)
    }
    pub(super) fn sync_dir(_: &Path) -> Result<()> {
        bail!(UNSUPPORTED)
    }
}

use private_fs::{create_new_private, ensure_private_dir, open_append, private_file_len, sync_dir};

const LANES: [&str; 4] = ["canonical", "provisional", "gaps", "history"];
/// Most exchange IDs accepted in one history message.
const MAX_HISTORY_IDS: usize = 5000;

fn surface_ok(surface: Option<&str>) -> bool {
    surface.is_none_or(|s| matches!(s, "web" | "desktop" | "mobile"))
}

fn timestamp_ok(value: Option<&str>) -> bool {
    value.is_none_or(|t| t.parse::<jiff::Timestamp>().is_ok())
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum EnrollmentEntry {
    Legacy(String, String),
    WithProvisional(String, String, bool),
}

impl EnrollmentEntry {
    fn into_parts(self) -> (String, String, bool) {
        match self {
            Self::Legacy(p, c) => (p, c, false),
            Self::WithProvisional(p, c, prov) => (p, c, prov),
        }
    }

    fn from_parts(p: String, c: String, prov: bool) -> Self {
        if prov {
            Self::WithProvisional(p, c, true)
        } else {
            Self::Legacy(p, c)
        }
    }
}

fn parse_enrollment_bytes(raw: &[u8]) -> Result<Vec<(String, String, bool)>> {
    let entries: Vec<EnrollmentEntry> =
        serde_json::from_slice(raw).context("malformed enrollment file")?;
    Ok(entries
        .into_iter()
        .map(EnrollmentEntry::into_parts)
        .collect())
}

/// Read the enrollment file, refusing symlinks and non-private files.
fn load_enrollment(root: &Path) -> Result<HashMap<(String, String), bool>> {
    let path = enrollment_path(root);
    if private_file_len(&path)?.is_none() {
        return Ok(HashMap::new());
    }
    let mut map = HashMap::new();
    for (p, c, prov) in parse_enrollment_bytes(&fs::read(&path)?)? {
        map.entry((p, c)).and_modify(|e| *e |= prov).or_insert(prov);
    }
    Ok(map)
}

/// The enrollment file under a capture root.
#[must_use]
pub fn enrollment_path(root: &Path) -> PathBuf {
    root.join("enrolled.json")
}

/// Add one `(provider, conversation UUID)` to the enrollment file (canonical-only).
///
/// # Errors
/// Fails on an invalid provider/UUID or I/O error.
pub fn enroll(root: &Path, provider: &str, conversation_id: &str) -> Result<()> {
    enroll_with_provisional(root, provider, conversation_id, false)
}

/// Add one `(provider, conversation UUID)` to the enrollment file with explicit
/// `provisional` opt-in.
///
/// # Errors
/// Fails on an invalid provider/UUID or I/O error.
pub fn enroll_with_provisional(
    root: &Path,
    provider: &str,
    conversation_id: &str,
    provisional: bool,
) -> Result<()> {
    if !provider_ok(provider) {
        bail!("provider must be chatgpt, claude, or gemini");
    }
    let id = conversation_id_for_provider(provider, conversation_id)
        .context("invalid conversation id for provider")?;
    ensure_private_dir(root)?;
    let path = enrollment_path(root);
    let mut list = match private_file_len(&path)? {
        Some(_) => parse_enrollment_bytes(&fs::read(&path)?)?,
        None => Vec::new(),
    };
    if let Some((_, _, existing_prov)) = list.iter_mut().find(|(p, c, _)| p == provider && *c == id)
    {
        *existing_prov |= provisional;
    } else {
        list.push((provider.to_owned(), id, provisional));
    }
    let serialized: Vec<EnrollmentEntry> = list
        .into_iter()
        .map(|(p, c, prov)| EnrollmentEntry::from_parts(p, c, prov))
        .collect();
    let tmp = root.join(".enrolled.json.tmp");
    match fs::symlink_metadata(&tmp) {
        Ok(meta) if meta.file_type().is_file() => fs::remove_file(&tmp)?,
        Ok(_) => bail!("refusing non-regular {}", tmp.display()),
        Err(_) => {}
    }
    {
        let mut f = create_new_private(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&serialized)?)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    sync_dir(root)
}

/// Enroll a Gemini chat whose messages so far should be stored too, instead of
/// being treated as history. Has no effect on the history of a chat that the
/// capture host has already seen.
///
/// # Errors
/// Fails on an invalid provider/ID or I/O error.
pub fn enroll_from_start(root: &Path, provider: &str, conversation_id: &str) -> Result<()> {
    if provider != "gemini" {
        bail!("only a Gemini chat can be enrolled from its start");
    }
    enroll(root, provider, conversation_id)?;
    let host = CaptureHost::open(root, Sanitizer::default(), u64::MAX)?;
    let seen = host.lane_lines::<HistoryLine>("history", provider)?;
    if seen.iter().any(|l| l.conversation_id == conversation_id) {
        return Ok(());
    }
    let line = serde_json::to_vec(&HistoryLine {
        conversation_id: conversation_id.to_owned(),
        exchange_ids: Vec::new(),
    })?;
    host.append_durable("history", provider, &line)?;
    Ok(())
}

impl CaptureHost {
    /// Open the store under `root` (created 0700 if missing).
    ///
    /// # Errors
    /// Fails if `root` or a lane directory is not private, or the enrollment
    /// file is malformed.
    pub fn open(root: &Path, sanitizer: Sanitizer, lane_cap_bytes: u64) -> Result<Self> {
        ensure_private_dir(root)?;
        for lane in LANES {
            let dir = root.join(lane);
            ensure_private_dir(&dir)?;
            for entry in fs::read_dir(&dir)? {
                private_file_len(&entry?.path())?;
            }
        }
        let enrolled = load_enrollment(root)?;
        Ok(Self {
            root: root.to_path_buf(),
            sanitizer,
            enrolled,
            lane_cap_bytes,
            greeted: false,
        })
    }

    /// Path of a lane file for a provider.
    #[must_use]
    pub fn lane_file(&self, lane: &str, provider: &str) -> PathBuf {
        let name = match lane {
            "canonical" => "observed",
            "gaps" => "gaps",
            "history" => "history",
            _ => "provisional",
        };
        self.root
            .join(lane)
            .join(format!("{name}-{provider}.ndjson"))
    }

    fn append_durable(&self, lane: &str, provider: &str, line: &[u8]) -> Result<bool> {
        let path = self.lane_file(lane, provider);
        let existing = private_file_len(&path)?;
        if existing.unwrap_or(0) + line.len() as u64 + 1 > self.lane_cap_bytes {
            return Ok(false);
        }
        let created = existing.is_none();
        let mut f = if created {
            create_new_private(&path)?
        } else {
            open_append(&path)?
        };
        f.write_all(line)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        if created {
            sync_dir(&self.root.join(lane))?;
        }
        Ok(true)
    }

    /// Recheck the current private enrollment file before each authorization.
    /// Revocation, downgrade, malformed or inaccessible enrollment must not
    /// leave a previously granted permission active in a running host.
    fn enrollment_state(&mut self, provider: &str, conversation: &str) -> (bool, bool) {
        let key = (provider.to_owned(), conversation.to_owned());
        self.enrolled = load_enrollment(&self.root).unwrap_or_default();
        match self.enrolled.get(&key) {
            Some(&prov) => (true, prov),
            None => (false, false),
        }
    }

    fn is_enrolled(&mut self, provider: &str, conversation: &str) -> bool {
        self.enrollment_state(provider, conversation).0
    }

    fn nack(seq: u64, reason: &str) -> Outbound {
        Outbound::Nack {
            seq,
            reason: reason.to_owned(),
        }
    }

    /// Handle one inbound frame and return the reply. Nothing is written
    /// unless the reply is `ack`.
    pub fn handle_frame(&mut self, frame: &[u8]) -> Outbound {
        let message: Inbound = match serde_json::from_slice(frame) {
            Ok(m) => m,
            Err(_) => return Self::nack(0, "invalid"),
        };
        match message {
            Inbound::Hello { protocol, .. } => {
                if protocol == CAPTURE_PROTOCOL {
                    self.greeted = true;
                    Outbound::Ready {
                        protocol: CAPTURE_PROTOCOL.to_owned(),
                    }
                } else {
                    Self::nack(0, "protocol")
                }
            }
            Inbound::Turn { seq, record } if self.greeted => self.canonical(seq, &record),
            Inbound::Provisional { seq, record } if self.greeted => self.provisional(seq, &record),
            Inbound::CheckEnrollment {
                seq,
                provider,
                conversation_id,
            } if self.greeted => self.check_enrollment(seq, &provider, &conversation_id),
            Inbound::History {
                seq,
                provider,
                conversation_id,
                exchange_ids,
            } if self.greeted => self.history(seq, &provider, &conversation_id, exchange_ids),
            Inbound::VolatileGap {
                seq,
                provider,
                conversation_id,
                lost_count,
                reason,
                observed_at,
            } if self.greeted => self.gap(
                seq,
                &provider,
                &conversation_id,
                lost_count,
                &reason,
                observed_at.as_deref(),
            ),
            Inbound::Turn { seq, .. }
            | Inbound::Provisional { seq, .. }
            | Inbound::CheckEnrollment { seq, .. }
            | Inbound::History { seq, .. }
            | Inbound::VolatileGap { seq, .. } => Self::nack(seq, "no_hello"),
        }
    }

    fn check_enrollment(&mut self, seq: u64, provider: &str, conversation_id: &str) -> Outbound {
        if !provider_ok(provider) {
            return Outbound::Enrollment {
                seq,
                enrolled: false,
                provisional: false,
            };
        }
        let Some(conversation) = conversation_id_for_provider(provider, conversation_id) else {
            return Outbound::Enrollment {
                seq,
                enrolled: false,
                provisional: false,
            };
        };
        let (enrolled, provisional) = self.enrollment_state(provider, &conversation);
        Outbound::Enrollment {
            seq,
            enrolled,
            provisional,
        }
    }

    /// Lines of a lane file, empty when it does not exist yet.
    fn lane_lines<T: serde::de::DeserializeOwned>(
        &self,
        lane: &str,
        provider: &str,
    ) -> Result<Vec<T>> {
        let path = self.lane_file(lane, provider);
        if private_file_len(&path)?.is_none() {
            return Ok(Vec::new());
        }
        // A torn last line is a write that was never acknowledged.
        Ok(fs::read(&path)?
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect())
    }

    /// Which of a page's finished exchanges are new since the chat was first
    /// seen. The first list of a chat becomes its history and is never stored.
    /// Later, an unknown exchange above every known one is older history that
    /// the page loaded on demand; any other unknown exchange is new.
    fn history(
        &mut self,
        seq: u64,
        provider: &str,
        conversation_id: &str,
        exchange_ids: Vec<String>,
    ) -> Outbound {
        let conversation = conversation_id_for_provider(provider, conversation_id);
        let (Some(conversation), "gemini") = (conversation, provider) else {
            return Self::nack(seq, "invalid");
        };
        if exchange_ids.is_empty()
            || exchange_ids.len() > MAX_HISTORY_IDS
            || exchange_ids
                .iter()
                .any(|id| message_id_for_provider(provider, id).is_none())
        {
            return Self::nack(seq, "invalid");
        }
        if !self.is_enrolled(provider, &conversation) {
            return Self::nack(seq, "not_enrolled");
        }
        let (Ok(seen), Ok(stored)) = (
            self.lane_lines::<HistoryLine>("history", provider),
            self.lane_lines::<StoredTurn>("canonical", provider),
        ) else {
            return Self::nack(seq, "storage");
        };
        let mut first_visit = true;
        let mut known = HashSet::new();
        for line in seen {
            if line.conversation_id == conversation {
                first_visit = false;
                known.extend(line.exchange_ids);
            }
        }
        known.extend(
            stored
                .into_iter()
                .filter(|t| t.conversation_id == conversation && t.role == "assistant")
                .map(|t| t.message_id),
        );
        let older = if first_visit {
            exchange_ids.len()
        } else {
            exchange_ids
                .iter()
                .position(|id| known.contains(id))
                .unwrap_or(0)
        };
        let mut new = exchange_ids;
        let old: Vec<String> = new.drain(..older).collect();
        new.retain(|id| !known.contains(id));
        if !old.is_empty() {
            let line = serde_json::to_vec(&HistoryLine {
                conversation_id: conversation,
                exchange_ids: old,
            });
            if let refused @ Outbound::Nack { .. } = self.write(seq, "history", provider, line) {
                return refused;
            }
        }
        Outbound::History { seq, new }
    }

    fn canonical(&mut self, seq: u64, r: &RawObservedTurn) -> Outbound {
        if !provider_ok(&r.provider) {
            return Self::nack(seq, "invalid");
        }
        let Some(conversation) = conversation_id_for_provider(&r.provider, &r.conversation_id)
        else {
            return Self::nack(seq, "invalid");
        };
        if !surface_ok(r.surface.as_deref())
            || !timestamp_ok(r.occurred_at.as_deref())
            || !timestamp_ok(r.observed_at.as_deref())
        {
            return Self::nack(seq, "invalid");
        }
        if !self.is_enrolled(&r.provider, &conversation) {
            return Self::nack(seq, "not_enrolled");
        }
        let Some(message_id) = r
            .message_id
            .as_deref()
            .and_then(|id| message_id_for_provider(&r.provider, id))
        else {
            return Self::nack(seq, "identity_required");
        };
        let Some(role) = role(&r.role) else {
            return Self::nack(seq, "invalid");
        };
        if !r.is_final {
            return Self::nack(seq, "not_final");
        }
        let text = canonical_visible_text(&self.sanitizer, &r.text);
        if text.trim().is_empty() {
            return Self::nack(seq, "empty");
        }
        let title = r
            .title
            .as_deref()
            .map(|t| truncate_utf8_bytes(&self.sanitizer.scrub(t), MAX_TITLE_BYTES));
        let line = CanonicalLine {
            schema: OBSERVED_TURN_SCHEMA,
            provider: &r.provider,
            surface: r.surface.as_deref(),
            conversation_id: conversation,
            message_id,
            role,
            is_final: true,
            text,
            occurred_at: r.occurred_at.as_deref(),
            observed_at: r.observed_at.as_deref(),
            title,
        };
        self.write(seq, "canonical", &r.provider, serde_json::to_vec(&line))
    }

    fn provisional(&mut self, seq: u64, r: &RawProvisionalTurn) -> Outbound {
        if !provider_ok(&r.provider) {
            return Self::nack(seq, "invalid");
        }
        let (Some(conversation), Some(observation), Some(epoch)) = (
            conversation_id_for_provider(&r.provider, &r.conversation_id),
            uuid(&r.observation_id),
            uuid(&r.session_epoch),
        ) else {
            return Self::nack(seq, "invalid");
        };
        if !surface_ok(r.surface.as_deref()) || !timestamp_ok(r.observed_at.as_deref()) {
            return Self::nack(seq, "invalid");
        }
        let (enrolled, provisional_allowed) = self.enrollment_state(&r.provider, &conversation);
        if !enrolled {
            return Self::nack(seq, "not_enrolled");
        }
        if !provisional_allowed {
            return Self::nack(seq, "provisional_not_enrolled");
        }
        let supersedes = match r.supersedes.as_deref() {
            None => None,
            Some(s) => match uuid(s) {
                Some(s) => Some(s),
                None => return Self::nack(seq, "invalid"),
            },
        };
        let Some(role) = role(&r.role) else {
            return Self::nack(seq, "invalid");
        };
        if !matches!(r.finality.as_str(), "final" | "unknown") {
            return Self::nack(seq, "not_final");
        }
        let text = canonical_visible_text(&self.sanitizer, &r.text);
        if text.trim().is_empty() {
            return Self::nack(seq, "empty");
        }
        let record = ProvisionalRecord {
            schema: PROVISIONAL_TURN_SCHEMA.to_owned(),
            provider: r.provider.clone(),
            surface: r.surface.clone(),
            conversation_id: conversation,
            observation_id: observation,
            session_epoch: epoch,
            supersedes,
            role: role.to_owned(),
            finality: r.finality.clone(),
            text_sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
            text,
            observed_at: r.observed_at.clone(),
            occurred_at: None,
            position_hint: r.position_hint,
        };
        self.write(seq, "provisional", &r.provider, serde_json::to_vec(&record))
    }

    fn gap(
        &mut self,
        seq: u64,
        provider: &str,
        conversation_id: &str,
        lost_count: u64,
        reason: &str,
        observed_at: Option<&str>,
    ) -> Outbound {
        let reason_ok = !reason.is_empty()
            && reason.len() <= 32
            && reason.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        let Some(conversation) = conversation_id_for_provider(provider, conversation_id) else {
            return Self::nack(seq, "invalid");
        };
        if !provider_ok(provider) || !reason_ok || !timestamp_ok(observed_at) {
            return Self::nack(seq, "invalid");
        }
        if !self.is_enrolled(provider, &conversation) {
            return Self::nack(seq, "not_enrolled");
        }
        let line = serde_json::to_vec(&serde_json::json!({
            "schema": "sessionmunch.capture-gap.v1",
            "provider": provider,
            "conversation_id": conversation,
            "lost_count": lost_count,
            "reason": reason,
            "observed_at": observed_at,
        }));
        match self.write(seq, "gaps", provider, line) {
            Outbound::Ack { seq, .. } => Outbound::Ack {
                seq,
                lane: "gap".to_owned(),
            },
            other => other,
        }
    }

    fn write(
        &self,
        seq: u64,
        lane: &str,
        provider: &str,
        line: serde_json::Result<Vec<u8>>,
    ) -> Outbound {
        let Ok(line) = line else {
            return Self::nack(seq, "invalid");
        };
        match self.append_durable(lane, provider, &line) {
            Ok(true) => Outbound::Ack {
                seq,
                lane: lane.to_owned(),
            },
            Ok(false) => Self::nack(seq, "backpressure"),
            Err(_) => Self::nack(seq, "storage"),
        }
    }

    /// Serve frames until end of input. Replies are written after durable
    /// writes. An unreadable frame ends the session.
    ///
    /// # Errors
    /// Fails on a malformed frame or output I/O error.
    pub fn serve(&mut self, input: &mut impl Read, output: &mut impl Write) -> Result<()> {
        while let Some(frame) = read_frame(input)? {
            let reply = self.handle_frame(&frame);
            write_frame(output, &serde_json::to_vec(&reply)?)?;
        }
        Ok(())
    }
}

/// Per-conversation reconciliation counts (report only, nothing promoted).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ReconcileCounts {
    /// Provisional records considered (latest revision per element).
    pub provisional: usize,
    /// Export messages in the conversation.
    pub export: usize,
    /// One-to-one matches (each export message consumed once, order kept).
    pub matched: usize,
    /// Provisional records refused because counts per (role, text) differ.
    pub ambiguous: usize,
    /// Provisional records without any export candidate.
    pub unmatched_provisional: usize,
}

/// Compare provisional observations with an explicit export, one-to-one,
/// separately for each `session_epoch` (each page load is an independent
/// re-observation of the same thread, so a reload never causes false
/// ambiguity). Within an epoch: keys are role + sha256 of sanitized text,
/// order is kept, each export message is consumed at most once, and a key
/// whose provisional count differs from its export count is ambiguous for
/// every record with that key. Exact repeats of the same observation (same
/// `observation_id` and text) count once; distinct observations are never
/// merged. Nothing is promoted.
#[must_use]
pub fn reconcile(
    provisional: &[ProvisionalRecord],
    export: &HostedChatExport,
) -> BTreeMap<String, ReconcileCounts> {
    let superseded: HashSet<&str> = provisional
        .iter()
        .filter_map(|r| r.supersedes.as_deref())
        .collect();
    let mut seen = HashSet::new();
    // conversation -> epochs in first-seen order -> records in observed order
    let mut by_conv: HashMap<&str, Vec<(&str, Vec<&ProvisionalRecord>)>> = HashMap::new();
    for r in provisional {
        if superseded.contains(r.observation_id.as_str())
            || !seen.insert((r.observation_id.as_str(), r.text_sha256.as_str()))
        {
            continue;
        }
        let epochs = by_conv.entry(r.conversation_id.as_str()).or_default();
        match epochs
            .iter_mut()
            .find(|(e, _)| *e == r.session_epoch.as_str())
        {
            Some((_, records)) => records.push(r),
            None => epochs.push((r.session_epoch.as_str(), vec![r])),
        }
    }
    let mut out = BTreeMap::new();
    for chat in &export.chats {
        let conv = chat.transcript.native_session_id.as_str();
        let epochs = by_conv.remove(conv).unwrap_or_default();
        let events: Vec<(String, String)> = chat
            .transcript
            .events
            .iter()
            .map(|e| {
                (
                    e.role.clone().unwrap_or_default(),
                    format!("{:x}", Sha256::digest(e.content.as_bytes())),
                )
            })
            .collect();
        let mut counts = ReconcileCounts {
            export: events.len(),
            ..Default::default()
        };
        let key = |role: &str, sha: &str| (role.to_owned(), sha.to_owned());
        let mut e_count: HashMap<(String, String), usize> = HashMap::new();
        for (role, sha) in &events {
            *e_count.entry(key(role, sha)).or_default() += 1;
        }
        for (_, records) in &epochs {
            counts.provisional += records.len();
            let mut p_count: HashMap<(String, String), usize> = HashMap::new();
            for r in records {
                *p_count.entry(key(&r.role, &r.text_sha256)).or_default() += 1;
            }
            let mut consumed = vec![false; events.len()];
            let mut cursor = 0;
            for r in records {
                let k = key(&r.role, &r.text_sha256);
                match e_count.get(&k) {
                    None => counts.unmatched_provisional += 1,
                    Some(n) if *n != p_count[&k] => counts.ambiguous += 1,
                    Some(_) => {
                        let hit = (cursor..events.len())
                            .find(|&i| !consumed[i] && key(&events[i].0, &events[i].1) == k);
                        if let Some(i) = hit {
                            consumed[i] = true;
                            cursor = i + 1;
                            counts.matched += 1;
                        } else {
                            counts.ambiguous += 1;
                        }
                    }
                }
            }
        }
        out.insert(conv.to_owned(), counts);
    }
    for (conv, epochs) in by_conv {
        let n: usize = epochs.iter().map(|(_, records)| records.len()).sum();
        out.insert(
            conv.to_owned(),
            ReconcileCounts {
                provisional: n,
                unmatched_provisional: n,
                ..Default::default()
            },
        );
    }
    out
}

/// Read a provisional lane file.
///
/// # Errors
/// Fails on unreadable files or malformed lines.
pub fn read_provisional(path: &Path) -> Result<Vec<ProvisionalRecord>> {
    let raw = fs::read_to_string(path)?;
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .enumerate()
        .map(|(i, l)| {
            let r: ProvisionalRecord =
                serde_json::from_str(l).with_context(|| format!("line {}", i + 1))?;
            if r.schema != PROVISIONAL_TURN_SCHEMA {
                bail!("line {}: not a provisional record", i + 1);
            }
            Ok(r)
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt as _;

    const CONV: &str = "11111111-1111-4111-8111-111111111111";
    const MSG: &str = "22222222-2222-4222-8222-222222222222";
    const EPOCH: &str = "33333333-3333-4333-8333-333333333333";

    fn host(root: &Path, cap: u64) -> CaptureHost {
        enroll_with_provisional(root, "claude", CONV, true).unwrap();
        let mut h = CaptureHost::open(root, Sanitizer::default(), cap).unwrap();
        assert_eq!(
            h.handle_frame(
                json!({"type":"hello","protocol":CAPTURE_PROTOCOL})
                    .to_string()
                    .as_bytes()
            ),
            Outbound::Ready {
                protocol: CAPTURE_PROTOCOL.into()
            }
        );
        h
    }

    fn turn(seq: u64, text: &str, msg: Option<&str>) -> Vec<u8> {
        let mut record = json!({"provider":"claude","conversation_id":CONV,"role":"assistant","final":true,"text":text});
        if let Some(m) = msg {
            record["message_id"] = json!(m);
        }
        json!({"type":"turn","seq":seq,"record":record})
            .to_string()
            .into_bytes()
    }

    fn prov(seq: u64, obs: &str, text: &str, supersedes: Option<&str>, finality: &str) -> Vec<u8> {
        let mut record = json!({"provider":"claude","conversation_id":CONV,"observation_id":obs,
            "session_epoch":EPOCH,"role":"assistant","finality":finality,"text":text,"position_hint":3});
        if let Some(s) = supersedes {
            record["supersedes"] = json!(s);
        }
        json!({"type":"provisional","seq":seq,"record":record})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn frames_round_trip_and_reject_oversize() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"{\"a\":1}").unwrap();
        let mut cur = std::io::Cursor::new(buf);
        assert_eq!(read_frame(&mut cur).unwrap().unwrap(), b"{\"a\":1}");
        assert!(read_frame(&mut cur).unwrap().is_none());
        let mut big = ((MAX_FRAME_BYTES + 1) as u32).to_ne_bytes().to_vec();
        big.extend([0u8; 8]);
        assert!(read_frame(&mut std::io::Cursor::new(big)).is_err());
    }

    /// Sanitized by the canonical scrubber (typed label, trailing whitespace
    /// trimmed), durable and private before the ACK.
    #[test]
    fn canonical_turn_is_sanitized_durable_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cap");
        let mut h = host(&root, 1 << 20);
        let secret = "key ghp_FAKEFAKEFAKEFAKE0123456789 done  ";
        assert_eq!(
            h.handle_frame(&turn(7, secret, Some(MSG))),
            Outbound::Ack {
                seq: 7,
                lane: "canonical".into()
            }
        );
        let path = h.lane_file("canonical", "claude");
        let line: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&path).unwrap().trim_end_matches('\n'))
                .unwrap();
        assert_eq!(
            line["text"],
            canonical_visible_text(&Sanitizer::default(), secret)
        );
        assert!(line["text"].as_str().unwrap().contains("[REDACTED:"));
        // Canonical text: scrubbed, CRLF -> LF, trailing whitespace removed.
        assert!(line["text"].as_str().unwrap().ends_with("done"));
        assert_eq!(line["schema"], OBSERVED_TURN_SCHEMA);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(root.join("canonical"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(!h.lane_file("provisional", "claude").exists());
    }

    /// No invented identity: a turn without a native message UUID is refused
    /// and nothing is written; it is never moved to another lane by the host.
    #[test]
    fn canonical_requires_native_message_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = host(&dir.path().join("cap"), 1 << 20);
        assert_eq!(
            h.handle_frame(&turn(1, "hello", None)),
            CaptureHost::nack(1, "identity_required")
        );
        assert!(!h.lane_file("canonical", "claude").exists());
        assert!(!h.lane_file("provisional", "claude").exists());
    }

    #[test]
    fn provisional_lane_is_separate_with_null_time_and_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = host(&dir.path().join("cap"), 1 << 20);
        let obs = Uuid::new_v4().to_string();
        assert_eq!(
            h.handle_frame(&prov(2, &obs, "answer ", None, "final")),
            Outbound::Ack {
                seq: 2,
                lane: "provisional".into()
            }
        );
        assert!(!h.lane_file("canonical", "claude").exists());
        let recs = read_provisional(&h.lane_file("provisional", "claude")).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].occurred_at, None);
        assert_eq!(recs[0].text, "answer");
        assert_eq!(
            recs[0].text_sha256,
            format!("{:x}", Sha256::digest(b"answer"))
        );
        assert_eq!(recs[0].observation_id, obs);
    }

    #[test]
    fn refusals_write_nothing_and_never_echo_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cap");
        let mut h = host(&root, 1 << 20);
        let other = json!({"type":"turn","seq":3,"record":{"provider":"claude","conversation_id":"44444444-4444-4444-8444-444444444444",
            "message_id":MSG,"role":"assistant","final":true,"text":"secretcanary"}}).to_string();
        assert_eq!(
            h.handle_frame(other.as_bytes()),
            CaptureHost::nack(3, "not_enrolled")
        );
        assert_eq!(
            h.handle_frame(&prov(
                4,
                &Uuid::new_v4().to_string(),
                "x",
                None,
                "streaming"
            )),
            CaptureHost::nack(4, "not_final")
        );
        let smuggled = json!({"type":"turn","seq":5,"record":{"provider":"claude","conversation_id":CONV,"message_id":MSG,
            "role":"assistant","final":true,"text":"secretcanary","html":"<div>"}}).to_string();
        let reply = h.handle_frame(smuggled.as_bytes());
        assert_eq!(reply, CaptureHost::nack(0, "invalid"));
        assert!(
            !serde_json::to_string(&reply)
                .unwrap()
                .contains("secretcanary")
        );
        let mut fresh = CaptureHost::open(&root, Sanitizer::default(), 1 << 20).unwrap();
        assert_eq!(
            fresh.handle_frame(&turn(6, "x", Some(MSG))),
            CaptureHost::nack(6, "no_hello")
        );
        assert!(!h.lane_file("canonical", "claude").exists());
    }

    #[test]
    fn backpressure_refuses_without_partial_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = host(&dir.path().join("cap"), 400);
        assert!(matches!(
            h.handle_frame(&turn(1, "short", Some(MSG))),
            Outbound::Ack { .. }
        ));
        let before = fs::read(h.lane_file("canonical", "claude")).unwrap();
        assert_eq!(
            h.handle_frame(&turn(2, &"y".repeat(500), Some(MSG))),
            CaptureHost::nack(2, "backpressure")
        );
        assert_eq!(
            fs::read(h.lane_file("canonical", "claude")).unwrap(),
            before
        );
    }

    #[test]
    fn refuses_non_private_storage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cap");
        fs::create_dir_all(root.join("canonical")).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(root.join("canonical"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(CaptureHost::open(&root, Sanitizer::default(), 1 << 20).is_err());
    }

    /// Titles are cut on a character boundary with the canonical helper.
    #[test]
    fn title_truncation_is_utf8_safe() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = host(&dir.path().join("cap"), 1 << 20);
        let title = format!("{}é", "a".repeat(MAX_TITLE_BYTES - 1));
        let msg = json!({"type":"turn","seq":9,"record":{"provider":"claude","conversation_id":CONV,"message_id":MSG,
            "role":"user","final":true,"text":"t","title":title}}).to_string();
        assert!(matches!(
            h.handle_frame(msg.as_bytes()),
            Outbound::Ack { .. }
        ));
        let line: serde_json::Value = serde_json::from_str(
            fs::read_to_string(h.lane_file("canonical", "claude"))
                .unwrap()
                .trim_end(),
        )
        .unwrap();
        let stored = line["title"].as_str().unwrap();
        assert!(stored.len() <= MAX_TITLE_BYTES && !stored.contains('\u{FFFD}'));
    }

    /// The importer re-scrubs canonical lines; scrub must be idempotent on its
    /// own output for identity to equal the export path.
    #[test]
    fn scrub_is_idempotent_on_redacted_output() {
        let s = Sanitizer::default();
        for raw in [
            "token ghp_FAKEFAKEFAKEFAKE0123456789",
            "OPENAI_API_KEY=sk-leak-1234567890abcdef and more",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789",
            "AKIAFAKEFAKEFAKEFAKE aws",
            "jwt=eyJFAKEfakeFAKEfake.eyJFAKEfakeFAKEfake.FAKEfakeFAKEfakeFAKEfake",
            "MY_INTERNAL_API_KEY=aaaaaaaaaaaa and DB_PASSWORD=hunter2",
            "connect to postgres://admin:hunter2@db.internal/prod",
            "trailing spaces stay   ",
        ] {
            let canon = canonical_visible_text(&s, raw);
            assert_eq!(canonical_visible_text(&s, &canon), canon);
            let once = s.scrub(raw);
            assert_eq!(
                s.scrub(&once),
                once,
                "not idempotent for a sample of kind {}",
                once.len()
            );
        }
    }

    fn export_with(texts: &[(&str, &str)]) -> HostedChatExport {
        use crate::{ExportedTranscript, HostedChat};
        use sessionmunch_core::{AgentKind, NewWorkstreamEvent, SessionId, WorkstreamEventKind};
        let events = texts
            .iter()
            .enumerate()
            .map(|(i, (role, text))| NewWorkstreamEvent {
                event_id: format!("e{i}"),
                agent: AgentKind::ClaudeChat,
                native_session_id: CONV.into(),
                source_record_id: Some(format!("m{i}")),
                kind: WorkstreamEventKind::Message,
                role: Some((*role).into()),
                content: Sanitizer::default().scrub(text),
                occurred_at: None,
                metadata: json!({}),
            })
            .collect();
        HostedChatExport {
            chats: vec![HostedChat {
                session_id: SessionId(Uuid::nil()),
                transcript: ExportedTranscript {
                    native_session_id: CONV.into(),
                    events,
                    ..Default::default()
                },
            }],
            ..Default::default()
        }
    }

    fn rec(obs: &str, role: &str, text: &str, supersedes: Option<&str>) -> ProvisionalRecord {
        let text = Sanitizer::default().scrub(text);
        ProvisionalRecord {
            schema: PROVISIONAL_TURN_SCHEMA.into(),
            provider: "claude".into(),
            surface: None,
            conversation_id: CONV.into(),
            observation_id: obs.into(),
            session_epoch: EPOCH.into(),
            supersedes: supersedes.map(Into::into),
            role: role.into(),
            finality: "final".into(),
            text_sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
            text,
            observed_at: None,
            occurred_at: None,
            position_hint: None,
        }
    }

    /// One-to-one: each export message consumed once; equal text keeps both
    /// when counts agree; mismatched counts are refused as ambiguous;
    /// superseded revisions and exact repeats of one observation don't count.
    #[test]
    fn reconcile_is_one_to_one_and_refuses_ambiguity() {
        let a = Uuid::new_v4().to_string();
        let b = Uuid::new_v4().to_string();
        let c = Uuid::new_v4().to_string();
        let d = Uuid::new_v4().to_string();
        let e = Uuid::new_v4().to_string();
        let export = export_with(&[
            ("user", "continue"),
            ("assistant", "ok"),
            ("user", "continue"),
            ("assistant", "done"),
        ]);
        let provisional = vec![
            rec(&a, "user", "continue", None),
            rec(&b, "assistant", "draft", None),
            rec(&c, "assistant", "ok", Some(&b)), // edit of b; b excluded
            rec(&a, "user", "continue", None),    // exact repeat of a, counted once
            rec(&d, "user", "continue", None),
            rec(&e, "assistant", "done", None),
        ];
        let report = reconcile(&provisional, &export);
        assert_eq!(
            report[CONV],
            ReconcileCounts {
                provisional: 4,
                export: 4,
                matched: 4,
                ambiguous: 0,
                unmatched_provisional: 0
            }
        );

        // Three provisional "continue" vs two in the export: all three refused.
        let f = Uuid::new_v4().to_string();
        let mut more = provisional.clone();
        more.push(rec(&f, "user", "continue", None));
        let report = reconcile(&more, &export);
        assert_eq!(report[CONV].ambiguous, 3);
        assert_eq!(report[CONV].matched, 2);
    }

    #[test]
    fn running_host_revokes_or_downgrades_cached_enrollment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cap");
        let mut h = host(&root, 1 << 20);
        assert_eq!(h.enrollment_state("claude", CONV), (true, true));
        let path = enrollment_path(&root);
        let replace = |bytes: &[u8]| {
            let tmp = root.join("test-replace");
            fs::write(&tmp, bytes).unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).unwrap();
            fs::rename(&tmp, &path).unwrap();
        };
        replace(b"[]");
        assert_eq!(h.enrollment_state("claude", CONV), (false, false));
        assert_eq!(
            h.handle_frame(&prov(
                1,
                &Uuid::new_v4().to_string(),
                "revoked",
                None,
                "final"
            )),
            CaptureHost::nack(1, "not_enrolled")
        );
        assert!(!h.lane_file("provisional", "claude").exists());
        enroll(&root, "claude", CONV).unwrap();
        assert_eq!(h.enrollment_state("claude", CONV), (true, false));
        assert_eq!(
            h.handle_frame(&prov(
                2,
                &Uuid::new_v4().to_string(),
                "downgraded",
                None,
                "final"
            )),
            CaptureHost::nack(2, "provisional_not_enrolled")
        );
        enroll_with_provisional(&root, "claude", CONV, true).unwrap();
        assert_eq!(h.enrollment_state("claude", CONV), (true, true));
        replace(b"malformed");
        assert_eq!(h.enrollment_state("claude", CONV), (false, false));
        assert_eq!(
            h.handle_frame(&turn(3, "malformed", Some(MSG))),
            CaptureHost::nack(3, "not_enrolled")
        );
        assert!(!h.lane_file("canonical", "claude").exists());
    }

    #[test]
    fn check_enrollment_and_provisional_opt_in_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cap");
        enroll(&root, "claude", CONV).unwrap();
        let mut h = CaptureHost::open(&root, Sanitizer::default(), 1 << 20).unwrap();
        assert_eq!(
            h.handle_frame(
                json!({"type":"check_enrollment","seq":1,"provider":"claude","conversation_id":CONV})
                    .to_string()
                    .as_bytes()
            ),
            CaptureHost::nack(1, "no_hello")
        );
        assert_eq!(
            h.handle_frame(
                json!({"type":"hello","protocol":CAPTURE_PROTOCOL})
                    .to_string()
                    .as_bytes()
            ),
            Outbound::Ready {
                protocol: CAPTURE_PROTOCOL.into()
            }
        );
        assert_eq!(
            h.handle_frame(
                json!({"type":"check_enrollment","seq":2,"provider":"claude","conversation_id":CONV})
                    .to_string()
                    .as_bytes()
            ),
            Outbound::Enrollment {
                seq: 2,
                enrolled: true,
                provisional: false
            }
        );
        assert_eq!(
            h.handle_frame(&prov(
                3,
                &Uuid::new_v4().to_string(),
                "blocked",
                None,
                "final"
            )),
            CaptureHost::nack(3, "provisional_not_enrolled")
        );
        assert_eq!(
            h.handle_frame(
                json!({"type":"check_enrollment","seq":4,"provider":"claude","conversation_id":"44444444-4444-4444-8444-444444444444"})
                    .to_string()
                    .as_bytes()
            ),
            Outbound::Enrollment {
                seq: 4,
                enrolled: false,
                provisional: false
            }
        );
        enroll_with_provisional(&root, "claude", CONV, true).unwrap();
        assert_eq!(
            h.handle_frame(
                json!({"type":"check_enrollment","seq":5,"provider":"claude","conversation_id":CONV})
                    .to_string()
                    .as_bytes()
            ),
            Outbound::Enrollment {
                seq: 5,
                enrolled: true,
                provisional: true
            }
        );
        assert_eq!(
            h.handle_frame(&prov(
                6,
                &Uuid::new_v4().to_string(),
                "allowed",
                None,
                "final"
            )),
            Outbound::Ack {
                seq: 6,
                lane: "provisional".into()
            }
        );
    }
    #[test]
    fn gemini_conversation_ids_are_case_sensitive_and_bounded() {
        assert_eq!(
            conversation_id_for_provider("gemini", "AbC_123-xyz").as_deref(),
            Some("AbC_123-xyz")
        );
        assert_ne!(
            conversation_id_for_provider("gemini", "AbC"),
            conversation_id_for_provider("gemini", "abc")
        );
        assert!(conversation_id_for_provider("gemini", "../etc").is_none());
        assert!(conversation_id_for_provider("gemini", &"a".repeat(129)).is_none());
        assert!(conversation_id_for_provider("gemini", "").is_none());
        assert!(conversation_id_for_provider("claude", "AbC_123").is_none());
        assert!(conversation_id_for_provider("chatgpt", "AbC_123").is_none());
        assert!(conversation_id_for_provider("unknown", CONV).is_none());
    }
    #[test]
    fn gemini_history_is_what_was_there_first_and_the_rest_is_new() {
        let root = std::env::temp_dir().join(format!("sm-gemini-{}", Uuid::new_v4()));
        enroll(&root, "gemini", "old").unwrap();
        enroll_from_start(&root, "gemini", "fresh").unwrap();
        let open = || {
            let mut h = CaptureHost::open(&root, Sanitizer::default(), 1 << 20).unwrap();
            let hello = json!({"type":"hello","protocol":CAPTURE_PROTOCOL});
            h.handle_frame(hello.to_string().as_bytes());
            h
        };
        let ids = |n: &[u8]| n.iter().map(|n| format!("r_{n:016x}")).collect::<Vec<_>>();
        let ask = |h: &mut CaptureHost, chat: &str, n: &[u8]| {
            let frame = json!({"type":"history","seq":1,"provider":"gemini",
                "conversation_id":chat,"exchange_ids":ids(n)});
            h.handle_frame(frame.to_string().as_bytes())
        };
        let new = |n: &[u8]| Outbound::History {
            seq: 1,
            new: ids(n),
        };
        let mut h = open();
        assert_eq!(ask(&mut h, "old", &[4, 5]), new(&[]), "first visit");
        // State survives a new host process; a new exchange stays new until stored.
        let mut h = open();
        assert_eq!(ask(&mut h, "old", &[4, 5, 6]), new(&[6]));
        for role in ["user", "assistant"] {
            assert_eq!(ask(&mut h, "old", &[5, 6]), new(&[6]), "before {role}");
            let frame = json!({"type":"turn","seq":2,"record":{"provider":"gemini",
                "conversation_id":"old","message_id":ids(&[6])[0],"role":role,"text":"t","final":true}});
            assert!(matches!(
                h.handle_frame(frame.to_string().as_bytes()),
                Outbound::Ack { .. }
            ));
        }
        assert_eq!(ask(&mut h, "old", &[5, 6]), new(&[]));
        // Older history loaded by scrolling is not new, and is remembered.
        assert_eq!(ask(&mut h, "old", &[2, 3, 4, 5, 6, 7]), new(&[7]));
        assert_eq!(ask(&mut h, "old", &[2, 3]), new(&[]));
        // A chat enrolled from its start has no history.
        assert_eq!(ask(&mut h, "fresh", &[1, 2]), new(&[1, 2]));
        // Refusals.
        assert_eq!(
            ask(&mut h, "unenrolled", &[1]),
            CaptureHost::nack(1, "not_enrolled")
        );
        assert_eq!(ask(&mut h, "old", &[]), CaptureHost::nack(1, "invalid"));
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn gemini_turns_need_an_exchange_id_and_both_roles_are_kept() {
        let root = std::env::temp_dir().join(format!("sm-gemini-{}", Uuid::new_v4()));
        enroll(&root, "gemini", "AbC_123").unwrap();
        let mut h = CaptureHost::open(&root, Sanitizer::default(), 1 << 20).unwrap();
        let mut send = |value: serde_json::Value| h.handle_frame(value.to_string().as_bytes());
        let _ = send(json!({"type":"hello","protocol":CAPTURE_PROTOCOL}));
        let check = |seq: u64, id: &str| json!({"type":"check_enrollment","seq":seq,"provider":"gemini","conversation_id":id});
        assert_eq!(
            send(check(1, "AbC_123")),
            Outbound::Enrollment {
                seq: 1,
                enrolled: true,
                provisional: false
            }
        );
        assert_eq!(
            send(check(2, "abc_123")),
            Outbound::Enrollment {
                seq: 2,
                enrolled: false,
                provisional: false
            }
        );
        let turn = |seq: u64, id: &str, role: &str| {
            json!({"type":"turn","seq":seq,"record":{"provider":"gemini","conversation_id":"AbC_123",
                "message_id":id,"role":role,"text":format!("{role} text"),"final":true}})
        };
        for (seq, id) in [
            (3, CONV),
            (4, "r_00"),
            (5, "r_00000000000000AA"),
            (6, "0123456789abcdef"),
        ] {
            assert_eq!(
                send(turn(seq, id, "user")),
                CaptureHost::nack(seq, "identity_required"),
                "{id}"
            );
        }
        for (seq, role) in [(7, "user"), (8, "assistant")] {
            assert_eq!(
                send(turn(seq, "r_0123456789abcdef", role)),
                Outbound::Ack {
                    seq,
                    lane: "canonical".into()
                }
            );
        }
        let lane = root.join("canonical/observed-gemini.ndjson");
        let live = crate::read_observed_visible_turns(
            &lane,
            crate::HostedChatProvider::Gemini,
            "acct",
            &Sanitizer::default(),
        )
        .unwrap();
        assert!(live.losses.is_empty() && live.notes.is_empty(), "{live:?}");
        assert_eq!(live.chats.len(), 1);
        let events = &live.chats[0].transcript.events;
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].source_record_id, events[1].source_record_id);
        let _ = std::fs::remove_dir_all(root);
    }
}
