# Contributing to Geffeniuse Launcher

Thanks for helping. Small pull requests are welcome, and you do not need to ask first for anything marked
[`good first issue`](https://github.com/deldown/geffeniuse-launcher/labels/good%20first%20issue).

## Translate the launcher (no coding needed)

The UI is written in German. English ships with the launcher; every other language is one JSON file in `ui/locales/`.

1. Create the file: `node scripts/i18n-missing.mjs <code> --new`, for example `fr` or `pt-BR`.
   This writes `ui/locales/<code>.json` filled with the English text.
2. Replace the English text on the right with your language. Keep the German keys on the left exactly as they are.
3. `patterns` are sentences with numbers or names: `"^(\\d+) Mods aktualisiert$": ""`. Fill in the value on the right,
   using `$1`, `$2` … for the numbers and names, e.g. `"$1 mods mis à jour"`. Do not change the left side; leave
   the value empty if you are unsure.
4. Add `["<code>", "<language name in that language>"]` to `LANGUAGES` in `ui/i18n.js`.
5. Add `"<code>"` to `LANGUAGES` in `crates/core/src/settings.rs` (and raise the number in `[&str; N]`).
6. Check what is still missing: `node scripts/i18n-missing.mjs <code>`, and run `node --test tests/*.test.mjs`.

A partial translation is fine: anything not translated yet shows in German. Please use a natural, friendly tone,
like the English text. Do not machine-translate the whole file without reading it.

Translation files are data only. The launcher never runs code from them, and the tests reject anything that is not
plain text, so a translation pull request cannot change what the launcher does.

## Code changes

- Rust core: `crates/core` (no UI). Window and commands: `src-tauri`. UI: plain HTML/CSS/JS in `ui/`, no framework.
- Before opening a pull request:

```sh
cargo test --workspace
node --test tests/*.test.mjs
```

- Keep pull requests focused on one thing. Explain *why* in the description.
- New strings in the UI are written in German in `ui/js`, with the English entry added to `ui/locales/en.js`.
  Other languages pick them up through `node scripts/i18n-missing.mjs <code>`.
- No further analytics, trackers, ads or new network connections without discussing them in an issue first. Apart
  from the opt-in start count, the launcher only talks to services its features need (see README, “What the launcher connects to”).
- New dependencies need a short reason in the pull request.

## Bugs and ideas

Open an issue with the templates. For security problems do **not** open an issue; see `SECURITY.md`.

## Licence

By contributing you agree that your contribution is licensed under the MIT licence of this project.
