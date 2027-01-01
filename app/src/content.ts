// Content search tab ("grep"): target files + text, results stream in while
// the engine reads files; the lower pane previews the matching lines.

import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { fileKeys } from "./filekeys";
import { fmtSize, onSizeUnit } from "./size";

export interface ContentProgress {
  type: "content_progress";
  session: number;
  generation: number;
  listing: boolean;
  files_total: number;
  files_done: number;
  hits: number;
  errors: number;
  elapsed_ms: number;
  current: string;
  done: boolean;
  error: string | null;
}

interface Hit {
  path: string;
  name: string;
  folder: string;
  size: number;
  modified_ms: number;
  count: number;
  lines: [number, string][];
}

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);
const n = (v: number) => v.toLocaleString("ja-JP");
const fmtDate = (ms: number) => {
  if (!ms) return "";
  const d = new Date(ms);
  const p = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
};

const MAX_ROWS = 100_000; // rows kept in the list; the engine keeps them all

const files = $<HTMLInputElement>("c-files");
const text = $<HTMLTextAreaElement>("c-text");
const repl = $<HTMLTextAreaElement>("c-repl");
const sub = $<HTMLInputElement>("c-sub");
const multi = $<HTMLInputElement>("c-multi");
const tool = document.querySelector(".ctool") as HTMLElement;
const list = $("c-rows");
const listWrap = $("c-list");
const preview = $("c-preview");
const opts = { case: false, regex: false };

let wantedGen = 0;
let gen = 0;
let hits: Hit[] = [];
let fetching = false;
let pendingTotal = 0;
let running = false;
/** The list shows the folder's files (no text was given). */
let listing = false;
const sel = new Set<number>();
let anchor = -1;
let cursor = -1;
let highlight: RegExp | null = null;
/** Folder chosen with 参照 (instead of the settings' folders); "" = none. */
let picked = "";
let settingsFolders: string[] = [];

// ------------------------------------------------------------------ search

function makeHighlight(): RegExp | null {
  const flags = opts.case ? "g" : "gi";
  try {
    if (opts.regex) return text.value.trim() ? new RegExp(text.value.trim(), flags) : null;
    if (multi.checked) return text.value ? new RegExp(text.value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), flags) : null;
    const words: string[] = [];
    const re = /(-|!)?"([^"]*)"?|(-|!)?(\S+)/g;
    let m: RegExpExecArray | null;
    while ((m = re.exec(text.value))) {
      const neg = m[1] || m[3];
      const w = m[2] ?? m[4];
      if (!neg && w) words.push(w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
    }
    return words.length ? new RegExp(words.join("|"), flags) : null;
  } catch {
    return null;
  }
}

async function start() {
  localStorage.setItem("c-files", files.value);
  localStorage.setItem("c-text", text.value);
  localStorage.setItem("c-repl", repl.value);
  highlight = makeHighlight();
  hits = [];
  pendingTotal = 0;
  sel.clear();
  anchor = cursor = -1;
  list.innerHTML = "";
  preview.innerHTML = "";
  running = true;
  updateButtons();
  listing = !text.value.trim();
  setStatus(listing ? "フォルダ内のファイルを一覧にしています…" : "検索を開始しています…");
  wantedGen = await invoke<number>("content_search", {
    files: files.value,
    text: text.value,
    case: opts.case,
    regex: opts.regex,
    folder: picked || null,
    subfolders: sub.checked,
    phrase: multi.checked,
  });
}

function stop() {
  invoke("content_cancel");
}

function updateButtons() {
  $("c-go").hidden = running;
  $("c-stop").hidden = !running;
}

function setStatus(s: string, title = "") {
  $("c-status").textContent = s;
  $("c-status").title = title;
}

export function onContentProgress(e: ContentProgress) {
  if (e.generation < wantedGen) return;
  gen = e.generation;
  if (e.error) {
    running = false;
    updateButtons();
    setStatus(e.error);
    return;
  }
  const secs = (e.elapsed_ms / 1000).toFixed(1);
  const what = e.listing ? `ファイル一覧を作成中… ${n(e.files_total)} 件` : `${n(e.files_done)} / ${n(e.files_total)} ファイル`;
  const err = e.errors ? ` ・ 読めなかったファイル ${n(e.errors)} 件（スキャンログ参照）` : "";
  if (e.done) {
    running = false;
    updateButtons();
    setStatus(listing ? `${n(e.hits)} ファイル ・ ${secs} 秒${err}` : `${n(e.hits)} 件ヒット ・ ${n(e.files_done)} ファイルを検索 ・ ${secs} 秒${err}`);
  } else {
    setStatus(`検索中 ${what} ・ ${n(e.hits)} 件ヒット ・ ${secs} 秒${err}`, e.current);
  }
  pendingTotal = Math.max(pendingTotal, e.hits);
  fetchMore();
}

