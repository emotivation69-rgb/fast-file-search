// Explorer's keyboard shortcuts on a list selection, shared by the lists.

import { invoke } from "@tauri-apps/api/core";

/**
 * Handle Ctrl+C (copy the files), Ctrl+Shift+C (copy as path), Ctrl+X (cut),
 * Delete (recycle bin), Shift+Delete (delete for good), Alt+Enter (properties).
 * Returns true when the key was one of them. `after` runs after a delete.
 */
export function fileKeys(ev: KeyboardEvent, generation: number, indices: number[], source: string | null, after?: () => void): boolean {
  if (!indices.length) return false;
  const code = ev.code;
  let op: string | null = null;
  if (ev.ctrlKey && !ev.altKey && code === "KeyC") {
    if (ev.shiftKey) {
      ev.preventDefault();
      invoke("copy_items", { generation, indices, full: true, source });
      return true;
    }
    op = "copy";
  } else if (ev.ctrlKey && !ev.altKey && !ev.shiftKey && code === "KeyX") op = "cut";
  else if (code === "Delete" && !ev.ctrlKey && !ev.altKey) op = ev.shiftKey ? "delete_permanent" : "delete";
  else if (ev.altKey && (code === "Enter" || code === "NumpadEnter")) op = "properties";
  if (!op) return false;
  ev.preventDefault();
  invoke<boolean>("file_op", { generation, indices, source, op })
    .then((done) => {
      if (done && op.startsWith("delete")) after?.();
    })
    .catch((e) => alert(String(e)));
  return true;
}
