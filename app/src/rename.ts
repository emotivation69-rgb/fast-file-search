// File name conversion tab: the current names of one folder on the left, the
// new names on the right (plain text, one per line, same rows), edited by hand
// or with the tools below, then applied with ← RENAME.

import { invoke } from "@tauri-apps/api/core";

interface Item {
  name: string;
  created_ms: number;
  modified_ms: number;
  key: string | null;
}

interface RenameReport {
  done: [string, string][];
  failed: [string, string][];
}

const $ = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;
const val = (id: string) => $<HTMLInputElement>(id).value;
const n = (v: number) => v.toLocaleString("ja-JP");

const left = $<HTMLTextAreaElement>("r-left");
const right = $<HTMLTextAreaElement>("r-right");
const filter = $<HTMLInputElement>("r-filter");
const sortSel = $<HTMLSelectElement>("r-sort");

let dir = "";
/** Everything listed in the folder. */
let listed: Item[] = [];
/** The items still on the left (lines deleted there are left out). */
let items: Item[] = [];
/** Bumped on each reload of the left list; RENAME needs a copy of this very list. */
let listVersion = 0;
let copiedVersion = -1;
let descending = false;
let lastRename: [string, string][] = [];
/** Modification-time mode: the names the right side held before. */
let savedNames: string | null = null;

function status(s: string) {
  $("r-status").textContent = s;
}

const kind = () => (document.querySelector('input[name="r-kind"]:checked') as HTMLInputElement).value;
const radio = (name: string) => (document.querySelector(`input[name="${name}"]:checked`) as HTMLInputElement).value;

// ------------------------------------------------------------------ list

async function load(keepRightIfSame = false) {
  if (!dir) return;
  const before = items.map((i) => i.name).join("\n");
  try {
    listed = await invoke<Item[]>("rename_list", {
      dir,
      folders: kind() === "folder",
      excludeHidden: $<HTMLInputElement>("r-hidden").checked,
      filter: filter.value,
      sort: sortSel.value,
      descending,
    });
  } catch (e) {
    listed = [];
    status(String(e));
  }
  items = listed.slice();
  listVersion++;
  const same = items.map((i) => i.name).join("\n") === before;
  if (keepRightIfSame && same) copiedVersion = listVersion;
  showLeft();
  const sortName = sortSel.selectedOptions[0].textContent;
  const missing = sortSel.value === "shot" || sortSel.value === "track" ? items.filter((i) => !i.key).length : 0;
  status(
    `${n(items.length)} 件（${sortName}${descending ? "・逆順" : ""}）` +
      (missing ? ` ・ ${sortSel.value === "shot" ? "撮影日時" : "トラック番号"}のない ${n(missing)} 件は最後` : "") +
      (copiedVersion !== listVersion && right.value ? " ・ 左の一覧が変わりました。→ 複写 してから RENAME してください" : ""),
  );
}

/** The left side was edited: keep the items whose lines remain (deleting a line leaves the item out). */
function readLeft() {
  const byName = new Map(listed.map((i) => [i.name, i]));
  const kept: Item[] = [];
  const unknown: string[] = [];
  for (const raw of left.value.replace(/\r/g, "").split("\n")) {
    const name = raw.split("\t")[0];
    if (!name.trim()) continue;
    const it = byName.get(name);
    if (it) kept.push(it);
    else unknown.push(name);
  }
  return { kept, unknown };
}

left.addEventListener("input", () => {
  const { kept, unknown } = readLeft();
  items = kept;
  listVersion++;
  $("r-count").textContent = `${n(items.length)} 件`;
  if (unknown.length) status(`左側は行の削除だけができます。変更された行は対象外になります: ${unknown.slice(0, 3).join("、")}${unknown.length > 3 ? " ほか" : ""}`);
  else status(`${n(listed.length - items.length)} 件を対象外にしました（左側の行を削除）${right.value ? " ・ → 複写 してから RENAME してください" : ""}`);
});

function showLeft() {
  const withKey = (sortSel.value === "shot" || sortSel.value === "track") && savedNames === null;
  left.value = items.map((i) => (withKey && i.key ? `${i.name}\t［${i.key}］` : i.name)).join("\n");
  $("r-count").textContent = items.length ? `${n(items.length)} 件` : "";
}

