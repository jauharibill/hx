// Helix desktop UI. Plain DOM, no dependencies.
//
// Everything the model or a tool writes is untrusted: it is put on the page
// with textContent / createElement only (never innerHTML), and links must be
// http(s). A script injected here could press "Allow" on a shell command.
"use strict";

const TOKEN = new URL(document.currentScript.src).searchParams.get("token") || "";
const $ = (id) => document.getElementById(id);

const ui = {
  app: $("app"), sessions: $("list"), find: $("find"), scroll: $("scroll"), log: $("log"),
  working: $("working"), prompt: $("msg"), send: $("send"), stop: $("stop"), composer: $("box"),
  attachments: $("pics"), file: $("file"), hint: $("hint"), model: $("model"), think: $("think"), mode: $("mode"),
  title: $("title"), rename: $("rename"), key: $("sid"), workdir: $("workdir"), meta: $("meta"),
  drop: $("drop"), up: $("up"), update: $("update"), banner: $("banner"), slash: $("slash"), more: $("more"), menu: $("menu"), ctx: $("ctx"), ask: $("ask"),
};

const MODES = {
  plan: "Plan: read-only. Nothing is changed.",
  ask: "Ask: you approve each tool call.",
  yolo: "Yolo: tools run without asking. Credential and database guardrails still apply.",
};

const S = {
  current: null,          // session key on screen
  sessions: [],
  models: null,           // last /api/models answer (picker source)
  think: null,            // reasoning level + levels for the current model
  busy: new Set(),        // sessions with a running turn
  live: new Map(),        // session -> events since its turn_start
  images: [],             // pending attachments: {data, url}
  view: null,             // render cursor of the running turn on screen
  approvals: new Map(),   // approval id -> card element
  es: null,
  lastSeq: 0,
  ctxUsed: 0,
  ctxBudget: 0,
  mode: "",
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

let flashTimer = 0;
// A message under the composer; without one it explains the permission mode.
function flash(msg, isError) {
  clearTimeout(flashTimer);
  ui.hint.textContent = msg || MODES[S.mode] || "";
  ui.hint.classList.toggle("err", !!(msg && isError));
  if (msg && !isError) flashTimer = setTimeout(() => flash(""), 4000);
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
  const l = ui.scroll;
  return l.scrollHeight - l.scrollTop - l.clientHeight < 80;
}

function scrollDown(force) {
  if (force || S.stick) ui.scroll.scrollTop = ui.scroll.scrollHeight;
}

ui.scroll.addEventListener("scroll", () => { S.stick = nearBottom(); });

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
  const box = el("div", "code");
  const cap = el("div", "cap");
  cap.appendChild(el("span", null, lang || "text"));
  const copy = el("button", null, "Copy");
  copy.type = "button";
  copy.addEventListener("click", () => {
    navigator.clipboard.writeText(code)
      .then(() => { copy.textContent = "Copied"; setTimeout(() => { copy.textContent = "Copy"; }, 1200); })
      .catch(() => flash("could not copy: the browser refused clipboard access", true));
  });
  cap.appendChild(copy);
  const pre = el("pre");
  pre.tabIndex = 0;
  pre.appendChild(el("code", null, code));
  box.append(cap, pre);
  return box;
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
  const m = el("div", "you", text);
  if (images) m.appendChild(el("small", null, images + " image" + (images > 1 ? "s" : "") + " attached"));
  ui.log.appendChild(m);
}

function addAssistant(text) {
  const body = el("div", "hx");
  ui.log.appendChild(body);
  if (text) renderMarkdown(body, text);
  return body;
}

function addTool(name, detail) {
  const d = el("details", "tool");
  const s = el("summary");
  s.append(el("b", null, name), el("code", null, detail), el("span", null, "running"));
  s.title = detail;
  d.appendChild(s);
  if (detail.length > 70) d.appendChild(el("pre", null, detail));
  ui.log.appendChild(d);
  return d;
}

function finishTool(d, ok, output, diff) {
  const lines = output ? output.replace(/\n$/, "").split("\n").length : 0;
  d.classList.toggle("err", !ok);
  d.querySelector("summary span").textContent = !ok ? "failed"
    : diff ? "+" + diff.added + " \u2212" + diff.removed
    : lines ? lines + (lines === 1 ? " line" : " lines") : "done";
  if (diff) { d.appendChild(diffBlock(diff)); d.open = true; }
  else if (output) d.appendChild(el("pre", null, output));
}

function diffBlock(diff) {
  const pre = el("pre", "diff");
  const rows = el("div");
  pre.tabIndex = 0;
  if (diff.created) rows.appendChild(el("span", "gap", "new file"));
  for (const l of diff.lines) {
    const sign = l.kind === "add" ? "+" : l.kind === "del" ? "-" : " ";
    rows.appendChild(el("span", l.kind, l.kind === "gap" ? "\u2026" : sign + l.text));
  }
  pre.appendChild(rows);
  return pre;
}

