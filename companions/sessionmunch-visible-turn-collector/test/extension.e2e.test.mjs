// Real Chromium MV3 + native messaging, fully isolated and synthetic:
// throwaway profile, unpacked extension from a temp copy, native-host manifest
// inside that profile pointing at `sessionmunch capture-host serve` with an
// isolated data dir, loopback-only fixture server, all other traffic blocked.
// Requires CHROMIUM_BIN (full Chromium, new headless) and SESSIONMUNCH_BIN.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { launch, openPage } from "../run.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");
const BIN = process.env.SESSIONMUNCH_BIN;
const CHROMIUM = process.env.CHROMIUM_BIN;
const CONV = "f1f1f1f1-0000-4000-8000-00000000f1f1";
const UNENROLLED_CONV = "f2f2f2f2-0000-4000-8000-00000000f2f2";
const CANON_ONLY_CONV = "f3f3f3f3-0000-4000-8000-00000000f3f3";
const HOST = "com.sessionmunch.capture_host";

/** Chromium's id for an unpacked extension: sha256(path) -> a..p. */
function unpackedExtensionId(path) {
  const hex = createHash("sha256").update(path).digest("hex").slice(0, 32);
  return [...hex].map((c) => String.fromCharCode("a".charCodeAt(0) + parseInt(c, 16))).join("");
}

function filesContaining(dir, needle) {
  const hits = [];
  const walk = (d) => {
    for (const name of readdirSync(d)) {
      const p = join(d, name);
      let st;
      try { st = statSync(p); } catch { continue; }
      if (st.isDirectory()) walk(p);
      else if (st.isFile() && st.size < 64 * 1024 * 1024 && readFileSync(p).includes(needle)) hits.push(p);
    }
  };
  walk(dir);
  return hits;
}

