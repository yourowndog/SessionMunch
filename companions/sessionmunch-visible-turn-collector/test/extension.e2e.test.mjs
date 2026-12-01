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

test("extension -> native host: provisional records stored by the host only", { skip: !(BIN && CHROMIUM) }, async () => {
  const root = mkdtempSync(join(tmpdir(), "sm-ext-e2e-"));
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(SESSIONMUNCH|AI_MEMORY)_/.test(k)));
  Object.assign(env, { HOME: join(root, "home"), SESSIONMUNCH_DATA_DIR: join(root, "data"), SESSIONMUNCH_IGNORE_MARKER: "1" });
  const server = http.createServer((req, res) => {
    if (req.url.startsWith("/chat/")) {
      res.setHeader("content-type", "text/html; charset=utf-8");
      res.end(readFileSync(join(HERE, "fixtures", "claude-shape.html")));
    } else {
      res.statusCode = 404;
      res.end();
    }
  });
  let browser;
  try {
    mkdirSync(env.HOME, { recursive: true });
    assert.equal(spawnSync(BIN, ["capture-host", "enroll", "--provider", "claude", "--conversation", CONV], { env }).status, 0);
    await new Promise((r) => server.listen(0, "127.0.0.1", r));
    const port = server.address().port;

    // Assemble the extension (single-copy sources) and a loopback test match.
    const ext = join(root, "extension");
    cpSync(join(ROOT, "extension"), ext, { recursive: true });
    for (const f of ["collector.js", "transport.js", "profiles.js"]) cpSync(join(ROOT, f), join(ext, f));
    const manifest = JSON.parse(readFileSync(join(ext, "manifest.json"), "utf8"));
    manifest.content_scripts[0].matches.push("http://127.0.0.1/chat/*");
    writeFileSync(join(ext, "manifest.json"), JSON.stringify(manifest));

    const wrapper = join(root, "host.sh");
    writeFileSync(wrapper, `#!/bin/sh\nexport HOME='${env.HOME}' SESSIONMUNCH_DATA_DIR='${env.SESSIONMUNCH_DATA_DIR}' SESSIONMUNCH_IGNORE_MARKER=1\nexec '${BIN}' capture-host serve "$@"\n`);
    chmodSync(wrapper, 0o700);
    const id = unpackedExtensionId(ext);
    browser = await launch(CHROMIUM, {
      args: [
        "--headless=new", "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check",
        "--disable-background-networking", "--disable-component-update", "--disable-sync",
        `--load-extension=${ext}`, `--disable-extensions-except=${ext}`,
        "--proxy-server=http://127.0.0.1:9", `--proxy-bypass-list=<-loopback>;127.0.0.1:${port}`,
        // The resolver rule also catches IP literals, so only the fixture host is
        // excluded; the proxy still refuses every other destination.
        "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1", "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
      ],
      prepareProfile: (profile) => {
        mkdirSync(join(profile, "NativeMessagingHosts"), { recursive: true });
        writeFileSync(join(profile, "NativeMessagingHosts", `${HOST}.json`), JSON.stringify({
          name: HOST, description: "test", path: wrapper, type: "stdio", allowed_origins: [`chrome-extension://${id}/`],
        }));
      },
    });
    const page = await openPage(browser, `http://127.0.0.1:${port}/chat/${CONV}`);
    // CDP's default context here can be the extension's isolated world, so
    // drive the fixture through the shared DOM: an inline <script> always runs
    // in the page's main world.
    const inMainWorld = (code) => page.evaluate(`(() => { const s = document.createElement("script");
      s.textContent = ${JSON.stringify(code)}; document.documentElement.appendChild(s); s.remove(); return true; })()`);
    const canary = `canary-${randomUUID()}`;
    for (let n = 1; n <= 6; n += 1) {
      await inMainWorld(`window.__fixtureStep(${n})`);
      await new Promise((r) => setTimeout(r, 300));
    }
    await inMainWorld(`user(${JSON.stringify(canary)})`);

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

    // The browser profile never holds the page-only canary text.
    assert.deepEqual(filesContaining(browser.profileDir, canary), []);
  } finally {
    await browser?.close();
    server.close();
    rmSync(root, { recursive: true, force: true });
  }
});