// Scroll both sides together so the rows stay side by side.
let syncing = false;
for (const [a, b] of [
  [left, right],
  [right, left],
] as const) {
  a.addEventListener("scroll", () => {
    if (syncing) return;
    syncing = true;
    b.scrollTop = a.scrollTop;
    requestAnimationFrame(() => (syncing = false));
  });
}

// ------------------------------------------------------------------ right side editing

/** Replace the right side so that Ctrl+Z undoes it (like typing). */
function setRight(text: string) {
  const top = right.scrollTop;
  right.focus();
  right.select();
  if (text) document.execCommand("insertText", false, text);
  else document.execCommand("delete");
  right.setSelectionRange(0, 0);
  right.scrollTop = top;
}

const lines = () => right.value.replace(/\r/g, "").split("\n");

/** name -> [stem, ".ext"]; folders have no extension. */
function split(name: string): [string, string] {
  if (kind() === "folder") return [name, ""];
  const dot = name.lastIndexOf(".");
  return dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ""];
}

function edit(fn: (line: string, i: number) => string) {
  if (!right.value) {
    status("先に → 複写 してください");
    return;
  }
  setRight(
    lines()
      .map((l, i) => (l === "" ? l : fn(l, i)))
      .join("\n"),
  );
}

const toHalf = (s: string) => s.replace(/[\uFF01-\uFF5E]/g, (c) => String.fromCharCode(c.charCodeAt(0) - 0xfee0)).replace(/\u3000/g, " ");
const toFull = (s: string) => s.replace(/[\x21-\x7E]/g, (c) => String.fromCharCode(c.charCodeAt(0) + 0xfee0)).replace(/ /g, "\u3000");

$("r-copy").addEventListener("click", () => {
  if (savedNames !== null) return;
  setRight(items.map((i) => i.name).join("\n"));
  copiedVersion = listVersion;
  status(`${n(items.length)} 件を右に写しました。書き換えたら ← RENAME`);
});
$("r-clear").addEventListener("click", () => savedNames === null && setRight(""));

$("r-add-head").addEventListener("click", () => {
  const t = val("r-add");
  if (t) edit((l) => t + l);
});
$("r-add-tail").addEventListener("click", () => {
  const t = val("r-add");
  if (t)
    edit((l) => {
      const [s, e] = split(l);
      return s + t + e;
    });
});
$("r-ext-go").addEventListener("click", () => {
  const ext = val("r-ext").trim().replace(/^\.+/, "");
  const swap = $<HTMLInputElement>("r-ext-swap").checked;
  if (!ext && !swap) return;
  edit((l) => {
    const [s] = split(l);
    if (swap) return ext ? `${s}.${ext}` : s;
    return `${l}.${ext}`;
  });
});
$("r-replace").addEventListener("click", () => {
  const f = val("r-find");
  if (!f) {
    status("検索する文字列を入れてください");
    return;
  }
  const w = val("r-with");
  let count = 0;
  edit((l) => {
    const parts = l.split(f);
    count += parts.length - 1;
    return parts.join(w);
  });
  status(`${n(count)} か所を置換しました（Ctrl+Z で戻せます）`);
});
$("r-seq").addEventListener("click", () => {
  const start = val("r-num").trim();
  if (!/^\d+$/.test(start)) {
    status("連番には数字を入れてください（例: 0001、1、10）");
    return;
  }
  const width = start.length;
  const first = Number(start);
  const join = val("r-join");
  const other = radio("r-base") === "other";
  const otherText = val("r-other");
  const head = radio("r-pos") === "head";
  let k = 0;
  edit((l) => {
    const [s, e] = split(l);
    const num = String(first + k++).padStart(width, "0");
    const base = other ? otherText : s;
    if (!base) return num + e;
    return (head ? num + join + base : base + join + num) + e;
  });
});
$("r-lower").addEventListener("click", () => edit((l) => l.toLowerCase()));
$("r-upper").addEventListener("click", () => edit((l) => l.toUpperCase()));
// Width conversions leave the extension alone ("．ＭＰ３" would not open).
$("r-half").addEventListener("click", () =>
  edit((l) => {
    const [s, e] = split(l);
    return toHalf(s) + e;
  }),
);
$("r-full").addEventListener("click", () =>
  edit((l) => {
    const [s, e] = split(l);
    return toFull(s) + e;
  }),
);