async function setupExtServer(env, { enrollFlags = [] } = {}) {
  const root = mkdtempSync(join(tmpdir(), "sm-ext-e2e-"));
  Object.assign(env, { HOME: join(root, "home"), SESSIONMUNCH_DATA_DIR: join(root, "data"), SESSIONMUNCH_IGNORE_MARKER: "1" });
  mkdirSync(env.HOME, { recursive: true });
  for (const args of enrollFlags) {
    assert.equal(spawnSync(BIN, ["capture-host", "enroll", ...args], { env }).status, 0);
  }
  const server = http.createServer((req, res) => {
    if (req.url.startsWith("/chat/")) {
      res.setHeader("content-type", "text/html; charset=utf-8");
      res.end(readFileSync(join(HERE, "fixtures", "claude-shape.html")));
    } else if (req.url.startsWith("/app/")) {
      res.setHeader("content-type", "text/html; charset=utf-8");
      res.end(readFileSync(join(HERE, "fixtures", "gemini-shape.html")));
    } else {
      res.statusCode = 404;
      res.end();
    }
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const port = server.address().port;

  const ext = join(root, "extension");
  cpSync(join(ROOT, "extension"), ext, { recursive: true });
  for (const f of ["collector.js", "transport.js", "profiles.js"]) cpSync(join(ROOT, f), join(ext, f));
  const manifest = JSON.parse(readFileSync(join(ext, "manifest.json"), "utf8"));
  manifest.content_scripts[0].matches.push("http://127.0.0.1/chat/*", "http://127.0.0.1/app/*");
  writeFileSync(join(ext, "manifest.json"), JSON.stringify(manifest));

  const wrapper = join(root, "host.sh");
  writeFileSync(wrapper, `#!/bin/sh\nexport HOME='${env.HOME}' SESSIONMUNCH_DATA_DIR='${env.SESSIONMUNCH_DATA_DIR}' SESSIONMUNCH_IGNORE_MARKER=1\nexec '${BIN}' capture-host serve "$@"\n`);
  chmodSync(wrapper, 0o700);
  const id = unpackedExtensionId(ext);
  const browser = await launch(CHROMIUM, {
    args: [
      "--headless=new", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check",
      "--disable-background-networking", "--disable-component-update", "--disable-sync",
      `--load-extension=${ext}`, `--disable-extensions-except=${ext}`,
      "--proxy-server=http://127.0.0.1:9", `--proxy-bypass-list=<-loopback>;127.0.0.1:${port}`,
      "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1", "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    ],
    prepareProfile: (profile) => {
      mkdirSync(join(profile, "NativeMessagingHosts"), { recursive: true });
      writeFileSync(join(profile, "NativeMessagingHosts", `${HOST}.json`), JSON.stringify({
        name: HOST, description: "test", path: wrapper, type: "stdio", allowed_origins: [`chrome-extension://${id}/`],
      }));
    },
  });
  return { root, port, server, browser, id };
}

function cleanEnv() {
  return Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(SESSIONMUNCH|AI_MEMORY)_/.test(k)));
}

async function driveFixture(page, canary) {
  const inMainWorld = (code) => page.evaluate(`(() => { const s = document.createElement("script");
    s.textContent = ${JSON.stringify(code)}; document.documentElement.appendChild(s); s.remove(); return true; })()`);
  // Allow extension content script -> check_enrollment -> collector.start() to complete.
  await new Promise((r) => setTimeout(r, 700));
  for (let n = 1; n <= 6; n += 1) {
    await inMainWorld(`window.__fixtureStep(${n})`);
    await new Promise((r) => setTimeout(r, 300));
  }
  await inMainWorld(`user(${JSON.stringify(canary)})`);
}

test("extension -> native host: provisional records stored only when enrolled with --provisional", { skip: !(BIN && CHROMIUM) }, async () => {
  const env = cleanEnv();
  const { root, port, server, browser, id } = await setupExtServer(env, {
    enrollFlags: [["--provider", "claude", "--conversation", CONV, "--provisional"]],
  });
  try {
    const page = await openPage(browser, `http://127.0.0.1:${port}/chat/${CONV}`);
    const canary = `canary-${randomUUID()}`;
    await driveFixture(page, canary);

    const lane = join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "provisional", "provisional-claude.ndjson");
    const deadline = Date.now() + 20000;
    let records = [];
    while (Date.now() < deadline) {
      records = existsSync(lane) ? readFileSync(lane, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : [];
      if (records.some((r) => r.text.includes(canary))) break;
      await new Promise((r) => setTimeout(r, 250));
    }
    const ids = new Set(records.map((r) => r.observation_id));
    assert.equal(ids.size, 9, `8 fixture observations + canary, got ${records.length}`);
    assert.ok(records.every((r) => r.conversation_id === CONV && r.occurred_at === null && r.schema === "sessionmunch.provisional-visible-turn.v1"));
    assert.equal(existsSync(join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "canonical", "observed-claude.ndjson")), false);
    assert.equal(statSync(lane).mode & 0o777, 0o600);
    assert.deepEqual(filesContaining(browser.profileDir, canary), []);
    // Read-only status page: the in-memory queue is drained once the host has
    // acknowledged durable storage, and it shows counters only.
    const status = await openPage(browser, `chrome-extension://${id}/status.html`);
    let fields = {};
    const until = Date.now() + 5000;
    while (Date.now() < until) {
      fields = await status.evaluate(`Object.fromEntries([...document.querySelectorAll("dd[data-field]")]
        .map((d) => [d.dataset.field, d.textContent]))`);
      if (fields.pending === "0" && Number(fields.acked) >= 9) break;
      await new Promise((r) => setTimeout(r, 200));
    }
    assert.equal(fields.pending, "0");
    assert.ok(Number(fields.acked) >= 9, `acked ${fields.acked}`);
    assert.equal(fields.stopped, "null");
    const body = await status.evaluate("document.body.innerText");
    assert.ok(!body.includes(canary) && !body.includes(CONV), "status shows no turn text or conversation id");
  } finally {
    await browser?.close();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("extension fails closed: unenrolled chat and canonical-only chat emit zero provisional records", { skip: !(BIN && CHROMIUM) }, async () => {
  const env = cleanEnv();
  const { root, port, server, browser } = await setupExtServer(env, {
    enrollFlags: [["--provider", "claude", "--conversation", CANON_ONLY_CONV]],
  });
  try {
    const p1 = await openPage(browser, `http://127.0.0.1:${port}/chat/${UNENROLLED_CONV}`);
    await driveFixture(p1, `unenrolled-${randomUUID()}`);
    await new Promise((r) => setTimeout(r, 1500));

    const p2 = await openPage(browser, `http://127.0.0.1:${port}/chat/${CANON_ONLY_CONV}`);
    await driveFixture(p2, `canononly-${randomUUID()}`);
    await new Promise((r) => setTimeout(r, 1500));

    assert.equal(existsSync(join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "provisional", "provisional-claude.ndjson")), false);
    assert.equal(existsSync(join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "canonical", "observed-claude.ndjson")), false);
  } finally {
    await browser?.close();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});

test("running MV3 and host stop durable capture after enrollment removal", { skip: !(BIN && CHROMIUM) }, async () => {
  const env = cleanEnv();
  const { root, port, server, browser } = await setupExtServer(env, {
    enrollFlags: [["--provider", "claude", "--conversation", CONV, "--provisional"]],
  });
  try {
    const page = await openPage(browser, `http://127.0.0.1:${port}/chat/${CONV}`);
    await driveFixture(page, "before-revoke");
    const lane = join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "provisional", "provisional-claude.ndjson");
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline && !(existsSync(lane) && readFileSync(lane, "utf8").includes("before-revoke"))) {
      await new Promise((r) => setTimeout(r, 100));
    }
    assert.ok(existsSync(lane) && readFileSync(lane, "utf8").includes("before-revoke"));
    const before = readFileSync(lane);
    const enrollment = join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "enrolled.json");
    const replacement = enrollment + ".test-revoke";
    writeFileSync(replacement, "[]", { mode: 0o600 });
    const { renameSync } = await import("node:fs");
    renameSync(replacement, enrollment);
    // Trigger a new observation immediately, then again after the lifecycle
    // revalidation interval. Neither is allowed to reach durable storage.
    const insert = (label) => page.evaluate(`(() => { const s = document.createElement("script"); s.textContent = ${JSON.stringify("user(" + JSON.stringify(label) + ")")}; document.documentElement.appendChild(s); s.remove(); return true; })()`);
    await insert("after-revoke-immediate");
    await new Promise((r) => setTimeout(r, 1500));
    await insert("after-revoke-later");
    await new Promise((r) => setTimeout(r, 1000));
    assert.deepEqual(readFileSync(lane), before);
  } finally {
    await browser?.close();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});
