// Helix desktop UI. Plain DOM, no dependencies.
//
// Everything the model or a tool writes is untrusted: it is put on the page
// with textContent / createElement only (never innerHTML), and links must be
// http(s). A script injected here could press "Allow" on a shell command.
"use strict";

const TOKEN = new URL(document.currentScript.src).searchParams.get("token") || "";
const $ = (id) => document.getElementById(id);

const ui = {
  sessions: $("sessions"), log: $("log"), prompt: $("prompt"), send: $("send"), stop: $("stop"),
  composer: $("composer"), attachments: $("attachments"), file: $("file"), status: $("status"),
  model: $("model"), title: $("session-title"), key: $("session-key"), workdir: $("workdir"),
  meta: $("meta"), banner: $("banner"),
};

const S = {
  current: null,          // session key on screen
  sessions: [],
  busy: new Set(),        // sessions with a running turn
  live: new Map(),        // session -> events since its turn_start
  images: [],             // pending attachments: {data, url}
  view: null,             // render cursor of the running turn on screen
  approvals: new Map(),   // approval id -> card element
  es: null,
  lastSeq: 0,
  ctxUsed: 0,
  bootSeq: 0,
  bootTurns: new Set(),
};

// ---------- api ----------

async function api(method, path, body) {
  const opts = { method, headers: { Authorization: "Bearer " + TOKEN } };
  if (body !== undefined) {
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const res = await fetch(path, opts);
  let data = null;
  try { data = await res.json(); } catch (_) { data = null; }
  if (!res.ok) throw new Error((data && data.error) || res.status + " " + res.statusText);
  return data;
}

function flash(msg, isError) {
  ui.status.textContent = msg || "";
  ui.status.style.color = isError ? "var(--danger)" : "";
}

// ---------- dom helpers ----------

function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined && text !== null) n.textContent = String(text);
  return n;
}

function safeHref(url) {
  try {
    const u = new URL(url, "http://invalid.local/");
    if (u.protocol === "http:" || u.protocol === "https:") {
      if (u.host === "invalid.local") return null;
      return u.href;
    }
  } catch (_) { /* not a url */ }
  return null;
}

function nearBottom() {
  const l = ui.log;
  return l.scrollHeight - l.scrollTop - l.clientHeight < 80;
}

function scrollDown(force) {
  if (force || S.stick) ui.log.scrollTop = ui.log.scrollHeight;
}

ui.log.addEventListener("scroll", () => { S.stick = nearBottom(); });

// ---------- markdown (DOM only) ----------

