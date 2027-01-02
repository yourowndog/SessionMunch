# Web capture host (MUNCH-022 prototype)

**Status:** prototype, tested on synthetic inputs only. It is not installed, not enrolled anywhere, and nothing it writes is ingested automatically.

The host is a Chrome/Chromium native-messaging host built into the existing `sessionmunch` binary as `sessionmunch capture-host`. A user-enrolled MV3 extension runs the existing visible-turn collector in the page and sends each finalized turn to the host. The host is the **only** place text is sanitized or given identity: the Rust `Sanitizer` and the importer remain the sole authority, and the browser never scrubs, hashes or derives IDs.

## Data path

```text
page (collector, memory only) --native messaging--> capture-host (Rust)
                                                     |- sanitize (canonical Sanitizer)
                                                     |- write line, fsync file, fsync dir
                                                     '- ACK {seq}  ->  page drops it from memory
canonical lane:   <data>/capture-host/canonical/observed-<provider>.ndjson
                  sessionmunch.observed-visible-turn.v1, only with a native message UUID
                  -> imported only by an explicit `sessionmunch import chats --format observed`
provisional lane: <data>/capture-host/provisional/provisional-<provider>.ndjson
                  sessionmunch.provisional-visible-turn.v1, never imported/searched/summarized
```

- **Browser.** Raw page text exists only in the page/extension memory, bounded. It is released only on a durable ACK. On a NACK `backpressure`, or when the host is disconnected, capture stops (fail closed); nothing raw is persisted in the browser.
- **Host writes.** Each write follows the same order: append one line to a 0600 file, fsync the file, fsync the 0700 directory, then ACK. Startup refuses lane directories or files with group/world permission bits.
- **Enrollment.** Only `(provider, conversation UUID)` pairs listed by `capture-host enroll` are accepted; anything else gets NACK `not_enrolled`. With no enrollment file, nothing is accepted.
- **Canonical lane.**
  - It requires a native conversation UUID, a native message UUID, role user/assistant and `final: true`. Gemini uses its own IDs instead: the case-sensitive chat ID from the URL and the exchange ID `r_<16 hex>`, which identifies a message together with its role.
  - A turn without a message UUID gets NACK `identity_required`. The host never invents IDs and never silently moves the turn to another lane.
  - Records are re-scrubbed by the importer. Scrub is idempotent on its own output (tested), so the event IDs equal the export path's.
- **Gemini history.** Gemini pages show no message times. The first exchange list received for a chat is written to `history/history-gemini.ndjson` and never stored as messages. Later lists are answered with the exchanges that are new since then and not stored yet. An unknown exchange above every known one is older history, not a new message.
- **Provisional lane.** For surfaces without native message IDs (currently both ChatGPT and Claude web).
  - The observation ID is a random UUID minted in the page per observed element, never ordinal or text-derived.
  - `session_epoch` changes on every page load. `supersedes` links an edit to the earlier observation of the same element.
  - `finality` is `final` or `unknown`; streaming turns are refused.
  - `occurred_at` is always null, so a provisional record can never pass the strict `--since` cutoff.
  - Records carry `text_sha256` of the sanitized text, and are bounded by a byte cap.
  - Equal text under different observation IDs is never collapsed. A restart creates new observation IDs, kept as distinct records.
- **Reconciliation** (`capture-host reconcile`). Report only.
  - It compares provisional records with an explicit export, one-to-one per conversation, using role plus the sanitized-text hash in observed order.
  - Each export message is consumed at most once. If a key's provisional count differs from its export count, every record with that key is reported `ambiguous`.
  - Superseded revisions are excluded.
  - It never promotes anything: promotion requires a verified native ID, time and export parity, separately approved.
- **Delivery to a hub.** It happens only through the existing importer and spool/drain (crash-safe batches, ACK-gated highwater, 400/422 poison quarantine tested in `drain.rs`), with the strict `--since` cutoff unchanged.

## Message protocol (`sessionmunch.capture-host.v1`)

Each frame is a 4-byte native-endian length followed by UTF-8 JSON, at most 1 MiB. Inbound messages are `hello`, `turn`, `provisional` and `history {seq, provider, conversation_id, exchange_ids}`, each with a monotonic `seq`. Outbound messages are `ready`, `ack {seq, lane}`, `history {seq, new}` and `nack {seq, reason}`.

Records use `deny_unknown_fields`. Error replies never echo content.

## Slice 1 hardening (Track C adversarial regressions, 2026-12-01)

- **Canonical visible text.** One definition for export, observed and capture-host paths: canonical scrub, then CRLF to LF, then trailing whitespace removed. The browser sends raw `innerText` and never normalizes.
- **Reconciliation per page load.** Reconciliation runs separately for each `session_epoch`, so a browser reload that re-observes the same turns never causes false ambiguity.
  - Within one epoch, a DOM node recreated by virtualized scrolling mints a new observation ID. Equal turns then exceed the export count and are reported `ambiguous`: fail-closed by design.
- **Enrollment and lane files.** Open refuses any group/world-accessible or symlinked enrollment file or existing lane file. Enrollment never follows or replaces a planted temp path.
- **Concurrent enrollment and revocation.** Every authorization re-reads the private enrollment file; removing or downgrading an entry takes effect without a host restart, and malformed or unreadable state denies writes. The extension binds each collector to its enrolled conversation and rechecks enrollment on its existing lifecycle timer. It stops on denial or changed route. This does not claim instantaneous browser-side observation revocation or real-provider acceptance.
- **`volatile_gap` messages.** These content-free messages are validated and stored in a separate `gaps/` lane, then acknowledged with `lane: "gap"`.
- **Validation.** `surface` must be `web`, `desktop` or `mobile`. Timestamps must parse as RFC 3339. Outbound frames are capped at 1 MiB.
- **Hello.** It accepts optional `extension_version`/`active_origins` and ignores them.
- **Unix only.** Lane privacy relies on POSIX permissions. Elsewhere the host compiles but refuses to open (fail closed), and its tests are Unix-gated.