// Ctrl+Z / Ctrl+Y outside the text box still undo the last change on the right.
document.addEventListener("keydown", (ev) => {
  if ($("tab-rename").hidden || !ev.ctrlKey || !["z", "y"].includes(ev.key.toLowerCase())) return;
  const t = ev.target as HTMLElement;
  if (t instanceof HTMLTextAreaElement || (t instanceof HTMLInputElement && t.type !== "checkbox" && t.type !== "radio")) return;
  ev.preventDefault();
  right.focus();
  document.execCommand(ev.key.toLowerCase() === "z" ? "undo" : "redo");
});

// ------------------------------------------------------------------ RENAME

function ask(title: string, text: string): Promise<boolean> {
  const d = $<HTMLDialogElement>("dlg-ask");
  $("ask-title").textContent = title;
  $("ask-text").textContent = text;
  d.returnValue = "";
  d.showModal();
  (d.querySelector("button[value=cancel]") as HTMLButtonElement).focus();
  return new Promise((resolve) => d.addEventListener("close", () => resolve(d.returnValue === "ok"), { once: true }));
}

async function doRename(pairs: [string, string][], undo = false) {
  try {
    const r = await invoke<RenameReport>("rename_apply", { dir, pairs });
    if (!undo) lastRename = r.done;
    else lastRename = [];
    $("r-undo-rename").hidden = lastRename.length === 0;
    let msg = `${n(r.done.length)} 件の名前を${undo ? "元に戻しました" : "変更しました"}`;
    if (r.failed.length) {
      msg += ` ・ 失敗 ${n(r.failed.length)} 件`;
      alert(`${msg}\n\n${r.failed.slice(0, 20).map(([o, e]) => `${o}: ${e}`).join("\n")}`);
    }
    // Reload, and put the new names on the right too, so a second RENAME is safe.
    await load();
    right.value = items.map((i) => i.name).join("\n");
    copiedVersion = listVersion;
    status(msg);
  } catch (e) {
    alert(String(e));
  }
}

$("r-rename").addEventListener("click", () => {
  if (savedNames !== null) return;
  if (!dir || !items.length) {
    status("参照でフォルダを選んでください");
    return;
  }
  if (copiedVersion !== listVersion) {
    status("左の一覧が変わったので、行がずれている可能性があります。→ 複写 してから書き換えてください");
    return;
  }
  const ls = lines();
  // Empty lines and lines past the last item leave those items as they are.
  const pairs: [string, string][] = items.map((it, i) => [it.name, ls[i] ?? ""] as [string, string]).filter(([o, nn]) => nn !== "" && nn !== o);
  if (!pairs.length) {
    status("変更する名前がありません");
    return;
  }
  doRename(pairs);
});

$("r-undo-rename").addEventListener("click", () => {
  if (lastRename.length && savedNames === null) doRename(lastRename.map(([o, nn]) => [nn, o] as [string, string]).reverse(), true);
});

// ------------------------------------------------------------------ modification time