async function fetchMore() {
  if (fetching || hits.length >= pendingTotal || hits.length >= MAX_ROWS) return;
  fetching = true;
  const g = gen;
  const got = await invoke<Hit[] | null>("content_rows", { generation: g, start: hits.length, count: 1000 });
  fetching = false;
  if (!got || g !== gen) return;
  const from = hits.length;
  hits.push(...got);
  appendRows(from);
  if (hits.length < pendingTotal) fetchMore();
}

// ------------------------------------------------------------------ list

function appendRows(from: number) {
  let html = "";
  for (let i = from; i < Math.min(hits.length, MAX_ROWS); i++) {
    const h = hits[i];
    html += `<div class="row" data-i="${i}">
      <div class="cell" style="width:260px"><span class="ico">📄</span>${esc(h.name)}</div>
      <div class="cell num" style="width:60px">${h.count ? n(h.count) : ""}</div>
      <div class="cell" style="width:420px">${esc(h.folder)}</div>
      <div class="cell num csize" style="width:100px" data-b="${h.size}">${fmtSize(h.size)}</div>
      <div class="cell" style="width:130px">${fmtDate(h.modified_ms)}</div>
    </div>`;
  }
  list.insertAdjacentHTML("beforeend", html);
  if (from === 0 && hits.length) select(0, { shiftKey: false, ctrlKey: false }, false);
}

function paint() {
  for (const el of list.children as HTMLCollectionOf<HTMLElement>) el.classList.toggle("sel", sel.has(Number(el.dataset.i)));
}

function select(i: number, ev: { shiftKey: boolean; ctrlKey: boolean }, scroll = true) {
  const count = Math.min(hits.length, MAX_ROWS);
  if (!count) return;
  i = Math.max(0, Math.min(count - 1, i));
  if (ev.shiftKey && anchor >= 0) {
    if (!ev.ctrlKey) sel.clear();
    for (let k = Math.min(anchor, i); k <= Math.max(anchor, i); k++) sel.add(k);
  } else if (ev.ctrlKey) {
    if (sel.has(i)) sel.delete(i);
    else sel.add(i);
    anchor = i;
  } else {
    sel.clear();
    sel.add(i);
    anchor = i;
  }
  cursor = i;
  paint();
  if (scroll) (list.children[i] as HTMLElement | undefined)?.scrollIntoView({ block: "nearest" });
  showPreview(i);
}

function mark(s: string): string {
  if (!highlight) return esc(s);
  let out = "";
  let last = 0;
  highlight.lastIndex = 0;
  for (const m of s.matchAll(highlight)) {
    if (!m[0]) break;
    out += esc(s.slice(last, m.index)) + `<mark>${esc(m[0])}</mark>`;
    last = m.index! + m[0].length;
  }
  return out + esc(s.slice(last));
}

function showPreview(i: number) {
  const h = hits[i];
  if (!h) {
    preview.innerHTML = "";
    return;
  }
  if (listing) {
    preview.innerHTML = `<div class="pv-path">${esc(h.path)}</div>`;
    return;
  }
  const more = h.count > h.lines.length ? `<div class="pv-more">ほか ${n(h.count - h.lines.length)} 行</div>` : "";
  preview.innerHTML =
    `<div class="pv-path">${esc(h.path)}</div>` +
    (h.lines.length
      ? h.lines.map(([ln, t]) => `<div class="pv-line"><span class="ln">${ln}</span>${mark(t)}</div>`).join("")
      : `<div class="pv-more">（複数行にまたがって一致）</div>`) +
    more;
}

const selected = () => [...sel].sort((a, b) => a - b);
const openSelected = () => sel.size && invoke("open_items", { generation: gen, indices: selected(), source: "content" });

