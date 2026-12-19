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
  gemini: {
    conversationIdPattern: "^/(?:u/\\d+/)?app/([A-Za-z0-9_-]+)/?$",
    pathOnly: true,
    roleSelectors: {
      user: "user-query .query-text",
      assistant: "model-response .markdown.markdown-main-panel",
    },
    // Preserve strict provisional vs canonical contract: never derive IDs from positions.
    messageIdResolver(element) {
      const id = element.getAttribute && element.getAttribute("data-message-id");
      return id && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id) ? id : null;
    },
    occurredAtResolver(element) {
      const row = element.closest && element.closest("[data-message-id]");
      const t = row && row.querySelector && row.querySelector("time[datetime]");
      const val = t && t.getAttribute ? t.getAttribute("datetime") : null;
      return val && !Number.isNaN(Date.parse(val)) ? val : null;
    },
    textExcludeSelectors: ["model-thoughts", "button"],
    globalStreamingSelector: 'button[aria-label*="Stop" i]',
    streamingSelectors: { assistant: '[data-is-streaming="true"]' },
    finalSelectors: { assistant: '[data-is-streaming="false"]' },
    defaultFinality: { user: "final", assistant: "unknown" },
    authWallSelector: 'a[href*="accounts.google.com/ServiceLogin"], [data-test-id="sign-in-button"]',
  },
};
