// Content script: run the collector on an enrolled chat page and hand records
// to the background worker. Text stays in memory; nothing is stored here.
// Profiles come from profiles.js.
(function main() {
  "use strict";
  const PROFILES = globalThis.__sessionmunchProfiles;
  const host = location.hostname;
  const isLoopbackTest = host === "127.0.0.1" || host === "localhost";
  let provider = null;
  if (host === "claude.ai" || (isLoopbackTest && location.pathname.startsWith("/chat/"))) provider = "claude";
  if (host === "chatgpt.com" || (isLoopbackTest && location.pathname.startsWith("/c/"))) provider = "chatgpt";
  if (!provider) return;
  const collector = globalThis.__sessionmunchVisibleTurnCollector.createCollector(PROFILES[provider], {
    provider,
    surface: "web",
    provisional: true,
  });
  collector.start();
  const timer = setInterval(() => {
    if (collector.stopped()) {
      clearInterval(timer);
      return;
    }
    const canonical = collector.drain();
    const provisional = collector.drainProvisional();
    if (canonical.length === 0 && provisional.length === 0) return;
    chrome.runtime.sendMessage({ type: "records", canonical, provisional }, (reply) => {
      if (reply && reply.stopped) {
        collector.stop();
        clearInterval(timer);
      }
    });
  }, 500);
})();