// Stored calls carry their raw JSON input: name what they acted on, and show
// an edit as the lines it replaced.
function addStoredTool(p) {
  let input = null;
  try { input = JSON.parse(p.input); } catch (_) { /* shown raw */ }
  const o = input && typeof input === "object" ? input : {};
  const main = [o.command, o.path, o.url, o.note].find((v) => typeof v === "string");
  const d = addTool(p.name, main !== undefined ? main.split(/\s+/).join(" ") : "");
  if (p.name === "edit_file" && typeof o.old_text === "string" && typeof o.new_text === "string") {
    const rows = (t, kind) => (t ? t.replace(/\n$/, "").split("\n").map((text) => ({ kind, text })) : []);
    const del = rows(o.old_text, "del");
    const add = rows(o.new_text, "add");
    d._diff = { lines: del.concat(add), added: add.length, removed: del.length };
  } else if (Object.keys(o).length > 1 || main === undefined) {
    d.appendChild(el("pre", null, p.input));
  }
  return d;
}

function addNote(text, kind) {
  ui.log.appendChild(el("div", "note" + (kind ? " " + kind : ""), text));
}

const STARTS = ["Explain this repository", "Find why the last build failed", "Review my uncommitted changes"];

function emptyState() {
  const box = el("div", "empty");
  const helix = el("div", "helix");
  helix.setAttribute("aria-hidden", "true");
  helix.appendChild(el("i"));
  box.append(helix, el("h2", null, "What are we working on?"));
  if (ui.workdir.textContent) box.appendChild(el("p", null, "Helix works in " + ui.workdir.textContent));
  const list = el("ul");
  for (const text of STARTS) {
    const li = el("li");
    const b = el("button", null, text);
    b.type = "button";
    // Fills the box rather than sending: in yolo mode a turn acts at once.
    b.addEventListener("click", () => { ui.prompt.value = text; autosize(); ui.prompt.focus(); });
    li.appendChild(b);
    list.appendChild(li);
  }
  box.appendChild(list);
  return box;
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
          if (d) { finishTool(d, !p.is_error, p.content, p.is_error ? null : d._diff); d.open = false; }
        }
      }
      if (texts.length || imgs) addUser(texts.join("\n"), imgs);
    } else {
      for (const p of m.parts) {
        if (p.type === "text" && p.text.trim()) addAssistant(p.text);
        else if (p.type === "tool_use") {
          tools.set(p.id, addStoredTool(p));
        }
      }
    }
  }
  // Calls a stopped turn never answered.
  for (const d of tools.values()) {
    const state = d.querySelector("summary span");
    if (state.textContent === "running") state.textContent = "no result";
  }
  if (!messages.length) ui.log.appendChild(emptyState());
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
      v.tools.set(ev.id, addTool(ev.name, ev.detail || ""));
      scrollDown();
      break;
    }
    case "tool_end": {
      const v = viewFor();
      const d = v.tools.get(ev.id) || addTool(ev.name, "");
      finishTool(d, ev.ok, ev.output || ev.preview, ev.diff);
      scrollDown();
      break;
    }
    case "context": S.ctxUsed = ev.used; paintContext(); break;
    case "warning": addNote(ev.message, "warn"); break;
    case "steered": addUser(ev.text); break;
    case "title": ui.title.textContent = ev.title; break;
    case "approval": showApproval(ev); break;
    case "approval_resolved": resolveApproval(ev.id, ev.allow); break;
    case "turn_end": {
      const v = S.view;
      if (v && v.text) renderMarkdown(v.text, v.buf);
      S.view = null;
      if (ev.error) addNote(ev.cancelled ? "Stopped (" + ev.error + ")" : "Error: " + ev.error, ev.cancelled ? "" : "err");
      if (ev.usage) ui.log.appendChild(el("div", "usage", usageLine(ev)));
      if (ev.step_limit_hit) addNote("Step limit reached. The job may be unfinished; send “continue” to go on.", "warn");
      for (const card of S.approvals.values()) markDone(card, "Expired");
      scrollDown();
      break;
    }
  }
}

function paintContext() {
  ui.ctx.hidden = !(S.ctxBudget > 0);
  if (ui.ctx.hidden) return;
  const pct = Math.round((S.ctxUsed / S.ctxBudget) * 100);
  ui.ctx.querySelector("progress").value = Math.min(pct, 100);
  ui.ctx.querySelector("span").textContent = pct + "% context";
  ui.ctx.title = "About " + S.ctxUsed.toLocaleString() + " of " + S.ctxBudget.toLocaleString() + " tokens. /compact summarises older messages.";
}

function usageLine(ev) {
  const u = ev.usage;
  const cache = u.input ? Math.round((u.cache_read / u.input) * 100) : 0;
  const secs = Math.max(ev.elapsed_ms / 1000, 0.1).toFixed(1);
  let s = secs + "s · " + ev.steps + " step" + (ev.steps === 1 ? "" : "s") + " · in " + u.input + " / out " + u.output + " tokens · cache " + cache + "%";
  if (ev.truncated) s += " · truncated";
  return s;
}

// ---------- approvals ----------

function markDone(card, label) {
  if (card.classList.contains("done")) return;
  card.classList.add("done");
  card.querySelectorAll("button").forEach((b) => { b.disabled = true; });
  card.querySelector(".countdown").textContent = label;
  if (card._timer) clearInterval(card._timer);
}

