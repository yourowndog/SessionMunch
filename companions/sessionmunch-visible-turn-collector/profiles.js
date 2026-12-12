// Provider profiles shared by the extension content script and the tests.
// They model the structure observed read-only on 2026-11-30 through the
// supported BTO route. Selectors marked UNVERIFIED were not observed there
// and must be re-verified before any real enrollment.
globalThis.__sessionmunchProfiles = {
  claude: {
    conversationIdPattern: "/chat/([0-9a-fA-F-]{36})",
    roleSelectors: { user: '[data-testid="user-message"]', assistant: "[data-is-streaming]" },
    streamingSelectors: { assistant: '[data-is-streaming="true"]' },
    finalSelectors: { assistant: '[data-is-streaming="false"]' },
    defaultFinality: { user: "final" },
    authWallSelector: 'a[href="/login"], input[type="email"]', // UNVERIFIED (Track A/B watchout)
  },
  chatgpt: {
    conversationIdPattern: "/c/([0-9a-fA-F-]{36})",
    headingSelector: "main h4",
    headingRoles: { "You said:": "user", "ChatGPT said:": "assistant" },
    textSelector: ":scope > div", // UNVERIFIED: body element next to the heading
    // Expand/collapse controls inside a long user message are not turn text.
    textExcludeSelectors: ["button"],
    globalStreamingSelector: '[data-testid="stop-button"]', // UNVERIFIED (absent when idle)
    defaultFinality: { user: "final", assistant: "unknown" },
    authWallSelector: 'a[href="/login"], input[type="email"]', // UNVERIFIED (Track A/B watchout)
  },
};
