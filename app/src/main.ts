import { fmtSize, onSizeUnit, setSizeInMB, sizeInMB } from "./size";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { initContent, onContentProgress, setContentFolders, focusContent, type ContentProgress } from "./content";
import { initRename, focusRename } from "./rename";
import { fileKeys } from "./filekeys";

// ------------------------------------------------------------------ types

type SortKey = "name" | "path" | "size" | "modified" | "created" | "ext";

interface Row {
  name: string;
  folder: string;
  size: number;
  is_dir: boolean;
  modified_ms: number;
  created_ms: number;
  ext: string;
}

type TargetState =
  | { state: "idle" | "queued" | "degraded" | "disabled" }
  | { state: "scanning"; dirs: number; entries: number; skipped: number; current: string }
  | { state: "offline" | "failed"; message: string };

type TargetStatus = TargetState & {
  path: string;
  network: boolean;
  entries: number;
  last_scan_ms: number;
  skipped_last_scan: number;
  watching: boolean;
};

interface Status {
  total: number;
  memory_bytes: number;
  scanning: boolean;
  targets: TargetStatus[];
}

type Schedule = { kind: "daily"; hour: number; minute: number } | { kind: "interval"; hours: number } | { kind: "never" };

interface TypeFilter {
  label: string;
  macro_name: string;
  extensions: string[];
}

interface Settings {
  filters: TypeFilter[];
  hotkeys: { new_window: string; defaults_rev?: number };
  targets: { path: string; enabled: boolean; include_subfolders: boolean; schedule: Schedule; watch: boolean }[];
  exclusions: { exclude_hidden: boolean; exclude_system: boolean; folders: string[]; patterns: string[] };
  performance: {
    local_threads: number;
    network_threads: number;
    per_share_threads: number;
    network_timeout_secs: number;
    probe_timeout_ms: number;
  };
  content: { folders: string[]; max_file_mb: number; threads: number };
  appearance: { theme: Theme };
}

type Theme = "system" | "light" | "dark";

type EngineEvent =
  | { type: "search_done"; session: number; generation: number; count: number; total: number; elapsed_ms: number; incomplete: boolean }
  | { type: "index_changed"; total: number }
  | ({ type: "status" } & Status)
  | ContentProgress;

// ------------------------------------------------------------------ columns

interface Column {
  key: SortKey;
  title: string;
  width: number;
  num?: boolean;
  render: (r: Row) => string;
}

const fmtDate = (ms: number) => {
  if (!ms) return "";
  const d = new Date(ms);
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
};
const fmtBytes = (b: number) => {
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  let v = b;
  while (v >= 1024 && i < u.length - 1) {
    v /= 1024;
    i++;
  }
  return `${i === 0 ? v : v.toFixed(1)} ${u[i]}`;
};
const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);

const savedWidths: Record<string, number> = JSON.parse(localStorage.getItem("colWidths") || "{}");
const columns: Column[] = [
  { key: "name", title: "名前", width: 320, render: (r) => `<span class="ico">${r.is_dir ? "📁" : "📄"}</span>${esc(r.name)}` },
  { key: "path", title: "フォルダ", width: 420, render: (r) => esc(r.folder) },
  { key: "size", title: "サイズ", width: 100, num: true, render: (r) => (r.is_dir ? "" : fmtSize(r.size)) },
  { key: "modified", title: "更新日時", width: 130, render: (r) => fmtDate(r.modified_ms) },
  { key: "created", title: "作成日時", width: 130, render: (r) => fmtDate(r.created_ms) },
  { key: "ext", title: "拡張子", width: 70, render: (r) => esc(r.ext) },
];
for (const c of columns) if (savedWidths[c.key]) c.width = savedWidths[c.key];

// Column order and visibility (header: right-click to show/hide, drag to move).
const DEFAULT_ORDER: SortKey[] = ["name", "ext", "path", "size", "modified", "created"];
const DEFAULT_HIDDEN: SortKey[] = ["created"];
// 0.3.4: new defaults (name, ext, folder, size, modified; newest first). Applied once to existing installs.
if (localStorage.getItem("colDefaults") !== "2") {
  localStorage.setItem("colOrder", JSON.stringify(DEFAULT_ORDER));
  localStorage.setItem("colHidden", JSON.stringify(DEFAULT_HIDDEN));
  localStorage.setItem("sort", "modified");
  localStorage.setItem("desc", "1");
  localStorage.setItem("colDefaults", "2");
}
let colOrder: SortKey[] = JSON.parse(localStorage.getItem("colOrder") || "null") ?? DEFAULT_ORDER;
colOrder = [...colOrder.filter((k) => DEFAULT_ORDER.includes(k)), ...DEFAULT_ORDER.filter((k) => !colOrder.includes(k))];
const colHidden = new Set<SortKey>(JSON.parse(localStorage.getItem("colHidden") || "[]"));
colHidden.delete("name"); // the name column always stays
const shown = () => colOrder.filter((k) => !colHidden.has(k)).map((k) => columns.find((c) => c.key === k)!);
const saveCols = () => {
  localStorage.setItem("colOrder", JSON.stringify(colOrder));
  localStorage.setItem("colHidden", JSON.stringify([...colHidden]));
};

// ------------------------------------------------------------------ state

const ROW_H = 24;
const MAX_PX = 8_000_000; // browsers cap element height; scale beyond this

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const q = $<HTMLInputElement>("q");
const head = $("head");
const viewport = $("viewport");
const spacer = $("spacer");
const rowsEl = $("rows");

