"use strict";
// UI language. The source strings in the files under js/ are German. English ships as code in
// locales/en.js. Every other language is a JSON file, locales/<code>.json, loaded as data only when chosen:
// exact entries plus templates for the sentences with numbers and names that en.js matches. Contributed
// files never bring their own regular expressions: patterns are { "<regex source from en.js>": "template with $1 …" }.
// See CONTRIBUTING.md for adding a language.
let LANG = "de";
const LANGUAGES = [["de", "Deutsch"], ["en", "English"], ["pt-BR", "Português (Brasil)"]];
const LOCALES = Object.create(null);
const LOCALE_CODE = /^[a-z]{2}(-[A-Z]{2})?$/;

function addLocale(code, strings, patterns = []) {
  if (!LOCALE_CODE.test(code) || LOCALES[code]) throw new Error("bad or duplicate locale " + code);
  const own = Object.create(null);
  for (const [k, v] of Object.entries(strings)) if (typeof v === "string" && v) own[k] = v;
  const compiled = [];
  if (Array.isArray(patterns)) {
    for (const [re, out] of patterns) if (re instanceof RegExp && typeof out === "function") compiled.push([re, out]);
  } else {
    const known = new Map((LOCALES.en?.patterns ?? []).map(([re]) => [re.source, re]));
    for (const [src, out] of Object.entries(patterns)) if (known.has(src) && typeof out === "string" && out) compiled.push([known.get(src), out]);
  }
  LOCALES[code] = { strings: own, patterns: compiled, cache: new Map() };
}

// Falls back to German when the file is missing or broken, so a bad translation never blocks the launcher.
async function loadLanguage(code) {
  if (code === "de" || LOCALES[code] || !LANGUAGES.some(([c]) => c === code) || !LOCALE_CODE.test(code)) return;
  try {
    const res = await fetch(`locales/${code}.json`);
    if (!res.ok) return;
    const data = await res.json();
    if (data && typeof data.strings === "object" && typeof (data.patterns ?? {}) === "object" && !Array.isArray(data.patterns)) addLocale(code, data.strings, data.patterns ?? {});
  } catch {}
}

const fill = (template, groups) => template.replace(/\$(\d)/g, (_, i) => groups[i - 1] ?? "");

function tr(text) {
  const loc = LOCALES[LANG];
  if (!loc || typeof text !== "string" || !text) return text;
  const hit = loc.strings[text];
  if (hit) return hit;
  const cache = loc.cache;
  if (cache) {
    const cached = cache.get(text);
    if (cached !== undefined) return cached;
  }
  let out = text;
  const t = text.trim();
  if (t !== text && loc.strings[t]) {
    out = text.replace(t, loc.strings[t]);
  } else {
    for (let i = 0; i < loc.patterns.length; i++) {
      const [re, build] = loc.patterns[i];
      const m = re.exec(text);
      if (m) {
        out = typeof build === "string" ? fill(build, m.slice(1)) : build(...m.slice(1));
        break;
      }
    }
  }
  if (cache && text.length <= 512) {
    if (cache.size >= 4000) cache.clear();
    cache.set(text, out);
  }
  return out;
}
