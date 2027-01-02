# Visible-turn collector (prototype)

**Status:** prototype, tested only against a synthetic fixture (MUNCH-022).
It ships with **no** ChatGPT or Claude profile and has **not** been pointed at
any real or authenticated page.

The collector reads finalized visible chat turns from a page the owner has
enrolled and emits `sessionmunch.observed-visible-turn.v1` NDJSON. That output
goes into `sessionmunch import chats --format observed`, which uses the same
session and event identity as account exports, so live capture, restarts and
later exports deduplicate.

## Pieces

| File | Role |
|---|---|
| `collector.js` | In-page collector. A surface profile selects message elements. It reads rendered visible text (`innerText`), which skips hidden DOM. Records stay in memory until the runner drains them. The collector sends nothing itself. |
| `profiles/fixture.json` | Profile for the synthetic fixture only. |
| `run.mjs` | Local runner. Drives headless Chromium over `--remote-debugging-pipe` (no TCP listener). Each run gets a fresh temporary profile that is deleted afterwards; HTTP(S) and WebSocket traffic (loopback and IP literals included) goes to a refusing proxy, every hostname resolves to NOTFOUND, WebRTC may not send non-proxied UDP, and no display variables are passed through. Tests assert HTTP, WebSocket and STUN/UDP egress against local listeners; nothing beyond those paths is claimed. Uses Node built-ins only. |
| `test/` | Synthetic fixture page and `node --test` suite. |

## Fail-closed rules (same as the importer)

A message is emitted only when all of these hold:

- The page URL contains a native conversation UUID.
- The element carries a native message UUID.
- The role is `user` or `assistant`.
- The message is not streaming.
- The visible text changed since the last emission for that message ID.

Everything else is counted, never guessed. The collector never derives an
identity from position, title, URL shape, time or text.

| Page event | What the collector emits | What the importer does with it |
|---|---|---|
| Edit (same ID, new text) | A new record | A new revision |
| Regeneration (new native ID) | A new message | A new message |
| Same text under two different IDs | Two messages | Two messages |
| Partial or streaming turn | Nothing | Nothing (never reaches it) |
| Tool block or hidden reasoning | Nothing | Nothing (never reaches it) |

## Running the tests

```bash
CHROME_HEADLESS_SHELL=/path/to/chrome-headless-shell \
SESSIONMUNCH_BIN=/path/to/sessionmunch \
node --test test/
```

`SESSIONMUNCH_BIN` is optional; without it the importer round trip is skipped (7 tests: 6 pass, 1 skip). When set, the emitted NDJSON is checked with
`import chats --format observed --dry-run` under an isolated `HOME` and data
directory.

## Extension prototype and native host (2026-12-01)

The collector also ships as an unpacked MV3 extension prototype for the local capture host. It is tested on synthetic pages only and is not installed or enrolled anywhere.

| File | Role |
|---|---|
| `extension/manifest.json` | MV3. Permission `nativeMessaging` only: no storage, cookies, scripting or host permissions. Content scripts match `claude.ai/chat/*`, `chatgpt.com/c/*` and `gemini.google.com/*` (the whole site, because a chat opened from the Gemini home page loads no new page). The page is still not read until the open chat is enrolled. |
| `extension/content.js` | Runs the collector with the provisional lane on and hands records to the worker. Keeps text in memory only. |
| `extension/background.js` | Bridges records to `com.sessionmunch.capture_host` through `transport.js`. |
| `transport.js` | Memory-only, ACK-gated queue (details below). |
| `profiles.js` | Provider profiles shared by the extension and the tests (details below). |
| `native-host/` | Host manifest template plus a wrapper that runs `sessionmunch capture-host serve`. See `docs/web-capture-host.md`. |

**Transport behaviour** (`transport.js`):
- A record is forgotten only after the host's `ack`, which the host sends after its own fsync.
- After a disconnect, everything unacknowledged is resent.
- `backpressure`/`storage` NACKs, or the in-memory bound, stop capture (fail closed).
- A poison NACK drops and counts that one record.

