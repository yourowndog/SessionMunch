// Gemini profile on synthetic fixtures of both live layouts. Headless shell,
// isolated profile, no network. Requires CHROME_HEADLESS_SHELL.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { drain, drainProvisional, installCollector, launch, loadSharedProfiles, openPage } from "../run.mjs";

const HERE = dirname(fileURLToPath(import.meta.url));
const P = loadSharedProfiles({ hashRouted: true });
const CHAT = "0123456789abcdef";
const OLD = "00000000000000aa", NEW = "00000000000000bb", NEXT = "00000000000000cc";
const url = (layout) => `${pathToFileURL(join(HERE, "fixtures", "gemini-shape.html")).href}?layout=${layout}#/app/${CHAT}`;
let browser;
before(async () => { browser = await launch(process.env.CHROME_HEADLESS_SHELL); });
after(async () => { await browser?.close(); });

const brief = (records) => records.map((r) => [r.role, r.message_id, r.text]);
const shape = (page) => page.evaluate("globalThis.__smCollector.shape()");

for (const layout of ["angular", "react"]) {
  test(`${layout}: only an exchange seen streaming is canonical, keyed by its exchange ID and role`, async () => {
    const page = await openPage(browser, url(layout));
    await page.evaluate(`exchange("${OLD}", "old question", "<p>old answer</p>"); true`);
    await installCollector(page, P.gemini, "gemini", { provisional: true });
    assert.deepEqual(await drain(page, 20), [], "history is never canonical");
    assert.deepEqual((await drainProvisional(page)).map((r) => r.text), ["old question", "old answer"]);

    await page.evaluate(`setStop(true); window.live = exchange("${NEW}", "fresh question", "<p>par</p>", true); true`);
    assert.deepEqual(await drain(page, 20), [], "nothing while streaming");
    await page.evaluate(`setAnswer(live, "<p>fresh <b>answer</b></p>"); settle(live); true`);
    const fresh = await drain(page, 20);
    assert.deepEqual(brief(fresh), [["user", `r_${NEW}`, "fresh question"], ["assistant", `r_${NEW}`, "fresh answer"]]);
    assert.ok(fresh.every((r) => r.conversation_id === CHAT && !("occurred_at" in r)));
    await page.evaluate("document.body.dataset.touch = 1");
    assert.deepEqual(await drain(page, 20), [], "a shared exchange ID does not re-emit either role");
    assert.deepEqual((await drainProvisional(page)).map((r) => r.text), ["fresh question", "fresh answer"], "the provisional lane stays complete");

    // Same exchange ID with a new reply: one revision. New ID: a new message.
    await page.evaluate(`resume(live); setAnswer(live, "<p>second try</p>"); settle(live); true`);
    assert.deepEqual(brief(await drain(page, 20)), [["assistant", `r_${NEW}`, "second try"]]);
    await page.evaluate(`setStop(true); window.live = exchange("${NEXT}", "fresh question", "<p>x</p>", true); true`);
    await drain(page, 20);
    await page.evaluate("settle(live)");
    assert.deepEqual(brief(await drain(page, 20)), [["user", `r_${NEXT}`, "fresh question"], ["assistant", `r_${NEXT}`, "x"]]);
    assert.equal(await shape(page), "ok");
  });

  test(`${layout}: text keeps code and tables, and drops controls and labels`, async () => {
    const page = await openPage(browser, url(layout));
    await installCollector(page, P.gemini, "gemini", { provisional: true });
    await page.evaluate(`exchange("${OLD}", "q", ${JSON.stringify(
      '<p>Run  this:</p><div><div class="code-block-decoration" data-suppress-highlight-to-ask><span>Python</span><button>Copy code</button></div><pre><code>if x:\n    go()\n</code></pre></div><ul><li>one</li><li>two</li></ul><table><tr><td>a</td><td>b</td></tr></table><p style="display:none">secret</p>')}); true`);
    await drain(page, 20);
    const [user, reply] = await drainProvisional(page);
    assert.equal(user.text, "q");
    assert.equal(reply.text, "Run this:\nif x:\n    go()\none\ntwo\na\tb");
  });

  test(`${layout}: a reply that gets its ID only as it finishes is still canonical`, async () => {
    const page = await openPage(browser, url(layout));
    await installCollector(page, P.gemini, "gemini", { provisional: true });
    await drain(page, 20);
    await page.evaluate(`exchange("${OLD}", "old", "old"); true`);
    assert.deepEqual(await drain(page, 20), [], "history that loads late is not live");
    await page.evaluate("setStop(true); window.live = exchange(null, 'q', '', true); true");
    assert.deepEqual(await drain(page, 20), []);
    await page.evaluate(`setId(live, "${NEW}"); setAnswer(live, "short"); settle(live); true`);
    assert.deepEqual(brief(await drain(page, 20)), [["user", `r_${NEW}`, "q"], ["assistant", `r_${NEW}`, "short"]]);
  });

  test(`${layout}: finished history is listed once it settles, and stored when the host calls it new`, async () => {
    const page = await openPage(browser, url(layout));
    await installCollector(page, P.gemini, "gemini", { provisional: true, historySettleMs: 50 });
    const list = async () => { await page.evaluate("globalThis.__smCollector.history()"); await new Promise((r) => setTimeout(r, 80)); return page.evaluate("globalThis.__smCollector.history()"); };
    await page.evaluate(`exchange("${OLD}", "old", "old"); exchange("${NEW}", "phone question", "phone answer"); window.live = exchange("${NEXT}", "q", "x", true); true`);
    await drain(page, 20);
    await drainProvisional(page);
    assert.equal(await list(), null, "nothing while a reply streams");
    await page.evaluate("settle(live)");
    await drain(page, 20);
    await page.evaluate("globalThis.__smCollector.accept(null)");
    assert.deepEqual(await list(), [`r_${OLD}`, `r_${NEW}`, `r_${NEXT}`]);
    assert.equal(await list(), null, "asked once per list");
    await page.evaluate(`globalThis.__smCollector.accept(["r_${NEW}"])`);
    assert.deepEqual(brief(await drain(page, 20)), [["user", `r_${NEW}`, "phone question"], ["assistant", `r_${NEW}`, "phone answer"]]);
  });

  test(`${layout}: citation markers and follow-up suggestions are not reply text`, async () => {
    const page = await openPage(browser, url(layout));
    await installCollector(page, P.gemini, "gemini", { provisional: true });
    // Shape seen on a signed-in page on 2027-01-02.
    await page.evaluate(`exchange("${OLD}", "q", ${JSON.stringify(
      '<p>Hello<source-footnote><sup style="display:flex"></sup></source-footnote><span>. Bye.</span><source-inline-chip><div class="hide-from-message-actions"><button>Memory + 1</button></div></source-inline-chip></p><p>a</p><p><br></p><p>b</p><div><elicitations><div class="elicitations-container hide-from-message-actions"><div role="heading">Where next?</div><button>Do it</button></div></elicitations></div>')}); true`);
    await drain(page, 20);
    assert.equal((await drainProvisional(page))[1].text, "Hello. Bye.\na\n\nb");
  });

  test(`${layout}: a page without usable IDs captures nothing canonical and says so`, async () => {
    const page = await openPage(browser, url(layout));
    await installCollector(page, P.gemini, "gemini");
    assert.equal(await shape(page), "no_turns");
    await page.evaluate("setStop(true); window.live = exchange(null, 'q', 'a', true); true");
    await drain(page, 20);
    await page.evaluate("settle(live)");
    assert.deepEqual(await drain(page, 20), []);
    assert.equal(await shape(page), "no_ids");
  });
}