function resolveApproval(id, allow) {
  const card = S.approvals.get(id);
  if (!card) return;
  markDone(card, allow === true ? "Allowed" : allow === false ? "Denied" : "Timed out");
  // The call above the card shows the same command or diff once it has run.
  if (allow === true) card.querySelectorAll("pre").forEach((n) => n.remove());
  S.approvals.delete(id);
  syncBusy();
}

function showApproval(a) {
  if (S.approvals.has(a.id)) return;
  const card = el("div", "allow");
  const head = el("strong", null, "Allow " + a.tool + "?");
  card.appendChild(head);
  if (a.credential) card.appendChild(el("span", "tag", "credentials"));
  if (a.guardrail) card.appendChild(el("span", "tag", "guardrail"));
  if (a.reason) card.appendChild(el("p", null, a.reason));
  if (a.summary) card.appendChild(el("pre", null, a.summary));
  if (a.detail && a.detail !== a.summary) card.appendChild(el("pre", null, a.detail));
  if (a.diff) card.appendChild(diffBlock(a.diff));
  const row = el("div", "row");
  const allow = el("button", "solid", "Allow once"); allow.type = "button";
  const deny = el("button", null, "Deny"); deny.type = "button";
  const cd = el("span", "countdown");
  row.append(allow, deny, cd);
  card.appendChild(row);
  const answer = (yes) => {
    allow.disabled = deny.disabled = true;
    api("POST", "/api/approve", { key: S.current, id: a.id, allow: yes })
      .catch((e) => { flash(e.message, true); markDone(card, "Expired"); });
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
  syncBusy();
  // Not while a message is being typed: Enter would then allow the call.
  if (!ui.prompt.value) allow.focus();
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
  es.addEventListener("reset", () => { if (S.current) openSession(S.current, true); });
  es.onopen = () => { ui.banner.hidden = true; };
  es.onerror = () => {
    ui.banner.textContent = "Connection to hx lost — reconnecting… (is `hx desktop` still running?)";
    ui.banner.hidden = false;
  };
}

function onEvent(env) {
  const key = env.session;
  if (env.type === "mode") { S.mode = env.mode; paintMode(); return; }
  // The boot replay reaches back to the oldest running turn; anything else
  // in that window is already in the stored history.
  if (env.seq && env.seq <= S.bootSeq && !S.bootTurns.has(key)) return;
  if (env.type === "compacted") { onCompacted(env); return; }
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

function label(s) { return s.title || s.preview || (s.messages ? s.key : "New chat"); }

async function loadSessions() {
  try {
    const r = await api("GET", "/api/sessions");
    S.sessions = r.sessions;
  } catch (e) { flash(e.message, true); return; }
  renderSessions();
  const cur = S.sessions.find((s) => s.key === S.current);
  if (cur) ui.title.textContent = label(cur);
}

function renderSessions() {
  const q = ui.find.value.trim().toLowerCase();
  const shown = S.sessions.filter((s) => (label(s) + " " + s.key).toLowerCase().includes(q));
  const focused = document.activeElement && document.activeElement.dataset.key;
  ui.sessions.replaceChildren();
  let day = "";
  const trash = (name, sessions) => {
    const b = el("button", "icon del");
    b.type = "button";
    b.title = name;
    b.setAttribute("aria-label", name);
    b.appendChild(svgIcon("", "M4 6h12M8 6V4h4v2M5.5 6l.7 10h7.6l.7-10M8.5 9v4.5M11.5 9v4.5"));
    b.addEventListener("click", () => deleteSessions(sessions));
    return b;
  };
  for (const s of shown) {
    if (dayOf(s.updated) !== day) {
      day = dayOf(s.updated);
      const head = el("div", "day");
      // With a search typed, this is only what is listed.
      head.append(el("h2", null, day), trash("Delete the chats listed under " + day, shown.filter((x) => dayOf(x.updated) === day)));
      ui.sessions.appendChild(head);
    }
    const item = el("div", "item");
    const b = el("button", "open");
    b.type = "button";
    b.dataset.key = s.key;
    b.title = s.key;
    if (s.key === S.current) b.setAttribute("aria-current", "true");
    const name = el("b");
    const busy = s.busy || S.busy.has(s.key);
    if (busy) name.appendChild(el("span", "dot"));
    name.appendChild(document.createTextNode(label(s)));
    const count = s.messages ? s.messages + (s.messages === 1 ? " message" : " messages") : "empty";
    b.append(name, el("small", null, when(s.updated)), el("small", null, busy ? "working" : count));
    b.addEventListener("click", () => openSession(s.key));
    item.append(b, trash("Delete " + label(s), [s]));
    ui.sessions.appendChild(item);
    if (focused === s.key) b.focus();
  }
  if (!shown.length) ui.sessions.appendChild(el("p", null, S.sessions.length ? "No sessions match." : "No sessions yet."));
}

ui.find.addEventListener("input", renderSessions);

function dayOf(ts) {
  const d = new Date(ts * 1000);
  const y = new Date();
  if (d.toDateString() === y.toDateString()) return "Today";
  y.setDate(y.getDate() - 1);
  if (d.toDateString() === y.toDateString()) return "Yesterday";
  return d.toLocaleDateString(undefined, { day: "numeric", month: "long", year: "numeric" });
}

function when(ts) {
  return new Date(ts * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

async function openSession(key, keepFocus) {
  endRename(false);
  drawer(false);
  S.current = key;
  localStorage.setItem("hx.session", key);
  ui.key.textContent = key;
  const cur = S.sessions.find((s) => s.key === key);
  ui.title.textContent = cur ? label(cur) : key;
  for (const b of ui.sessions.querySelectorAll(".open")) {
    if (b.dataset.key === key) b.setAttribute("aria-current", "true"); else b.removeAttribute("aria-current");
  }
  try {
    const h = await api("GET", "/api/history?key=" + encodeURIComponent(key));
    if (S.current !== key) return;
    if (h.title) ui.title.textContent = h.title;
    S.ctxUsed = h.context || 0;
    paintContext();
    renderHistory(h.messages);
    // A running turn is not stored yet: replay what the stream has sent.
    for (const env of S.live.get(key) || []) apply(env, true);
    scrollDown(true);
  } catch (e) { flash(e.message, true); }
  syncBusy();
  loadModels();
  if (!keepFocus) ui.prompt.focus();
}

async function loadModels() {
  if (!S.current) return;
  try {
    const r = await api("GET", "/api/models?key=" + encodeURIComponent(S.current));
    S.models = r;
    const cur = r.models.find((m) => m.current);
    ui.model.querySelector("span").textContent = cur ? cur.model : "Model";
    ui.model.title = r.current;
    paintThink(r.reasoning);
  } catch (e) { flash(e.message, true); }
}

// ---------- pickers (model, reasoning) ----------
// A small listbox popover instead of a native <select>: two-line rows, a
// filter for long lists and full keyboard support. Hand-written on purpose:
// the page stays self-contained (CSP 'self', every asset in the binary).

const pop = { el: $("pop"), owner: null, items: [], shown: [], at: 0, onPick: null };

function svgIcon(cls, d) {
  const ns = "http://www.w3.org/2000/svg";
  const s = document.createElementNS(ns, "svg");
  s.setAttribute("viewBox", "0 0 20 20");
  s.setAttribute("class", cls);
  s.setAttribute("aria-hidden", "true");
  const p = document.createElementNS(ns, "path");
  p.setAttribute("d", d);
  s.appendChild(p);
  return s;
}

function openPicker(owner, { title, note, items, filter, onPick }) {
  const again = pop.owner === owner;
  closePicker();
  if (again) return;
  pop.owner = owner;
  pop.items = items;
  pop.onPick = onPick;
  pop.at = Math.max(0, items.findIndex((i) => i.current));
  owner.setAttribute("aria-expanded", "true");
  const head = el("div", "pop-title", title);
  if (note) head.appendChild(el("small", null, note));
  const list = el("div", "pop-list");
  list.setAttribute("role", "listbox");
  list.setAttribute("aria-label", title);
  pop.el.replaceChildren(head);
  if (filter) {
    const f = el("input", "pop-find");
    f.type = "search";
    f.placeholder = "Filter…";
    f.setAttribute("aria-label", "Filter " + title.toLowerCase());
    f.autocomplete = "off";
    f.addEventListener("input", () => { pop.at = 0; paintPicker(f.value); });
    pop.el.appendChild(f);
  }
  pop.el.appendChild(list);
  pop.el.hidden = false;
  paintPicker("");
  // Sit under the button, but never past the composer's right edge.
  const room = pop.el.parentElement.clientWidth - pop.el.offsetWidth - 4;
  pop.el.style.left = Math.max(4, Math.min(owner.offsetLeft, room)) + "px";
  (pop.el.querySelector(".pop-find") || pop.el.querySelector("[aria-selected=true]") || list).focus();
}

function paintPicker(query) {
  const q = query.trim().toLowerCase();
  const list = pop.el.querySelector(".pop-list");
  pop.shown = pop.items.map((_, i) => i).filter((i) => {
    const it = pop.items[i];
    return !q || [it.label, it.sub, it.tag].join(" ").toLowerCase().includes(q);
  });
  if (pop.at >= pop.shown.length) pop.at = 0;
  list.replaceChildren();
  if (!pop.shown.length) { list.appendChild(el("div", "pop-empty", "No match")); return; }
  let group = null;
  pop.shown.forEach((i, pos) => {
    const it = pop.items[i];
    if (it.group && it.group !== group) { group = it.group; list.appendChild(el("h3", null, group)); }
    const b = el("button", "pop-item" + (it.current ? " on" : ""));
    b.type = "button";
    b.tabIndex = -1;
    b.setAttribute("role", "option");
    b.setAttribute("aria-selected", String(pos === pop.at));
    b.appendChild(svgIcon("tick", "M4.5 10.5l3.5 3.5 7.5-8"));
    b.appendChild(el("b", null, it.label));
    if (it.tag) b.appendChild(el("span", "tag", it.tag));
    if (it.sub) b.appendChild(el("small", it.mono ? "mono" : null, it.sub));
    b.addEventListener("mousemove", () => { if (pop.at !== pos) { pop.at = pos; markPicker(); } });
    b.addEventListener("click", () => pickAt(pos));
    list.appendChild(b);
  });
}

function markPicker() {
  pop.el.querySelectorAll(".pop-item").forEach((b, pos) => b.setAttribute("aria-selected", String(pos === pop.at)));
  const on = pop.el.querySelector(".pop-item[aria-selected=true]");
  if (on) on.scrollIntoView({ block: "nearest" });
}

function pickAt(pos) {
  const it = pop.items[pop.shown[pos]];
  const onPick = pop.onPick;
  const owner = pop.owner;
  closePicker();
  owner.focus();
  if (it && onPick) onPick(it);
}

function closePicker() {
  if (!pop.owner) return;
  pop.owner.setAttribute("aria-expanded", "false");
  pop.owner = null;
  pop.el.hidden = true;
  pop.el.replaceChildren();
}

pop.el.addEventListener("click", (e) => e.stopPropagation());
pop.el.addEventListener("keydown", (e) => {
  const n = pop.shown.length;
  if (e.key === "ArrowDown" && n) pop.at = (pop.at + 1) % n;
  else if (e.key === "ArrowUp" && n) pop.at = (pop.at - 1 + n) % n;
  else if (e.key === "Home" && n) pop.at = 0;
  else if (e.key === "End" && n) pop.at = n - 1;
  else if (e.key === "Enter") { e.preventDefault(); if (n) pickAt(pop.at); return; }
  else if (e.key === "Escape" || e.key === "Tab") { const o = pop.owner; closePicker(); if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); o.focus(); } return; }
  else return;
  e.preventDefault();
  markPicker();
});
document.addEventListener("click", closePicker);

ui.model.addEventListener("click", (e) => {
  e.stopPropagation();
  const r = S.models;
  if (!r) return;
  const items = r.models.map((m) => m.current
    ? { label: m.model, sub: m.provider, group: "Current", current: true, value: "" }
    : { label: m.preset || m.model, sub: m.model, mono: true, tag: m.provider, group: "Presets", value: m.preset || m.model });
  openPicker(ui.model, {
    title: "Model",
    note: r.current,
    items,
    filter: items.length > 6,
    onPick: async (it) => {
      if (!it.value) return;
      try {
        const res = await api("POST", "/api/model", { key: S.current, model: it.value });
        flash("Model: " + res.current);
      } catch (err) { flash(err.message, true); }
      loadModels();
    },
  });
});

// Reasoning level: the same setting `/reasoning` changes in `hx chat`.
const THINK = {
  default: "Whatever the provider does",
  off: "No thinking, fastest replies",
  low: "Quick reasoning",
  medium: "Balanced depth and speed",
  high: "Deeper reasoning, slower",
  max: "Most thorough, slowest",
};

function paintThink(r) {
  S.think = r;
  if (!r) { ui.think.hidden = true; return; }
  ui.think.hidden = false;
  ui.think.querySelector("span").textContent = r.level === "default" ? "Thinking" : "Thinking: " + r.level;
  ui.think.title = "Reasoning level (" + r.style + ")";
}

ui.think.addEventListener("click", (e) => {
  e.stopPropagation();
  const r = S.think;
  if (!r) return;
  const items = ["default", ...r.levels].map((l) => ({
    label: l[0].toUpperCase() + l.slice(1), sub: THINK[l] || "", current: l === r.level, value: l,
  }));
  openPicker(ui.think, {
    title: "Reasoning",
    note: r.style,
    items,
    onPick: async (it) => {
      try {
        const res = await api("POST", "/api/reasoning", { key: S.current, level: it.value });
        paintThink(res.reasoning);
        flash(res.note ? res.note : "Reasoning: " + res.reasoning.level);
      } catch (err) { flash(err.message, true); loadModels(); }
    },
  });
});

// ---------- settings ----------

// The first value of each is the default. Names match the CSS in app.css.
const LOOK = {
  theme: ["system", "light", "dark"],
  color: ["cobalt", "chlorophyll", "gel", "strands", "steel"],
  font: ["atkinson", "spline", "chivo", "redhat", "geist"],
};

function applyLook() {
  for (const [name, values] of Object.entries(LOOK)) {
    const saved = localStorage.getItem("hx." + name);
    const value = values.includes(saved) ? saved : values[0];
    if (value === "system") document.documentElement.removeAttribute("data-theme");
    else document.documentElement.dataset[name] = value;
    for (const r of document.querySelectorAll("#settings input[name=" + name + "]")) r.checked = r.value === value;
  }
}
applyLook();
// Another window of the same hx changed it.
window.addEventListener("storage", applyLook);

const settings = $("settings");
settings.addEventListener("change", (e) => {
  if (!LOOK[e.target.name]) return;
  localStorage.setItem("hx." + e.target.name, e.target.value);
  applyLook();
  autosize(); // another font, another line height
});
function openSettings() { drawer(false); settings.showModal(); }
$("gear").addEventListener("click", openSettings);

async function newSession() {
  try {
    // Reuse the empty session on screen instead of piling up new ones.
    const cur = S.sessions.find((s) => s.key === S.current);
    if (cur && !cur.messages && !S.busy.has(cur.key) && cur.key.startsWith("cli:")) { drawer(false); ui.prompt.focus(); return; }
    const r = await api("POST", "/api/sessions", { name: "" });
    await loadSessions();
    openSession(r.key);
  } catch (e) { flash(e.message, true); }
}
$("new").addEventListener("click", newSession);

function startRename() {
  if (!S.current) return;
  const cur = S.sessions.find((s) => s.key === S.current);
  ui.rename.value = cur ? label(cur) : "";
  ui.rename.hidden = false;
  ui.title.parentNode.hidden = true;
  ui.rename.focus();
  ui.rename.select();
}

async function endRename(save) {
  if (ui.rename.hidden) return;
  const key = S.current;
  const title = ui.rename.value.trim();
  ui.rename.hidden = true;
  ui.title.parentNode.hidden = false;
  if (!save || title === ui.title.textContent) return;
  try {
    await api("POST", "/api/sessions/title", { key, title });
    loadSessions();
  } catch (e) { flash(e.message, true); }
}
ui.title.addEventListener("click", startRename);
ui.rename.addEventListener("blur", () => endRename(true));
ui.rename.addEventListener("keydown", (e) => {
  if (e.isComposing) return;
  if (e.key === "Enter") endRename(true);
  if (e.key === "Escape") endRename(false);
});

// Resolves to true when the user confirms.
function confirmBox(title, text, action) {
  ui.ask.querySelector("h2").textContent = title;
  ui.ask.querySelector("p").textContent = text;
  ui.ask.querySelector(".danger").textContent = action;
  ui.ask.returnValue = "";
  ui.ask.showModal();
  return new Promise((done) => {
    ui.ask.addEventListener("close", () => done(ui.ask.returnValue === "ok"), { once: true });
  });
}

async function resetSession() {
  const key = S.current;
  if (!key) return;
  const text = "Every message in “" + ui.title.textContent + "” will be removed. This can’t be undone.";
  if (!await confirmBox("Clear this session?", text, "Clear messages")) return;
  try {
    await api("POST", "/api/sessions/reset", { key });
    if (S.current === key) openSession(key);
    loadSessions();
  } catch (e) { flash(e.message, true); }
}

function deleteSession() {
  const cur = S.sessions.find((s) => s.key === S.current);
  if (cur) deleteSessions([cur]);
}

// One chat, or all of a day. Chats with a running turn are left alone.
async function deleteSessions(list) {
  const idle = list.filter((s) => !s.busy && !S.busy.has(s.key));
  if (!idle.length) { flash("Helix is working in this chat. Stop it before deleting.", true); return; }
  const one = idle.length === 1;
  let text = (one ? "“" + label(idle[0]) + "” and all its messages" : idle.length + " chats and all their messages") + " will be removed, here and in the terminal. This can’t be undone.";
  const skipped = list.length - idle.length;
  if (skipped) text += " " + (skipped === 1 ? "One chat is" : skipped + " chats are") + " still working and will be kept.";
  if (!await confirmBox(one ? "Delete this chat?" : "Delete " + idle.length + " chats?", text, one ? "Delete chat" : "Delete " + idle.length + " chats")) return;
  let failed = "";
  for (const { key } of idle) {
    try {
      await api("DELETE", "/api/sessions", { key });
      if (S.current === key) { S.current = null; localStorage.removeItem("hx.session"); }
    } catch (e) { failed = e.message; }
  }
  await loadSessions();
  try {
    if (!S.current) {
      if (S.sessions.length) await openSession(S.sessions[0].key); else await pickInitial();
    }
  } catch (e) { failed = e.message; }
  if (failed) flash(failed, true);
  else flash(one ? "Chat deleted" : idle.length + " chats deleted");
}

// ---------- update ----------

// A newer hx that is on disk already; this window still runs the old one.
let installed = "";

function paintUpdate() {
  ui.update.querySelector("b").textContent = installed ? "Restart" : "Update";
  ui.update.title = installed ? "Restart into hx " + installed : "Check for updates";
}

// One dialog for every step: what is going on, and at most one thing to do.
function upStep(title, text, action, run) {
  ui.up.querySelector("h2").textContent = title;
  ui.up.querySelector("p").textContent = text || "";
  const b = ui.up.querySelector(".solid");
  b.hidden = !action;
  b.textContent = action || "";
  b.onclick = run || null;
  if (action) b.focus();
}

async function openUpdate() {
  const link = ui.up.querySelector("a");
  link.hidden = true;
  if (!ui.up.open) ui.up.showModal();
  if (installed) { offerRestart(); return; }
  upStep("Checking for updates", "Asking GitHub for the latest release.");
  let r;
  try {
    r = await api("GET", "/api/update");
  } catch (e) { upStep("Could not check for updates", e.message, "Try again", openUpdate); return; }
  const href = safeHref(r.url || "");
  if (r.up_to_date) { upStep("Helix is up to date", "You have hx " + r.current + ", the latest release."); return; }
  if (href) { link.href = href; link.hidden = false; }
  if (r.missing) {
    upStep("hx " + r.latest + " is out", "You have hx " + r.current + ". This release has no build for this computer (" + r.missing + ") yet.");
    return;
  }
  upStep("hx " + r.latest + " is out", "You have hx " + r.current + ". Your chats and settings stay as they are.", "Install update", installUpdate);
}

async function installUpdate() {
  upStep("Installing the update", "Downloading from GitHub. You can close this and keep working.");
  try {
    installed = (await api("POST", "/api/update")).installed;
  } catch (e) { upStep("The update was not installed", e.message, "Try again", openUpdate); return; }
  paintUpdate();
  if (ui.up.open) offerRestart(); else flash("hx " + installed + " is installed. Restart to use it.");
}

function offerRestart() {
  upStep("hx " + installed + " is installed", "Restart Helix to use it. This window comes back by itself.", "Restart now", restartApp);
}

async function restartApp() {
  const want = installed;
  try {
    await api("POST", "/api/restart");
  } catch (e) { upStep("Not restarted yet", e.message, "Restart now", restartApp); return; }
  upStep("Restarting", "Waiting for hx " + want + ".");
  if (S.es) S.es.close();
  // The old server answers until it has shut down, so look at the version.
  for (let i = 0; i < 60; i++) {
    await new Promise((r) => setTimeout(r, 500));
    try {
      if ((await api("GET", "/api/state")).version === want) { location.reload(); return; }
    } catch (_) { /* not up yet */ }
  }
  upStep("Helix did not come back", "The update is installed. Run hx desktop again in your terminal.");
}

ui.update.addEventListener("click", openUpdate);

// ---------- header menu, sidebar drawer ----------

function showMenu(on) {
  ui.menu.hidden = !on;
  ui.more.setAttribute("aria-expanded", String(on));
}
ui.more.addEventListener("click", (e) => {
  e.stopPropagation();
  showMenu(ui.menu.hidden);
  if (!ui.menu.hidden) ui.menu.querySelector("button").focus();
});
ui.menu.addEventListener("click", (e) => {
  const act = { rename: startRename, reset: resetSession, delete: deleteSession }[e.target.dataset.do];
  if (!act) return;
  showMenu(false);
  act();
});
document.addEventListener("click", () => showMenu(false));

function drawer(open) { ui.app.classList.toggle("open", open); }
$("burger").addEventListener("click", () => drawer(true));
$("shade").addEventListener("click", () => drawer(false));

document.addEventListener("keydown", (e) => {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    drawer(true);
    ui.find.focus();
    ui.find.select();
  }
  if (e.key === "Escape") { showMenu(false); closePicker(); drawer(false); }
});

// ---------- permission mode, compaction ----------

function paintMode() {
  ui.mode.replaceChildren(...Object.keys(MODES).map((m) => {
    const b = el("button", null, m[0].toUpperCase() + m.slice(1));
    b.type = "button";
    b.title = MODES[m];
    b.dataset.mode = m;
    b.setAttribute("aria-pressed", String(m === S.mode));
    b.addEventListener("click", () => setMode(m));
    return b;
  }));
  flash("");
}

async function setMode(mode) {
  if (mode === S.mode) return;
  try {
    S.mode = (await api("POST", "/api/mode", { mode })).mode;
    paintMode();
  } catch (e) { flash(e.message, true); }
}

async function compact() {
  const key = S.current;
  if (!key || S.busy.has(key)) return;
  S.busy.add(key); // before the call: the result may arrive first
  syncBusy();
  try {
    await api("POST", "/api/compact", { key });
  } catch (e) {
    S.busy.delete(key);
    syncBusy();
    flash(e.message, true);
  }
}

async function onCompacted(ev) {
  S.busy.delete(ev.session);
  loadSessions();
  if (ev.session !== S.current) return;
  await openSession(ev.session, true); // the stored history was rewritten
  if (ev.session !== S.current) return;
  if (ui.log.querySelector(".empty")) { flash(ev.message, !ev.ok); return; }
  addNote(ev.message, ev.ok ? "" : "err");
  scrollDown(true);
}

// ---------- composer ----------

function syncBusy() {
  const busy = !!S.current && S.busy.has(S.current);
  ui.send.hidden = busy;
  ui.stop.hidden = !busy;
  ui.stop.disabled = false;
  if (!busy) { ui.stop.title = "Stop"; ui.stop.setAttribute("aria-label", "Stop"); }
  const follow = nearBottom();
  ui.working.hidden = !busy || S.approvals.size > 0; // an open approval waits for the user
  if (follow && busy) scrollDown(true);
}

async function send() {
  const text = ui.prompt.value.trim();
  if ((!text && !S.images.length) || !S.current) return;
  if (S.busy.has(S.current)) { flash("A turn is running. Wait, or press Stop.", true); return; }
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
  if (slashKey(e)) return;
  if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); }
  if (e.key === "Escape" && S.current && S.busy.has(S.current)) { e.preventDefault(); stop(); }
});

