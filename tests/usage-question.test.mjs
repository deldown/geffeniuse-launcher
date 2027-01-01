import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const read = (p) => readFileSync(new URL(p, import.meta.url), "utf8");
const base = read("../ui/js/base.js");
const modalCode = base.slice(base.indexOf("let modalGen"), base.indexOf("function openImageModal"));
const settled = () => new Promise((r) => setTimeout(r, 5));

const element = (tag, props, ...kids) => {
  const on = {};
  return { tag, kids: kids.flat(), on, querySelectorAll: () => [], addEventListener: (n, f) => { on[n] = f; }, ...props };
};

const disk = (answer = null) => ({ available: true, answer, revision: answer === null ? "" : "0" });

function launcher({ answer = null, saveFails = false, delay = () => 0, saved = disk(answer) } = {}) {
  const calls = [];
  const modal = { hidden: true, classList: { remove() {} }, querySelectorAll: () => [], replaceChildren(...k) { this.kids = k; } };
  const ctx = vm.createContext({
    h: element, $: () => modal, icon: () => null, openUrl() {}, queueMicrotask, toast() { calls.push("told"); },
    state: { usage: { ...saved }, settings: {} },
    invoke: async (c) => { if (c === "usage_consent") return { ...saved }; calls.push(c); },
    call: async (c, { yes, seen }) => {
      calls.push(`${c} ${yes}`);
      await new Promise((r) => setTimeout(r, delay(yes)));
      if (saveFails) throw new Error("disk full");
      if (!yes || seen === saved.revision) Object.assign(saved, { answer: yes, revision: saved.revision + "+" });
      return { ...saved };
    },
  });
  vm.runInContext(`${modalCode}\n${read("../ui/js/setup.js")}\nthis.ui = { askUsage, usageToggle, openModal, closeModal, setUsage };`, ctx);
  const button = (label) => modal.kids[0].kids.at(-1).kids.find((k) => k.kids[0] === label);
  return { ...ctx.ui, calls, modal, get usage() { return ctx.state.usage; }, get stored() { return saved.answer; }, press: async (label) => { button(label).onclick(); await settled(); } };
}

const YES = "Ja, ich bin mindestens 16";

test("only the yes button counts, closing the question means no", async () => {
  const yes = launcher();
  yes.askUsage();
  await yes.press(YES);
  assert.deepEqual(yes.calls, ["set_usage_consent true", "count_start"]);
  const no = launcher();
  no.askUsage();
  await no.press("Nein");
  assert.deepEqual(no.calls, ["set_usage_consent false"]);
  const closed = launcher();
  closed.askUsage();
  closed.closeModal();
  await settled();
  assert.deepEqual(closed.calls, ["set_usage_consent false"]);
});

test("another dialog in its place is no answer", async () => {
  const l = launcher();
  l.askUsage();
  l.openModal(element("div"));
  await settled();
  assert.deepEqual([l.calls, l.usage.answer], [[], null]);
});

test("the switch asks before it turns on and turns off at once", async () => {
  const on = launcher({ answer: false });
  let [box] = on.usageToggle().kids;
  box.checked = true;
  box.on.change();
  await settled();
  assert.deepEqual([on.calls, box.checked, on.modal.hidden], [[], false, false]);
  await on.press(YES);
  assert.equal(box.checked, true);
  const off = launcher({ answer: true });
  [box] = off.usageToggle().kids;
  box.checked = false;
  box.on.change();
  await settled();
  assert.deepEqual([off.calls, off.usage.answer], [["set_usage_consent false"], false]);
});

test("a no that could not be saved does not look saved", async () => {
  const l = launcher({ answer: true, saveFails: true });
  const [box] = l.usageToggle().kids;
  box.checked = false;
  box.on.change();
  await settled();
  assert.deepEqual([box.checked, l.usage.answer], [true, true]);
});

test("a slow yes never lands on top of a later no", async () => {
  const l = launcher({ delay: (yes) => (yes ? 30 : 0) });
  const yes = l.setUsage(true);
  await settled();
  await Promise.all([yes, l.setUsage(false)]);
  assert.deepEqual([l.calls, l.stored, l.usage.answer], [["set_usage_consent true", "set_usage_consent false"], false, false]);
  const quick = launcher();
  await Promise.all([quick.setUsage(true), quick.setUsage(false)]);
  assert.deepEqual([quick.calls, quick.stored], [["set_usage_consent false"], false]);
});

test("a slow yes in one window loses to a no in another", async () => {
  const saved = disk();
  const slow = launcher({ saved, delay: () => 30 }), other = launcher({ saved });
  const yes = slow.setUsage(true);
  await settled();
  await other.setUsage(false);
  await yes;
  assert.deepEqual([saved.answer, slow.usage.answer, slow.calls], [false, false, ["set_usage_consent true", "told"]]);
  await slow.setUsage(true);
  assert.equal(saved.answer, true, "a new yes after seeing the no counts");
});

test("a yes given before a newer answer was on screen is refused", async () => {
  const l = launcher({ delay: () => 10 });
  await Promise.all([l.setUsage(false), l.setUsage(true)]);
  assert.deepEqual([l.stored, l.usage.answer, l.calls.includes("count_start")], [false, false, false]);
});

test("an answer that cannot be read keeps the switch, and no is still possible", async () => {
  const unreadable = { available: true, unreadable: true, answer: null, revision: "" };
  const l = launcher({ saved: unreadable });
  const box = l.usageToggle().kids[0];
  box.checked = true;
  box.on.change();
  await settled();
  assert.equal(box.checked, false);
  await l.press("Nein");
  assert.deepEqual([l.stored, l.calls.at(-1)], [false, "set_usage_consent false"]);
});

test("a failed read does not replace the answer already known", async () => {
  const saved = disk(true);
  const l = launcher({ saved, saveFails: true });
  Object.assign(saved, { unreadable: true, answer: null, revision: "" });
  await assert.rejects(l.setUsage(false));
  assert.equal(l.usage.answer, true);
});

test("the switch shows a yes that could not be read at first", async () => {
  const saved = disk(true);
  const l = launcher({ saved });
  Object.assign(l.usage, { unreadable: true, answer: null, revision: "" });
  const box = l.usageToggle().kids[0];
  await settled();
  assert.equal(box.checked, true);
});

test("the privacy link follows the language", () => {
  const code = read("../ui/js/setup.js");
  for (const [LANG, page] of [["de", "launcher-datenschutz"], ["en", "launcher-privacy"], ["pt-BR", "launcher-privacidade"]]) {
    const ctx = vm.createContext({ LANG });
    vm.runInContext(`${code}\nthis.url = privacyUrl();`, ctx);
    assert.equal(ctx.url, `https://geffeniuse.de/${page}.html`);
  }
});