function inline(parent, text) {
  // Order matters: code spans first so their contents stay literal.
  const re = /(`+)([\s\S]*?[^`])\1(?!`)|\*\*([^*\n]+?)\*\*|__([^_\n]+?)__|\*([^*\s][^*\n]*?)\*|(?<![\w])_([^_\s][^_\n]*?)_(?![\w])|~~([^~\n]+?)~~|\[([^\]\n]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)|(https?:\/\/[^\s<>()]+[^\s<>().,;:!?'"])/g;
  let last = 0;
  let m;
  while ((m = re.exec(text)) !== null) {
    if (m.index > last) parent.appendChild(document.createTextNode(text.slice(last, m.index)));
    if (m[1]) {
      parent.appendChild(el("code", null, m[2].replace(/^ (.*) $/, "$1")));
    } else if (m[3] || m[4]) {
      const b = el("strong"); inline(b, m[3] || m[4]); parent.appendChild(b);
    } else if (m[5] || m[6]) {
      const i = el("em"); inline(i, m[5] || m[6]); parent.appendChild(i);
    } else if (m[7]) {
      const s = el("del"); inline(s, m[7]); parent.appendChild(s);
    } else if (m[8]) {
      const href = safeHref(m[9]);
      if (href) {
        const a = el("a"); a.href = href; a.target = "_blank"; a.rel = "noopener noreferrer";
        inline(a, m[8]); parent.appendChild(a);
      } else {
        parent.appendChild(document.createTextNode(m[0]));
      }
    } else if (m[10]) {
      const href = safeHref(m[10]);
      if (href) {
        const a = el("a", null, m[10]); a.href = href; a.target = "_blank"; a.rel = "noopener noreferrer";
        parent.appendChild(a);
      } else {
        parent.appendChild(document.createTextNode(m[10]));
      }
    }
    last = re.lastIndex;
  }
  if (last < text.length) parent.appendChild(document.createTextNode(text.slice(last)));
}

function inlineLines(parent, lines) {
  lines.forEach((line, i) => {
    if (i > 0) parent.appendChild(el("br"));
    inline(parent, line);
  });
}

function codeBlock(lang, code) {
  const pre = el("pre");
  if (lang) pre.appendChild(el("span", "lang", lang));
  const copy = el("button", "copy", "copy");
  copy.type = "button";
  copy.addEventListener("click", () => {
    navigator.clipboard.writeText(code).then(() => { copy.textContent = "copied"; setTimeout(() => { copy.textContent = "copy"; }, 1200); });
  });
  pre.appendChild(copy);
  pre.appendChild(el("code", null, code));
  return pre;
}

const LIST_RE = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;

function markdown(src) {
  const root = document.createDocumentFragment();
  const lines = src.replace(/\r\n?/g, "\n").split("\n");
  let i = 0;
  let para = [];
  const flush = () => {
    if (para.length) { const p = el("p"); inlineLines(p, para); root.appendChild(p); para = []; }
  };
  while (i < lines.length) {
    const line = lines[i];
    const fence = line.match(/^\s*(`{3,}|~{3,})\s*([\w+#.-]*)/);
    if (fence) {
      flush();
      const mark = fence[1];
      const body = [];
      i++;
      while (i < lines.length && !lines[i].trim().startsWith(mark)) { body.push(lines[i]); i++; }
      i++; // closing fence (or end while streaming)
      root.appendChild(codeBlock(fence[2], body.join("\n")));
      continue;
    }
    if (!line.trim()) { flush(); i++; continue; }
    const h = line.match(/^(#{1,6})\s+(.*?)\s*#*\s*$/);
    if (h) {
      flush();
      const n = el("h" + Math.min(h[1].length, 4)); inline(n, h[2]); root.appendChild(n);
      i++; continue;
    }
    if (/^\s*([-*_])(\s*\1){2,}\s*$/.test(line)) { flush(); root.appendChild(el("hr")); i++; continue; }
    if (/^\s*>/.test(line)) {
      flush();
      const quoted = [];
      while (i < lines.length && /^\s*>/.test(lines[i])) { quoted.push(lines[i].replace(/^\s*>\s?/, "")); i++; }
      const bq = el("blockquote"); bq.appendChild(markdown(quoted.join("\n"))); root.appendChild(bq);
      continue;
    }
    if (/^\s*\|.*\|\s*$/.test(line) && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])) {
      flush();
      const cells = (l) => l.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((c) => c.trim());
      const table = el("table");
      const thead = el("thead"); const tr = el("tr");
      cells(line).forEach((c) => { const th = el("th"); inline(th, c); tr.appendChild(th); });
      thead.appendChild(tr); table.appendChild(thead);
      const tbody = el("tbody");
      i += 2;
      while (i < lines.length && /^\s*\|.*\|\s*$/.test(lines[i])) {
        const row = el("tr");
        cells(lines[i]).forEach((c) => { const td = el("td"); inline(td, c); row.appendChild(td); });
        tbody.appendChild(row); i++;
      }
      table.appendChild(tbody); root.appendChild(table);
      continue;
    }
    const li = line.match(LIST_RE);
    if (li) {
      flush();
      const ordered = /\d/.test(li[2]);
      const list = el(ordered ? "ol" : "ul");
      const indent = li[1].length;
      let item = null;
      while (i < lines.length) {
        const m = lines[i].match(LIST_RE);
        if (m && m[1].length <= indent + 1) {
          item = el("li"); inline(item, m[3]); list.appendChild(item); i++;
        } else if (item && lines[i].trim() && /^\s+/.test(lines[i])) {
          // continuation or nested list: render the indented block inside the item
          const block = [];
          while (i < lines.length && lines[i].trim() && /^\s+/.test(lines[i]) && !(lines[i].match(LIST_RE) && lines[i].match(LIST_RE)[1].length <= indent + 1)) {
            block.push(lines[i].replace(/^\s{1,4}/, "")); i++;
          }
          item.appendChild(markdown(block.join("\n")));
        } else {
          break;
        }
      }
      root.appendChild(list);
      continue;
    }
    para.push(line);
    i++;
  }
  flush();
  return root;
}