function autosize() {
  ui.prompt.style.height = "auto";
  ui.prompt.style.height = Math.min(ui.prompt.scrollHeight + 2, window.innerHeight * 0.4) + "px";
}
ui.prompt.addEventListener("input", () => { autosize(); slashAt = 0; paintSlash(); });

// ---------- slash commands ----------

const COMMANDS = [
  ["/compact", "Summarise older messages now", compact],
  ["/clear", "Clear this session’s messages", resetSession],
  ["/new", "Start a new session", newSession],
  ["/rename", "Rename this session", startRename],
  ["/delete", "Delete this chat", deleteSession],
  ["/plan", "Switch to plan mode", () => setMode("plan")],
  ["/ask", "Switch to ask mode", () => setMode("ask")],
  ["/yolo", "Switch to yolo mode", () => setMode("yolo")],
  ["/image", "Attach an image", () => ui.file.click()],
  ["/settings", "Change the colours and the font", openSettings],
  ["/update", "Check for a new version of hx", openUpdate],
];
let slashAt = 0;
let slashOff = ""; // text the list was dismissed for

function slashHits() {
  const v = ui.prompt.value;
  return /^\/\S*$/.test(v) && v !== slashOff ? COMMANDS.filter((c) => c[0].startsWith(v)) : [];
}

