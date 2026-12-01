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
use crate::{HostedChatExport, OBSERVED_TURN_SCHEMA};
use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use sessionmunch_core::{Sanitizer, truncate_utf8_bytes};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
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
        /// `canonical` or `provisional`.
        lane: String,
    },
    /// Nothing was written. `reason` is a fixed code, never content.
    Nack {
        /// Echoed sequence (0 when unparseable).
        seq: u64,
        /// Fixed reason code.
        reason: String,
    },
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
    enrolled: HashSet<(String, String)>,
    lane_cap_bytes: u64,
    greeted: bool,
}

fn uuid(value: &str) -> Option<String> {
    Uuid::parse_str(value).ok().map(|u| u.to_string())
}

fn provider_ok(p: &str) -> bool {
    matches!(p, "chatgpt" | "claude")
}

fn role(r: &str) -> Option<&'static str> {
    match r {
        "user" | "human" => Some("user"),
        "assistant" => Some("assistant"),
        _ => None,
    }
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    if dir.exists() {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
            bail!("{} must be a private (0700) directory", dir.display());
        }
    } else {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// The enrollment file under a capture root.
#[must_use]
pub fn enrollment_path(root: &Path) -> PathBuf {
    root.join("enrolled.json")
}

/// Add one `(provider, conversation UUID)` to the enrollment file.
///
/// # Errors
/// Fails on an invalid provider/UUID or I/O error.
pub fn enroll(root: &Path, provider: &str, conversation_id: &str) -> Result<()> {
    if !provider_ok(provider) {
        bail!("provider must be chatgpt or claude");
    }
    let id = uuid(conversation_id).context("conversation must be a UUID")?;
    ensure_private_dir(root)?;
    let path = enrollment_path(root);
    let mut list: Vec<(String, String)> = if path.exists() {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        Vec::new()
    };
    if !list.iter().any(|(p, c)| p == provider && *c == id) {
        list.push((provider.to_owned(), id));
    }
    let tmp = root.join(".enrolled.json.tmp");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(&list)?)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    sync_dir(root)
}

impl CaptureHost {
    /// Open the store under `root` (created 0700 if missing).
    ///
    /// # Errors
    /// Fails if `root` or a lane directory is not private, or the enrollment
    /// file is malformed.
    pub fn open(root: &Path, sanitizer: Sanitizer, lane_cap_bytes: u64) -> Result<Self> {
        ensure_private_dir(root)?;
        for lane in ["canonical", "provisional"] {
            ensure_private_dir(&root.join(lane))?;
        }
        let path = enrollment_path(root);
        let enrolled = if path.exists() {
            let list: Vec<(String, String)> =
                serde_json::from_slice(&fs::read(&path)?).context("malformed enrollment file")?;
            list.into_iter().collect()
        } else {
            HashSet::new()
        };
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
        let name = if lane == "canonical" {
            "observed"
        } else {
            "provisional"
        };
        self.root
            .join(lane)
            .join(format!("{name}-{provider}.ndjson"))
    }

    fn append_durable(&self, lane: &str, provider: &str, line: &[u8]) -> Result<bool> {
        let path = self.lane_file(lane, provider);
        let existing = match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
                    bail!("lane file must be a private regular file");
                }
                meta.len()
            }
            Err(_) => 0,
        };
        if existing + line.len() as u64 + 1 > self.lane_cap_bytes {
            return Ok(false);
        }
        let created = existing == 0 && !path.exists();
        let mut f = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        f.write_all(line)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        if created {
            sync_dir(&self.root.join(lane))?;
        }
        Ok(true)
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
            Inbound::Hello { protocol } => {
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
            Inbound::Turn { seq, .. } | Inbound::Provisional { seq, .. } => {
                Self::nack(seq, "no_hello")
            }
        }
    }

    fn canonical(&mut self, seq: u64, r: &RawObservedTurn) -> Outbound {
        if !provider_ok(&r.provider) {
            return Self::nack(seq, "invalid");
        }
        let Some(conversation) = uuid(&r.conversation_id) else {
            return Self::nack(seq, "invalid");
        };
        if !self
            .enrolled
            .contains(&(r.provider.clone(), conversation.clone()))
        {
            return Self::nack(seq, "not_enrolled");
        }
        let Some(message_id) = r.message_id.as_deref().and_then(uuid) else {
            return Self::nack(seq, "identity_required");
        };
        let Some(role) = role(&r.role) else {
            return Self::nack(seq, "invalid");
        };
        if !r.is_final {
            return Self::nack(seq, "not_final");
        }
        let text = self.sanitizer.scrub(&r.text);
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
            uuid(&r.conversation_id),
            uuid(&r.observation_id),
            uuid(&r.session_epoch),
        ) else {
            return Self::nack(seq, "invalid");
        };
        if !self
            .enrolled
            .contains(&(r.provider.clone(), conversation.clone()))
        {
            return Self::nack(seq, "not_enrolled");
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
        let text = self.sanitizer.scrub(&r.text);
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

/// Compare provisional observations with an explicit export, one-to-one.
/// Keys are role + sha256 of sanitized text; order within a conversation is
/// kept; a key whose provisional count differs from its export count is
/// ambiguous for every record with that key. Exact repeats of the same
/// observation (same `observation_id` and text) count once; distinct
/// observations are never merged.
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
    let mut by_conv: HashMap<&str, Vec<&ProvisionalRecord>> = HashMap::new();
    for r in provisional {
        if superseded.contains(r.observation_id.as_str())
            || !seen.insert((r.observation_id.as_str(), r.text_sha256.as_str()))
        {
            continue;
        }
        by_conv
            .entry(r.conversation_id.as_str())
            .or_default()
            .push(r);
    }
    let mut out = BTreeMap::new();
    for chat in &export.chats {
        let conv = chat.transcript.native_session_id.as_str();
        let records = by_conv.remove(conv).unwrap_or_default();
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
            provisional: records.len(),
            export: events.len(),
            ..Default::default()
        };
        let key = |role: &str, sha: &str| (role.to_owned(), sha.to_owned());
        let mut p_count: HashMap<(String, String), usize> = HashMap::new();
        for r in &records {
            *p_count.entry(key(&r.role, &r.text_sha256)).or_default() += 1;
        }
        let mut e_count: HashMap<(String, String), usize> = HashMap::new();
        for (role, sha) in &events {
            *e_count.entry(key(role, sha)).or_default() += 1;
        }
        let mut consumed = vec![false; events.len()];
        let mut cursor = 0;
        for r in &records {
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
        out.insert(conv.to_owned(), counts);
    }
    for (conv, records) in by_conv {
        out.insert(
            conv.to_owned(),
            ReconcileCounts {
                provisional: records.len(),
                unmatched_provisional: records.len(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CONV: &str = "11111111-1111-4111-8111-111111111111";
    const MSG: &str = "22222222-2222-4222-8222-222222222222";
    const EPOCH: &str = "33333333-3333-4333-8333-333333333333";

    fn host(root: &Path, cap: u64) -> CaptureHost {
        enroll(root, "claude", CONV).unwrap();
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
    /// kept), durable and private before the ACK.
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
        assert_eq!(line["text"], Sanitizer::default().scrub(secret));
        assert!(line["text"].as_str().unwrap().contains("[REDACTED:"));
        assert!(line["text"].as_str().unwrap().ends_with("done  "));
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
        assert_eq!(recs[0].text, "answer ");
        assert_eq!(
            recs[0].text_sha256,
            format!("{:x}", Sha256::digest(b"answer "))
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
}