function renderMarkdown(node, text) {
  node.replaceChildren(markdown(text));
}

// ---------- transcript ----------

function clearLog() {
  ui.log.replaceChildren();
  S.view = null;
  S.approvals.clear();
}

function addUser(text, images) {
  const m = el("div", "msg user");
  m.appendChild(el("div", "who", "you"));
  const body = el("div", "body", text);
  m.appendChild(body);
  if (images) m.appendChild(el("div", "dim", "📎 " + images + " image" + (images > 1 ? "s" : "")));
  ui.log.appendChild(m);
}

function addAssistant(text) {
  const m = el("div", "msg assistant");
  m.appendChild(el("div", "who", "helix"));
  const body = el("div", "body");
  m.appendChild(body);
  ui.log.appendChild(m);
  if (text) renderMarkdown(body, text);
  return body;
}

function addTool(name, detail) {
  const d = el("details", "tool running");
  const s = el("summary");
  s.appendChild(el("span", "state", "●"));
  s.appendChild(el("span", null, name + (detail ? "  " + detail.split("\n")[0] : "")));
  d.appendChild(s);
  if (detail && detail.includes("\n")) d.appendChild(el("pre", null, detail));
  ui.log.appendChild(d);
  return d;
}

function finishTool(d, ok, output) {
  d.classList.remove("running");
  d.classList.add(ok ? "ok" : "err");
  d.querySelector(".state").textContent = ok ? "✓" : "✗";
  if (output) d.appendChild(el("pre", null, output));
}

function addNote(text, kind) {
  ui.log.appendChild(el("div", "note" + (kind ? " " + kind : ""), text));
}

function renderHistory(messages) {
  clearLog();
  const tools = new Map();
  for (const m of messages) {
    if (m.role === "user") {
      const texts = [];
      let imgs = 0;
      for (const p of m.parts) {
        if (p.type === "text") texts.push(p.text);
        else if (p.type === "image") imgs++;
        else if (p.type === "tool_result") {
          const d = tools.get(p.id);
          if (d) finishTool(d, !p.is_error, p.content);
        }
      }
      if (texts.length || imgs) addUser(texts.join("\n"), imgs);
    } else {
      for (const p of m.parts) {
        if (p.type === "text" && p.text.trim()) addAssistant(p.text);
        else if (p.type === "tool_use") {
          const d = addTool(p.name, "");
          d.appendChild(el("pre", null, p.input));
          tools.set(p.id, d);
        }
      }
    }
  }
  if (!messages.length) ui.log.appendChild(el("div", "empty", "New session. Ask Helix anything about " + (ui.workdir.textContent || "this folder") + "."));
  scrollDown(true);
}

// ---------- live events ----------

function viewFor() {
  if (!S.view) S.view = { text: null, buf: "", tools: new Map(), pending: false };
  return S.view;
}

function paintText() {
  const v = S.view;
  if (!v || !v.text) return;
  v.pending = false;
  renderMarkdown(v.text, v.buf);
  scrollDown();
}

