// Local runner for the visible-turn collector prototype (MUNCH-022).
//
// Drives a headless Chromium over the DevTools protocol on a PIPE
// (--remote-debugging-pipe): no TCP listener is opened. Each run uses a fresh
// temporary profile that is deleted afterwards. HTTP(S) and WebSocket traffic,
// loopback and IP literals included, goes to a proxy that refuses it; every
// hostname resolves to NOTFOUND; WebRTC may not send non-proxied UDP. The
// test suite asserts these against local listeners (HTTP, WebSocket, STUN
// over UDP). Other egress paths are not claimed beyond what is tested.
// Node built-ins only; no npm dependencies.
//
// This prototype is for synthetic fixtures. Pointing it at an authenticated
// provider page is out of scope until the owner approves a specific surface
// (see README.md).

import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
export const COLLECTOR_SOURCE = readFileSync(join(HERE, "collector.js"), "utf8");

export function loadProfile(name) {
  return JSON.parse(readFileSync(join(HERE, "profiles", `${name}.json`), "utf8"));
}

export const ISOLATION_FLAGS = [
  "--headless",
  "--remote-debugging-pipe",
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-background-networking",
  "--disable-component-update",
  "--disable-sync",
  "--disable-extensions",
  "--disable-default-apps",
  "--metrics-recording-only",
  "--proxy-server=http://127.0.0.1:9",
  "--proxy-bypass-list=<-loopback>",
  "--host-resolver-rules=MAP * ~NOTFOUND",
  // The proxy covers HTTP(S)/WebSocket only (IP literals included) and the
  // resolver rules do not apply to IP literals; WebRTC could still send UDP
  // (e.g. STUN) to any address. Forbid all non-proxied UDP.
  "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
];

class Cdp {
  constructor(child) {
    this.child = child;
    this.nextId = 1;
    this.waiting = new Map();
    this.listeners = [];
    let buffer = "";
    child.stdio[4].on("data", (chunk) => {
      buffer += chunk.toString("utf8");
      let end;
      while ((end = buffer.indexOf("\0")) !== -1) {
        const message = JSON.parse(buffer.slice(0, end));
        buffer = buffer.slice(end + 1);
        if (message.id && this.waiting.has(message.id)) {
          const { resolve, reject } = this.waiting.get(message.id);
          this.waiting.delete(message.id);
          if (message.error) reject(new Error(`${message.error.message}`));
          else resolve(message.result);
        } else if (message.method) {
          for (const listener of this.listeners) listener(message);
        }
      }
    });
  }

  send(method, params = {}, sessionId) {
    const id = this.nextId++;
    const payload = { id, method, params };
    if (sessionId) payload.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      this.waiting.set(id, { resolve, reject });
      this.child.stdio[3].write(`${JSON.stringify(payload)}\0`);
    });
  }

  once(method, sessionId, timeoutMs = 10_000) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`timeout waiting for ${method}`)), timeoutMs);
      const listener = (message) => {
        if (message.method === method && message.sessionId === sessionId) {
          clearTimeout(timer);
          this.listeners = this.listeners.filter((l) => l !== listener);
          resolve(message.params);
        }
      };
      this.listeners.push(listener);
    });
  }
}