function paintSlash() {
  const hits = slashHits();
  ui.slash.hidden = !hits.length;
  ui.slash.replaceChildren(...hits.map((c, i) => {
    const b = el("button");
    b.type = "button";
    b.tabIndex = -1;
    b.setAttribute("role", "option");
    b.setAttribute("aria-selected", String(i === slashAt));
    b.append(el("code", null, c[0]), el("span", null, c[1]));
    b.addEventListener("click", () => runSlash(c));
    return b;
  }));
  const on = ui.slash.children[slashAt];
  if (on) on.scrollIntoView({ block: "nearest" });
}

function runSlash(c) {
  ui.prompt.value = "";
  autosize();
  paintSlash();
  ui.prompt.focus();
  c[2]();
}

// True when the key belonged to the open command list.
function slashKey(e) {
  const hits = slashHits();
  if (!hits.length || e.isComposing) return false;
  if (e.key === "ArrowDown" || e.key === "ArrowUp") slashAt = (slashAt + (e.key === "ArrowDown" ? 1 : -1) + hits.length) % hits.length;
  else if ((e.key === "Enter" && !e.shiftKey) || e.key === "Tab") { e.preventDefault(); runSlash(hits[slashAt]); return true; }
  else if (e.key === "Escape") { slashOff = ui.prompt.value; e.stopPropagation(); }
  else return false;
  e.preventDefault();
  paintSlash();
  return true;
}

