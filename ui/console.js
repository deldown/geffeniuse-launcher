(() => {
  const id = new URLSearchParams(location.search).get("id") || "";
  if (!/^[a-z0-9][a-z0-9-]*$/.test(id)) return;
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const log = document.getElementById("log");
  const MAX_LINES = 3000;
  let chunks = [], total = 0, queue = [], queued = false;
  const flush = () => {
    queued = false;
    const lines = queue.splice(0);
    if (!lines.length) return;
    const stick = log.scrollTop + log.clientHeight >= log.scrollHeight - 24;
    const node = document.createTextNode((chunks.length ? "\n" : "") + lines.join("\n"));
    log.append(node);
    chunks.push([node, lines.length]);
    total += lines.length;
    while (total > MAX_LINES && chunks.length > 1) { const [old, n] = chunks.shift(); old.remove(); total -= n; }
    if (stick) log.scrollTop = log.scrollHeight;
  };
  const enqueue = (lines) => {
    if (!lines.length) return;
    const latest = lines.slice(-MAX_LINES);
    const excess = queue.length + latest.length - MAX_LINES;
    if (excess > 0) queue.splice(0, excess);
    queue.push(...latest);
    if (!queued) { queued = true; requestAnimationFrame(flush); }
  };
  const words = () => {
    for (const [elId, text] of [["copy", "Kopieren"], ["clear", "Leeren"]]) document.getElementById(elId).textContent = typeof tr === "function" ? tr(text) : text;
  };
  invoke("get_settings").then(async (s) => { await loadLanguage(s.language); LANG = s.language in LOCALES ? s.language : "de"; words(); }).catch(words);
  invoke("get_log", { id }).then((lines) => { enqueue(lines); flush(); log.scrollTop = log.scrollHeight; });
  listen("game-log", (e) => { const [from, lines] = e.payload; if (from === id) enqueue(lines); });
  document.getElementById("clear").onclick = async () => { await invoke("clear_log", { id }); log.textContent = ""; chunks = []; total = 0; queue.length = 0; };
  document.getElementById("copy").onclick = () => navigator.clipboard?.writeText(log.textContent);
})();