function apply(ev, replaying) {
  switch (ev.type) {
    case "turn_start": {
      const empty = ui.log.querySelector(".empty");
      if (empty) empty.remove();
      addUser(ev.prompt, ev.images);
      S.view = null;
      viewFor();
      scrollDown(true);
      break;
    }
    case "text_delta": {
      const v = viewFor();
      if (!v.text) { v.text = addAssistant(""); v.buf = ""; }
      v.buf += ev.text;
      if (replaying) { renderMarkdown(v.text, v.buf); break; }
      if (!v.pending) { v.pending = true; requestAnimationFrame(paintText); }
      break;
    }
    case "tool_start": {
      const v = viewFor();
      if (v.text) renderMarkdown(v.text, v.buf);
      v.text = null;
      v.tools.set(ev.id, addTool(ev.name, ev.detail));
      scrollDown();
      break;
    }
    case "tool_end": {
      const v = viewFor();
      const d = v.tools.get(ev.id) || addTool(ev.name, "");
      finishTool(d, ev.ok, ev.output || ev.preview);
      scrollDown();
      break;
    }
    case "context": S.ctxUsed = ev.used; break;
    case "warning": addNote(ev.message, "warn"); break;
    case "steered": addUser(ev.text); break;
    case "title": ui.title.textContent = ev.title; break;
    case "approval": showApproval(ev); break;
    case "approval_resolved": resolveApproval(ev.id, ev.allow); break;
    case "turn_end": {
      const v = S.view;
      if (v && v.text) renderMarkdown(v.text, v.buf);
      S.view = null;
      if (ev.error) addNote(ev.cancelled ? "stopped (" + ev.error + ")" : "error: " + ev.error, ev.cancelled ? "" : "err");
      if (ev.usage) ui.log.appendChild(el("div", "usage", usageLine(ev)));
      if (ev.step_limit_hit) addNote("step limit reached — the job may be unfinished; send “continue” to go on.", "warn");
      for (const card of S.approvals.values()) markDone(card, "expired");
      scrollDown();
      break;
    }
  }
}

function usageLine(ev) {
  const u = ev.usage;
  const cache = u.input ? Math.round((u.cache_read / u.input) * 100) : 0;
  const secs = Math.max(ev.elapsed_ms / 1000, 0.1).toFixed(1);
  let s = secs + "s · " + ev.steps + " step" + (ev.steps === 1 ? "" : "s") + " · in " + u.input + " / out " + u.output + " tokens · cache " + cache + "%";
  if (S.ctxUsed) s += " · context ~" + S.ctxUsed;
  if (ev.truncated) s += " · truncated";
  return s;
}

// ---------- approvals ----------

function markDone(card, label) {
  if (card.classList.contains("done")) return;
  card.classList.add("done");
  card.querySelectorAll("button").forEach((b) => { b.disabled = true; });
  const cd = card.querySelector(".countdown");
  if (cd) cd.textContent = label;
  if (card._timer) clearInterval(card._timer);
}

function resolveApproval(id, allow) {
  const card = S.approvals.get(id);
  if (!card) return;
  markDone(card, allow === true ? "allowed" : allow === false ? "denied" : "timed out");
  S.approvals.delete(id);
}