let sort: SortKey = (localStorage.getItem("sort") as SortKey) || "modified";
let desc = localStorage.getItem("desc") === "1";
let wantedGen = 0; // newest search we asked for
let gen = 0; // search whose results are shown
let count = 0;
let keepScroll = false;
const cache = new Map<number, Row>();
let stale: Map<number, Row> | null = null; // previous results, shown until the new rows arrive
const sel = new Set<number>();
let anchor = -1;
let cursor = -1;

// ------------------------------------------------------------------ search

const filterSel = $<HTMLSelectElement>("filter");
const options = { case: false, regex: false, path: false, whole_word: false };
const toggles: [string, keyof typeof options][] = [
  ["opt-case", "case"],
  ["opt-ww", "whole_word"],
  ["opt-regex", "regex"],
  ["opt-path", "path"],
];
Object.assign(options, JSON.parse(localStorage.getItem("options") || "{}"));
for (const [id, k] of toggles) {
  const b = $(id);
  b.classList.toggle("on", options[k]);
  b.addEventListener("click", () => {
    options[k] = !options[k];
    b.classList.toggle("on", options[k]);
    localStorage.setItem("options", JSON.stringify(options));
    runSearch();
    q.focus();
  });
}

function fillFilters(filters: TypeFilter[]) {
  const keep = filterSel.value || localStorage.getItem("filter") || "";
  filterSel.innerHTML =
    `<option value="">すべて</option><option value="folder">フォルダのみ</option><option value="file">ファイルのみ</option>` +
    filters.map((f) => `<option value="${esc(f.macro_name)}">${esc(f.label)}</option>`).join("");
  filterSel.value = [...filterSel.options].some((o) => o.value === keep) ? keep : "";
}
filterSel.addEventListener("change", () => {
  localStorage.setItem("filter", filterSel.value);
  runSearch();
  q.focus();
});

let searching = false; // a search we asked for has not answered yet
let refreshPending = false; // the index changed meanwhile

async function runSearch(keep = false) {
  if (keep && searching) {
    // Index refresh while a search is still running: run once more afterwards
    // instead of cancelling it (a busy index would otherwise never answer).
    refreshPending = true;
    return;
  }
  keepScroll = keep;
  searching = true;
  searchingSince = Date.now();
  localStorage.setItem("sort", sort);
  localStorage.setItem("desc", desc ? "1" : "0");
  wantedGen = await invoke<number>("search", { text: q.value, filter: filterSel.value, options, sort, descending: desc });
}

function onSearchDone(e: { generation: number; count: number; total: number; elapsed_ms: number; incomplete: boolean }) {
  // Show any answer newer than what is on screen; a still newer one may follow.
  if (e.generation <= gen) return;
  if (e.generation >= wantedGen) {
    searching = false;
    if (refreshPending) {
      refreshPending = false;
      setTimeout(() => runSearch(true), 0);
    }
  }
  q.classList.toggle("invalid", e.incomplete);
  q.title = e.incomplete ? "書きかけの条件は無視して検索しています" : "";
  gen = e.generation;
  count = e.count;
  // On a refresh keep painting the old rows until the new ones arrive (no blank flash).
  stale = keepScroll ? (cache.size ? new Map(cache) : stale) : null;
  cache.clear();
  if (!keepScroll) {
    sel.clear();
    anchor = cursor = -1;
    viewport.scrollTop = 0;
    $("st-sel").textContent = "";
  }
  $("st-hits").textContent = `${count.toLocaleString("ja-JP")} 件ヒット`;
  $("st-total").textContent = `インデックス ${e.total.toLocaleString("ja-JP")} 件`;
  $("st-time").textContent = `${e.elapsed_ms} ms`;
  layout();
}

// ------------------------------------------------------------------ virtual list

function scale() {
  return Math.min(count * ROW_H, MAX_PX);
}

/** Index of the first row to show for the current scroll position. */
function firstRow(): number {
  const vh = viewport.clientHeight;
  const visible = Math.ceil(vh / ROW_H);
  if (count * ROW_H <= MAX_PX) return Math.floor(viewport.scrollTop / ROW_H);
  const maxScroll = Math.max(1, MAX_PX - vh);
  return Math.round((viewport.scrollTop / maxScroll) * Math.max(0, count - visible));
}

function layout() {
  spacer.style.height = `${scale()}px`;
  render();
}

let fetching = false;
let refetch = false;

async function ensureRows(start: number, n: number) {
  let missing = -1;
  for (let i = start; i < Math.min(count, start + n); i++) {
    if (!cache.has(i)) {
      missing = i;
      break;
    }
  }
  if (missing < 0) return;
  if (fetching) {
    refetch = true;
    return;
  }
  fetching = true;
  const g = gen;
  const from = Math.max(0, start - 50);
  let got: { generation: number; count: number; rows: Row[] } | null = null;
  try {
    got = await invoke<{ generation: number; count: number; rows: Row[] } | null>("rows", { start: from, count: n + 100 });
  } catch {
    got = null;
  } finally {
    fetching = false; // never leave the list stuck waiting
  }
  if (got && got.generation > gen) {
    // A newer search finished than the one on screen (its event may still be
    // on the way, or lost): show it right away.
    gen = got.generation;
    if (got.count !== count) {
      count = got.count;
      spacer.style.height = `${scale()}px`;
      $("st-hits").textContent = `${count.toLocaleString("ja-JP")} 件ヒット`;
    }
    stale = null;
    cache.clear();
  }
  if (got && got.generation === gen) {
    if (cache.size > 20000) cache.clear();
    got.rows.forEach((r, k) => cache.set(from + k, r));
    stale = null;
    render();
  } else if (g === gen) {
    refetch = true; // nothing usable yet: try again shortly
    await new Promise((r) => setTimeout(r, 150));
  }
  if (refetch) {
    refetch = false;
    render();
  }
}

