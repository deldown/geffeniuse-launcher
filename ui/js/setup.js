"use strict";
const SETUP_STEPS = 4;
const PRIVACY = { de: "launcher-datenschutz.html", "pt-BR": "launcher-privacidade.html" };
const privacyUrl = () => "https://geffeniuse.de/" + (PRIVACY[LANG] || "launcher-privacy.html");
const USAGE_YES = "Ja, ich bin mindestens 16";
const countStart = () => invoke("count_start").catch(() => {});
// Answers are saved one after the other, so a slow yes can never land on top of a later no. A yes is refused if anything
// was answered since the state (revision) that was on screen when it was given.
let usageSaved = Promise.resolve(), usageLatest = 0;
function setUsage(yes) {
  const { revision: seen } = state.usage, mine = ++usageLatest, overtaken = () => yes && mine !== usageLatest;
  const saving = usageSaved.then(async () => {
    if (overtaken()) return;
    try { state.usage = await call("set_usage_consent", { yes, seen }); }
    catch (e) { await refreshUsage(); throw e; }
    if (state.usage.answer && !overtaken()) countStart();
    else if (yes && !overtaken()) toast("Dein Ja wurde nicht gespeichert, weil inzwischen Nein gespeichert wurde. Du kannst es in den Optionen ändern.");
  });
  usageSaved = saving.catch(() => {});
  return saving;
}
const refreshUsage = async () => {
  const now = await invoke("usage_consent").catch(() => null);
  if (now && !now.unreadable) state.usage = now;
};
const usageText = () => [
  h("p", { class: "small dim" }, "So wissen wir ungefähr, wie viele Leute den Launcher mit welcher Version, welchem System und aus welchem Land nutzen. Dafür gehen bei jedem Start Launcher-Version und Betriebssystem an deldown. Aus deiner IP-Adresse bestimmen wir das Land und eine Prüfsumme, die wir nach Mitternacht löschen. Die IP-Adresse speichern wir nicht."),
  h("p", { class: "small dim" }, "Das ist freiwillig. Du kannst dein Ja jederzeit in den Optionen unter Updates zurücknehmen. Wenn du unter 16 bist, wähle bitte Nein."),
];
const privacyLink = () => h("button", { class: "ghost small", onclick: () => openUrl(privacyUrl()) }, "Datenschutz");
// Closing means no. Another dialog taking its place is no answer.
function askUsage(done = () => {}) {
  const answer = async (yes) => { modalOnClose = null; closeModal(); await setUsage(yes).catch(() => {}); done(); };
  openModal(h("div", { class: "dialog block" },
    h("h2", null, "Dürfen wir deine Starts zählen?"), ...usageText(),
    h("div", { class: "row" }, h("button", { onclick: () => answer(true) }, USAGE_YES), h("button", { onclick: () => answer(false) }, "Nein"), h("span", { class: "grow" }), privacyLink())));
  modalOnClose = () => queueMicrotask(() => { if ($("#modal").hidden) setUsage(false).catch(() => {}).then(done); });
}
function usageToggle() {
  const box = h("input", { type: "checkbox", checked: state.usage.answer === true });
  const show = () => { box.checked = state.usage.answer === true; };
  box.addEventListener("change", () => {
    if (!box.checked) return setUsage(false).catch(show);
    show();
    refreshUsage().then(() => { show(); if (!state.usage.answer) askUsage(show); });
  });
  if (state.usage.unreadable) refreshUsage().then(show);
  return h("label", { class: "toggle" }, box, h("span", null, "Beim Start mitzählen", h("div", { class: "small dim" }, "Sendet bei jedem Start Launcher-Version und Betriebssystem an deldown.")));
}
async function finishSetup() {
  await saveSettings({ setup_done: true });
  const lastStep = state.setupStep === SETUP_STEPS - 1;
  usageSaved.then(() => { if (state.usage.available && state.usage.answer === null && lastStep) setUsage(false).catch(() => {}); });
  const el = $("#setup");
  el.classList.add("leaving");
  setTimeout(() => { el.hidden = true; el.classList.remove("leaving"); el.replaceChildren(); }, 180);
  renderNav(); render();
}
function showSetup(step = 0) {
  state.setupStep = step;
  $("#setup").hidden = false;
  renderSetup(true);
}
async function renderSetup(first = false) {
  const el = $("#setup");
  const step = state.setupStep || 0;
  const s = state.settings;
  const accounts = step === 2 ? await listAccounts() : [];
  const colors = [["auto", "Automatisch", "conic-gradient(#3f7ae0, #f08a1c, #e0453a, #f2c94c, #3f7ae0)"], ["blue", "Blau", "#3f7ae0"], ["green", "Grün", "#4fb948"], ["red", "Rot", "#e0503c"], ["gold", "Gold", "#e0a91f"], ["purple", "Lila", "#9a62e0"]];
  let body;
  if (step === 0) {
    body = [h("h1", null, "Willkommen bei Geffeniuse Launcher"), h("p", { class: "dim" }, "Wähle deine Sprache"),
      h("div", { class: "langs" }, LANGUAGES.map(([code, label]) =>
        h("button", { class: "lang", "aria-pressed": String(s.language === code), onclick: async () => { await saveSettings({ language: code }); renderNav(); renderSetup(); } }, label))),
      h("p", { class: "small dim" }, "Du kannst das später in den Optionen ändern.")];
  } else if (step === 1) {
    body = [h("h1", null, "Wähle dein Aussehen"),
      h("div", { class: "preview", "aria-label": "Vorschau" }),
      h("div", { class: "field" }, h("span", null, "Farbe"),
        h("div", { class: "swatches" }, colors.map(([k, label, bg]) => h("button", { title: label, "aria-label": label, "aria-pressed": String((s.color || "auto") === k), style: `background:${bg}`, onclick: async () => { await saveSettings({ color: k }); applyTheme(); renderSetup(); } }))))];
  } else if (step === 2) {
    body = [h("h1", null, "Minecraft-Konten"),
      h("p", { class: "dim" }, "Melde dich mit deinem Microsoft-Konto an. Du kannst mehrere Konten hinzufügen und später oben wechseln."),
      accounts.length ? h("div", { class: "acctlist" }, accounts.map((a) => h("div", { class: "acctrow" }, headCanvas(a.skin), h("span", null, a.name)))) : h("p", { class: "small dim" }, "Noch kein Konto angemeldet."),
      h("div", { class: "row" }, h("button", { class: "primary", onclick: addAccount }, "Microsoft-Konto hinzufügen")),
      h("p", { class: "small dim" }, "Zum Spielen ist ein Microsoft-Konto nötig. Du kannst es auch später hinzufügen.")];
  } else {
    body = [h("h1", null, "Alles bereit"), h("p", { class: "dim" }, "Du kannst jetzt Modpacks entdecken, Instanzen anlegen und spielen."),
      ...(state.usage.available ? [h("h2", null, "Dürfen wir deine Starts zählen?"), ...usageText(),
        h("div", { class: "row" },
          h("div", { class: "seg" }, [[true, USAGE_YES], [false, "Nein"]].map(([yes, label]) =>
            h("button", { "aria-pressed": String(state.usage.answer === yes), onclick: () => setUsage(yes).catch(() => {}).then(() => renderSetup()) }, label))),
          h("span", { class: "grow" }), privacyLink())] : [])];
  }
  const last = step === SETUP_STEPS - 1;
  // The card is built once; later steps only swap what is inside, so nothing blinks or moves.
  let card = el.querySelector(".setup-card");
  if (!card || first) {
    card = h("div", { class: "setup-card block" + (first ? " enter" : ""), role: "dialog", "aria-modal": "true", "aria-label": "Einrichtung" },
      h("div", { class: "setup-top" }, h("div", { class: "dots", "aria-hidden": "true" }), h("span", { class: "skipslot" })),
      h("div", { class: "setup-body" }),
      h("div", { class: "row setup-nav" }));
    el.replaceChildren(card);
  }
  card.querySelector(".dots").replaceChildren(...Array.from({ length: SETUP_STEPS }, (_, n) => h("i", { class: n === step ? "on" : n < step ? "done" : "" })));
  card.querySelector(".skipslot").replaceChildren(...(last ? [] : [h("button", { class: "ghost small", onclick: finishSetup }, "Überspringen")]));
  card.querySelector(".setup-body").replaceChildren(...body);
  card.querySelector(".setup-nav").replaceChildren(
    ...(step > 0 ? [h("button", { onclick: () => { state.setupStep = step - 1; renderSetup(); } }, "Zurück")] : []),
    h("span", { class: "grow" }),
    h("button", { class: "primary", onclick: last ? finishSetup : () => { state.setupStep = step + 1; renderSetup(); } }, last ? "Los geht's" : "Weiter"));
  $("#setup .setup-card button.primary")?.focus();
}
