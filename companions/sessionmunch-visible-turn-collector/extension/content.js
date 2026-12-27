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
    else if (host === "gemini.google.com" || (isLoopbackTest && /^\/(?:u\/\d+\/)?app\//.test(location.pathname))) provider = "gemini";
    if (!provider) return null;
    const profile = PROFILES[provider];
    const match = (profile.pathOnly ? location.pathname : location.href).match(new RegExp(profile.conversationIdPattern));
    if (!match) return null;
    return { provider, conversationId: provider === "gemini" ? match[1] : match[1].toLowerCase() };
  }

  let activeKey = null;
  let activeCollector = null;
  let drainTimer = null;
  let checkToken = 0;
  let pendingKey = null;
  let activeProvisional = false;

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
    activeProvisional = false;
  }

  function startFor(target, provisional) {
    const collector = globalThis.__sessionmunchVisibleTurnCollector.createCollector(PROFILES[target.provider], {
      provider: target.provider,
      surface: "web",
      provisional: Boolean(provisional),
      enrolledConversationId: target.conversationId,
    });
    collector.start();
    activeCollector = collector;
    activeKey = `${target.provider}:${target.conversationId}`;
    activeProvisional = Boolean(provisional);
    drainTimer = setInterval(() => {
      const current = parseTarget();
      if (!current || current.provider !== target.provider ||
          current.conversationId !== target.conversationId || collector.stopped()) {
        stopActive();
        return;
      }
      const canonical = collector.drain();
      const provisionalBatch = collector.drainProvisional();
      if (canonical.length === 0 && provisionalBatch.length === 0) return;
      chrome.runtime.sendMessage(
        { type: "records", canonical, provisional: provisionalBatch },
        (reply) => {
          if (activeCollector === collector &&
              (chrome.runtime.lastError || (reply && reply.stopped))) {
            stopActive();
          }
        },
      );
    }, 500);
  }

  function syncToLocation() {
    const target = parseTarget();
    const nextKey = target ? `${target.provider}:${target.conversationId}` : null;
    if (nextKey !== activeKey || activeCollector?.stopped()) stopActive();
    if (!target) {
      pendingKey = null;
      ++checkToken;
      return;
    }
    // Revalidate the active enrollment using the existing lifecycle timer.
    // Only one outstanding check per route; old callbacks cannot revive a
    // collector after a route switch.
    if (pendingKey === nextKey) return;
    pendingKey = nextKey;
    const token = ++checkToken;
    chrome.runtime.sendMessage(
      { type: "check_enrollment", provider: target.provider, conversationId: target.conversationId },
      (reply) => {
        if (token !== checkToken) return;
        pendingKey = null;
        const current = parseTarget();
        if (!current || `${current.provider}:${current.conversationId}` !== nextKey) return;
        if (chrome.runtime.lastError || !reply || reply.enrolled !== true || reply.stopped) {
          stopActive();
          return;
        }
        if (activeKey === nextKey && activeCollector &&
            activeProvisional === Boolean(reply.provisional)) return;
        stopActive();
        startFor(current, Boolean(reply.provisional));
      },
    );
  }

  syncToLocation();
  addEventListener("popstate", syncToLocation);
  addEventListener("hashchange", syncToLocation);
  setInterval(syncToLocation, 500);
})();
