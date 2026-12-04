// Transport <-> real Rust capture host over native-messaging framing.
// Synthetic records only; isolated HOME/data dir per test; no network.
// Requires SESSIONMUNCH_BIN (a build with `capture-host`).
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { MAX_FRAME_BYTES, createTransport } from "../transport.js";

const HERE = dirname(fileURLToPath(import.meta.url));
const BIN = process.env.SESSIONMUNCH_BIN;
const CONV = "d1d1d1d1-0000-4000-8000-00000000d1d1";
const STRANGER = "d2d2d2d2-0000-4000-8000-00000000d2d2";
const skip = !BIN;

function isolated() {
  const root = mkdtempSync(join(tmpdir(), "sm-transport-"));
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(SESSIONMUNCH|AI_MEMORY)_/.test(k)));
  Object.assign(env, { HOME: join(root, "home"), SESSIONMUNCH_DATA_DIR: join(root, "data"), SESSIONMUNCH_IGNORE_MARKER: "1" });
  const enrolled = spawnSync(BIN, ["capture-host", "enroll", "--provider", "claude", "--conversation", CONV, "--provisional"], { env });
  assert.equal(enrolled.status, 0, String(enrolled.stderr));
  return { root, env, lanes: join(root, "data", "capture-host"), cleanup: () => rmSync(root, { recursive: true, force: true }) };
}

/** A chrome.runtime.Port look-alike backed by a real host process. */
function hostPort(bin, env, { dropReplies = false, args = [] } = {}) {
  const child = spawn(bin, ["capture-host", "serve", ...args, "chrome-extension://synthetic/"], { env, stdio: ["pipe", "pipe", "ignore"] });
  const onMsg = [];
  const onDisc = [];
  let buf = Buffer.alloc(0);
  let gone = false;
  child.stdout.on("data", (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 4) {
      const len = buf.readUInt32LE(0);
      if (buf.length < 4 + len) break;
      const message = JSON.parse(buf.subarray(4, 4 + len).toString("utf8"));
      buf = buf.subarray(4 + len);
      if (!dropReplies) for (const f of onMsg) f(message);
    }
  });
  const disconnect = () => { if (!gone) { gone = true; for (const f of onDisc) f(); } };
  child.on("exit", disconnect);
  child.on("error", disconnect);
  child.stdin.on("error", () => {});
  return {
    postMessage(message) {
      if (gone || !child.stdin.writable) return;
      const body = Buffer.from(JSON.stringify(message));
      const head = Buffer.alloc(4);
      head.writeUInt32LE(body.length);
      child.stdin.write(Buffer.concat([head, body]));
    },
    onMessage: { addListener: (f) => onMsg.push(f) },
    onDisconnect: { addListener: (f) => onDisc.push(f) },
    close() { child.stdin.end(); },
    kill() { child.kill("SIGKILL"); },
  };
}

