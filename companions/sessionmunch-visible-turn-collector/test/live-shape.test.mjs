// Collector tests on synthetic fixtures shaped like the 2026-11-30 observed
// claude.ai / chatgpt.com structure (no native message IDs). Headless shell,
// isolated profile, no network. Requires CHROME_HEADLESS_SHELL.
import assert from "node:assert/strict";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { drain, drainProvisional, installCollector, launch, loadSharedProfiles, openPage } from "../run.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const P = loadSharedProfiles();
const CLAUDE = "c1c1c1c1-0000-4000-8000-00000000c1c1";
const OTHER = "c3c3c3c3-0000-4000-8000-00000000c3c3";
const GPT = "c2c2c2c2-0000-4000-8000-00000000c2c2";
const fixture = (name, hash) => `${pathToFileURL(join(HERE, "fixtures", name)).href}#${hash}`;
const UUIDV4 = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
let browser;
before(async () => { browser = await launch(process.env.CHROME_HEADLESS_SHELL); });
after(async () => { await browser?.close(); });

async function stepAll(page, waitMs = 20) {
  const out = [];
  const steps = await page.evaluate("window.__fixtureSteps");
  for (let n = 1; n <= steps; n += 1) {
    await page.evaluate(`window.__fixtureStep(${n})`);
    assert.deepEqual(await drain(page, waitMs), [], "no canonical records without native ids");
    out.push(...(await drainProvisional(page)));
  }
  return out;
}

test("claude-shape: provisional lane only, random ids, edits supersede, equal text kept apart", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, P.claude, "claude", { provisional: true });
  const records = await stepAll(page);
  assert.deepEqual(records.map((r) => [r.role, r.text]), [
    ["user", "synthetic question"],
    ["assistant", "synthetic answer"],
    ["user", "synthetic question (edited)"],
    ["assistant", "synthetic answer"],
    ["user", "continue"], ["assistant", "ok"], ["user", "continue"], ["assistant", "ok"],
  ]);
  const ids = records.map((r) => r.observation_id);
  assert.equal(new Set(ids).size, ids.length, "every observation has its own id");
  assert.ok(ids.every((id) => UUIDV4.test(id)), "random v4 ids, not ordinal/text-derived");
  assert.equal(records[2].supersedes, records[0].observation_id, "edit supersedes the earlier observation");
  assert.equal(records[3].supersedes, undefined, "regeneration is a new element, not an edit");
  assert.ok(records.every((r) => r.finality === "final" && r.conversation_id === CLAUDE));
  assert.equal(new Set(records.map((r) => r.session_epoch)).size, 1);
  assert.ok(records.every((r) => !("occurred_at" in r) && !("message_id" in r)));
  assert.ok(!JSON.stringify(records).includes("hidden reasoning"));
  assert.ok(!JSON.stringify(records).includes("partial"), "streaming text never emitted");
  const counts = await page.evaluate("globalThis.__smCollector.counts()");
  assert.equal(counts.non_final, 2);
  assert.equal(counts.emitted, 0);
});

test("conversation switch resets the epoch; leaving the chat route captures nothing", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, P.claude, "claude", { provisional: true });
  await page.evaluate("window.__fixtureStep(1)");
  await drain(page, 20);
  const [first] = await drainProvisional(page);
  await page.evaluate(`location.hash = "/chat/${OTHER}"; user("other thread")`);
  await drain(page, 20);
  const [second] = await drainProvisional(page);
  assert.equal(second.conversation_id, OTHER);
  assert.notEqual(second.session_epoch, first.session_epoch);
  await page.evaluate(`location.hash = "/login"; user("after leaving")`);
  await drain(page, 20);
  assert.deepEqual(await drainProvisional(page), []);
  const counts = await page.evaluate("globalThis.__smCollector.counts()");
  assert.equal(counts.conversation_resets, 2);
});