function showApproval(a) {
  if (S.approvals.has(a.id)) return;
  const card = el("div", "approval");
  const head = el("div", "head", "Allow " + a.tool + "?");
  if (a.credential) head.appendChild(el("span", "tag", "credentials"));
  if (a.guardrail) head.appendChild(el("span", "tag", "guardrail"));
  card.appendChild(head);
  if (a.summary) card.appendChild(el("div", null, a.summary));
  if (a.reason) card.appendChild(el("div", "dim", a.reason));
  if (a.detail && a.detail !== a.summary) card.appendChild(el("pre", null, a.detail));
  if (a.diff) {
    const pre = el("pre", "diff");
    pre.appendChild(el("span", "gap", (a.diff.created ? "new file · " : "") + "+" + a.diff.added + " −" + a.diff.removed));
    for (const l of a.diff.lines) {
      const sign = l.kind === "add" ? "+ " : l.kind === "del" ? "- " : l.kind === "gap" ? "  … " : "  ";
      pre.appendChild(el("span", l.kind, sign + (l.kind === "gap" ? "" : l.text)));
    }
    card.appendChild(pre);
  }
  const row = el("div", "row");
  const allow = el("button", "primary", "Allow"); allow.type = "button";
  const deny = el("button", "danger", "Deny"); deny.type = "button";
  const cd = el("span", "countdown");
  row.append(allow, deny, cd);
  card.appendChild(row);
  const answer = (yes) => {
    allow.disabled = deny.disabled = true;
    api("POST", "/api/approve", { key: S.current, id: a.id, allow: yes })
      .catch((e) => { flash(e.message, true); markDone(card, "expired"); });
  };
  allow.addEventListener("click", () => answer(true));
  deny.addEventListener("click", () => answer(false));
  // The agent enforces guardrail timeouts itself; this only shows them.
  if (a.guardrail && a.timeout_secs > 0) {
    let left = a.timeout_secs;
    const tick = () => { cd.textContent = left + "s left · then " + (a.default_allow ? "allow" : "deny"); left--; if (left < 0) clearInterval(card._timer); };
    tick();
    card._timer = setInterval(tick, 1000);
  }
  S.approvals.set(a.id, card);
  ui.log.appendChild(card);
  scrollDown(true);
  allow.focus();
}

// ---------- event stream ----------

function connect(since) {
  if (S.es) S.es.close();
  const es = new EventSource("/api/events?token=" + encodeURIComponent(TOKEN) + "&since=" + since);
  S.es = es;
  es.onmessage = (m) => {
    let env;
    try { env = JSON.parse(m.data); } catch (_) { return; }
    if (env.seq) S.lastSeq = env.seq;
    onEvent(env);
  };
  es.addEventListener("reset", () => { if (S.current) openSession(S.current); });
  es.onopen = () => { ui.banner.hidden = true; };
  es.onerror = () => {
    ui.banner.textContent = "Connection to hx lost — reconnecting… (is `hx desktop` still running?)";
    ui.banner.hidden = false;
  };
}

function onEvent(env) {
  const key = env.session;
  // The boot replay reaches back to the oldest running turn; anything else
  // in that window is already in the stored history.
  if (env.seq && env.seq <= S.bootSeq && !S.bootTurns.has(key)) return;
  if (env.type === "turn_start") { S.busy.add(key); S.live.set(key, []); }
  const buf = S.live.get(key);
  if (buf) buf.push(env);
  if (env.type === "turn_end") { S.busy.delete(key); S.live.delete(key); }
  if (key === S.current) {
    apply(env, false);
    syncBusy();
  }
  if (env.type === "turn_start" || env.type === "turn_end" || env.type === "title") loadSessions();
}

// ---------- sessions ----------

function label(s) { return s.title || s.preview || s.key; }

async function loadSessions() {
  try {
    const r = await api("GET", "/api/sessions");
    S.sessions = r.sessions;
  } catch (e) { flash(e.message, true); return; }
  ui.sessions.replaceChildren();
  for (const s of S.sessions) {
    const li = el("li");
    li.tabIndex = 0;
    if (s.key === S.current) li.classList.add("active");
    const name = el("div", "name");
    if (s.busy || S.busy.has(s.key)) name.appendChild(el("span", "busy-dot"));
    name.appendChild(document.createTextNode(label(s)));
    li.appendChild(name);
    li.appendChild(el("div", "sub dim", s.key + " · " + s.messages + " msgs · " + when(s.updated)));
    li.title = s.key;
    const go = () => openSession(s.key);
    li.addEventListener("click", go);
    li.addEventListener("keydown", (e) => { if (e.key === "Enter") go(); });
    ui.sessions.appendChild(li);
  }
  const cur = S.sessions.find((s) => s.key === S.current);
  if (cur) ui.title.textContent = label(cur);
}