test("extension -> native host: canonical transcript-row turns are acknowledged and stored", { skip: !(BIN && CHROMIUM) }, async () => {
  const env = cleanEnv();
  const { root, port, server, browser, id } = await setupExtServer(env, {
    enrollFlags: [["--provider", "claude", "--conversation", CONV]],
  });
  try {
    const page = await openPage(browser, `http://127.0.0.1:${port}/chat/${CONV}?rows=1`);
    const canary = `canary-${randomUUID()}`;
    await driveFixture(page, canary);
    const lane = join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "canonical", "observed-claude.ndjson");
    const deadline = Date.now() + 20000;
    let records = [];
    while (Date.now() < deadline) {
      records = existsSync(lane) ? readFileSync(lane, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l)) : [];
      if (records.some((r) => r.text.includes(canary))) break;
      await new Promise((r) => setTimeout(r, 250));
    }
    assert.ok(records.some((r) => r.text.includes(canary)), `canary stored; got ${records.length} records`);
    assert.ok(records.every((r) => r.conversation_id === CONV && r.message_id && r.occurred_at));
    // 8 native messages (edit = new revision of the same id; regeneration = new id) + canary.
    assert.equal(new Set(records.map((r) => r.message_id)).size, 8);
    const status = await openPage(browser, `chrome-extension://${id}/status.html`);
    let fields = {};
    const until = Date.now() + 5000;
    while (Date.now() < until) {
      fields = await status.evaluate(`Object.fromEntries([...document.querySelectorAll("dd[data-field]")]
        .map((d) => [d.dataset.field, d.textContent]))`);
      if (fields.pending === "0" && Number(fields.acked) >= records.length) break;
      await new Promise((r) => setTimeout(r, 200));
    }
    assert.equal(fields.pending, "0");
    assert.equal(fields.rejected, "0", "the host accepts every canonical frame");
    assert.equal(fields.stopped, "null");
  } finally {
    await browser?.close();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});

