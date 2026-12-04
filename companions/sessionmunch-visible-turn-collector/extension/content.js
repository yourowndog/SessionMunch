// Content script: fail closed until the native host confirms enrollment for
// the current (provider, conversation_id). Never reads DOM on unenrolled URLs.
(function main() {
  "use strict";
  const PROFILES = globalThis.__sessionmunchProfiles;
  const host = location.hostname;
  const isLoopbackTest = host === "127.0.0.1" || host === "localhost";

  function parseTarget() {
    let provider = null;
    if (host === "claude.ai" || (isLoopbackTest && location.pathname.startsWith("/chat/"))) provider = "claude";
    else if (host === "chatgpt.com" || (isLoopbackTest && location.pathname.startsWith("/c/"))) provider = "chatgpt";
    if (!provider) return null;
    const profile = PROFILES[provider];
    const match = location.href.match(new RegExp(profile.conversationIdPattern));
    if (!match) return null;
    return { provider, conversationId: match[1].toLowerCase() };
  }

  let activeKey = null;
  let activeCollector = null;
  let drainTimer = null;
  let checkToken = 0;

  function stopActive() {
    if (drainTimer !== null) {
      clearInterval(drainTimer);
      drainTimer = null;
    }
    if (activeCollector) {
      activeCollector.stop();
      activeCollector = null;
    }
    activeKey = null;
  }

  function startFor(target, provisional) {
    const collector = globalThis.__sessionmunchVisibleTurnCollector.createCollector(PROFILES[target.provider], {
      provider: target.provider,
      surface: "web",
      provisional: Boolean(provisional),
    });
    collector.start();
    activeCollector = collector;
    activeKey = `${target.provider}:${target.conversationId}`;
    drainTimer = setInterval(() => {
      if (collector.stopped()) {
        stopActive();
        return;
      }
      const canonical = collector.drain();
      const provisionalBatch = collector.drainProvisional();
      if (canonical.length === 0 && provisionalBatch.length === 0) return;
      chrome.runtime.sendMessage(
        { type: "records", canonical, provisional: provisionalBatch },
        (reply) => {
          if (chrome.runtime.lastError || (reply && reply.stopped)) {
            stopActive();
          }
        },
      );
    }, 500);
  }

  function syncToLocation() {
    const target = parseTarget();
    const nextKey = target ? `${target.provider}:${target.conversationId}` : null;
    if (nextKey === activeKey) return;
    stopActive();
    if (!target) return;
    const token = ++checkToken;
    chrome.runtime.sendMessage(
      { type: "check_enrollment", provider: target.provider, conversationId: target.conversationId },
      (reply) => {
        if (token !== checkToken || chrome.runtime.lastError) return;
        const current = parseTarget();
        if (!current || `${current.provider}:${current.conversationId}` !== nextKey) return;
        if (!reply || reply.enrolled !== true || reply.stopped) return;
        startFor(current, Boolean(reply.provisional));
      },
    );
  }

  syncToLocation();
  addEventListener("popstate", syncToLocation);
  addEventListener("hashchange", syncToLocation);
  setInterval(syncToLocation, 500);
})();
