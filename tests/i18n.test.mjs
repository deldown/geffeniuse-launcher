import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import vm from "node:vm";

const ctx = vm.createContext({});
const read = (p) => readFileSync(new URL(p, import.meta.url), "utf8");
vm.runInContext(read("../ui/i18n.js") + "\n" + read("../ui/locales/en.js") + "\nLANG = 'en'; this.tr = tr; this.LANGUAGES = LANGUAGES; this.EN_PATTERNS = LOCALES.en.patterns.map(([re]) => re);", ctx);

const MUST_TRANSLATE = [
  "Benötigte Mods installieren?",
  "Dieser Mod braucht einen weiteren Mod, damit er läuft:",
  "Dieser Mod braucht 3 weitere Mods, damit er läuft:",
  "Nur diesen Mod",
  "Mit Abhängigkeit installieren",
  "Mit Abhängigkeiten installieren",
  "Abhängigkeiten",
  "1 Abhängigkeit",
  "3 Abhängigkeiten",
  "3 Abhängigkeiten · 1 installiert",
  "Dieser Mod braucht keine weiteren Mods.",
  "Lizenz",
  "Aktualisiert",
  "Zeigt nur Mods für Minecraft 1.21.1 mit fabric. Beim Installieren fragen wir, ob benötigte Mods mitkommen sollen.",
  "Öffnet den Ordner dieses Modpacks im Dateimanager, zum Beispiel um Mods von Hand hineinzulegen.",
  "Modpack-Ordner",
  "4 Einträge",
  "In diesem Modpack suchen …",
  "Die Landschaft folgt dem Datum. Automatisch ist Blau, zu Halloween, Weihnachten und Silvester mit passenden Farben.",
  "Spiel beendet mit Code 1",
  "Version 0.18.0 ist verfügbar",
  "Gruppe für 1 Eintrag",
  "Gruppe für 5 Einträge",
  "1 Mod aktualisiert",
  "4 Mods aktualisiert",
  "Neue Version 0.6.1",
  "Sodium und 2 benötigte Mods installiert",
  "Sodium installiert",
  "Weiteres Fenster",
  "Weiteres Fenster (2 offen)",
  "Du hast die neueste Version (0.17.6).",
  "Version 0.18.0 ist verfügbar (du hast 0.17.6).",
  "Lade Version 0.18.0 und prüfe sie …",
  "Version 0.18.0 ist installiert. Starte den Launcher neu, um sie zu nutzen.",
  "Du hast Version 0.17.6.",
  "Erneut suchen",
  "Aktualisiere …",
  "Zum Hinzufügen loslassen",
  "Fabric API automatisch in neue Modpacks packen",
  "Bei Fabric kommt Fabric API dazu, bei Quilt QFAPI. Fast alle Mods brauchen das. Forge und NeoForge bringen es selbst mit.",
  "Lese Archiv …",
  "Entpacke Dateien",
  "Lade Dateien",
  "Erkenne Mods …",
  "Breche ab …",
  "Import abgebrochen",
  "Ein anderer Import läuft bereits",
  "Dein Ja wurde nicht gespeichert, weil inzwischen Nein gespeichert wurde. Du kannst es in den Optionen ändern.",
  "Deine frühere Antwort ist nicht lesbar. Wähle erst Nein, dann kannst du neu zustimmen.",
  "Dein Nein konnte nicht sicher gespeichert werden. Bitte wähle noch einmal Nein.",
  "Beim Start mitzählen",
  "So wissen wir ungefähr, wie viele Leute den Launcher mit welcher Version, welchem System und aus welchem Land nutzen. Dafür gehen bei jedem Start Launcher-Version und Betriebssystem an deldown. Aus deiner IP-Adresse bestimmen wir das Land und eine Prüfsumme, die wir nach Mitternacht löschen. Die IP-Adresse speichern wir nicht.",
  "Das ist freiwillig. Du kannst dein Ja jederzeit in den Optionen unter Updates zurücknehmen. Wenn du unter 16 bist, wähle bitte Nein.",
  "Ja, ich bin mindestens 16",
  "Sendet bei jedem Start Launcher-Version und Betriebssystem an deldown.",
  "Ohne eigenen Schlüssel laufen Suchanfragen über api-geffeniuse.deldown.de. Der Dienst sieht deine IP-Adresse, gibt sie aber nicht weiter. Bilder und Dateien kommen direkt von CurseForge. Aus: nur mit eigenem Schlüssel.",
  "Dürfen wir deine Starts zählen?",
  "Datenschutz",
  "Nein",
];