onSizeUnit(() => render());

function render() {
  const vh = viewport.clientHeight;
  const n = Math.ceil(vh / ROW_H) + 1;
  const first = firstRow();
  const offset = count * ROW_H <= MAX_PX ? viewport.scrollTop - (viewport.scrollTop % ROW_H) : viewport.scrollTop;
  rowsEl.style.transform = `translateY(${offset}px)`;
  const cols = shown();
  const totalW = cols.reduce((a, c) => a + c.width, 0);
  rowsEl.style.width = `${totalW}px`;
  let html = "";
  for (let i = first; i < Math.min(count, first + n); i++) {
    const r = cache.get(i) ?? stale?.get(i);
    html += `<div class="row${sel.has(i) ? " sel" : ""}" data-i="${i}">`;
    for (const c of cols) {
      html += `<div class="cell${c.num ? " num" : ""}" style="width:${c.width}px">${r ? c.render(r) : ""}</div>`;
    }
    html += "</div>";
  }
  rowsEl.innerHTML = html;
  placeRename();
  ensureRows(first, n);
}

// Safety net: rows on screen without data, or a search that never answered.
let searchingSince = 0;
setInterval(() => {
  if (searching && searchingSince && Date.now() - searchingSince > 5000) {
    searching = false;
    runSearch(true);
  }
  if (!fetching && !$("tab-name").hidden) {
    const first = firstRow();
    const n = Math.ceil(viewport.clientHeight / ROW_H) + 1;
    for (let i = first; i < Math.min(count, first + n); i++) {
      if (!cache.has(i)) {
        render();
        break;
      }
    }
  }
}, 1000);

viewport.addEventListener("scroll", () => {
  head.scrollLeft = viewport.scrollLeft;
  render();
});
new ResizeObserver(() => render()).observe(viewport);

// ------------------------------------------------------------------ header: sort and resize

function renderHead() {
  head.innerHTML = shown()
    .map(
      (c) =>
        `<div class="hcell${c.key === sort ? " sorted" : ""}${c.key === sort && desc ? " desc" : ""}${c.num ? " num" : ""}" data-k="${c.key}" style="width:${c.width}px">${c.title}<span class="grip" data-k="${c.key}"></span></div>`,
    )
    .join("");
}

let suppressClick = false;
head.addEventListener("click", (ev) => {
  const t = ev.target as HTMLElement;
  if (t.classList.contains("grip")) return;
  if (suppressClick) {
    suppressClick = false;
    return;
  }
  const k = (t.closest(".hcell") as HTMLElement | null)?.dataset.k as SortKey | undefined;
  if (!k) return;
  if (k === sort) desc = !desc;
  else {
    sort = k;
    desc = k === "size" || k === "modified" || k === "created"; // newest / largest first
  }
  renderHead();
  runSearch();
});

// Drag a header cell to move its column.
head.addEventListener("mousedown", (ev) => {
  const t = ev.target as HTMLElement;
  if (t.classList.contains("grip") || ev.button !== 0) return;
  const cell = t.closest(".hcell") as HTMLElement | null;
  if (!cell) return;
  const k = cell.dataset.k as SortKey;
  const x0 = ev.clientX;
  let ghost: HTMLElement | null = null;
  let marker: HTMLElement | null = null;
  let dropAt = -1;
  const slots = () => [...head.querySelectorAll<HTMLElement>(".hcell")].map((c) => c.getBoundingClientRect());
  const move = (e: MouseEvent) => {
    if (!ghost) {
      if (Math.abs(e.clientX - x0) < 6) return;
      ghost = cell.cloneNode(true) as HTMLElement;
      ghost.classList.add("hghost");
      document.body.appendChild(ghost);
      marker = document.createElement("div");
      marker.className = "hmarker";
      document.body.appendChild(marker);
      cell.classList.add("hdragging");
    }
    const r = cell.getBoundingClientRect();
    ghost.style.left = `${e.clientX - (x0 - r.left)}px`;
    ghost.style.top = `${r.top}px`;
    ghost.style.width = `${r.width}px`;
    // Insert before the cell whose middle is right of the pointer.
    const rects = slots();
    dropAt = rects.findIndex((b) => e.clientX < b.left + b.width / 2);
    if (dropAt < 0) dropAt = rects.length;
    const edge = dropAt < rects.length ? rects[dropAt].left : rects[rects.length - 1].right;
    marker!.style.left = `${edge - 1}px`;
    marker!.style.top = `${r.top}px`;
    marker!.style.height = `${r.height}px`;
  };
  const up = () => {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
    if (!ghost) return;
    ghost.remove();
    marker?.remove();
    suppressClick = true;
    const vis = shown().map((c) => c.key);
    const from = vis.indexOf(k);
    if (dropAt >= 0 && dropAt !== from && dropAt !== from + 1) {
      const before = vis[dropAt]; // undefined = to the end
      colOrder = colOrder.filter((x) => x !== k);
      const at = before ? colOrder.indexOf(before) : colOrder.length;
      colOrder.splice(at, 0, k);
      saveCols();
    }
    renderHead();
    render();
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
});

// Right-click on the header: choose the columns to show.
const colMenu = document.createElement("div");
colMenu.id = "colmenu";
colMenu.hidden = true;
document.body.appendChild(colMenu);
function showColMenu(x: number, y: number) {
  colMenu.innerHTML =
    columns
      .map((c) => `<div class="mi${c.key === "name" ? " disabled" : ""}" data-k="${c.key}"><span class="ck">${colHidden.has(c.key) ? "" : "✓"}</span>${c.title}</div>`)
      .join("") + `<div class="msep"></div><div class="mi" data-reset="1"><span class="ck"></span>既定の列と順番に戻す</div>`;
  colMenu.hidden = false;
  const w = colMenu.offsetWidth;
  const h = colMenu.offsetHeight;
  colMenu.style.left = `${Math.min(x, window.innerWidth - w - 4)}px`;
  colMenu.style.top = `${Math.min(y, window.innerHeight - h - 4)}px`;
}
head.addEventListener("contextmenu", (ev) => {
  ev.preventDefault();
  ev.stopPropagation();
  showColMenu(ev.clientX, ev.clientY);
});
colMenu.addEventListener("mousedown", (ev) => ev.stopPropagation());
colMenu.addEventListener("click", (ev) => {
  const it = (ev.target as HTMLElement).closest(".mi") as HTMLElement | null;
  if (!it || it.classList.contains("disabled")) return;
  if (it.dataset.reset) {
    colOrder = [...DEFAULT_ORDER];
    colHidden.clear();
    for (const k of DEFAULT_HIDDEN) colHidden.add(k);
    colMenu.hidden = true;
  } else {
    const k = it.dataset.k as SortKey;
    if (colHidden.has(k)) colHidden.delete(k);
    else colHidden.add(k);
    showColMenu(parseFloat(colMenu.style.left), parseFloat(colMenu.style.top)); // keep open to tick several
  }
  saveCols();
  renderHead();
  render();
});
window.addEventListener("mousedown", () => (colMenu.hidden = true));
window.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape") colMenu.hidden = true;
});
window.addEventListener("blur", () => (colMenu.hidden = true));