const pad = (v: number, w = 2) => String(v).padStart(w, "0");
const fmt = (ms: number) => {
  const d = new Date(ms);
  return `${d.getFullYear()}/${pad(d.getMonth() + 1)}/${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
};
const DATE_RE = /^\s*(\d{1,4})\/(\d{1,2})\/(\d{1,2})\s+(\d{1,2}):(\d{1,2}):(\d{1,2})\s*$/;

function setDating(on: boolean) {
  left.readOnly = on;
  $("r-date-tools").hidden = !on;
  $("r-date-edit").hidden = on;
  document.querySelector(".rops")!.classList.toggle("dating", on);
  for (const id of ["r-copy", "r-clear", "r-rename", "r-browse", "r-sort", "r-desc", "r-filter", "r-undo-rename"]) ($(id) as HTMLButtonElement).disabled = on;
  $("r-right-title").textContent = on ? "更新日時（書き換えて「完了する」）" : "新しい名前";
}

$("r-date-edit").addEventListener("click", () => {
  if (!items.length) {
    status("参照でフォルダを選んでください");
    return;
  }
  savedNames = right.value;
  showLeft();
  right.value = items.map((i) => fmt(i.modified_ms)).join("\n");
  setDating(true);
  status("右側の更新日時を書き換えるか、年・月・日… に入れて「一括実行」。終わったら「完了する」");
});

$("r-date-bulk").addEventListener("click", () => {
  const parts = ["r-y", "r-mo", "r-d", "r-h", "r-mi", "r-s"].map((id) => val(id).trim());
  if (parts.every((p) => !p)) {
    status("置き換える欄（年・月・日・時・分・秒）に数字を入れてください");
    return;
  }
  if (parts.some((p) => p && !/^\d+$/.test(p))) {
    status("年・月・日・時・分・秒には数字だけを入れてください");
    return;
  }
  setRight(
    lines()
      .map((l) => {
        const m = DATE_RE.exec(l);
        if (!m) return l;
        const v = m.slice(1).map((x, k) => (parts[k] ? Number(parts[k]) : Number(x)));
        return `${pad(v[0], 4)}/${pad(v[1])}/${pad(v[2])} ${pad(v[3])}:${pad(v[4])}:${pad(v[5])}`;
      })
      .join("\n"),
  );
});

function endDating() {
  right.value = savedNames ?? "";
  savedNames = null;
  setDating(false);
  showLeft();
}

$("r-date-cancel").addEventListener("click", () => {
  endDating();
  status("更新日時の修正をやめました");
});

$("r-date-done").addEventListener("click", async () => {
  const ls = lines();
  const changes: [string, number][] = [];
  const bad: string[] = [];
  items.forEach((it, i) => {
    const l = ls[i] ?? "";
    if (l.trim() === fmt(it.modified_ms)) return;
    const m = DATE_RE.exec(l);
    const v = m?.slice(1).map(Number);
    const d = v && new Date(v[0], v[1] - 1, v[2], v[3], v[4], v[5]);
    if (!v || !d || d.getFullYear() !== v[0] || d.getMonth() !== v[1] - 1 || d.getDate() !== v[2] || v[3] > 23 || v[4] > 59 || v[5] > 59) {
      bad.push(`${i + 1} 行目（${it.name}）: ${l || "空"}`);
      return;
    }
    changes.push([it.name, d.getTime()]);
  });
  if (bad.length) {
    alert(`日時の書き方が正しくない行があります（例: 2024/05/03 10:20:30）。\n\n${bad.slice(0, 15).join("\n")}`);
    return;
  }
  if (!changes.length) {
    endDating();
    status("変更された更新日時はありません");
    return;
  }
  if (!(await ask("更新日時の変更", `${n(changes.length)} 件の更新日時を置換します。よろしいですか？`))) return;
  const failed = await invoke<[string, string][]>("rename_set_times", { dir, items: changes });
  endDating();
  await load(true);
  const msg = `${n(changes.length - failed.length)} 件の更新日時を変更しました` + (failed.length ? ` ・ 失敗 ${n(failed.length)} 件` : "");
  if (failed.length) alert(`${msg}\n\n${failed.slice(0, 20).map(([nm, e]) => `${nm}: ${e}`).join("\n")}`);
  status(msg);
});

// ------------------------------------------------------------------ top bar

$("r-browse").addEventListener("click", async () => {
  const f = await invoke<string | null>("pick_folder", { start: dir || null, title: "名前を変えるフォルダを選択" });
  if (!f) return;
  dir = f;
  localStorage.setItem("r-dir", dir);
  $("r-dir").textContent = dir;
  $("r-dir").title = dir;
  lastRename = [];
  $("r-undo-rename").hidden = true;
  await load();
});
filter.addEventListener("keydown", (ev) => {
  if (ev.key === "Enter") {
    ev.preventDefault();
    load();
  }
});
filter.addEventListener("search", () => load());
for (const el of document.querySelectorAll('input[name="r-kind"]')) el.addEventListener("change", () => load());
$("r-hidden").addEventListener("change", () => load());
sortSel.addEventListener("change", () => {
  localStorage.setItem("r-sort", sortSel.value);
  load();
});
$("r-desc").addEventListener("click", () => {
  descending = !descending;
  $("r-desc").classList.toggle("on", descending);
  load();
});

export function initRename() {
  dir = localStorage.getItem("r-dir") ?? "";
  sortSel.value = localStorage.getItem("r-sort") ?? "name";
  if (dir) {
    $("r-dir").textContent = dir;
    $("r-dir").title = dir;
  }
}

let loadedOnce = false;
export function focusRename() {
  if (dir && !loadedOnce) {
    loadedOnce = true;
    load();
  }
  right.focus();
}