**Profiles** (`profiles.js`): they model the structure observed read-only on 2026-11-30 through the supported BTO route, and do not ship with the extension packaged.
- Claude: per-role selectors and `data-is-streaming` finality.
- ChatGPT: `h4` heading turns, with assistant finality `unknown`.
- Selectors marked `UNVERIFIED` were not observed live.
- Gemini: both page layouts (Angular and React). See "Gemini" below.

**Identity and lanes.** The browser never scrubs, hashes or derives identity; the Rust host and importer are the sole authority.
- Turns with a native message UUID go to the canonical lane.
- Everything else goes to the separate provisional lane, and only when `provisional: true`. There, observation IDs are random per element, an edit `supersedes` the earlier observation, and equal text on different elements is never merged.
- Provisional records are never imported, searched, summarized or used as cursors.
- Reconciliation against an export (`capture-host reconcile`) is report-only and refuses ambiguity.

**Collector behaviour.**
- Scans are debounced (`settleMs`, default 250).
- Leaving the chat route, a conversation switch (new `session_epoch`) or an `authWallSelector` match stops or resets capture.

**Test layers.**

| Suite | What it exercises | Needs |
|---|---|---|
| `test/live-shape.test.mjs` | Collector on live-shaped synthetic fixtures | `CHROME_HEADLESS_SHELL` |
| `test/transport.test.mjs` | Transport against the real host over native-messaging framing: delivery, restart/resend, outage, backpressure, poison, memory bound, plus a static no-persistence check | `SESSIONMUNCH_BIN` |
| `test/extension.e2e.test.mjs` | Real Chromium (new headless) loads the unpacked extension in a throwaway profile, with a profile-local host manifest, a loopback fixture server and all other traffic blocked. It asserts the host stored provisional records and that a page-only canary never reaches the browser profile on disk. | `CHROMIUM_BIN`, `SESSIONMUNCH_BIN` |

Without those variables, the tests that need them are skipped.

**Queue status (read-only).** `extension/status.html` shows the background
transport counters: `pending`, `connected`, `open`, `stopped`, `acked`,
`sent`, `reconnects`, a `rejected` total and `page_shape`. Open
`chrome-extension://<extension id>/status.html` in the same browser profile.
It sends the existing `{type: "status"}` message and shows numbers and state
names only, never turn text, conversation IDs or credentials. It is not
web-accessible, so provider pages cannot load it, and it adds no permission.
`pending` is the count of records not yet acknowledged as durably stored by
the host. Reloading or stopping the extension discards them.

**Provider controls inside a turn.** A profile can list
`textExcludeSelectors`. A matching control is removed at most once, and only
when it is the last content of the turn body and its exact rendered label ends
the text; the line break before it goes too. Text that merely ends with the
same words is kept. The
ChatGPT profile uses `["button"]`, so its "Show more" expander on long user
messages does not create a second revision of the same message. A label
inside the text is kept.

**Native identity resolvers (from the deployed fleet package).** Profiles may
match `conversationIdPattern` against the URL path only (`pathOnly`), so a
query or hash can never supply a conversation ID. Claude takes a message ID
from its transcript row (`data-of`) only when the row holds exactly one
message and exactly one `<time datetime>`, which also becomes `occurred_at`;
anything ambiguous stays provisional. ChatGPT's untimed message IDs
(`data-chatgpt-search-message-ids`, plus `data-accepted-prompt-id` for user
turns) are canonical only for a pair first seen during a live streaming
episode (`livePairOnly`); history already on the page stays provisional. The
background worker strips the collector's NDJSON `schema` tag before sending a
canonical turn, because the host's raw turn frame rejects unknown fields.
Tests cover these rules with synthetic fixtures only.