test("every German UI sentence has an English translation", () => {
  const missing = MUST_TRANSLATE.filter((s) => ctx.tr(s) === s);
  assert.deepEqual(missing, []);
});

test("numbers and names survive translation", () => {
  assert.equal(ctx.tr("3 Abhängigkeiten · 1 installiert"), "3 dependencies · 1 installed");
});

test("locale files register themselves and German stays the source language", () => {
  assert.equal(JSON.stringify(ctx.LANGUAGES.map(([c]) => c).slice(0, 2)), JSON.stringify(["de", "en"]));
  vm.runInContext("LANG = 'de'; this.de = tr('Start'); LANG = 'xx'; this.xx = tr('Start'); LANG = 'en';", ctx);
  assert.equal(ctx.de, "Start");
  assert.equal(ctx.xx, "Start", "an unknown language falls back to the German source");
  assert.equal(ctx.tr("Sodium und 2 benötigte Mods installiert"), "Sodium and 2 required mods installed");
  assert.equal(ctx.tr("Version 0.18.0 ist verfügbar (du hast 0.17.6)."), "Version 0.18.0 is available (you have 0.17.6).");
});

// Contributed languages are JSON and loaded as data, never executed.
test("contributed locale files are valid data and listed", () => {
  const dir = new URL("../ui/locales/", import.meta.url);
  const files = readdirSync(dir);
  assert.deepEqual(files.filter((f) => !f.endsWith(".json") && f !== "en.js"), [], "only en.js may be code");
  const listed = new Set(Array.from(ctx.LANGUAGES, ([c]) => c));
  for (const file of files.filter((f) => f.endsWith(".json"))) {
    const code = file.slice(0, -5);
    assert.ok(/^[a-z]{2}(-[A-Z]{2})?$/.test(code), `${file}: file name must be a language code`);
    assert.ok(listed.has(code), `${file}: add ["${code}", "<name>"] to LANGUAGES in ui/i18n.js`);
    const data = JSON.parse(readFileSync(new URL(file, dir), "utf8"));
    assert.deepEqual(Object.keys(data).sort(), ["patterns", "strings"], `${file}: needs exactly "strings" and "patterns"`);
    for (const [k, v] of Object.entries(data.strings)) assert.ok(typeof v === "string" && v.length < 2000, `${file}: "${k}" must map to text`);
    assert.ok(data.patterns && typeof data.patterns === "object" && !Array.isArray(data.patterns), `${file}: patterns must be an object`);
    const known = new Map(Array.from(ctx.EN_PATTERNS, (re) => [re.source, re]));
    for (const [src, out] of Object.entries(data.patterns)) {
      assert.ok(known.has(src), `${file}: unknown pattern ${src}; only the ones from en.js can be translated`);
      assert.ok(typeof out === "string", `${file}: template for ${src} must be text`);
      const groups = new RegExp(known.get(src).source + "|").exec("").length - 1;
      for (const [, i] of out.matchAll(/\$(\d)/g)) assert.ok(Number(i) >= 1 && Number(i) <= groups, `${file}: $${i} has no value in ${src}`);
    }
  }
});

test("contributed templates only use the regular expressions from en.js", () => {
  vm.runInContext(`addLocale("zz", { "Start": "Inicio", "Leer": "" }, { "^(\\\\d+) Mods aktualisiert$": "$1 mods actualizados", "^(.+)+Z$": "evil", "^Gespeichert: (.+)$": "" });
    LANG = "zz"; this.a = tr("Start"); this.b = tr("4 Mods aktualisiert"); this.c = tr("Gespeichert: x"); this.d = tr("Leer"); this.n = LOCALES.zz.patterns.length; LANG = "en";`, ctx);
  assert.equal(ctx.a, "Inicio");
  assert.equal(ctx.b, "4 mods actualizados");
  assert.equal(ctx.c, "Gespeichert: x", "an empty template counts as not translated");
  assert.equal(ctx.d, "Leer", "an empty string counts as not translated");
  assert.equal(ctx.n, 1, "a pattern that is not in en.js is ignored");
});
