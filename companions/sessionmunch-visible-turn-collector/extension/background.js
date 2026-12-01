// MV3 service worker: bridge content-script records to the native capture
// host. Memory only (no chrome.storage); see transport.js.
import { createTransport } from "./transport.js";

const HOST = "com.sessionmunch.capture_host";
let stopped = null;
const transport = createTransport({
  connect: () => chrome.runtime.connectNative(HOST),
  onStop: (reason) => { stopped = reason; },
});

chrome.runtime.onMessage.addListener((message, _sender, reply) => {
  if (message && message.type === "records") {
    for (const record of message.canonical || []) transport.enqueue("turn", record);
    for (const record of message.provisional || []) transport.enqueue("provisional", record);
    transport.reconnect();
  }
  if (message && (message.type === "records" || message.type === "status")) {
    reply({ stopped, stats: transport.stats() });
  }
  return false;
});