async function stop() {
  try {
    const r = await api("POST", "/api/stop", { key: S.current });
    ui.stop.title = r.stop === "interrupted" ? "Force stop" : "Stopping";
    ui.stop.setAttribute("aria-label", ui.stop.title);
    if (r.stop !== "interrupted") ui.stop.disabled = true;
  } catch (e) { flash(e.message, true); }
}
ui.stop.addEventListener("click", stop);

// ---------- images ----------

const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

function addFiles(files) {
  for (const f of files) {
    if (!IMAGE_TYPES.includes(f.type)) { flash("Not a supported image: " + (f.name || f.type), true); continue; }
    const r = new FileReader();
    r.onload = () => { S.images.push({ data: r.result, url: URL.createObjectURL(f) }); renderAttachments(); };
    r.readAsDataURL(f);
  }
}

function renderAttachments() {
  ui.attachments.replaceChildren();
  S.images.forEach((img, i) => {
    const t = el("button");
    t.type = "button";
    t.setAttribute("aria-label", "Remove image " + (i + 1));
    const im = el("img"); im.src = img.url; im.alt = "";
    t.appendChild(im);
    t.addEventListener("click", () => { URL.revokeObjectURL(img.url); S.images.splice(i, 1); renderAttachments(); });
    ui.attachments.appendChild(t);
  });
}