/** Launch an isolated headless browser; returns { cdp, close, profileDir }. */
export async function launch(executable, { args = ISOLATION_FLAGS, prepareProfile = () => {} } = {}) {
  const profileDir = mkdtempSync(join(tmpdir(), "sm-visible-turn-collector-"));
  // Full Chromium may ignore the headless-shell flag. Pin the same
  // WebRTC restriction in this disposable test profile before startup.
  mkdirSync(join(profileDir, "Default"), { recursive: true });
  writeFileSync(join(profileDir, "Default", "Preferences"),
    JSON.stringify({ webrtc: { ip_handling_policy: "disable_non_proxied_udp" } }),
    { mode: 0o600, flag: "wx" });
  prepareProfile(profileDir);
  // No display server: headless only, and nothing inherited from a desktop.
  const env = { ...process.env };
  delete env.DISPLAY;
  delete env.WAYLAND_DISPLAY;
  const child = spawn(executable, [...args, `--user-data-dir=${profileDir}`], {
    stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"],
    env,
  });
  const exited = new Promise((resolve) => child.once("exit", resolve));
  const cdp = new Cdp(child);
  await cdp.send("Browser.getVersion");
  return {
    cdp,
    profileDir,
    async close() {
      try {
        await Promise.race([cdp.send("Browser.close"), new Promise((r) => setTimeout(r, 2_000))]);
      } finally {
        if (child.exitCode === null) child.kill("SIGKILL");
        await exited;
        rmSync(profileDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
        // Helper processes can recreate cache dirs just after the main
        // process exits; remove again once they have settled.
        await new Promise((r) => setTimeout(r, 500));
        rmSync(profileDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
      }
    },
  };
}

/** Open a page in a new target and return a small page handle. */
export async function openPage(browser, url) {
  const { cdp } = browser;
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
  await cdp.send("Page.enable", {}, sessionId);
  await cdp.send("Runtime.enable", {}, sessionId);
  const loaded = cdp.once("Page.loadEventFired", sessionId);
  await cdp.send("Page.navigate", { url }, sessionId);
  await loaded;
  return {
    async evaluate(expression) {
      const result = await cdp.send(
        "Runtime.evaluate",
        { expression, returnByValue: true, awaitPromise: true },
        sessionId,
      );
      if (result.exceptionDetails) {
        throw new Error(result.exceptionDetails.exception?.description ?? "page exception");
      }
      return result.result.value;
    },
  };
}

/** Inject the collector into a page and start observing. Options are passed
 * to createCollector (settleMs defaults to 0 so tests stay deterministic). */
/** Profile as page source. JSON would silently drop the provider resolver functions. */
function profileSource(profile) {
  const entries = Object.entries(profile).map(([key, value]) => {
    if (typeof value !== "function") return `${JSON.stringify(key)}: ${JSON.stringify(value)}`;
    const src = value.toString();
    return src.startsWith(`${key}(`) ? src : `${JSON.stringify(key)}: ${src}`;
  });
  return `({ ${entries.join(", ")} })`;
}

export async function installCollector(page, profile, provider, options = {}) {
  await page.evaluate(COLLECTOR_SOURCE);
  const opts = { provider, surface: "web", settleMs: 0, ...options };
  await page.evaluate(
    `globalThis.__smCollector = globalThis.__sessionmunchVisibleTurnCollector.createCollector(${profileSource(profile)}, ${JSON.stringify(opts)}); globalThis.__smCollector.start(); true`,
  );
}

/** Let debounced MutationObserver scans settle, then take pending records. */
export async function drain(page, waitMs = 0) {
  await page.evaluate(`new Promise((resolve) => setTimeout(resolve, ${Number(waitMs)}))`);
  return page.evaluate("globalThis.__smCollector.drain()");
}

/** Take pending provisional observations (after `drain` let scans settle). */
export async function drainProvisional(page) {
  return page.evaluate("globalThis.__smCollector.drainProvisional()");
}

/** The shared provider profiles from profiles.js. */
export function loadSharedProfiles({ hashRouted = false } = {}) {
  const sandbox = {};
  new Function("globalThis", readFileSync(join(HERE, "profiles.js"), "utf8"))(sandbox);
  const profiles = sandbox.__sessionmunchProfiles;
  if (!hashRouted) return profiles;
  // file:// fixtures route by `#/chat/<uuid>`. Anchor the real path pattern on
  // the hash instead of the pathname; everything else stays the shipped profile.
  return Object.fromEntries(Object.entries(profiles).map(([name, p]) => [name, {
    ...p, pathOnly: false, conversationIdPattern: p.conversationIdPattern.replace(/^\^/, "#"),
  }]));
}

export function toNdjson(records) {
  return records.map((record) => `${JSON.stringify(record)}\n`).join("");
}
