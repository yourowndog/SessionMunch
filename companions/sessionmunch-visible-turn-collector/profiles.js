// Provider profiles shared by the extension content script and the tests.
// They model the structure observed read-only on 2026-11-30 through the
// supported BTO route. Selectors marked UNVERIFIED were not observed there
// and must be re-verified before any real enrollment.
globalThis.__sessionmunchProfiles = {
  claude: {
    conversationIdPattern: "^/chat/([0-9a-fA-F-]{36})/?$",
    pathOnly: true,
    roleSelectors: { user: '[data-testid="user-message"]', assistant: '[data-testid="assistant-message"][data-is-streaming]' },
    // Provider-rendered transcript row IDs and occurrence times verified on live Claude.
    // Ambiguous rows/times remain provisional; never derive IDs from positions.
    messageIdResolver(element, role) {
      const row = element.closest('[data-transcript-row]');
      if (!row || row.querySelectorAll('[data-testid="user-message"],[data-testid="assistant-message"]').length !== 1 ||
          element.getAttribute('data-testid') !== `${role}-message`) return null;
      const id = row.getAttribute('data-of');
      return this.occurredAtResolver(element) && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id || '') ? id : null;
    },
    occurredAtResolver(element) {
      const row = element.closest('[data-transcript-row]');
      if (!row) return null;
      const values = [...new Set([...row.querySelectorAll('time[datetime]')].map(x => x.getAttribute('datetime')))];
      return values.length === 1 && !Number.isNaN(Date.parse(values[0])) ? values[0] : null;
    },
    streamingSelectors: { assistant: '[data-is-streaming="true"]' },
    finalSelectors: { assistant: '[data-is-streaming="false"]' },
    defaultFinality: { user: "final" },
    authWallSelector: 'a[href="/login"], input[type="email"]', // UNVERIFIED (Track A/B watchout)
  },
  chatgpt: {
    conversationIdPattern: "^/(?:g/[^/]+/)?c/([0-9a-fA-F-]{36})/?$",
    pathOnly: true,
    headingSelector: "main h4",
    headingRoles: { "You said:": "user", "ChatGPT said:": "assistant", "You said:You": "user", "ChatGPT said:ChatGPT": "assistant" },
    textSelector: ":scope > div", // UNVERIFIED: body element next to the heading
    // Expand/collapse controls inside a long user message are not turn text.
    textExcludeSelectors: ["button"],
    globalStreamingSelector: '[data-testid="stop-button"], button[aria-label="Stop"]',
    livePairOnly: true,
    messageIdResolver(element, role) {
      const body = element.querySelector(":scope > div");
      if (!body) return null;
      const raw = element.getAttribute("data-chatgpt-search-message-ids") || body.getAttribute("data-chatgpt-search-message-ids") || "";
      const ids = [...new Set(raw.trim().split(/\s+/).filter(Boolean))];
      if (ids.length !== 1) return null;
      if (role === "user" && body.getAttribute("data-accepted-prompt-id") !== ids[0]) return null;
      return ids[0];
    }, // UNVERIFIED (absent when idle)
    finalSelectors: { assistant: "[data-final-response][data-chatgpt-assistant-response]" }, // live DOM marker verified Dec4
    defaultFinality: { user: "final", assistant: "unknown" },
    authWallSelector: 'a[href="/login"], input[type="email"]', // UNVERIFIED (Track A/B watchout)
  },
  // Two page layouts are live: Angular (`user-query` / `model-response`
  // elements) and React (`section[data-test-id]`). Both render the server's
  // exchange ID, `r_<16 hex>`, on the reply; the prompt has none of its own and
  // is identified by its exchange ID plus role. The Angular shape was verified
  // on an enrolled chat (January 2027); the React one comes from published page
  // samples (December 2026) and is UNVERIFIED there.
  gemini: {
    conversationIdPattern: "^/(?:u/\\d+/)?(?:app|gem/[^/]+)/([A-Za-z0-9_-]+)/?$",
    pathOnly: true,
    roleSelectors: {
      user: 'user-query, section[data-test-id="user-query"]',
      assistant: 'model-response, section[data-test-id="model-response"]',
    },
    textSelectors: {
      user: '.query-text, [data-testid="user-prompt-content"]',
      assistant: 'message-content .markdown-main-panel, [data-model-response-turn-id]',
    },
    // Labels, icons and controls drawn inside a message are not its text.
    textSkipSelector: "button, mat-icon, model-thoughts, .cdk-visually-hidden, .code-block-decoration, .hide-from-message-actions, [data-hide-from-message-actions], [data-suppress-highlight-to-ask]",
    // History has no time and may also come from a Takeout import, so an
    // exchange is canonical only if it was seen while it streamed, or if the
    // host says that it appeared after the chat was first seen.
    livePairOnly: true,
    // The provisional lane stays complete for its readers.
    mirrorProvisional: true,
    messageIdResolver(element, role) {
      const ID = /^r_[0-9a-f]{16}$/;
      const only = (values) => {
        const ids = [...new Set(values.filter((v) => ID.test(v || "")))];
        return ids.length === 1 ? ids[0] : null;
      };
      const container = element.closest(".conversation-container");
      if (container) {
        // One container is one exchange; its ID must agree with the reply's.
        if (container.querySelectorAll("user-query").length > 1) return null;
        const own = only([`r_${container.id}`]);
        const reply = [...container.querySelectorAll('message-content[id^="message-content-id-r_"]')]
          .map((e) => e.id.slice("message-content-id-".length));
        return own && reply.every((id) => id === own) ? own : null;
      }
      const TURNS = 'section[data-test-id="user-query"], section[data-test-id="model-response"]';
      const replyId = (section) => only([...section.querySelectorAll("[data-model-response-turn-id]")]
        .map((e) => e.getAttribute("data-model-response-turn-id")));
      if (role === "assistant") return replyId(element);
      // The prompt takes the ID of the reply directly after it, never a later one.
      const sections = [...(element.closest("article") || element.ownerDocument).querySelectorAll(TURNS)];
      const next = sections[sections.indexOf(element) + 1];
      return next && next.matches('section[data-test-id="model-response"]') ? replyId(next) : null;
    },
    globalStreamingSelector: '.send-button.stop, button[aria-label="Stop response"], model-response .markdown[aria-busy="true"], section[data-test-id="model-response"][data-turn-status]:not([data-turn-status="settled"])',
    finalSelectors: { assistant: '.markdown-main-panel[aria-busy="false"], section[data-turn-status="settled"]' },
    defaultFinality: { user: "final", assistant: "unknown" },
    authWallSelector: 'a[href*="accounts.google.com/ServiceLogin"], [data-test-id="sign-in-button"]',
  },
};