function when(ts) {
  const d = new Date(ts * 1000);
  const now = new Date();
  return d.toDateString() === now.toDateString() ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : d.toLocaleDateString();
}

async function openSession(key) {
  S.current = key;
  localStorage.setItem("hx.session", key);
  ui.key.textContent = key;
  const cur = S.sessions.find((s) => s.key === key);
  ui.title.textContent = cur ? label(cur) : key;
  for (const li of ui.sessions.children) li.classList.toggle("active", li.title === key);
  try {
    const h = await api("GET", "/api/history?key=" + encodeURIComponent(key));
    if (S.current !== key) return;
    if (h.title) ui.title.textContent = h.title;
    renderHistory(h.messages);
    // A running turn is not stored yet: replay what the stream has sent.
    for (const env of S.live.get(key) || []) apply(env, true);
    scrollDown(true);
  } catch (e) { flash(e.message, true); }
  syncBusy();
  loadModels();
  ui.prompt.focus();
}

async function loadModels() {
  if (!S.current) return;
  try {
    const r = await api("GET", "/api/models?key=" + encodeURIComponent(S.current));
    ui.model.replaceChildren();
    for (const m of r.models) {
      const o = el("option", null, m.current ? m.model + " (current)" : m.label);
      o.value = m.current ? "" : (m.preset || m.model);
      if (m.current) o.selected = true;
      ui.model.appendChild(o);
    }
    ui.model.title = r.current;
  } catch (e) { flash(e.message, true); }
}

ui.model.addEventListener("change", async () => {
  const v = ui.model.value;
  if (!v) return;
  try {
    const r = await api("POST", "/api/model", { key: S.current, model: v });
    flash("model → " + r.current);
  } catch (e) { flash(e.message, true); }
  loadModels();
});

$("new-session").addEventListener("click", async () => {
  try {
    const r = await api("POST", "/api/sessions", { name: "" });
    await loadSessions();
    openSession(r.key);
  } catch (e) { flash(e.message, true); }
});

$("rename").addEventListener("click", async () => {
  if (!S.current) return;
  const cur = S.sessions.find((s) => s.key === S.current);
  const t = window.prompt("Session title", cur ? cur.title : "");
  if (t === null) return;
  try {
    await api("POST", "/api/sessions/title", { key: S.current, title: t });
    loadSessions();
  } catch (e) { flash(e.message, true); }
});

$("reset").addEventListener("click", async () => {
  if (!S.current || !window.confirm("Clear every message of " + S.current + "?")) return;
  try {
    await api("POST", "/api/sessions/reset", { key: S.current });
    openSession(S.current);
    loadSessions();
  } catch (e) { flash(e.message, true); }
});

$("delete").addEventListener("click", async () => {
  if (!S.current || !window.confirm("Delete session " + S.current + "? This cannot be undone.")) return;
  try {
    await api("DELETE", "/api/sessions", { key: S.current });
    S.current = null;
    localStorage.removeItem("hx.session");
    await loadSessions();
    await pickInitial();
  } catch (e) { flash(e.message, true); }
});

// ---------- composer ----------

function syncBusy() {
  const busy = S.current && S.busy.has(S.current);
  ui.send.hidden = !!busy;
  ui.stop.hidden = !busy;
  ui.stop.disabled = false;
  if (!busy) ui.stop.textContent = "Stop";
}

async function send() {
  const text = ui.prompt.value.trim();
  if ((!text && !S.images.length) || !S.current) return;
  if (S.busy.has(S.current)) { flash("a turn is running — wait or press Stop", true); return; }
  const images = S.images.map((i) => ({ data: i.data }));
  ui.send.disabled = true;
  try {
    await api("POST", "/api/turn", { key: S.current, prompt: text, images });
    ui.prompt.value = "";
    S.images = [];
    renderAttachments();
    flash("");
    S.stick = true;
  } catch (e) {
    flash(e.message, true);
  } finally {
    ui.send.disabled = false;
    autosize();
  }
}