head.addEventListener("mousedown", (ev) => {
  const t = ev.target as HTMLElement;
  if (!t.classList.contains("grip")) return;
  ev.preventDefault();
  const col = columns.find((c) => c.key === t.dataset.k)!;
  const x0 = ev.clientX;
  const w0 = col.width;
  const move = (e: MouseEvent) => {
    col.width = Math.max(40, w0 + e.clientX - x0);
    renderHead();
    render();
  };
  const up = () => {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
    localStorage.setItem("colWidths", JSON.stringify(Object.fromEntries(columns.map((c) => [c.key, c.width]))));
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
});

// ------------------------------------------------------------------ selection and opening

let selTimer = 0;
function paintSelection() {
  for (const el of rowsEl.children as HTMLCollectionOf<HTMLElement>) {
    el.classList.toggle("sel", sel.has(Number(el.dataset.i)));
  }
}

function selectionChanged() {
  // Only restyle the rows: rebuilding them would swallow the second click of a double-click.
  paintSelection();
  clearTimeout(selTimer);
  selTimer = window.setTimeout(async () => {
    if (sel.size === 0) {
      $("st-sel").textContent = "";
      return;
    }
    const idx = [...sel].slice(0, 200_000);
    const bytes = await invoke<number | null>("selection_size", { generation: gen, indices: idx });
    if (bytes != null) $("st-sel").textContent = `選択 ${sel.size.toLocaleString("ja-JP")} 件 / ${fmtBytes(bytes)}`;
  }, 120);
}

function selectTo(i: number, ev: { shiftKey: boolean; ctrlKey: boolean }) {
  i = Math.max(0, Math.min(count - 1, i));
  if (i < 0) return;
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
  scrollIntoView(i);
  selectionChanged();
}

function scrollIntoView(i: number) {
  if (count * ROW_H > MAX_PX) {
    const vh = viewport.clientHeight;
    const visible = Math.ceil(vh / ROW_H);
    const f = firstRow();
    if (i < f || i >= f + visible - 1) {
      const target = Math.max(0, i - Math.floor(visible / 2));
      viewport.scrollTop = (target / Math.max(1, count - visible)) * (MAX_PX - vh);
    }
    return;
  }
  const top = i * ROW_H;
  if (top < viewport.scrollTop) viewport.scrollTop = top;
  else if (top + ROW_H > viewport.scrollTop + viewport.clientHeight) viewport.scrollTop = top + ROW_H - viewport.clientHeight;
}

function openSelected() {
  if (sel.size) invoke("open_items", { generation: gen, indices: [...sel].sort((a, b) => a - b) });
}

rowsEl.addEventListener("mousedown", (ev) => {
  const r = (ev.target as HTMLElement).closest(".row") as HTMLElement | null;
  if (!r || ev.button !== 0) return;
  ev.preventDefault(); // no browser text selection or element drag
  viewport.focus();
  const i = Number(r.dataset.i);
  if (ev.detail >= 2 && sel.has(i)) {
    openSelected();
    return;
  }
  // Pressing on an already selected row may start a drag of the whole
  // selection; a plain click (no movement) still selects just that row.
  const wasSelected = sel.has(i) && !ev.shiftKey && !ev.ctrlKey;
  if (!wasSelected) selectTo(i, ev);
  const x0 = ev.clientX;
  const y0 = ev.clientY;
  const move = (e: MouseEvent) => {
    if (Math.abs(e.clientX - x0) + Math.abs(e.clientY - y0) < 6) return;
    done();
    const indices = [...sel].sort((a, b) => a - b).slice(0, 10000);
    invoke("start_drag", { generation: gen, indices });
  };
  const up = () => {
    done();
    if (wasSelected) selectTo(i, { shiftKey: false, ctrlKey: false });
  };
  const done = () => {
    window.removeEventListener("mousemove", move);
    window.removeEventListener("mouseup", up);
  };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
});

/** Selected rows in order; "everything" is sent as a single marker. */
function selectedIndices(): number[] {
  if (count > 0 && sel.size === count) return [Number.MAX_SAFE_INTEGER];
  return [...sel].sort((a, b) => a - b);
}

function showContextMenu() {
  if (!sel.size) return;
  // Every selected item: the Explorer part of the menu uses the first 256,
  // our copy commands use them all.
  invoke("context_menu", { generation: gen, indices: selectedIndices() });
}

// ------------------------------------------------------------------ rename (F2)

let renaming: { i: number; gen: number; old: string; input: HTMLInputElement; done: boolean } | null = null;

function nameCell(i: number): HTMLElement | null {
  const row = rowsEl.querySelector<HTMLElement>(`.row[data-i="${i}"]`);
  const k = shown().findIndex((c) => c.key === "name");
  return row && k >= 0 ? ((row.children[k] as HTMLElement) ?? null) : null;
}

/** Keep the name editor over its row (the list is redrawn on every scroll). */
function placeRename() {
  if (!renaming) return;
  const inp = renaming.input;
  const cell = nameCell(renaming.i);
  const v = viewport.getBoundingClientRect();
  if (!cell) {
    inp.style.visibility = "hidden";
    return;
  }
  const r = cell.getBoundingClientRect();
  const ico = cell.querySelector(".ico")?.getBoundingClientRect();
  const left = Math.max(v.left, ico ? ico.right + 2 : r.left + 4);
  inp.style.visibility = r.bottom <= v.top || r.top >= v.bottom ? "hidden" : "visible";
  inp.style.left = `${left}px`;
  inp.style.top = `${r.top}px`;
  inp.style.height = `${r.height}px`;
  inp.style.width = `${Math.max(160, Math.min(r.right, v.right) - left)}px`;
}

function startRename() {
  if (renaming || cursor < 0 || $("tab-name").hidden) return;
  const row = cache.get(cursor);
  if (!row) return;
  const input = document.createElement("input");
  input.className = "rename";
  input.value = row.name;
  input.spellcheck = false;
  document.body.appendChild(input);
  renaming = { i: cursor, gen, old: row.name, input, done: false };
  placeRename();
  input.focus();
  // Like Explorer: select the name without its extension.
  const dot = row.is_dir ? -1 : row.name.lastIndexOf(".");
  input.setSelectionRange(0, dot > 0 ? dot : row.name.length);
  input.addEventListener("keydown", (ev) => {
    ev.stopPropagation();
    if (ev.key === "Enter") {
      ev.preventDefault();
      finishRename(true);
    } else if (ev.key === "Escape") {
      ev.preventDefault();
      finishRename(false);
    }
  });
  input.addEventListener("blur", () => finishRename(true));
}

async function finishRename(commit: boolean) {
  const st = renaming;
  if (!st || st.done) return;
  st.done = true;
  renaming = null;
  const name = st.input.value;
  const hadFocus = document.activeElement === st.input;
  st.input.remove();
  if (hadFocus) viewport.focus();
  if (!commit || name === st.old || !name.trim()) return;
  try {
    await invoke<string>("rename_item", { generation: st.gen, index: st.i, newName: name });
    // Show the new name now; the index refresh that follows re-sorts the list.
    const r = cache.get(st.i);
    if (r && gen === st.gen && r.name === st.old) {
      r.name = name.trim().replace(/[ .]+$/, "");
      render();
    }
  } catch (e) {
    alert(String(e));
  }
}

getCurrentWindow().listen("rename", () => startRename());

rowsEl.addEventListener("contextmenu", (ev) => {
  ev.preventDefault();
  const r = (ev.target as HTMLElement).closest(".row") as HTMLElement | null;
  if (!r) return;
  const i = Number(r.dataset.i);
  if (!sel.has(i)) selectTo(i, { shiftKey: false, ctrlKey: false });
  viewport.focus();
  showContextMenu();
});
// No browser menu anywhere except text fields.
document.addEventListener("contextmenu", (ev) => {
  const t = ev.target as HTMLElement;
  if (!(t instanceof HTMLInputElement || t instanceof HTMLTextAreaElement)) ev.preventDefault();
});

function listKey(ev: KeyboardEvent) {
  if (sel.size && fileKeys(ev, gen, selectedIndices(), null, () => runSearch(true))) return;
  if (ev.key === "F5") {
    ev.preventDefault();
    runSearch(true);
    return;
  }
  const page = Math.max(1, Math.floor(viewport.clientHeight / ROW_H) - 1);
  const moves: Record<string, number> = { ArrowDown: 1, ArrowUp: -1, PageDown: page, PageUp: -page };
  if (ev.key in moves) {
    ev.preventDefault();
    selectTo((cursor < 0 ? -1 : cursor) + moves[ev.key], ev);
  } else if (ev.key === "Home") {
    ev.preventDefault();
    selectTo(0, ev);
  } else if (ev.key === "End") {
    ev.preventDefault();
    selectTo(count - 1, ev);
  } else if (ev.key === "Enter" && !ev.altKey) {
    ev.preventDefault();
    if (ev.ctrlKey && cursor >= 0) invoke("reveal_item", { generation: gen, index: cursor });
    else openSelected();
  } else if (ev.key === "F2") {
    ev.preventDefault();
    startRename();
  } else if (ev.key === "ContextMenu" || (ev.key === "F10" && ev.shiftKey)) {
    ev.preventDefault();
    showContextMenu();
  } else if (ev.code === "KeyA" && ev.ctrlKey) {
    ev.preventDefault();
    sel.clear();
    for (let i = 0; i < count; i++) sel.add(i);
    selectionChanged();
  } else if (ev.key.length === 1 && !ev.ctrlKey && !ev.altKey) {
    q.focus(); // typing in the list goes to the search box
  }
}
viewport.addEventListener("keydown", listKey);
// After a menu or a dialog the focus can be on the page itself: the list keys still work.
document.addEventListener("keydown", (ev) => {
  if (ev.target === document.body && !$("tab-name").hidden && !ev.defaultPrevented) listKey(ev);
});

q.addEventListener("input", () => runSearch());
q.addEventListener("keydown", (ev) => {
  if (ev.key === "ArrowDown" || ev.key === "Enter") {
    ev.preventDefault();
    viewport.focus();
    if (count) selectTo(0, { shiftKey: false, ctrlKey: false });
  } else if (ev.key === "Escape") {
    q.value = "";
    runSearch();
  }
});

// ------------------------------------------------------------------ status bar

function stateText(t: TargetStatus): string {
  switch (t.state) {
    case "idle":
      return (t.skipped_last_scan ? `完了（スキップ ${t.skipped_last_scan} 件）` : "完了") + (t.watching ? "・リアルタイム" : "");
    case "queued":
      return "待機中";
    case "scanning":
      return `走査中 ${t.entries.toLocaleString("ja-JP")} 件`;
    case "degraded":
      return "一部更新失敗（前回のインデックスを使用）";
    case "disabled":
      return "無効";
    case "offline":
      return `オフライン: ${t.message}`;
    case "failed":
      return `失敗: ${t.message}`;
  }
}

let lastStatus: Status | null = null;
function onStatus(s: Status) {
  lastStatus = s;
  $("st-total").textContent = `インデックス ${s.total.toLocaleString("ja-JP")} 件`;
  const scanning = s.targets.filter((t) => t.state === "scanning" || t.state === "queued");
  const problems = s.targets.filter((t) => t.state === "offline" || t.state === "failed" || t.state === "degraded");
  let text = "";
  if (scanning.length) {
    const n = scanning.reduce((a, t) => a + (t.state === "scanning" ? t.entries : 0), 0);
    text = `更新中 ${scanning.length} 対象 / ${n.toLocaleString("ja-JP")} 件走査`;
  } else if (problems.length) {
    text = `要確認 ${problems.length} 対象`;
  }
  $("st-scan").textContent = text;
  $("st-scan").title = s.targets.map((t) => `${t.path}: ${stateText(t)}`).join("\n");
  $("btn-cancel").hidden = !s.scanning;
  if (dlg.open) renderTargets();
}

$("btn-cancel").addEventListener("click", () => invoke("cancel_scan", { path: null }));
$("btn-rescan").addEventListener("click", () => invoke("rescan", { path: null }));

// ------------------------------------------------------------------ targets and exclusions dialog

const dlg = $<HTMLDialogElement>("dlg-targets");
let draft: Settings | null = null;
let autostartWas = false;

const scheduleOptions: [string, Schedule][] = [
  ["毎日 3:00", { kind: "daily", hour: 3, minute: 0 }],
  ["1時間ごと", { kind: "interval", hours: 1 }],
  ["6時間ごと", { kind: "interval", hours: 6 }],
  ["更新しない（手動のみ）", { kind: "never" }],
];
const schedKey = (s: Schedule) => JSON.stringify(s);

function renderTargets() {
  if (!draft) return;
  const byPath = new Map((lastStatus?.targets ?? []).map((t) => [t.path.toLowerCase(), t]));
  $("targets-body").innerHTML = draft.targets
    .map((t, i) => {
      const st = byPath.get(t.path.toLowerCase());
      const opts = scheduleOptions
        .map(([label, s]) => `<option value='${esc(schedKey(s))}'${schedKey(s) === schedKey(t.schedule) ? " selected" : ""}>${label}</option>`)
        .join("");
      const custom = scheduleOptions.some(([, s]) => schedKey(s) === schedKey(t.schedule))
        ? ""
        : `<option value='${esc(schedKey(t.schedule))}' selected>${esc(schedKey(t.schedule))}</option>`;
      return `<tr>
        <td><input type="checkbox" data-en="${i}" ${t.enabled ? "checked" : ""}></td>
        <td class="path">${esc(t.path)}</td>
        <td><input type="checkbox" data-watch="${i}" ${t.watch ? "checked" : ""} title="変更をすぐ反映する"></td>
        <td><select data-sch="${i}">${opts}${custom}</select></td>
        <td>${st ? st.entries.toLocaleString("ja-JP") : ""}</td>
        <td>${st ? esc(stateText(st)) : "未保存"}</td>
        <td><button type="button" data-scan="${esc(t.path)}">今すぐ更新</button> <button type="button" data-del="${i}">削除</button></td>
      </tr>`;
    })
    .join("");
}

$("targets-body").addEventListener("change", (ev) => {
  const t = ev.target as HTMLInputElement;
  if (!draft) return;
  if (t.dataset.en) draft.targets[+t.dataset.en].enabled = t.checked;
  if (t.dataset.sch) draft.targets[+t.dataset.sch].schedule = JSON.parse(t.value);
  if (t.dataset.watch) draft.targets[+t.dataset.watch].watch = t.checked;
});
$("targets-body").addEventListener("click", (ev) => {
  const t = ev.target as HTMLElement;
  if (!draft) return;
  if (t.dataset.del) {
    draft.targets.splice(+t.dataset.del, 1);
    renderTargets();
  }
  if (t.dataset.scan) invoke("rescan", { path: t.dataset.scan });
});

const lines = (s: string) =>
  s
    .split(/\r?\n/)
    .map((l) => l.trim().replace(/^"|"$/g, "").trim())
    .filter(Boolean);

$("btn-targets").addEventListener("click", () => openSettings());

async function openSettings(section?: string) {
  draft = await invoke<Settings>("get_settings");
  lastStatus = await invoke<Status>("status");
  $<HTMLTextAreaElement>("targets-add").value = "";
  $("bk-msg").textContent = "";
  $<HTMLInputElement>("ex-hidden").checked = draft.exclusions.exclude_hidden;
  $<HTMLInputElement>("ex-system").checked = draft.exclusions.exclude_system;
  $<HTMLTextAreaElement>("ex-folders").value = draft.exclusions.folders.join("\n");
  $<HTMLTextAreaElement>("ex-patterns").value = draft.exclusions.patterns.join("\n");
  $<HTMLInputElement>("hk-new").value = draft.hotkeys.new_window;
  $<HTMLInputElement>("pf-local").value = String(draft.performance.local_threads);
  $<HTMLInputElement>("pf-share").value = String(draft.performance.per_share_threads);
  $<HTMLInputElement>("pf-timeout").value = String(draft.performance.network_timeout_secs);
  $<HTMLTextAreaElement>("ct-folders").value = draft.content.folders.join("\n");
  $<HTMLInputElement>("ct-threads").value = String(draft.content.threads);
  $<HTMLInputElement>("ct-max").value = String(draft.content.max_file_mb);
  $<HTMLSelectElement>("ap-theme").value = draft.appearance.theme;
  autostartWas = await invoke<boolean>("get_autostart").catch(() => false);
  $<HTMLInputElement>("as-auto").checked = autostartWas;
  $<HTMLInputElement>("ap-mb").checked = sizeInMB();
  renderTargets();
  showCacheInfo();
  dlg.showModal();
  if (section) {
    $(section).scrollIntoView({ block: "start" });
    if (section === "h-content") $("ct-folders").focus();
  }
}

// Moves the pasted paths into the target list above (saved with 保存).
function addTargets() {
  if (!draft) return;
  const box = $<HTMLTextAreaElement>("targets-add");
  for (const p of lines(box.value)) {
    const path = p.replace(/[\\/]+$/, "") + (/^[A-Za-z]:$/.test(p.replace(/[\\/]+$/, "")) ? "\\" : "");
    if (draft.targets.some((t) => t.path.toLowerCase() === path.toLowerCase())) continue;
    const unc = path.startsWith("\\\\") || path.startsWith("//");
    draft.targets.push({
      path,
      enabled: true,
      include_subfolders: true,
      watch: true,
      schedule: unc ? { kind: "daily", hour: 3, minute: 0 } : { kind: "interval", hours: 1 },
    });
  }
  box.value = "";
  renderTargets();
}
$("targets-add-btn").addEventListener("click", () => {
  addTargets();
  $("targets-body").lastElementChild?.scrollIntoView({ block: "nearest" });
});

async function showCacheInfo() {
  const el = $("ct-cache-info");
  el.textContent = "…";
  try {
    const [files, bytes] = await invoke<[number, number]>("content_cache_info");
    el.textContent = `${files.toLocaleString("ja-JP")} ファイル・${(bytes / 1048576).toLocaleString("ja-JP", { maximumFractionDigits: 1 })} MB`;
  } catch {
    el.textContent = "不明";
  }
}
$("ct-cache-clear").addEventListener("click", async () => {
  await invoke("content_cache_clear").catch(() => {});
  showCacheInfo();
});

$("btn-save").addEventListener("click", async () => {
  if (!draft) return;
  addTargets();
  draft.exclusions.exclude_hidden = $<HTMLInputElement>("ex-hidden").checked;
  draft.exclusions.exclude_system = $<HTMLInputElement>("ex-system").checked;
  draft.exclusions.folders = [...new Set(lines($<HTMLTextAreaElement>("ex-folders").value))];
  draft.exclusions.patterns = [...new Set(lines($<HTMLTextAreaElement>("ex-patterns").value))];
  const num = (id: string, lo: number, hi: number, d: number) => {
    const v = Number($<HTMLInputElement>(id).value);
    return Number.isFinite(v) ? Math.min(hi, Math.max(lo, Math.round(v))) : d;
  };
  draft.performance.local_threads = num("pf-local", 1, 64, 8);
  draft.performance.per_share_threads = num("pf-share", 1, 32, 4);
  draft.performance.network_threads = Math.max(draft.performance.network_threads, draft.performance.per_share_threads);
  draft.performance.network_timeout_secs = num("pf-timeout", 1, 300, 15);
  draft.hotkeys.new_window = $<HTMLInputElement>("hk-new").value;
  draft.content.folders = [...new Set(lines($<HTMLTextAreaElement>("ct-folders").value))];
  draft.content.threads = num("ct-threads", 1, 64, 8);
  draft.content.max_file_mb = num("ct-max", 1, 4096, 100);
  draft.appearance.theme = $<HTMLSelectElement>("ap-theme").value as Theme;
  try {
    const auto = $<HTMLInputElement>("as-auto").checked;
    if (auto !== autostartWas) {
      await invoke("set_autostart", { on: auto });
      autostartWas = auto;
    }
    await invoke("set_settings", { settings: draft });
    fillFilters(draft.filters);
    setContentFolders(draft.content.folders);
    applyTheme(draft.appearance.theme, true);
    if ($<HTMLInputElement>("ap-mb").checked !== sizeInMB()) setSizeInMB($<HTMLInputElement>("ap-mb").checked);
    dlg.close();
  } catch (e) {
    alert(`${e}`);
  }
});
$("btn-log").addEventListener("click", () => invoke("open_log"));

invoke<[string, string, number]>("app_version")
  .then(([v, commit, secs]) => {
    const d = secs ? new Date(secs * 1000) : null;
    const p = (n: number) => String(n).padStart(2, "0");
    const when = d ? `${d.getFullYear()}/${p(d.getMonth() + 1)}/${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}` : "";
    $("ver").textContent = `バージョン ${v}${commit ? `（${commit}` : ""}${when ? `、${when} ビルド` : ""}${commit ? "）" : ""}`;
  })
  .catch(() => {});

$("btn-backup").addEventListener("click", async () => {
  const msg = $("bk-msg");
  msg.textContent = "保存しています…";
  try {
    const where = await invoke<string | null>("backup_settings");
    msg.textContent = where ? `保存しました: ${where}` : "";
  } catch (e) {
    msg.textContent = `保存できませんでした: ${e}`;
  }
});

$("btn-restore").addEventListener("click", async () => {
  const msg = $("bk-msg");
  if (!confirm("いまの設定とインデックスは、選んだバックアップの内容に置き換わります。\n必要なら先に「バックアップ…」で保存してください。\n\n続けますか？")) return;
  try {
    const done = await invoke<boolean>("restore_settings");
    if (!done) return;
    const s = await invoke<Settings>("get_settings");
    fillFilters(s.filters);
    setContentFolders(s.content.folders);
    applyTheme(s.appearance.theme, true);
    dlg.close();
    await openSettings();
    $("bk-msg").textContent = "復元しました。インデックスのない対象は今から更新します。";
  } catch (e) {
    msg.textContent = `復元できませんでした: ${e}`;
  }
});

// Hotkey capture: press the combination while the field has focus.
const hk = $<HTMLInputElement>("hk-new");
hk.addEventListener("keydown", (ev) => {
  ev.preventDefault();
  if (ev.key === "Backspace" || ev.key === "Delete") {
    hk.value = "";
    return;
  }
  if (["Control", "Alt", "Shift", "Meta"].includes(ev.key)) return;
  let key = ev.code;
  if (key.startsWith("Key")) key = key.slice(3);
  else if (key.startsWith("Digit")) key = key.slice(5);
  const mods = [ev.ctrlKey && "Ctrl", ev.altKey && "Alt", ev.shiftKey && "Shift", ev.metaKey && "Super"].filter(Boolean);
  if (!mods.length && !/^F\d+$/.test(key)) return; // a bare letter would steal normal typing
  hk.value = [...mods, key].join("+");
});

// ------------------------------------------------------------------ theme

function applyTheme(t: Theme, broadcast = false) {
  if (t === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = t;
  // Title bar and native scrollbars follow too.
  getCurrentWindow()
    .setTheme(t === "system" ? null : t)
    .catch(() => {});
  if (broadcast) localStorage.setItem("theme", t); // other windows pick it up via "storage"
}
window.addEventListener("storage", (ev) => {
  if (ev.key === "theme" && ev.newValue) applyTheme(ev.newValue as Theme);
});

// ------------------------------------------------------------------ tabs

type Tab = "name" | "content" | "rename";
const TABS: Tab[] = ["name", "content", "rename"];
function showTab(t: Tab) {
  for (const x of TABS) {
    $(`tab-${x}`).hidden = t !== x;
    $(`tab-btn-${x}`).classList.toggle("on", t === x);
  }
  localStorage.setItem("tab", t);
  if (t === "name") {
    render();
    q.focus();
  } else if (t === "content") focusContent();
  else focusRename();
}
for (const t of TABS) $(`tab-btn-${t}`).addEventListener("click", () => showTab(t));
document.addEventListener("keydown", (ev) => {
  if (dlg.open) return;
  if (ev.ctrlKey && ev.key === "1") {
    ev.preventDefault();
    showTab("name");
  } else if (ev.ctrlKey && ev.key === "2") {
    ev.preventDefault();
    showTab("content");
  } else if (ev.ctrlKey && ev.key === "3") {
    ev.preventDefault();
    showTab("rename");
  } else if (ev.ctrlKey && ev.key === "Tab") {
    ev.preventDefault();
    const cur = TABS.findIndex((x) => !$(`tab-${x}`).hidden);
    showTab(TABS[(cur + (ev.shiftKey ? TABS.length - 1 : 1)) % TABS.length]);
  }
});

// ------------------------------------------------------------------ start

// This window's search session ("main" is 0, "w3" is 3), as the backend numbers it.
const myLabel = getCurrentWindow().label;
const mySession = myLabel === "main" ? 0 : Number(myLabel.replace(/^w/, "")) || 0;

// A notice is sent to one window: listen on this window only.
getCurrentWindow().listen<string>("notice", (ev) => alert(ev.payload));

listen<EngineEvent>("engine", (ev) => {
  const e = ev.payload;
  // Every window hears every event: a result of another window's search
  // (generations are shared) must never replace this window's list.
  if ((e.type === "search_done" || e.type === "content_progress") && e.session !== mySession) return;
  if (e.type === "search_done") onSearchDone(e);
  else if (e.type === "index_changed") runSearch(true);
  else if (e.type === "status") onStatus(e);
  else if (e.type === "content_progress") onContentProgress(e);
});

applyTheme((localStorage.getItem("theme") as Theme) || "system");
renderHead();
initContent();
invoke<Status>("status").then(onStatus);
invoke<Settings>("get_settings").then((s) => {
  fillFilters(s.filters);
  setContentFolders(s.content.folders);
  applyTheme(s.appearance.theme);
  runSearch();
});
initRename();
showTab(TABS.includes(localStorage.getItem("tab") as Tab) ? (localStorage.getItem("tab") as Tab) : "name");
