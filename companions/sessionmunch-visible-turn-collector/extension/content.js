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
    else if (host === "gemini.google.com" || (isLoopbackTest && /^\/(?:u\/\d+\/)?(?:app|gem)\//.test(location.pathname))) provider = "gemini";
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
  // How long an enrolled Gemini chat may show no recognizable message or ID
  // before the toolbar says so (loading and streaming are normal gaps).
  const SHAPE_GRACE_MS = 20000;
  let badSince = null;
  let reportedShape = "ok";

  function reportShape(shape) {
    if (shape === reportedShape) return;
    reportedShape = shape;
    chrome.runtime.sendMessage({ type: "page_shape", shape }, () => void chrome.runtime.lastError);
  }

  function checkShape(collector) {
    const shape = collector.shape();
    if (shape === "ok") {
      badSince = null;
      reportShape("ok");
      return;
    }
    if (badSince === null) badSince = Date.now();
    if (Date.now() - badSince >= SHAPE_GRACE_MS) reportShape(shape);
  }

  function stopActive() {
    badSince = null;
    reportShape("ok");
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
    const flush = () => {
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
    };
    drainTimer = setInterval(() => {
      const current = parseTarget();
      if (!current || current.provider !== target.provider ||
          current.conversationId !== target.conversationId || collector.stopped()) {
        stopActive();
        return;
      }
      if (target.provider === "gemini") {
        checkShape(collector);
        const exchangeIds = collector.history();
        if (exchangeIds) {
          chrome.runtime.sendMessage(
            { type: "history", provider: target.provider, conversationId: target.conversationId, exchangeIds },
            (reply) => {
              collector.accept(chrome.runtime.lastError || !reply ? null : reply.fresh);
              // The page may be closed soon after it is read.
              if (activeCollector === collector) flush();
            },
          );
        }
      }
      flush();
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
