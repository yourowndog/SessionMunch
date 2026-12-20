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
//   the element carries a native message UUID and the turn is final.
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
        seenNative: new Set(), liveUser: null, liveFresh: new Set(), initialized: false,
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

    function visibleText(element) {
      const target = profile.textSelector ? element.querySelector(profile.textSelector) : element;
      // innerText follows rendering, so hidden content is omitted. No trimming
      // or scrubbing here: the Rust host is the only normalizer.
      if (!target) return "";
      let text = target.innerText;
      if ((!text || !text.trim()) && profile.fallbackTextContent) {
        const cs = global.getComputedStyle ? global.getComputedStyle(target) : null;
        if (!cs || (cs.display !== "none" && cs.visibility !== "hidden")) {
          if (typeof target.cloneNode === "function") {
            const clone = target.cloneNode(true);
            for (const sel of profile.textExcludeSelectors || []) {
              for (const node of clone.querySelectorAll(sel)) node.remove();
            }
            return clone.textContent || "";
          }
          return target.textContent || "";
        }
      }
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
      const nativeId = (element, role) => {
        const raw = profile.messageIdResolver ? profile.messageIdResolver(element, role) :
          (profile.messageIdAttribute ? element.getAttribute(profile.messageIdAttribute) : null);
        return raw && UUID.test(raw) ? raw.toLowerCase() : null;
      };
      // Untimed ChatGPT history stays provisional. Only a new accepted user ID
      // seen during a real streaming episode can establish a fresh pair.
      // Use the mutation-time streaming latch so sub-settleMs responses still
      // register as a live streaming episode instead of falling back to provisional.
      if (profile.livePairOnly) {
        const ids = found.map(({element, role}) => nativeId(element, role));
        const streaming = Boolean(global.document.querySelector(profile.globalStreamingSelector));
        const observedStreaming = streaming || streamingObservedSinceLastScan;
        streamingObservedSinceLastScan = false;
        const lastUser = found.findLastIndex(x => x.role === "user");
        const uid = ids[lastUser];
        if (state.initialized && observedStreaming && uid && !state.seenNative.has(uid)) state.liveUser = uid;
        if (!streaming && state.liveUser && uid === state.liveUser) {
          const last = found.length - 1;
          if (last > lastUser && found[last].role === "assistant" && ids[last] && finality(found[last].element, "assistant") === "final") {
            state.liveFresh.add(uid); state.liveFresh.add(ids[last]); state.liveUser = null;
          }
        }
        for (const id of ids) if (id) state.seenNative.add(id);
        state.initialized = true;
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
        const text = visibleText(element);
        if (text.trim().length === 0) return;
        const rawId = nativeId(element, role);
        const now = new Date().toISOString();
        if (rawId && (!profile.livePairOnly || state.liveFresh.has(rawId) || occurredAt(element))) {
          if (fin !== "final") {
            countOnce("non_final", element);
            return;
          }
          const messageId = rawId.toLowerCase();
          if (state.lastCanonical.get(messageId) === text) return;
          state.lastCanonical.set(messageId, text);
          const record = {
            schema: SCHEMA, provider, surface, conversation_id: conversation,
            message_id: messageId, role, final: true, text, observed_at: now,
          };
          const occurred = occurredAt(element);
          if (occurred) record.occurred_at = occurred;
          pending.push(record);
          counts.emitted += 1;
          return;
        }
        countOnce("no_message_id", element);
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

    const rescanMs = options?.rescanMs ?? 5000;
    let observer = null;
    let started = false;
    let timer = null;
    let streamingObservedSinceLastScan = false;
    let rescanTimer = null;
    function schedule() {
      if (profile.livePairOnly && profile.globalStreamingSelector &&
          global.document.querySelector(profile.globalStreamingSelector)) {
        streamingObservedSinceLastScan = true;
      }
      if (timer !== null) global.clearTimeout(timer);
      timer = global.setTimeout(() => { timer = null; scan(); }, settleMs);
    }
    function stop() {
      if (observer) observer.disconnect();
      observer = null;
      if (timer !== null) global.clearTimeout(timer);
      timer = null;
      if (rescanTimer !== null) global.clearInterval(rescanTimer);
      rescanTimer = null;
    }
    return {
      scan,
      start() {
        started = true;
        observer = new global.MutationObserver(schedule);
        observer.observe(global.document.body, { subtree: true, childList: true, characterData: true, attributes: true });
        if (rescanMs > 0 && typeof global.setInterval === "function") {
          rescanTimer = global.setInterval(() => { if (observer) scan(); }, rescanMs);
        }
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