test("react: a prompt whose own reply is missing never borrows a later reply's ID", async () => {
  const page = await openPage(browser, url("react"));
  await page.evaluate(`exchange("${OLD}", "unanswered", "").querySelector('[data-test-id="model-response"]').remove(); exchange("${NEW}", "answered", "a"); true`);
  await installCollector(page, P.gemini, "gemini");
  const ids = await page.evaluate(`(() => { const p = ${`({ ${P.gemini.messageIdResolver.toString()} })`};
    return [...document.querySelectorAll('[data-test-id="user-query"]')].map((e) => p.messageIdResolver(e, "user")); })()`);
  assert.deepEqual(ids, [null, `r_${NEW}`]);
});

test("a long unbroken stream is still seen while streaming", async () => {
  const page = await openPage(browser, url("angular"));
  await page.evaluate(`exchange("${OLD}", "old", "old"); true`);
  await installCollector(page, P.gemini, "gemini", { settleMs: 200, maxWaitMs: 300 });
  await page.evaluate(`(async () => {
    setStop(true); window.live = exchange("${NEW}", "q", "0", true);
    for (let i = 1; i <= 12; i += 1) { setAnswer(live, String(i)); await new Promise((r) => setTimeout(r, 50)); }
    settle(live);
  })()`);
  assert.deepEqual(brief(await drain(page, 400)), [["user", `r_${NEW}`, "q"], ["assistant", `r_${NEW}`, "12"]]);
});

test("chat paths: app, account-scoped and Gem chats match; the home page does not", () => {
  const re = new RegExp(loadSharedProfiles().gemini.conversationIdPattern);
  for (const path of [`/app/${CHAT}`, `/u/1/app/${CHAT}`, `/gem/my-gem/${CHAT}`, `/u/2/gem/g1/${CHAT}/`]) {
    assert.equal(re.exec(path)?.[1], CHAT, path);
  }
  for (const path of ["/app", "/gem/my-gem", `/share/${CHAT}`, `/app/${CHAT}/x`]) assert.equal(re.exec(path), null, path);
  const { content_scripts } = JSON.parse(readFileSync(join(HERE, "..", "extension", "manifest.json"), "utf8"));
  assert.ok(content_scripts[0].matches.includes("https://gemini.google.com/*"), "a chat opened from the home page is covered");
});