const prov = (n, conversation = CONV) => ({
  provider: "claude", surface: "web", conversation_id: conversation,
  observation_id: `e1e1e1e1-0000-4000-8000-${String(n).padStart(12, "0")}`,
  session_epoch: "e2e2e2e2-0000-4000-8000-00000000e2e2", role: "user", finality: "final",
  text: `synthetic ${n} ghp_FAKEFAKEFAKEFAKE0123456789  `, observed_at: new Date().toISOString(),
});
const canonical = () => ({
  provider: "claude", surface: "web", conversation_id: CONV, message_id: "e3e3e3e3-0000-4000-8000-00000000e3e3",
  role: "assistant", final: true, text: "synthetic canonical", occurred_at: "2026-11-30T12:00:00Z",
});
async function until(pred, ms = 5000) {
  const end = Date.now() + ms;
  while (!pred()) {
    if (Date.now() > end) throw new Error("timeout");
    await new Promise((r) => setTimeout(r, 20));
  }
}
const lines = (file) => (existsSync(file) ? readFileSync(file, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : []);

test("delivery: ACK only after the host stored sanitized records in the right lane", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    const t = createTransport({ connect: () => { const p = hostPort(BIN, iso.env); ports.push(p); return p; } });
    for (const n of [1, 2, 3]) assert.equal(t.enqueue("provisional", prov(n)), true);
    assert.equal(t.enqueue("turn", canonical()), true);
    await until(() => t.stats().pending === 0);
    assert.equal(t.stats().acked, 4);
    const provisional = lines(join(iso.lanes, "provisional", "provisional-claude.ndjson"));
    const canon = lines(join(iso.lanes, "canonical", "observed-claude.ndjson"));
    assert.equal(provisional.length, 3);
    assert.equal(canon.length, 1);
    assert.ok(provisional.every((r) => r.text.includes("[REDACTED:") && !/\s$/.test(r.text) && r.occurred_at === null));
    assert.ok(!JSON.stringify(provisional).includes("ghp_FAKE"));
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("restart: unacked records survive a host crash and are resent to a new host", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    let silent = true;
    const t = createTransport({ connect: () => {
      const p = silent ? hostPort(BIN, iso.env, { dropReplies: true }) : hostPort(BIN, iso.env);
      ports.push(p);
      return p;
    } });
    t.enqueue("provisional", prov(1));
    t.enqueue("provisional", prov(2));
    await new Promise((r) => setTimeout(r, 300));
    assert.equal(t.stats().pending, 2, "no ack seen, nothing forgotten");
    ports[0].kill();
    await until(() => !t.stats().open);
    silent = false;
    t.reconnect();
    await until(() => t.stats().pending === 0);
    const ids = new Set(lines(join(iso.lanes, "provisional", "provisional-claude.ndjson")).map((r) => r.observation_id));
    assert.equal(ids.size, 2, "duplicates from the resend share one observation id");
    assert.equal(t.stats().reconnects, 1);
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("outage: host unavailable keeps records in memory until a host answers", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    let bin = join(HERE, "no-such-host-binary");
    const t = createTransport({ connect: () => { const p = hostPort(bin, iso.env); ports.push(p); return p; } });
    t.enqueue("provisional", prov(1));
    await until(() => !t.stats().connected && ports.length === 1);
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(t.stats().pending, 1);
    assert.equal(existsSync(join(iso.lanes, "provisional", "provisional-claude.ndjson")), false);
    bin = BIN;
    t.reconnect();
    await until(() => t.stats().pending === 0);
    assert.equal(lines(join(iso.lanes, "provisional", "provisional-claude.ndjson")).length, 1);
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("backpressure fails closed: capture stops, nothing on disk, unacked stays in memory", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    let stopped = null;
    const t = createTransport({
      connect: () => { const p = hostPort(BIN, iso.env, { args: ["--lane-cap-mib", "0"] }); ports.push(p); return p; },
      onStop: (reason) => { stopped = reason; },
    });
    t.enqueue("provisional", prov(1));
    await until(() => stopped !== null);
    assert.equal(stopped, "backpressure");
    assert.equal(t.enqueue("provisional", prov(2)), false, "no new records after stop");
    assert.equal(t.stats().pending, 1);
    assert.equal(existsSync(join(iso.lanes, "provisional", "provisional-claude.ndjson")), false);
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("poison is dropped and counted without blocking good records", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    const t = createTransport({ connect: () => { const p = hostPort(BIN, iso.env); ports.push(p); return p; } });
    t.enqueue("provisional", prov(1, STRANGER));
    t.enqueue("provisional", prov(2));
    t.enqueue("turn", { ...canonical(), message_id: undefined });
    await until(() => t.stats().pending === 0);
    assert.deepEqual(t.stats().rejected, { not_enrolled: 1, identity_required: 1 });
    assert.equal(t.stats().acked, 1);
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("memory bound fails closed when the host never acknowledges", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    const t = createTransport({ maxPending: 2, connect: () => { const p = hostPort(BIN, iso.env, { dropReplies: true }); ports.push(p); return p; } });
    assert.equal(t.enqueue("provisional", prov(1)), true);
    assert.equal(t.enqueue("provisional", prov(2)), true);
    assert.equal(t.enqueue("provisional", prov(3)), false);
    assert.equal(t.stats().stopped, "memory_bound");
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("browser side never persists, fetches or reads cookies (static check)", () => {
  const root = join(HERE, "..");
  for (const file of ["collector.js", "transport.js", "profiles.js", "extension/background.js", "extension/content.js"]) {
    const src = readFileSync(join(root, file), "utf8").replace(/\/\/.*$/gm, "");
    for (const banned of ["chrome.storage", "indexedDB", "localStorage", "sessionStorage", "fetch(", "XMLHttpRequest", "document.cookie", "WebSocket"]) {
      assert.ok(!src.includes(banned), `${file} uses ${banned}`);
    }
  }
  const manifest = JSON.parse(readFileSync(join(root, "extension", "manifest.json"), "utf8"));
  assert.deepEqual(manifest.permissions, ["nativeMessaging"]);
  assert.equal(manifest.host_permissions, undefined);
});

test("checkEnrollment reports enrolled/provisional flags and fails closed for unenrolled or missing host", { skip }, async () => {
  const iso = isolated();
  const CANON_ONLY = "d3d3d3d3-0000-4000-8000-00000000d3d3";
  assert.equal(spawnSync(BIN, ["capture-host", "enroll", "--provider", "claude", "--conversation", CANON_ONLY], { env: iso.env }).status, 0);
  const ports = [];
  try {
    const t = createTransport({ connect: () => { const p = hostPort(BIN, iso.env); ports.push(p); return p; } });
    assert.deepEqual(await t.checkEnrollment("claude", CONV), { enrolled: true, provisional: true, stopped: null });
    assert.deepEqual(await t.checkEnrollment("claude", CANON_ONLY), { enrolled: true, provisional: false, stopped: null });
    assert.deepEqual(await t.checkEnrollment("claude", STRANGER), { enrolled: false, provisional: false, stopped: null });

    // Canonical-only conversation rejects provisional records at host.
    assert.equal(t.enqueue("provisional", prov(1, CANON_ONLY)), true);
    await until(() => t.stats().pending === 0);
    assert.equal(t.stats().rejected.provisional_not_enrolled, 1);

    // Missing host fails closed on checkEnrollment.
    const tBad = createTransport({ connect: () => { const p = hostPort(join(HERE, "no-such-host-binary"), iso.env); ports.push(p); return p; } });
    assert.deepEqual(await tBad.checkEnrollment("claude", CONV), { enrolled: false, provisional: false, stopped: null });
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});

test("oversized single record (>1 MiB UTF-8 frame) is rejected cleanly without crashing or reconnect loop", { skip }, async () => {
  const iso = isolated();
  const ports = [];
  try {
    const t = createTransport({ connect: () => { const p = hostPort(BIN, iso.env); ports.push(p); return p; } });
    const huge = { ...prov(1), text: "x".repeat(MAX_FRAME_BYTES) };
    assert.equal(t.enqueue("provisional", huge), false);
    assert.equal(t.stats().rejected.oversized, 1);
    assert.equal(t.stats().pending, 0);
    assert.equal(ports.length, 0);
  } finally {
    ports.forEach((p) => p.kill());
    iso.cleanup();
  }
});