test("auth wall stops the collector before anything else is read", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, { ...P.claude, authWallSelector: "[data-sm-fixture-auth-wall]" }, "claude", { provisional: true });
  await page.evaluate("window.__authWall()");
  await drain(page, 20);
  assert.deepEqual(await drainProvisional(page), []);
  assert.equal(await page.evaluate("globalThis.__smCollector.stopped()"), true);
  assert.equal((await page.evaluate("globalThis.__smCollector.counts()")).stopped_auth_wall, 1);
});

test("chatgpt-shape: heading turns, global streaming guard, assistant finality unknown", async () => {
  const page = await openPage(browser, fixture("chatgpt-shape.html", `/c/${GPT}`));
  await installCollector(page, P.chatgpt, "chatgpt", { provisional: true });
  const records = await stepAll(page);
  assert.deepEqual(records.map((r) => [r.role, r.text, r.finality]), [
    ["user", "synthetic question", "final"],
    ["assistant", "synthetic answer", "unknown"],
  ]);
  assert.ok(!JSON.stringify(records).includes("Latest response"));
});

test("debounce: rapid streaming updates settle into one observation", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, P.claude, "claude", { provisional: true, settleMs: 150 });
  await page.evaluate(`(async () => {
    const a = assistant("v0", false);
    for (let i = 1; i <= 5; i += 1) { a.querySelector("p").textContent = "v" + i; await new Promise((r) => setTimeout(r, 20)); }
  })()`);
  await drain(page, 400);
  const records = await drainProvisional(page);
  assert.deepEqual(records.map((r) => r.text), ["v5"]);
});

test("provisional mode is opt-in: off means identity-less turns are only counted", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, P.claude, "claude");
  await stepAll(page);
  const counts = await page.evaluate("globalThis.__smCollector.counts()");
  assert.equal(counts.provisional_emitted, 0);
  assert.ok(counts.no_message_id >= 6);
});

test("enrolled collector stops before scanning a same-document route switch", async () => {
  const page = await openPage(browser, fixture("claude-shape.html", `/chat/${CLAUDE}`));
  await installCollector(page, P.claude, "claude", { provisional: true, enrolledConversationId: CLAUDE });
  await page.evaluate("window.__fixtureStep(1)");
  await drain(page, 40);
  assert.equal((await drainProvisional(page)).length, 1);
  await page.evaluate(`location.hash = "/chat/${OTHER}"; user("out-of-scope synthetic canary")`);
  await drain(page, 40);
  assert.deepEqual(await drainProvisional(page), []);
  assert.equal(await page.evaluate("globalThis.__smCollector.stopped()"), true);
});

test("chatgpt-shape: a rendered Show more expander is not a new revision", async () => {
  const run = async (profile) => {
    const page = await openPage(browser, fixture("chatgpt-shape.html", `/c/${GPT}`));
    await installCollector(page, profile, "chatgpt", { provisional: true });
    const first = await stepAll(page);
    // The provider later renders an expander inside the long user message body.
    await page.evaluate(`document.querySelector("#thread > div .markdown")
      .insertAdjacentHTML("beforeend", "<button>Show more</button>")`);
    assert.deepEqual(await drain(page, 20), []);
    return { page, first, later: await drainProvisional(page) };
  };
  const { page, first, later } = await run(P.chatgpt);
  assert.deepEqual(first.map((r) => [r.role, r.text]), [["user", "synthetic question"], ["assistant", "synthetic answer"]]);
  assert.deepEqual(later, [], "expander label must not produce a superseding observation");
  // A real edit of the same turn is still observed, without the label.
  await page.evaluate(`document.querySelector("#thread > div .markdown p").textContent = "synthetic question (edited)"`);
  await drain(page, 20);
  const edited = await drainProvisional(page);
  assert.deepEqual(edited.map((r) => [r.role, r.text]), [["user", "synthetic question (edited)"]]);
  assert.equal(edited[0].supersedes, first[0].observation_id);
  // Control: without the exclusion the label leaks in as a revision (the live bug).
  const { textExcludeSelectors, ...bare } = P.chatgpt;
  assert.deepEqual(textExcludeSelectors, ["button"]);
  const control = await run(bare);
  assert.equal(control.later.length, 1);
  assert.match(control.later[0].text, /^synthetic question\n+Show more$/);
});