for (const layout of ["angular", "react"]) {
  test(`gemini (${layout}): a live exchange reaches the canonical lane and imports as one chat`, { skip: !(BIN && CHROMIUM) }, async () => {
    const env = cleanEnv();
    const CHAT = "0123456789abcdef";
    const { root, port, server, browser } = await setupExtServer(env, {
      enrollFlags: [["--provider", "gemini", "--conversation", CHAT]],
    });
    try {
      const page = await openPage(browser, `http://127.0.0.1:${port}/app/${CHAT}?layout=${layout}`);
      const inMainWorld = (code) => page.evaluate(`(() => { const s = document.createElement("script");
        s.textContent = ${JSON.stringify(code)}; document.documentElement.appendChild(s); s.remove(); return true; })()`);
      await inMainWorld(`exchange("00000000000000aa", "old question", "old answer")`);
      await new Promise((r) => setTimeout(r, 1200));
      await inMainWorld(`setStop(true); window.live = exchange("00000000000000bb", "fresh question", "par", true)`);
      await new Promise((r) => setTimeout(r, 500));
      await inMainWorld(`setAnswer(live, "fresh answer"); settle(live)`);
      const lane = join(env.SESSIONMUNCH_DATA_DIR, "capture-host", "canonical", "observed-gemini.ndjson");
      const read = () => (existsSync(lane) ? readFileSync(lane, "utf8").trim().split("\n").map((l) => JSON.parse(l)) : []);
      for (const until = Date.now() + 15000; read().length < 2 && Date.now() < until;) await new Promise((r) => setTimeout(r, 200));
      assert.deepEqual(read().map((r) => [r.role, r.message_id, r.text]), [
        ["user", "r_00000000000000bb", "fresh question"], ["assistant", "r_00000000000000bb", "fresh answer"],
      ]);
      // Written elsewhere (a phone) and only ever seen finished, after the first visit.
      await new Promise((r) => setTimeout(r, 2500));
      await inMainWorld(`exchange("00000000000000cc", "phone question", "phone answer")`);
      for (const until = Date.now() + 15000; read().length < 4 && Date.now() < until;) await new Promise((r) => setTimeout(r, 200));
      assert.deepEqual(read().slice(2).map((r) => [r.role, r.message_id, r.text]), [
        ["user", "r_00000000000000cc", "phone question"], ["assistant", "r_00000000000000cc", "phone answer"],
      ]);
      const out = spawnSync(BIN, ["import", "chats", "--provider", "gemini", "--format", "observed", "--account", "test",
        "--workspace", "w", "--project", "p", "--dry-run", "--json", lane], { env, encoding: "utf8" });
      const [report] = JSON.parse(out.stdout).harnesses;
      assert.deepEqual([report.harness, report.sessions_found, report.events_queued, report.losses], ["gemini-chat", 1, 4, []]);
    } finally {
      await browser.close();
      server.close();
      rmSync(root, { recursive: true, force: true });
    }
  });
}
