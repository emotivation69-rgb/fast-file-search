// Size display: MB (default) or KB, chosen in the settings.
const KEY = "sizeMB";

export const sizeInMB = () => localStorage.getItem(KEY) !== "0";

export function setSizeInMB(on: boolean) {
  localStorage.setItem(KEY, on ? "1" : "0");
  window.dispatchEvent(new Event("size-unit"));
}

export function fmtSize(b: number): string {
  if (sizeInMB()) {
    const v = b === 0 ? 0 : Math.max(0.1, Math.ceil(b / 104857.6) / 10); // rounded up to 0.1 MB
    return `${v.toLocaleString("ja-JP", { minimumFractionDigits: 1, maximumFractionDigits: 1 })} MB`;
  }
  return `${Math.ceil(b / 1024).toLocaleString("ja-JP")} KB`;
}

/** Calls `f` when the unit changes here or in another window. */
export function onSizeUnit(f: () => void) {
  window.addEventListener("size-unit", f);
  window.addEventListener("storage", (e) => e.key === KEY && f());
}
