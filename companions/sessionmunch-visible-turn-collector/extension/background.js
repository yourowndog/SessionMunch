// MV3 service worker: fail-closed enrollment gating and memory-only
// bridging of verified enrolled records to the native capture host.
import { createTransport } from "./transport.js";

const HOST = "com.sessionmunch.capture_host";
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const GEMINI_ID_RE = /^[A-Za-z0-9_-]{1,128}$/;
let stopped = null;
let pageShape = "ok";
const SHAPES = {
  no_turns: "SessionMunch: no messages recognized in this enrolled chat; capture is not working here",
  no_ids: "SessionMunch: this chat's messages have no usable IDs; capture is not working here",
};
const verifiedConversations = new Map(); // `${provider}:${id}` -> { enrolled, provisional }
const transport = createTransport({
  connect: () => chrome.runtime.connectNative(HOST),
  onStop: (reason) => {
    stopped = reason;
    verifiedConversations.clear();
  },
});

function convKey(provider, conversationId) {
  if (provider !== "claude" && provider !== "chatgpt" && provider !== "gemini") return null;
  if (typeof conversationId !== "string") return null;
  if (provider === "gemini") {
    if (!GEMINI_ID_RE.test(conversationId)) return null;
    return `${provider}:${conversationId}`;
  }
  if (!UUID_RE.test(conversationId)) return null;
  return `${provider}:${conversationId.toLowerCase()}`;
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  if (!message || typeof message !== "object") return false;
  if (message.type === "check_enrollment") {
    const key = convKey(message.provider, message.conversationId);
    if (!key || stopped !== null) {
      reply({ enrolled: false, provisional: false, stopped });
      return false;
    }
    transport
      .checkEnrollment(message.provider, message.provider === "gemini" ? message.conversationId : message.conversationId.toLowerCase())
      .then((res) => {
        const enrolled = Boolean(res.enrolled) && stopped === null;
        const provisional = enrolled && Boolean(res.provisional);
        if (enrolled) verifiedConversations.set(key, { enrolled, provisional });
        else verifiedConversations.delete(key);
        reply({ enrolled, provisional, stopped });
      })
      .catch(() => {
        verifiedConversations.delete(key);
        reply({ enrolled: false, provisional: false, stopped });
      });
    return true;
  }
  if (message.type === "records") {
    let enqueued = false;
    if (stopped === null) {
      for (const record of message.canonical || []) {
        const key = record && convKey(record.provider, record.conversation_id);
        if (key && verifiedConversations.get(key)?.enrolled) {
          // The collector schema tags persisted NDJSON; the host frame is the raw turn.
          const { schema, ...raw } = record;
          if (schema === "sessionmunch.observed-visible-turn.v1" && transport.enqueue("turn", raw)) enqueued = true;
        }
      }
      for (const record of message.provisional || []) {
        const key = record && convKey(record.provider, record.conversation_id);
        if (key && verifiedConversations.get(key)?.provisional) {
          if (transport.enqueue("provisional", record)) enqueued = true;
        }
      }
      if (enqueued) transport.reconnect();
    }
    reply({ stopped, stats: transport.stats() });
    return false;
  }
  if (message.type === "history") {
    const key = convKey(message.provider, message.conversationId);
    if (stopped !== null || message.provider !== "gemini" || !Array.isArray(message.exchangeIds) ||
        !verifiedConversations.get(key)?.enrolled) {
      reply({ fresh: null });
      return false;
    }
    transport.history(message.provider, message.conversationId, message.exchangeIds)
      .then((fresh) => reply({ fresh }));
    return true;
  }
  if (message.type === "page_shape") {
    const title = Object.hasOwn(SHAPES, message.shape) ? SHAPES[message.shape] : "";
    pageShape = title ? message.shape : "ok";
    const tabId = sender.tab?.id;
    if (tabId !== undefined) {
      chrome.action.setBadgeText({ tabId, text: title ? "!" : "" });
      chrome.action.setTitle({ tabId, title });
    }
    return false;
  }
  if (message.type === "status") {
    reply({ stopped, page_shape: pageShape, stats: transport.stats() });
  }
  return false;
});