list.addEventListener("mousedown", (ev) => {
  const r = (ev.target as HTMLElement).closest(".row") as HTMLElement | null;
  if (!r || ev.button !== 0) return;
  ev.preventDefault();
  listWrap.focus();
  const i = Number(r.dataset.i);
  if (ev.detail >= 2 && sel.has(i)) {
    openSelected();
    return;
  }
  const wasSelected = sel.has(i) && !ev.shiftKey && !ev.ctrlKey;
  if (!wasSelected) select(i, ev, false);
  const x0 = ev.clientX;
  const y0 = ev.clientY;
  const move = (e: MouseEvent) => {
    if (Math.abs(e.clientX - x0) + Math.abs(e.clientY - y0) < 6) return;
    done();
    invoke("start_drag", { generation: gen, indices: selected().slice(0, 10000), source: "content" });
  };
  const up = () => {
    done();
    if (wasSelected) select(i, { shiftKey: false, ctrlKey: false }, false);
  };
  const done = () => {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
});

function contextMenu() {
  if (sel.size) invoke("context_menu", { generation: gen, indices: selected(), source: "content" });
}

list.addEventListener("contextmenu", (ev) => {
  ev.preventDefault();
  const r = (ev.target as HTMLElement).closest(".row") as HTMLElement | null;
  if (!r) return;
  const i = Number(r.dataset.i);
  if (!sel.has(i)) select(i, { shiftKey: false, ctrlKey: false }, false);
  listWrap.focus();
  contextMenu();
});

function listKey(ev: KeyboardEvent) {
  if (sel.size && fileKeys(ev, gen, selected(), "content", () => setStatus("削除しました（一覧は次の検索で更新されます）"))) return;
  const page = Math.max(1, Math.floor(listWrap.clientHeight / 24) - 1);
  const moves: Record<string, number> = { ArrowDown: 1, ArrowUp: -1, PageDown: page, PageUp: -page };
  if (ev.key in moves) {
    ev.preventDefault();
    select((cursor < 0 ? -1 : cursor) + moves[ev.key], ev);
  } else if (ev.key === "Home") {
    ev.preventDefault();
    select(0, ev);
  } else if (ev.key === "End") {
    ev.preventDefault();
    select(hits.length - 1, ev);
  } else if (ev.key === "Enter" && !ev.altKey) {
    ev.preventDefault();
    if (ev.ctrlKey && cursor >= 0) invoke("reveal_item", { generation: gen, index: cursor, source: "content" });
    else openSelected();
  } else if (ev.key === "ContextMenu" || (ev.key === "F10" && ev.shiftKey)) {
    ev.preventDefault();
    contextMenu();
  } else if (ev.code === "KeyA" && ev.ctrlKey) {
    ev.preventDefault();
    sel.clear();
    for (let i = 0; i < Math.min(hits.length, MAX_ROWS); i++) sel.add(i);
    paint();
  } else if (ev.key === "Escape" && running) {
    stop();
  }
}
listWrap.addEventListener("keydown", listKey);
document.addEventListener("keydown", (ev) => {
  if (ev.target === document.body && !$("tab-content").hidden && !ev.defaultPrevented) listKey(ev);
});

// ------------------------------------------------------------------ toolbar

for (const [id, k] of [
  ["c-case", "case"],
  ["c-regex", "regex"],
] as const) {
  const b = $(id);
  b.addEventListener("click", () => {
    opts[k] = !opts[k];
    b.classList.toggle("on", opts[k]);
    localStorage.setItem("c-opts", JSON.stringify(opts));
  });
}

for (const el of [files, text, repl]) {
  el.addEventListener("keydown", (ev) => {
    const e = ev as KeyboardEvent;
    // Multi-line: Enter is a line break, Ctrl+Enter searches.
    if (e.key === "Enter" && (!multi.checked || e.ctrlKey || el === files)) {
      ev.preventDefault();
      if (el !== repl) start();
    } else if (e.key === "Escape" && running) {
      stop();
    } else if (e.key === "ArrowDown" && hits.length && !multi.checked) {
      ev.preventDefault();
      listWrap.focus();
    }
  });
}
// One line unless 複数行: pasted line breaks become spaces.
for (const el of [text, repl]) {
  el.addEventListener("input", () => {
    if (!multi.checked && /[\r\n]/.test(el.value)) el.value = el.value.replace(/\r?\n/g, " ");
  });
}
$("c-go").addEventListener("click", start);
$("c-stop").addEventListener("click", stop);

/** Show the folders this tab searches: the one chosen with 参照, else the settings' folders. */
export function setContentFolders(folders: string[]) {
  settingsFolders = folders;
  showFolders();
}

function showFolders() {
  const shown = picked ? [picked] : settingsFolders;
  $("c-folders").textContent = shown.length ? shown.join("　/　") : "（未設定）";
  $("c-folders").title = shown.join("\n");
  $("c-folder-clear").hidden = !picked;
}

$("c-browse").addEventListener("click", async () => {
  const f = await invoke<string | null>("pick_folder", { start: picked || null });
  if (!f) return;
  picked = f;
  localStorage.setItem("c-folder", picked);
  showFolders();
  start();
});
$("c-folder-clear").addEventListener("click", () => {
  picked = "";
  localStorage.removeItem("c-folder");
  showFolders();
  if (running) stop();
});
sub.addEventListener("change", () => {
  localStorage.setItem("c-sub", sub.checked ? "1" : "0");
  if (picked || hits.length) start();
});
multi.addEventListener("change", () => {
  localStorage.setItem("c-multi", multi.checked ? "1" : "0");
  applyMulti();
  text.focus();
});

function applyMulti() {
  tool.classList.toggle("multi", multi.checked);
  for (const el of [text, repl]) {
    el.rows = multi.checked ? 4 : 1;
    if (!multi.checked) {
      el.value = el.value.replace(/\r?\n/g, " ");
      el.style.height = "";
    }
  }
}

// ------------------------------------------------------------------ replace

const dlg = $<HTMLDialogElement>("dlg-replace");

function confirmReplace(what: string): Promise<boolean> {
  $("rp-what").textContent = what;
  $("rp-find").textContent = text.value;
  $("rp-with").textContent = repl.value || "（空欄: 見つかった文字列を削除）";
  dlg.returnValue = "";
  dlg.showModal();
  (dlg.querySelector("button[value=cancel]") as HTMLButtonElement).focus();
  return new Promise((resolve) => dlg.addEventListener("close", () => resolve(dlg.returnValue === "ok"), { once: true }));
}

async function replace(indices: number[] | null) {
  if (running) {
    setStatus("検索が終わってから置換してください");
    return;
  }
  if (!text.value || (!multi.checked && !text.value.trim())) {
    text.focus();
    setStatus("探す文字列を入力してください");
    return;
  }
  const total = indices ? indices.length : hits.length;
  if (!total) {
    setStatus("一覧にファイルがありません。先に検索するか、参照でフォルダを選んでください");
    return;
  }
  const how = opts.regex ? "正規表現として" : "そのまま（スペースも含めて1つの文字列として）";
  const ok = await confirmReplace(`${indices ? "選択した" : "一覧の"} ${n(total)} 件のファイルで、探す文字列を${how}探して置換します。`);
  if (!ok) return;
  setStatus(`置換しています… ${n(total)} ファイル`);
  try {
    const r = await invoke<{ files_changed: number; replacements: number; unchanged: number; unsupported: string[]; failed: [string, string][] }>("content_replace", {
      generation: gen,
      indices,
      find: text.value,
      with: repl.value,
      case: opts.case,
      regex: opts.regex,
    });
    let msg = `${n(r.files_changed)} ファイルで ${n(r.replacements)} か所を置換しました`;
    if (r.unchanged) msg += ` ・ 該当なし ${n(r.unchanged)} ファイル`;
    if (r.unsupported.length) msg += ` ・ 対象外の形式 ${n(r.unsupported.length)} ファイル`;
    if (r.failed.length) msg += ` ・ 失敗 ${n(r.failed.length)} ファイル`;
    if (r.failed.length || r.unsupported.length) {
      const lines = [
        ...r.failed.slice(0, 15).map(([p, e]) => `失敗: ${p}\n　${e}`),
        ...r.unsupported.slice(0, 10).map((p) => `対象外（PDF）: ${p}`),
      ];
      alert(`${msg}\n\n${lines.join("\n")}${r.failed.length + r.unsupported.length > 25 ? "\n…（詳しくはスキャンログ）" : ""}`);
    }
    setStatus(msg);
  } catch (e) {
    setStatus(`置換できませんでした: ${e}`);
  }
}

$("c-replace-all").addEventListener("click", () => replace(null));
getCurrentWindow().listen("replace-selected", () => {
  if (!$("tab-content").hidden && sel.size) replace(selected());
});

// Splitter between the list and the preview.
$("c-split").addEventListener("mousedown", (ev) => {
  ev.preventDefault();
  const y0 = ev.clientY;
  const h0 = preview.offsetHeight;
  const move = (e: MouseEvent) => {
    preview.style.height = `${Math.max(60, h0 - (e.clientY - y0))}px`;
  };
  const up = () => {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
    localStorage.setItem("c-preview-h", String(preview.offsetHeight));
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
});

export function initContent() {
  onSizeUnit(() => {
    for (const el of list.querySelectorAll<HTMLElement>(".csize")) el.textContent = fmtSize(Number(el.dataset.b));
  });
  files.value = localStorage.getItem("c-files") ?? "";
  text.value = localStorage.getItem("c-text") ?? "";
  repl.value = localStorage.getItem("c-repl") ?? "";
  picked = localStorage.getItem("c-folder") ?? "";
  sub.checked = localStorage.getItem("c-sub") === "1";
  multi.checked = localStorage.getItem("c-multi") === "1";
  applyMulti();
  showFolders();
  Object.assign(opts, JSON.parse(localStorage.getItem("c-opts") || "{}"));
  $("c-case").classList.toggle("on", opts.case);
  $("c-regex").classList.toggle("on", opts.regex);
  const h = Number(localStorage.getItem("c-preview-h"));
  if (h > 0) preview.style.height = `${h}px`;
  updateButtons();
}

export function focusContent() {
  (text.value ? text : files).focus();
}