**Gemini.** Gemini renders the server's exchange ID (`r_` and 16 hex digits)
on each reply. The prompt has no ID of its own.

- A message is identified by chat ID, exchange ID and role. A prompt takes the
  ID of the reply directly after it, never a later one. Conflicting or missing
  IDs leave the turn provisional.
- An exchange is canonical if it was seen while it streamed, or if it appeared
  after the chat was first seen. That covers messages written on a phone. The
  page lists its finished exchange IDs, and the host says which ones are new.
- What a chat already held on its first visit is its history. It has no time and
  may also come from a Takeout import, so it stays provisional. Older messages
  that load later, above the known ones, are history too.
- For a chat you follow from its beginning, `capture-host enroll --provider
  gemini --from-start` stores the messages already in it as well. Leave it out
  for a chat that you import from Takeout, or they are stored twice.
- With `--provisional`, the provisional lane also keeps a copy of every stored
  message, so its readers see the whole chat.
- An old reply regenerated under the same ID while no capturing browser shows it
  is missed.
- A background tab pauses Gemini's rendering. A reply that arrives there is
  recorded once the tab is shown.
- New text under the same exchange ID is a new revision. A new exchange ID is a
  new message.
- Text is read from the rendered page without buttons, code-block headers,
  screen-reader labels or model thoughts.
- If an enrolled Gemini chat shows no recognizable message or no usable ID for
  20 seconds, the toolbar icon shows `!` and the status page reports
  `page_shape` as `no_turns` or `no_ids`. Google has probably changed the page.

The Angular layout was checked on a real enrolled chat in January 2027, from
the page through the capture host and the importer.

**Not yet proven:**
- whether regenerating a Gemini reply keeps its exchange ID, and Gemini's React layout, on a real enrolled chat;
- live enrollment;
- real provider DOM nesting for the `UNVERIFIED` selectors;
- the resolver attribute shapes above on today's provider pages (observed live in December 2026, not re-verified here);
- live edit, regenerate and logout;
- export parity on real data (D15).

## Requirements a real surface must meet

These are checks, not assumptions. Each surface (ChatGPT web, Claude web, and
any desktop app) needs an owner decision and an owner-selected harmless
thread before a profile for it is written.

1. **Native conversation ID** must be in the page URL as a UUID that matches
   the account export's conversation ID for the same thread.
2. **Native message ID** must be present on each rendered message, and it
   must equal the export's message ID for the same message. If it is absent,
   or it differs from the export (for example a DOM-local ID), the surface
   fails closed: nothing is captured for it.
3. **A finality signal** must reliably mark streaming, interrupted and
   stopped turns. Without one, only post-completion rescans are safe; that
   needs evidence before use.
4. **Visible text boundary:** the profile's text selector must cover
   rendered message text only. Tool calls, artifacts, citations, attachments
   and hidden reasoning stay out unless separately approved.
5. **Edit and regeneration behaviour** must be observed on a harmless
   thread. Does an edit keep the message ID? Does regeneration create a new
   one? Is the old branch still rendered?
6. **Account label:** use the same stable non-secret label as exports. A
   collector must never read account identity from cookies or storage.
7. **Supported access only.** No private APIs, response interception,
   cookie or storage reads, credential handling, or automated sending.
   Enrollment is per thread or per tab with explicit owner action, and stops
   on logout or revocation.
8. **Desktop apps** (Electron) offer no supported injection point.
   Desktop-originated threads are covered only when viewed on the web or
   through an account export. The collector makes no desktop claim.
9. **Transport:** records leave the page only through the local runner (or a
   future reviewed browser extension) into the local import. There is no
   direct network send from the page.
10. **Acceptance evidence** for each surface:
    - exact app or site version;
    - an ID equality check against an export of the same thread;
    - replay, edit, regeneration and restart checks;
    - a privacy check for hidden reasoning and tool content;
    - the coverage limits written down.

Until a surface passes all of these, use account export (historical only) for
it.
