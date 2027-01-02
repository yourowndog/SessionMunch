// SessionMunch visible-turn collector (prototype, MUNCH-022).
//
// Runs inside a page the owner has enrolled and reads ONLY what is rendered
// as visible text for the turn elements a surface profile selects. It never
// reads cookies, storage or network responses, never scrubs, hashes or
// derives identity (the Rust capture host and importer are the sole
// authority), and never persists anything: records stay in memory until the
// transport drains them and the host durably acknowledges them.
//
// Two output lanes:
// - canonical (`drain()`): `sessionmunch.observed-visible-turn.v1`, ONLY when
//   the element carries a native message ID and the turn is final. The ID is a
//   UUID, or for Gemini the exchange ID `r_<16 hex>` (unique with the role).
// - provisional (`drainProvisional()`, opt-in via options.provisional): for
//   surfaces without native message IDs. Each observed element gets a random
//   observation UUID (never ordinal or text-derived); a text change on the same
//   element is a new observation that `supersedes` the previous one; equal text
//   on different elements stays separate. Finality is "final" or "unknown";
//   streaming turns are never emitted.
//
// Fail closed: no native conversation UUID in the URL, an auth wall, or a
// non-chat route stops emission; unknown roles and streaming turns are counted.
(function install(global) {
  "use strict";

  const SCHEMA = "sessionmunch.observed-visible-turn.v1";
  const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

  function createCollector(profile, options) {
    const provider = options && options.provider;
    if (provider !== "chatgpt" && provider !== "claude" && provider !== "gemini") {
      throw new Error("options.provider must be chatgpt, claude, or gemini");
    }
    if (typeof profile.conversationIdPattern !== "string") {
      throw new Error("profile.conversationIdPattern must be a string");
    }
    const surface = (options && options.surface) || "web";
    const provisionalEnabled = Boolean(options && options.provisional);
    // A page's history must hold still this long before it is listed.
    const historySettleMs = options && Number.isFinite(options.historySettleMs) ? options.historySettleMs : 1000;
    const HISTORY_RETRY_MS = 30000;
    const maxWaitMs = options && Number.isFinite(options.maxWaitMs) ? options.maxWaitMs : 1000;
    const settleMs = options && Number.isFinite(options.settleMs) ? options.settleMs : 250;
    const newUuid = (options && options.uuid) || (() => global.crypto.randomUUID());
    const conversationPattern = new RegExp(profile.conversationIdPattern);
    const legacyRoles = profile.roles || { user: "user", assistant: "assistant" };

    const pending = [];
    const pendingProvisional = [];
    const counts = {
      emitted: 0,
      provisional_emitted: 0,
      no_conversation_id: 0,
      no_message_id: 0,
      non_final: 0,
      unsupported_role: 0,
      stopped_auth_wall: 0,
      conversation_resets: 0,
    };
    let state = freshState(null);

    function freshState(conversation) {
      return {
        conversation,
        epoch: newUuid(),
        lastCanonical: new Map(),
        seenNative: new Set(), liveUser: null, liveFresh: new Set(), streamed: false, initialized: false,
        history: { list: "", since: 0, asked: null, retryAt: 0 },
        elements: new WeakMap(),
        seen: {
          no_conversation_id: new WeakSet(),
          no_message_id: new WeakSet(),
          non_final: new WeakSet(),
          unsupported_role: new WeakSet(),
        },
      };
    }
    function countOnce(kind, element) {
      if (!state.seen[kind].has(element)) {
        state.seen[kind].add(element);
        counts[kind] += 1;
      }
    }

    const GEMINI_ID = /^[A-Za-z0-9_-]{1,128}$/;
    const GEMINI_TURN_ID = /^r_[0-9a-f]{16}$/;
    function conversationId() {
      const match = conversationPattern.exec(profile.pathOnly ? global.location.pathname : global.location.href);
      const id = match && match[1];
      if (!id) return null;
      if (provider === "gemini") return GEMINI_ID.test(id) ? id : null;
      return UUID.test(id) ? id.toLowerCase() : null;
    }

    // Turn discovery: [{element, role}] in document order.
    function turns() {
      const doc = global.document;
      if (profile.roleSelectors) {
        const found = [];
        for (const [role, selector] of Object.entries(profile.roleSelectors)) {
          for (const element of doc.querySelectorAll(selector)) found.push({ element, role });
        }
        return found.sort((a, b) =>
          a.element.compareDocumentPosition(b.element) & global.Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1);
      }
      if (profile.headingSelector) {
        const found = [];
        for (const heading of doc.querySelectorAll(profile.headingSelector)) {
          const role = profile.headingRoles[heading.textContent.trim()];
          if (!role) continue;
          const element = profile.turnContainer ? heading.closest(profile.turnContainer) : heading.parentElement;
          if (element) found.push({ element, role });
        }
        return found;
      }
      return Array.from(doc.querySelectorAll(profile.messageSelector), (element) => ({
        element,
        role: legacyRoles[element.getAttribute(profile.roleAttribute)],
      }));
    }

    function finality(element, role) {
      if (profile.globalStreamingSelector && global.document.querySelector(profile.globalStreamingSelector)) {
        return "streaming";
      }
      const hit = (sel) => sel && (element.matches(sel) || element.querySelector(sel));
      if (hit(profile.streamingSelector) || hit(profile.streamingSelectors && profile.streamingSelectors[role])) {
        return "streaming";
      }
      if (hit(profile.finalSelectors && profile.finalSelectors[role])) return "final";
      if (profile.defaultFinality && profile.defaultFinality[role]) return profile.defaultFinality[role];
      return profile.streamingSelector ? "final" : "unknown";
    }

    // Rendered text of `root` without the parts `skip` matches anywhere inside
    // it. innerText cannot leave out a control in the middle of a message.
    function renderedText(root, skip) {
      let out = "";
      // The edges of a block break the line, but only around text: an empty
      // block in mid-sentence (Gemini's citation markers) leaves no trace.
      let broken = false;
      const add = (text) => {
        if (broken && out && !out.endsWith("\n")) out += "\n";
        broken = false;
        out += text;
      };
      const walk = (node, pre) => {
        if (node.nodeType === 3) {
          let text = pre ? node.data : node.data.replace(/\s+/g, " ");
          if (!pre && (out === "" || broken || /\s$/.test(out))) text = text.replace(/^ /, "");
          if (text) add(text);
          return;
        }
        if (node.nodeType !== 1 || (skip && node.matches(skip))) return;
        if (node.tagName === "BR") { add("\n"); return; }
        const style = global.getComputedStyle(node);
        if (style.display === "none" || style.visibility === "hidden") return;
        const cell = style.display === "table-cell";
        const block = !cell && !/^(inline|contents)/.test(style.display);
        const before = { length: out.length, broken };
        if (block) broken = true;
        for (const child of node.childNodes) walk(child, /^(pre|break-spaces)/.test(style.whiteSpace));
        if (cell) add("\t");
        if (block) broken = out.length > before.length || before.broken;
      };
      walk(root, false);
      return out.replace(/[ \t]+\n/g, "\n").replace(/^\n+|\s+$/g, "");
    }

    function visibleText(element, role) {
      if (profile.textSelectors) {
        const found = [...element.querySelectorAll(profile.textSelectors[role])]
          .filter((e) => !(profile.textSkipSelector && e.closest(profile.textSkipSelector)));
        return found.filter((e) => !found.some((o) => o !== e && o.contains(e)))
          .map((e) => renderedText(e, profile.textSkipSelector)).filter(Boolean).join("\n\n");
      }
      const target = profile.textSelector ? element.querySelector(profile.textSelector) : element;
      // innerText follows rendering, so hidden content is omitted. No trimming
      // or scrubbing here: the Rust host is the only normalizer.
      if (!target) return "";
      let text = target.innerText;
      // Provider controls rendered inside the turn body (ChatGPT's "Show more"
      // expander) are UI, not turn text. Each matching control is removed at
      // most once, and only when it is the last text-bearing content of the
      // body and its exact rendered label ends the text (plus the line break
      // before it). Turn text that merely ends with the same words is kept.
      // The Rust host still does all normalization.
      const controls = [...new Set((profile.textExcludeSelectors || [])
        .flatMap((sel) => [...target.querySelectorAll(sel)]))];
      // Last control first (reverse document order).
      controls.sort((a, b) => (a.compareDocumentPosition(b) & global.Node.DOCUMENT_POSITION_FOLLOWING ? 1 : -1));
      let removed = null; // content from here on is already gone
      for (const control of controls) {
        const label = control.innerText;
        if (!label || !label.trim()) continue;
        const after = global.document.createRange();
        after.setStartAfter(control);
        if (removed) after.setEndBefore(removed);
        else after.setEnd(target, target.childNodes.length);
        if (after.toString().trim() || !text.endsWith(label)) break;
        text = text.slice(0, -label.length).replace(/\n+$/, "");
        removed = control;
      }
      return text;
    }

    function nativeId(element, role) {
      const raw = profile.messageIdResolver ? profile.messageIdResolver(element, role) :
        (profile.messageIdAttribute ? element.getAttribute(profile.messageIdAttribute) : null);
      if (provider === "gemini") return raw && GEMINI_TURN_ID.test(raw) ? raw : null;
      return raw && UUID.test(raw) ? raw.toLowerCase() : null;
    }

    function scan() {
      if (!observer && started) return;
      if (options?.enrolledConversationId && conversationId() !== options.enrolledConversationId) {
        stop();
        return;
      }
      if (profile.authWallSelector && global.document.querySelector(profile.authWallSelector)) {
        counts.stopped_auth_wall += 1;
        stop();
        return;
      }
      const conversation = conversationId();
      if (conversation !== state.conversation) {
        if (state.conversation !== null) counts.conversation_resets += 1;
        state = freshState(conversation);
      }
      const found = turns();
      if (!conversation) {
        for (const { element } of found) countOnce("no_conversation_id", element);
        return;
      }
      // Untimed ChatGPT history stays provisional. Only a new accepted user ID
      // seen during a real streaming episode can establish a fresh pair.
      if (profile.livePairOnly) {
        const ids = found.map(({element, role}) => nativeId(element, role));
        const streaming = Boolean(global.document.querySelector(profile.globalStreamingSelector));
        const lastUser = found.findLastIndex(x => x.role === "user");
        const uid = ids[lastUser];
        // A short reply can get its ID and finish between two scans, so the
        // stream and the new ID need not be seen by the same scan.
        if (state.initialized && streaming) state.streamed = true;
        if (state.streamed && uid && !state.seenNative.has(uid)) state.liveUser = uid;
        if (!streaming && uid) state.streamed = false;
        if (!streaming && state.liveUser && uid === state.liveUser) {
          const last = found.length - 1;
          if (last > lastUser && found[last].role === "assistant" && ids[last] && finality(found[last].element, "assistant") === "final") {
            state.liveFresh.add(uid); state.liveFresh.add(ids[last]); state.liveUser = null;
          }
        }
        for (const id of ids) if (id) state.seenNative.add(id);
        // An empty page is still loading its history.
        if (found.length > 0) state.initialized = true;
      }
      found.forEach(({ element, role }, index) => {
        if (role !== "user" && role !== "assistant") {
          countOnce("unsupported_role", element);
          return;
        }
        const fin = finality(element, role);
        if (fin === "streaming") {
          countOnce("non_final", element);
          return;
        }
        const text = visibleText(element, role);
        if (text.trim().length === 0) return;
        const rawId = nativeId(element, role);
        const now = new Date().toISOString();
        if (rawId && (!profile.livePairOnly || state.liveFresh.has(rawId) || occurredAt(element))) {
          if (fin !== "final") {
            countOnce("non_final", element);
            return;
          }
          const messageId = rawId.toLowerCase();
          // A Gemini prompt and its reply share one exchange ID.
          const key = `${role}:${messageId}`;
          if (state.lastCanonical.get(key) === text) return;
          state.lastCanonical.set(key, text);
          const record = {
            schema: SCHEMA, provider, surface, conversation_id: conversation,
            message_id: messageId, role, final: true, text, observed_at: now,
          };
          const occurred = occurredAt(element);
          if (occurred) record.occurred_at = occurred;
          pending.push(record);
          counts.emitted += 1;
          if (!profile.mirrorProvisional) return;
        } else {
          countOnce("no_message_id", element);
        }
        if (!provisionalEnabled) return;
        const prior = state.elements.get(element);
        if (prior && prior.text === text) return;
        const observationId = newUuid();
        state.elements.set(element, { id: observationId, text });
        const record = {
          provider, surface, conversation_id: conversation, observation_id: observationId,
          session_epoch: state.epoch, role, finality: fin, text, observed_at: now, position_hint: index,
        };
        if (prior) record.supersedes = prior.id;
        pendingProvisional.push(record);
        counts.provisional_emitted += 1;
      });
    }

    function occurredAt(element) {
      let raw = profile.occurredAtResolver ? profile.occurredAtResolver(element) : null;
      if (!raw && profile.occurredAtAttribute) raw = element.getAttribute(profile.occurredAtAttribute);
      if (!raw && profile.occurredAtSelector) {
        const node = element.querySelector(profile.occurredAtSelector);
        raw = node && node.getAttribute("datetime");
      }
      return raw && !Number.isNaN(Date.parse(raw)) ? new Date(raw).toISOString() : null;
    }

    let observer = null;
    let started = false;
    let timer = null;
    let waitingSince = null;
    // Some changes, such as a tab becoming visible, mutate nothing.
    const rescanMs = options && Number.isFinite(options.rescanMs) ? options.rescanMs : 5000;
    let rescanTimer = null;
    // Debounced, but a long unbroken stream still gets a scan every maxWaitMs:
    // live-only profiles must see an exchange while it streams.
    function schedule() {
      // A reply can start and end between two scans.
      if (profile.livePairOnly && state.initialized && profile.globalStreamingSelector &&
          global.document.querySelector(profile.globalStreamingSelector)) state.streamed = true;
      const now = Date.now();
      if (waitingSince === null) waitingSince = now;
      if (timer !== null) global.clearTimeout(timer);
      const wait = Math.max(0, Math.min(settleMs, waitingSince + maxWaitMs - now));
      timer = global.setTimeout(() => { timer = null; waitingSince = null; scan(); }, wait);
    }
    // Content-free: whether the page still has the shape this profile expects.
    // "no_turns" and "no_ids" mean the provider changed its page.
    function shape() {
      if (!conversationId()) return "ok";
      const found = turns();
      if (found.length === 0) return "no_turns";
      return found.some(({ element, role }) => nativeId(element, role)) ? "ok" : "no_ids";
    }
    // Finished exchanges in page order, once per settled list; null otherwise.
    // The caller passes the host's answer to accept().
    function history() {
      const conversation = conversationId();
      if (!conversation || conversation !== state.conversation) return null;
      if (global.document.querySelector(profile.globalStreamingSelector)) return null;
      const ids = [];
      for (const { element, role } of turns()) {
        const id = role === "assistant" && finality(element, role) === "final" ? nativeId(element, role) : null;
        if (id && !ids.includes(id)) ids.push(id);
      }
      const list = ids.join();
      const h = state.history;
      const now = Date.now();
      if (list !== h.list) { h.list = list; h.since = now; h.retryAt = 0; }
      if (!list || list === h.asked || now - h.since < historySettleMs || now < h.retryAt) return null;
      h.asked = list;
      return ids;
    }
    function accept(ids) {
      if (!Array.isArray(ids)) {
        // No answer: ask again later.
        state.history.asked = null;
        state.history.retryAt = Date.now() + HISTORY_RETRY_MS;
        return;
      }
      for (const id of ids) state.liveFresh.add(id);
      if (ids.length > 0) scan();
    }
    function stop() {
      if (observer) observer.disconnect();
      observer = null;
      if (timer !== null) global.clearTimeout(timer);
      timer = null;
      waitingSince = null;
      if (rescanTimer !== null) global.clearInterval(rescanTimer);
      rescanTimer = null;
    }
    return {
      scan,
      shape,
      history,
      accept,
      start() {
        started = true;
        observer = new global.MutationObserver(schedule);
        observer.observe(global.document.body, { subtree: true, childList: true, characterData: true, attributes: true });
        if (rescanMs > 0) rescanTimer = global.setInterval(scan, rescanMs);
        scan();
      },
      stop,
      stopped() { return started && observer === null; },
      drain() { return pending.splice(0, pending.length); },
      drainProvisional() { return pendingProvisional.splice(0, pendingProvisional.length); },
      counts() { return { ...counts }; },
    };
  }

  global.__sessionmunchVisibleTurnCollector = { createCollector, SCHEMA };
})(globalThis);