$("img").addEventListener("click", () => ui.file.click());
ui.file.addEventListener("change", () => { addFiles(ui.file.files); ui.file.value = ""; });
ui.prompt.addEventListener("paste", (e) => {
  const files = [...(e.clipboardData ? e.clipboardData.files : [])];
  if (files.length) { e.preventDefault(); addFiles(files); }
});
// Files can be dropped anywhere in the window. Every drag with files is
// taken, also unsupported ones: the browser would otherwise open the file in
// place of the app.
const hasFiles = (e) => !!e.dataTransfer && [...e.dataTransfer.types].includes("Files");
function dropZone(on) { ui.drop.hidden = !on; }
for (const type of ["dragenter", "dragover"]) {
  window.addEventListener(type, (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    const blocked = !!document.querySelector("dialog[open]");
    e.dataTransfer.dropEffect = blocked ? "none" : "copy";
    dropZone(!blocked);
  });
}
// relatedTarget is null only when the drag leaves the window itself.
window.addEventListener("dragleave", (e) => { if (!e.relatedTarget) dropZone(false); });
window.addEventListener("drop", (e) => {
  if (!hasFiles(e)) return;
  e.preventDefault();
  dropZone(false);
  if (document.querySelector("dialog[open]")) return;
  addFiles([...e.dataTransfer.files]);
  ui.prompt.focus();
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
    ui.meta.textContent = "hx " + st.version;
    installed = st.installed || "";
    paintUpdate();
    S.ctxBudget = st.context_budget;
    S.mode = st.mode;
    paintMode();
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