ui.composer.addEventListener("submit", (e) => { e.preventDefault(); send(); });
ui.prompt.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); }
  if (e.key === "Escape" && S.current && S.busy.has(S.current)) { e.preventDefault(); stop(); }
});

function autosize() {
  ui.prompt.style.height = "auto";
  ui.prompt.style.height = Math.min(ui.prompt.scrollHeight + 2, window.innerHeight * 0.4) + "px";
}
ui.prompt.addEventListener("input", autosize);

async function stop() {
  try {
    const r = await api("POST", "/api/stop", { key: S.current });
    ui.stop.textContent = r.stop === "interrupted" ? "Force stop" : "Stopping…";
    if (r.stop !== "interrupted") ui.stop.disabled = true;
  } catch (e) { flash(e.message, true); }
}
ui.stop.addEventListener("click", stop);

// ---------- images ----------

const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

function addFiles(files) {
  for (const f of files) {
    if (!IMAGE_TYPES.includes(f.type)) { flash("not a supported image: " + (f.name || f.type), true); continue; }
    const r = new FileReader();
    r.onload = () => { S.images.push({ data: r.result, url: URL.createObjectURL(f) }); renderAttachments(); };
    r.readAsDataURL(f);
  }
}

function renderAttachments() {
  ui.attachments.replaceChildren();
  S.images.forEach((img, i) => {
    const t = el("div", "thumb");
    const im = el("img"); im.src = img.url; im.alt = "attachment " + (i + 1);
    const x = el("button", null, "×"); x.type = "button"; x.title = "Remove";
    x.addEventListener("click", () => { URL.revokeObjectURL(img.url); S.images.splice(i, 1); renderAttachments(); });
    t.append(im, x);
    ui.attachments.appendChild(t);
  });
}

ui.file.addEventListener("change", () => { addFiles(ui.file.files); ui.file.value = ""; });
ui.prompt.addEventListener("paste", (e) => {
  const files = [...(e.clipboardData ? e.clipboardData.files : [])];
  if (files.length) { e.preventDefault(); addFiles(files); }
});
ui.composer.addEventListener("dragover", (e) => { e.preventDefault(); ui.composer.classList.add("drag"); });
ui.composer.addEventListener("dragleave", () => ui.composer.classList.remove("drag"));
ui.composer.addEventListener("drop", (e) => {
  e.preventDefault();
  ui.composer.classList.remove("drag");
  addFiles([...e.dataTransfer.files]);
});

// ---------- boot ----------

async function pickInitial() {
  const saved = localStorage.getItem("hx.session");
  const keys = S.sessions.map((s) => s.key);
  let key = saved && keys.includes(saved) ? saved : null;
  if (!key) {
    const r = await api("POST", "/api/sessions", { name: "" });
    await loadSessions();
    key = r.key;
  }
  await openSession(key);
}

async function boot() {
  S.stick = true;
  try {
    const st = await api("GET", "/api/state");
    ui.workdir.textContent = st.workdir;
    ui.meta.textContent = "hx " + st.version + " · permission " + st.mode;
    // Replay running turns from their start, so a reloaded page shows them.
    let since = st.seq;
    S.bootSeq = st.seq;
    S.bootTurns = new Set(st.turns.map((t) => t.session));
    for (const t of st.turns) {
      S.busy.add(t.session);
      if (t.start_seq) since = Math.min(since, t.start_seq - 1);
    }
    for (const t of st.turns) S.live.set(t.session, []);
    await loadSessions();
    connect(since);
    await pickInitial();
  } catch (e) {
    flash(e.message, true);
  }
}

boot();
