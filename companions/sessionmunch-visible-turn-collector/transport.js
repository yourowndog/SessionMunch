// SessionMunch capture transport (prototype, MUNCH-022).
//
// Memory-only, ACK-gated delivery of collector records to the Rust capture
// host over a native-messaging port. Nothing is persisted on the browser side:
// a record is forgotten only when the host replies `ack` (after its own durable
// write), and is resent after any reconnect until then.
//
// - nack backpressure|storage, or the in-memory bound -> stop (fail closed):
//   no new records are accepted; unacked ones stay in memory, never on disk.
// - nack invalid|not_enrolled|provisional_not_enrolled|identity_required|not_final|empty|no_hello ->
//   that record is poison for this host: dropped and counted, never retried.
// - disconnect -> keep everything unacked; `reconnect()` (or the next record)
//   opens a new port, re-handshakes and resends in sequence order.
export const PROTOCOL = "sessionmunch.capture-host.v1";
export const MAX_FRAME_BYTES = 1024 * 1024;
const FATAL = new Set(["backpressure", "storage"]);
const encoder = new TextEncoder();

export function createTransport({ connect, maxPending = 500, maxBytes = 4 * 1024 * 1024, onStop = () => {} }) {
  let seq = 0;
  let port = null;
  let ready = false;
  let stopReason = null;
  let pendingBytes = 0;
  const pending = new Map(); // seq -> { type, record, bytes }
  const pendingChecks = new Map(); // seq -> { provider, conversationId, resolve, timer }
  const pendingHistory = new Map(); // seq -> { provider, conversationId, exchangeIds, resolve, timer }
  const stats = { acked: 0, rejected: {}, sent: 0, reconnects: 0 };

  // `ids` is null when the host gave no answer, so the page may ask again.
  function answerHistory(s, ids) {
    const ask = pendingHistory.get(s);
    if (!ask) return false;
    clearTimeout(ask.timer);
    pendingHistory.delete(s);
    ask.resolve(ids);
    return true;
  }

  function sendHistory(s) {
    const ask = pendingHistory.get(s);
    if (!ask || !port || !ready) return;
    port.postMessage({
      type: "history", seq: s, provider: ask.provider,
      conversation_id: ask.conversationId, exchange_ids: ask.exchangeIds,
    });
  }

  function stop(reason) {
    if (stopReason === null) {
      stopReason = reason;
      for (const s of [...pendingHistory.keys()]) answerHistory(s, null);
      for (const [s, check] of pendingChecks) {
        clearTimeout(check.timer);
        pendingChecks.delete(s);
        check.resolve({ enrolled: false, provisional: false, stopped: reason });
      }
      onStop(reason);
    }
  }

  function send(s) {
    const entry = pending.get(s);
    if (!entry || !port || !ready) return;
    port.postMessage({ type: entry.type, seq: s, record: entry.record });
    stats.sent += 1;
  }

  function sendCheck(s) {
    const check = pendingChecks.get(s);
    if (!check || !port || !ready) return;
    port.postMessage({
      type: "check_enrollment",
      seq: s,
      provider: check.provider,
      conversation_id: check.conversationId,
    });
  }

  function flush() {
    for (const s of pendingHistory.keys()) sendHistory(s);
    for (const s of [...pendingChecks.keys()].sort((a, b) => a - b)) sendCheck(s);
    for (const s of [...pending.keys()].sort((a, b) => a - b)) send(s);
  }

  function onMessage(message) {
    if (message.type === "ready" && message.protocol === PROTOCOL) {
      ready = true;
      flush();
    } else if (message.type === "enrollment") {
      const check = pendingChecks.get(message.seq);
      if (check) {
        clearTimeout(check.timer);
        pendingChecks.delete(message.seq);
        check.resolve({
          enrolled: Boolean(message.enrolled),
          provisional: Boolean(message.provisional),
          stopped: stopReason,
        });
      }
    } else if (message.type === "history") {
      answerHistory(message.seq, Array.isArray(message.new) ? message.new : null);
    } else if (message.type === "ack") {
      const entry = pending.get(message.seq);
      if (entry) {
        pending.delete(message.seq);
        pendingBytes -= entry.bytes;
        stats.acked += 1;
      }
    } else if (message.type === "nack") {
      if (answerHistory(message.seq, null)) return;
      const check = pendingChecks.get(message.seq);
      if (check) {
        clearTimeout(check.timer);
        pendingChecks.delete(message.seq);
        check.resolve({ enrolled: false, provisional: false, stopped: stopReason });
        return;
      }
      if (FATAL.has(message.reason)) {
        stop(message.reason);
        return;
      }
      const entry = pending.get(message.seq);
      if (entry) {
        pending.delete(message.seq);
        pendingBytes -= entry.bytes;
      }
      stats.rejected[message.reason] = (stats.rejected[message.reason] || 0) + 1;
    }
  }

  function ensurePort() {
    if (port || stopReason !== null) return;
    ready = false;
    const opened = connect();
    port = opened;
    opened.onMessage.addListener(onMessage);
    opened.onDisconnect.addListener(() => {
      if (port === opened) {
        port = null;
        ready = false;
        for (const s of [...pendingHistory.keys()]) answerHistory(s, null);
        for (const [s, check] of pendingChecks) {
          clearTimeout(check.timer);
          pendingChecks.delete(s);
          check.resolve({ enrolled: false, provisional: false, stopped: stopReason });
        }
      }
    });
    opened.postMessage({ type: "hello", protocol: PROTOCOL });
  }

  return {
    checkEnrollment(provider, conversationId, timeoutMs = 3000) {
      if (stopReason !== null) {
        return Promise.resolve({ enrolled: false, provisional: false, stopped: stopReason });
      }
      return new Promise((resolve) => {
        seq += 1;
        const s = seq;
        const timer = setTimeout(() => {
          if (pendingChecks.delete(s)) {
            resolve({ enrolled: false, provisional: false, stopped: stopReason });
          }
        }, timeoutMs);
        pendingChecks.set(s, { provider, conversationId, resolve, timer });
        ensurePort();
        sendCheck(s);
      });
    },
    /** Which of a page's finished exchanges are new to the host; null if unknown. */
    history(provider, conversationId, exchangeIds, timeoutMs = 3000) {
      if (stopReason !== null) return Promise.resolve(null);
      return new Promise((resolve) => {
        seq += 1;
        const s = seq;
        const timer = setTimeout(() => answerHistory(s, null), timeoutMs);
        pendingHistory.set(s, { provider, conversationId, exchangeIds, resolve, timer });
        ensurePort();
        sendHistory(s);
      });
    },
    enqueue(type, record) {
      if (type !== "turn" && type !== "provisional") throw new Error("unknown record type");
      if (stopReason !== null) return false;
      const frameBytes = encoder.encode(JSON.stringify({ type, seq: seq + 1, record })).length;
      if (frameBytes > MAX_FRAME_BYTES) {
        stats.rejected.oversized = (stats.rejected.oversized || 0) + 1;
        return false;
      }
      const bytes = JSON.stringify(record).length;
      if (pending.size >= maxPending || pendingBytes + bytes > maxBytes) {
        stop("memory_bound");
        return false;
      }
      seq += 1;
      pending.set(seq, { type, record, bytes });
      pendingBytes += bytes;
      ensurePort();
      send(seq);
      return true;
    },
    reconnect() {
      if (!port && stopReason === null && pending.size > 0) {
        stats.reconnects += 1;
        ensurePort();
      }
    },
    stats() {
      return { ...stats, pending: pending.size, open: port !== null, connected: port !== null && ready, stopped: stopReason };
    },
  };
}
