// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Thin Tauri shell around `ffs-engine`. Every command returns immediately:
//! the engine does its work on its own threads and reports through events.
//! The app stays in the notification area; a global hotkey or the tray icon
//! opens a new search window, each with its own results.

mod shell;

use ffs_engine::config::Settings;
use ffs_engine::{ContentHit, Engine, Event, Options, Row, SortKey, Status};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder, Window};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

struct App {
    engine: Engine,
    hotkey: Mutex<String>,
}

static NEXT_WINDOW: AtomicU32 = AtomicU32::new(1);

/// Each window searches independently; its label gives its session number.
fn session_of(w: &Window) -> u32 {
    session_of_label(w.label())
}

fn session_of_label(label: &str) -> u32 {
    label.strip_prefix('w').and_then(|n| n.parse().ok()).unwrap_or(0)
}

fn label_of(session: u32) -> String {
    if session == 0 { "main".into() } else { format!("w{session}") }
}

#[tauri::command]
fn search(window: Window, app: State<App>, text: String, filter: String, options: Options, sort: SortKey, descending: bool) -> u64 {
    app.engine.search(session_of(&window), &text, &filter, options, sort, descending)
}

#[derive(serde::Serialize)]
struct RowsReply {
    /// The search these rows belong to (may be newer than the one asked about).
    generation: u64,
    count: usize,
    rows: Vec<Row>,
}

/// Rows of this window's newest finished search.
#[tauri::command]
fn rows(window: Window, app: State<App>, start: usize, count: usize) -> Option<RowsReply> {
    app.engine.latest_rows(session_of(&window), start, count.min(2000)).map(|(generation, count, rows)| RowsReply { generation, count, rows })
}

#[tauri::command]
fn selection_size(window: Window, app: State<App>, generation: u64, indices: Vec<usize>) -> Option<u64> {
    app.engine.size_of(session_of(&window), generation, &indices)
}

#[tauri::command]
fn status(app: State<App>) -> Status {
    app.engine.status()
}

#[tauri::command]
fn rescan(app: State<App>, path: Option<String>) {
    app.engine.rescan(path.as_deref())
}

#[tauri::command]
fn cancel_scan(app: State<App>, path: Option<String>) {
    app.engine.cancel_scan(path.as_deref())
}

#[tauri::command]
fn get_settings(app: State<App>) -> Settings {
    app.engine.settings()
}

/// Save settings. Returns an error message when the hotkey could not be registered
/// (the rest of the settings are saved anyway).
#[tauri::command]
fn set_settings(handle: AppHandle, app: State<App>, settings: Settings) -> Result<(), String> {
    let hotkey = settings.hotkeys.new_window.clone();
    app.engine.set_settings(settings).map_err(|e| e.to_string())?;
    register_hotkey(&handle, &app, &hotkey)
}

/// Index the window sends for "every row" (JavaScript's Number.MAX_SAFE_INTEGER).
const ALL: usize = (1 << 53) - 1;

/// Paths of rows in the file-name list, or in the content list when `source` is `"content"`.
fn paths(window: &Window, app: &App, generation: u64, indices: &[usize], source: &Option<String>) -> Result<Vec<String>, String> {
    let s = session_of(window);
    // A single ALL marker stands for every hit (select all of 1.7M rows would
    // otherwise send every index over IPC).
    if indices == [ALL] && source.as_deref() != Some("content") {
        return app.engine.all_paths(s, generation).ok_or_else(|| "results changed".to_string());
    }
    let p = if source.as_deref() == Some("content") { app.engine.content_paths(s, generation, indices) } else { app.engine.paths(s, generation, indices) };
    p.ok_or_else(|| "results changed".to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn content_search(window: Window, app: State<App>, files: String, text: String, case: bool, regex: bool, folder: Option<String>, subfolders: Option<bool>, phrase: Option<bool>) -> u64 {
    app.engine.content_search_in(session_of(&window), folder.as_deref(), subfolders.unwrap_or(true), &files, &text, case, regex, phrase.unwrap_or(false))
}

/// Replace in the files of the content list: `indices`, or every row.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn content_replace(window: Window, app: State<'_, App>, generation: u64, indices: Option<Vec<usize>>, find: String, with: String, case: bool, regex: bool) -> Result<ffs_engine::replace::Report, String> {
    let engine = app.engine.clone();
    let session = session_of(&window);
    tauri::async_runtime::spawn_blocking(move || engine.content_replace(session, generation, indices.as_deref(), &find, &with, case, regex)).await.map_err(|e| e.to_string())?
}

// ------------------------------------------------------------------ file name conversion tab

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn rename_list(app: State<'_, App>, dir: String, folders: bool, exclude_hidden: bool, filter: String, sort: ffs_engine::renamer::SortBy, descending: bool) -> Result<Vec<ffs_engine::renamer::Item>, String> {
    let filters = app.engine.settings().filters;
    tauri::async_runtime::spawn_blocking(move || {
        ffs_engine::renamer::list(&ffs_engine::renamer::ListOptions { dir: &dir, folders, exclude_hidden, filter: &filter, sort, descending, filters: &filters })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Rename (old, new) pairs in `dir`. Nothing is renamed when a new name is unusable.
#[tauri::command]
async fn rename_apply(app: State<'_, App>, dir: String, pairs: Vec<(String, String)>) -> Result<ffs_engine::renamer::RenameReport, String> {
    let engine = app.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let r = ffs_engine::renamer::apply(&dir, &pairs);
        if r.as_ref().is_ok_and(|r| !r.done.is_empty()) {
            engine.refresh_dirs(&[dir]);
        }
        r
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Set modification times: (name, ms since 1970). Returns the failures.
#[tauri::command]
async fn rename_set_times(app: State<'_, App>, dir: String, items: Vec<(String, i64)>) -> Result<Vec<(String, String)>, String> {
    let engine = app.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let failed = ffs_engine::renamer::set_modified(&dir, &items);
        engine.refresh_dirs(&[dir]);
        failed
    })
    .await
    .map_err(|e| e.to_string())
}

/// Folder picker for the content tab. `None` = cancelled.
#[tauri::command]
async fn pick_folder(window: Window, start: Option<String>, title: Option<String>) -> Option<String> {
    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let mut d = rfd::FileDialog::new().set_parent(&window).set_title(title.as_deref().unwrap_or("検索するフォルダを選択"));
            if let Some(s) = start.filter(|s| std::path::Path::new(s).is_dir()) {
                d = d.set_directory(s);
            }
            d.pick_folder().map(|p| p.to_string_lossy().into_owned())
        })
        .await
        .ok()
        .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = (window, start, title);
        None
    }
}

/// (files, bytes) of the saved texts of content search.
#[tauri::command]
async fn content_cache_info(app: State<'_, App>) -> Result<(u64, u64), String> {
    let engine = app.engine.clone();
    let i = tauri::async_runtime::spawn_blocking(move || engine.content_cache_info()).await.map_err(|e| e.to_string())?;
    Ok((i.files, i.bytes))
}

#[tauri::command]
async fn content_cache_clear(app: State<'_, App>) -> Result<(), String> {
    let engine = app.engine.clone();
    tauri::async_runtime::spawn_blocking(move || engine.content_cache_clear()).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn content_cancel(window: Window, app: State<App>) {
    app.engine.content_cancel(session_of(&window))
}

#[tauri::command]
fn content_rows(window: Window, app: State<App>, generation: u64, start: usize, count: usize) -> Option<Vec<ContentHit>> {
    app.engine.content_rows(session_of(&window), generation, start, count.min(2000))
}

/// Open the selected items with their default program (or Explorer for folders).
#[tauri::command]
fn open_items(window: Window, app: State<App>, generation: u64, indices: Vec<usize>, source: Option<String>) -> Result<(), String> {
    let p = paths(&window, &app, generation, &indices, &source)?;
    // Opening a file on a slow share can block inside the shell: never on the UI thread.
    std::thread::spawn(move || p.iter().take(32).for_each(|x| shell::open(x)));
    Ok(())
}

#[tauri::command]
fn reveal_item(window: Window, app: State<App>, generation: u64, index: usize, source: Option<String>) -> Result<(), String> {
    let p = paths(&window, &app, generation, &[index], &source)?;
    std::thread::spawn(move || p.iter().for_each(|x| shell::reveal(x)));
    Ok(())
}

#[tauri::command]
fn copy_items(window: Window, app: State<App>, generation: u64, indices: Vec<usize>, full: bool, source: Option<String>) -> Result<(), String> {
    let p = paths(&window, &app, generation, &indices, &source)?;
    let text: Vec<String> = p.iter().map(|x| if full { x.clone() } else { file_name(x) }).collect();
    shell::copy_text(&text.join("\r\n"));
    Ok(())
}

/// Explorer's keyboard commands on the selection: "copy" / "cut" (files to
/// the clipboard), "delete" (recycle bin), "delete_permanent" (Shift+Delete),
/// "properties" (Alt+Enter).
#[tauri::command]
async fn file_op(window: Window, app: State<'_, App>, generation: u64, indices: Vec<usize>, source: Option<String>, op: String) -> Result<bool, String> {
    let p = paths(&window, &app, generation, &indices, &source)?;
    if p.is_empty() {
        return Ok(false);
    }
    #[cfg(windows)]
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(windows))]
    let hwnd = 0isize;
    match op.as_str() {
        "copy" | "cut" => {
            let cut = op == "cut";
            tauri::async_runtime::spawn_blocking(move || shell::fileops::set_clipboard_files(hwnd, &p, cut)).await.map_err(|e| e.to_string())??;
            Ok(true)
        }
        "delete" | "delete_permanent" => {
            let permanent = op == "delete_permanent";
            let engine = app.engine.clone();
            // Its own STA thread: Windows shows the confirmation and progress there.
            let worker = std::thread::spawn(move || {
                let r = shell::fileops::delete(hwnd, &p, permanent);
                if r.as_ref().is_ok_and(|done| *done) {
                    let dirs: std::collections::HashSet<String> = p.iter().filter_map(|x| std::path::Path::new(x).parent().map(|d| d.to_string_lossy().into_owned())).collect();
                    engine.refresh_dirs(&dirs.into_iter().collect::<Vec<_>>());
                }
                r
            });
            tauri::async_runtime::spawn_blocking(move || worker.join()).await.map_err(|e| e.to_string())?.map_err(|_| "削除の処理が異常終了しました".to_string())?
        }
        "properties" => {
            window.run_on_main_thread(move || shell::fileops::properties(&p)).map_err(|e| e.to_string())?;
            Ok(true)
        }
        _ => Err(format!("unknown operation {op}")),
    }
}

fn file_name(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
}

/// Right-click menu: Explorer's own menu with our items on top.
#[tauri::command]
fn context_menu(window: Window, app: State<App>, generation: u64, indices: Vec<usize>, source: Option<String>) -> Result<(), String> {
    // The Explorer menu only needs a few items; the copy commands need them
    // all, gathered after the pick (off the UI thread) so a right-click on
    // "select all" stays instant.
    let few: Vec<usize> = if indices == [ALL] { (0..256).collect() } else { indices.iter().copied().take(256).collect() };
    let p = paths(&window, &app, generation, &few, &source)?;
    if p.is_empty() {
        return Ok(());
    }
    let engine = app.engine.clone();
    let session = session_of(&window);
    let is_content = source.as_deref() == Some("content");
    let (export_window, export_engine, export_session, export_indices, export_source) = (window.clone(), engine.clone(), session, indices.clone(), source.clone());
    let all = move || -> Vec<String> {
        let r = if indices == [ALL] && source.as_deref() != Some("content") {
            engine.all_paths(session, generation)
        } else if source.as_deref() == Some("content") {
            engine.content_paths(session, generation, &indices)
        } else {
            engine.paths(session, generation, &indices)
        };
        r.unwrap_or_default()
    };
    #[cfg(windows)]
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(windows))]
    let hwnd = 0isize;
    window
        .run_on_main_thread(move || {
            let pick = shell::context_menu(hwnd, &p, is_content);
            match pick {
                Some(shell::OwnCommand::Open) => {
                    let p = p.clone();
                    std::thread::spawn(move || p.iter().take(32).for_each(|x| shell::open(x)));
                }
                Some(shell::OwnCommand::OpenFolder) => {
                    let first = p[0].clone();
                    std::thread::spawn(move || shell::reveal(&first));
                }
                Some(shell::OwnCommand::CopyName) => {
                    std::thread::spawn(move || shell::copy_text(&all().iter().map(|x| file_name(x)).collect::<Vec<_>>().join("\r\n")));
                }
                Some(shell::OwnCommand::CopyPath) => {
                    std::thread::spawn(move || shell::copy_text(&all().join("\r\n")));
                }
                Some(shell::OwnCommand::ReplaceSelected) => {
                    let _ = export_window.emit_to(export_window.label(), "replace-selected", ());
                }
                Some(shell::OwnCommand::Rename) => {
                    let _ = export_window.emit_to(export_window.label(), "rename", ());
                }
                Some(cmd @ (shell::OwnCommand::ExportCsv | shell::OwnCommand::ExportText)) => {
                    let csv = cmd == shell::OwnCommand::ExportCsv;
                    let w = export_window.clone();
                    tauri::async_runtime::spawn(async move {
                        let r = export_to_file(w.clone(), export_engine, export_session, generation, export_indices, export_source, csv).await;
                        if let Err(e) = r {
                            let _ = w.emit_to(w.label(), "notice", format!("書き出せませんでした: {e}"));
                        }
                    });
                }
                None => {}
            }
        })
        .map_err(|e| e.to_string())
}

/// Rename row `index` of the window's list to `new_name` (same folder).
/// Returns the new full path.
#[tauri::command]
async fn rename_item(window: Window, app: State<'_, App>, generation: u64, index: usize, new_name: String, source: Option<String>) -> Result<String, String> {
    let p = paths(&window, &app, generation, &[index], &source)?;
    let old = p.into_iter().next().ok_or_else(|| "項目が見つかりません".to_string())?;
    let name = new_name.trim_end_matches([' ', '.']).trim_start();
    if name.is_empty() {
        return Err("名前を入力してください".into());
    }
    if name.chars().any(|c| "\\/:*?\"<>|".contains(c) || (c as u32) < 32) {
        return Err("名前に次の文字は使えません: \\ / : * ? \" < > |".into());
    }
    let old_path = std::path::Path::new(&old);
    let dir = old_path.parent().ok_or_else(|| "フォルダが分かりません".to_string())?.to_path_buf();
    let new_path = dir.join(name);
    if new_path == old_path {
        return Ok(old);
    }
    let engine = app.engine.clone();
    let (from, to) = (old_path.to_path_buf(), new_path.clone());
    // Off the async runtime: a rename on a slow share may take a while.
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        // Only the case changes (a.txt -> A.txt): the same file on Windows.
        let same_file = from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
        if !same_file && std::fs::symlink_metadata(&to).is_ok() {
            return Err(format!("同じ名前の項目がすでにあります: {}", to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        }
        std::fs::rename(&from, &to).map_err(|e| format!("名前を変更できませんでした: {e}"))?;
        let d = dir.to_string_lossy().into_owned();
        engine.refresh_dirs(&[d]);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(new_path.to_string_lossy().into_owned())
}

/// Start dragging the selected items out of the list (to Explorer, desktop, mail...).
#[tauri::command]
fn start_drag(window: Window, app: State<App>, generation: u64, indices: Vec<usize>, source: Option<String>) -> Result<(), String> {
    let p = paths(&window, &app, generation, &indices, &source)?;
    if p.is_empty() {
        return Ok(());
    }
    #[cfg(windows)]
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(windows))]
    let hwnd = 0isize;
    window.run_on_main_thread(move || shell::drag_out(hwnd, &p)).map_err(|e| e.to_string())
}

/// Save the selected rows of a list as CSV or a list of full paths.
async fn export_to_file(window: Window, engine: Engine, session: u32, generation: u64, indices: Vec<usize>, source: Option<String>, csv: bool) -> Result<(), String> {
    let Some(path) = pick_export(window, csv).await else { return Ok(()) };
    tauri::async_runtime::spawn_blocking(move || {
        let text = if source.as_deref() == Some("content") {
            let p = engine.content_paths(session, generation, &indices).unwrap_or_default();
            if csv {
                let mut t = String::from("\u{FEFF}フルパス\r\n");
                for x in p {
                    t.push_str(&if x.contains([',', '"']) { format!("\"{}\"", x.replace('"', "\"\"")) } else { x });
                    t.push_str("\r\n");
                }
                t
            } else {
                p.join("\r\n") + "\r\n"
            }
        } else {
            let ix = if indices == [ALL] { None } else { Some(indices.as_slice()) };
            engine.export(session, generation, ix, csv).ok_or("検索結果が変わりました。もう一度選んでください")?
        };
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(windows)]
async fn pick_export(window: Window, csv: bool) -> Option<std::path::PathBuf> {
    tauri::async_runtime::spawn_blocking(move || {
        let d = rfd::FileDialog::new().set_parent(&window).set_title("検索結果の書き出し");
        let d = if csv { d.add_filter("CSV（Excel で開けます）", &["csv"]).set_file_name("検索結果.csv") } else { d.add_filter("テキスト", &["txt"]).set_file_name("検索結果.txt") };
        d.save_file()
    })
    .await
    .ok()
    .flatten()
}

#[cfg(not(windows))]
async fn pick_export(_window: Window, _csv: bool) -> Option<std::path::PathBuf> {
    None
}

/// Ask where to save, then write settings + indexes there. `None` = cancelled.
#[tauri::command]
async fn backup_settings(window: Window, app: State<'_, App>) -> Result<Option<String>, String> {
    let Some(path) = pick_file(window, true).await else { return Ok(None) };
    let engine = app.engine.clone();
    let p = path.clone();
    let n = tauri::async_runtime::spawn_blocking(move || engine.backup(&p)).await.map_err(|e| e.to_string())??;
    Ok(Some(format!("{}（インデックス {n} 件を含む）", path.display())))
}

/// Ask for a backup file, then replace settings and indexes with it. `false` = cancelled.
#[tauri::command]
async fn restore_settings(window: Window, handle: AppHandle, app: State<'_, App>) -> Result<bool, String> {
    let Some(path) = pick_file(window, false).await else { return Ok(false) };
    let engine = app.engine.clone();
    tauri::async_runtime::spawn_blocking(move || engine.restore(&path)).await.map_err(|e| e.to_string())??;
    let hotkey = app.engine.settings().hotkeys.new_window;
    register_hotkey(&handle, &app, &hotkey)?;
    Ok(true)
}

#[cfg(windows)]
async fn pick_file(window: Window, save: bool) -> Option<std::path::PathBuf> {
    tauri::async_runtime::spawn_blocking(move || {
        let d = rfd::FileDialog::new().add_filter("FastFileSearch バックアップ", &["ffsbak"]).set_parent(&window);
        if save {
            d.set_title("設定とインデックスのバックアップ").set_file_name("FastFileSearch.ffsbak").save_file()
        } else {
            d.set_title("バックアップから復元").pick_file()
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(not(windows))]
async fn pick_file(_window: Window, _save: bool) -> Option<std::path::PathBuf> {
    None
}

/// Whether the app starts (in the notification area) when the user signs in.
#[tauri::command]
fn get_autostart() -> bool {
    autostart::enabled()
}

#[tauri::command]
fn set_autostart(on: bool) -> Result<(), String> {
    autostart::set(on)
}

/// Sign-in start through the user's Run key (no administrator rights needed).
/// Version 0.2.0-0.2.2 used an elevated Task Scheduler task instead; it is
/// removed and replaced by the Run key the first time this version starts.
#[cfg(windows)]
mod autostart {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE: &str = "FastFileSearch";
    const OLD_TASK: &str = "FastFileSearch 常駐";
    const NO_WINDOW: u32 = 0x0800_0000;

    fn run(exe: &str, args: &[&str]) -> bool {
        Command::new(exe).args(args).creation_flags(NO_WINDOW).output().is_ok_and(|o| o.status.success())
    }

    const APPROVED: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

    /// HKCU value `sub`\`name` as raw bytes.
    fn reg_bytes(sub: windows::core::PCWSTR, name: windows::core::PCWSTR, kind: windows::Win32::System::Registry::REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER};
        let mut buf = vec![0u8; 8192];
        let mut len = buf.len() as u32;
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, sub, name, kind, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)) };
        if r.0 != 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(buf)
    }

    /// The command in the Run key ("exe" --tray), if any.
    fn run_command() -> Option<String> {
        use windows::core::w;
        let b = reg_bytes(w!(r"Software\Microsoft\Windows\CurrentVersion\Run"), w!("FastFileSearch"), windows::Win32::System::Registry::RRF_RT_REG_SZ)?;
        let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
        Some(String::from_utf16_lossy(&u))
    }

    /// Turned off in Task Manager / Settings → Startup apps (odd first byte).
    fn disabled_by_windows() -> bool {
        use windows::core::w;
        reg_bytes(w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"), w!("FastFileSearch"), windows::Win32::System::Registry::RRF_RT_REG_BINARY)
            .and_then(|b| b.first().copied())
            .is_some_and(|b| b & 1 == 1)
    }

    pub fn enabled() -> bool {
        run_command().is_some() && !disabled_by_windows()
    }

    /// A Run entry that starts an exe that is no longer there (an older
    /// install that was removed) is pointed at this exe.
    pub fn repair() {
        let Some(cmd) = run_command() else { return };
        let exe = cmd.trim().strip_prefix('"').and_then(|r| r.split('"').next()).unwrap_or(cmd.trim()).to_string();
        if !exe.is_empty() && !std::path::Path::new(&exe).exists() {
            let ok = set(true).is_ok();
            tracing::info!("sign-in start pointed at a missing exe ({exe}); repointed: {ok}");
        }
    }

    pub fn set(on: bool) -> Result<(), String> {
        if !on {
            if run_command().is_some() && !run("reg.exe", &["delete", RUN, "/v", VALUE, "/f"]) {
                return Err("自動起動を解除できませんでした".into());
            }
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd = format!("\"{}\" --tray", exe.display());
        if run("reg.exe", &["add", RUN, "/v", VALUE, "/t", "REG_SZ", "/d", &cmd, "/f"]) {
            // Also undo "disabled" from Task Manager / Settings → Startup apps.
            let _ = run("reg.exe", &["delete", APPROVED, "/v", VALUE, "/f"]);
            Ok(())
        } else {
            Err("自動起動を登録できませんでした".into())
        }
    }

    pub fn elevated() -> bool {
        unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
    }

    /// Delete the old elevated task and make sure the Run key starts the app.
    pub fn retire_old_task() {
        let _ = run("schtasks.exe", &["/Delete", "/TN", OLD_TASK, "/F"]);
        if !enabled() {
            let _ = set(true);
        }
    }

    const MARK_KEY: &str = r"HKCU\Software\FastFileSearch";
    const MARK_VALUE: &str = "AutostartDefault";

    /// Replace the old elevated task by the Run key (once), and turn sign-in
    /// start on by default the first time (turning it off later sticks).
    pub fn migrate() {
        repair();
        if !run("reg.exe", &["query", MARK_KEY, "/v", MARK_VALUE]) {
            let on = run_command().is_some() || set(true).is_ok();
            tracing::info!("sign-in start on by default: {on}");
            let _ = run("reg.exe", &["add", MARK_KEY, "/v", MARK_VALUE, "/t", "REG_DWORD", "/d", "1", "/f"]);
        }
        if run("schtasks.exe", &["/Query", "/TN", OLD_TASK]) {
            let removed = run("schtasks.exe", &["/Delete", "/TN", OLD_TASK, "/F"]);
            tracing::info!("old elevated sign-in task removed: {removed}");
            let _ = set(true);
        }
    }
}

#[cfg(not(windows))]
mod autostart {
    pub fn migrate() {}
    pub fn elevated() -> bool {
        false
    }
    pub fn retire_old_task() {}
    pub fn enabled() -> bool {
        false
    }
    pub fn set(_on: bool) -> Result<(), String> {
        Err("Windows 専用です".into())
    }
}

/// "0.2.0", the commit and the build time (Unix seconds) for the About line.
#[tauri::command]
fn app_version() -> (String, String, u64) {
    (env!("CARGO_PKG_VERSION").to_string(), env!("FFS_COMMIT").to_string(), env!("FFS_BUILD_SECS").parse().unwrap_or(0))
}

#[tauri::command]
fn open_log(app: State<App>) {
    let p = app.engine.log_path().to_string_lossy().into_owned();
    std::thread::spawn(move || shell::open(&p));
}

#[tauri::command]
async fn new_window(handle: AppHandle) {
    open_search_window(&handle);
}

fn open_search_window(handle: &AppHandle) {
    // Started at sign-in with --tray, the first window is created hidden: use it first.
    if let Some(w) = handle.webview_windows().into_values().find(|w| !w.is_visible().unwrap_or(true)) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    let n = NEXT_WINDOW.fetch_add(1, Ordering::SeqCst);
    let h = handle.clone();
    // Build from a worker thread: Tauri hands the work to the event loop and
    // waits. Building on the UI thread itself (a sync command, an event
    // handler, run_on_main_thread from the UI thread) hangs WebView2 on
    // Windows and leaves a blank, frozen window.
    let _ = std::thread::spawn(move || {
        if let Ok(w) = WebviewWindowBuilder::new(&h, label_of(n), WebviewUrl::App("index.html".into()))
            .title(format!("FastFileSearch {}", env!("CARGO_PKG_VERSION")))
            .inner_size(1200.0, 760.0)
            .min_inner_size(640.0, 360.0)
            .build()
        {
            let _ = w.set_focus();
        }
    });
}

fn register_hotkey(handle: &AppHandle, app: &App, hotkey: &str) -> Result<(), String> {
    let gs = handle.global_shortcut();
    let mut current = app.hotkey.lock().unwrap();
    if !current.is_empty() {
        let _ = gs.unregister(current.as_str());
        current.clear();
    }
    let hotkey = hotkey.trim();
    if hotkey.is_empty() {
        return Ok(());
    }
    gs.on_shortcut(hotkey, |app, _sc, ev| {
        if ev.state == ShortcutState::Pressed {
            open_search_window(app);
        }
    })
    .map_err(|e| format!("ホットキー「{hotkey}」を登録できませんでした（他のアプリが使用中の可能性があります）: {e}"))?;
    *current = hotkey.to_string();
    Ok(())
}

fn main() {
    // Started at sign-in by the old elevated task (0.2.0-0.2.2): remove that
    // task (only an elevated process may) and leave sign-in to the Run key,
    // which starts the app with normal rights. Running elevated breaks
    // copy/paste with other apps.
    if std::env::args().any(|a| a == "--tray") && autostart::elevated() {
        autostart::retire_old_task();
        return;
    }
    static HANDLE: OnceLock<AppHandle> = OnceLock::new();
    let app = tauri::Builder::default()
        // A second launch (or a shortcut click) opens a new window in the running
        // app; a second sign-in start (--tray) stays in the tray.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|a| a == "--tray") {
                open_search_window(app);
            }
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .setup(|app| {
            HANDLE.set(app.handle().clone()).ok();
            let data_dir = app.path().app_local_data_dir()?;
            let engine = Engine::start(&data_dir, |ev: Event| {
                let Some(h) = HANDLE.get() else { return };
                match &ev {
                    // Search results go only to the window that asked.
                    Event::SearchDone { session, .. } | Event::ContentProgress { session, .. } => {
                        let _ = h.emit_to(label_of(*session), "engine", ev);
                    }
                    _ => {
                        let _ = h.emit("engine", ev);
                    }
                }
            });
            let hotkey = engine.settings().hotkeys.new_window;
            app.manage(App { engine, hotkey: Mutex::new(String::new()) });
            let state = app.state::<App>();
            if let Err(e) = register_hotkey(app.handle(), &state, &hotkey) {
                tracing::warn!("{e}");
            }

            let new = MenuItem::with_id(app, "new", "新規検索ウインドウ", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&new, &quit])?;
            TrayIconBuilder::with_id("tray")
                .icon(app.default_window_icon().cloned().expect("app icon"))
                .tooltip("FastFileSearch")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "new" => open_search_window(app),
                    "quit" => {
                        // Keep real-time changes made since the last periodic save.
                        app.state::<App>().engine.flush();
                        app.exit(0)
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        // Bring back an open window, or open one if all were closed.
                        let app = tray.app_handle();
                        match app.webview_windows().into_values().max_by_key(|w| session_of_label(w.label())) {
                            Some(w) => {
                                let _ = w.unminimize();
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                            None => open_search_window(app),
                        }
                    }
                })
                .build(app)?;
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.set_title(&format!("FastFileSearch {}", env!("CARGO_PKG_VERSION")));
            }
            std::thread::spawn(autostart::migrate);
            // The first window is created hidden; show it unless started at sign-in.
            if !std::env::args().any(|a| a == "--tray") {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            search,
            rename_item,
            content_replace,
            pick_folder,
            rename_list,
            file_op,
            rename_apply,
            rename_set_times,
            rows,
            selection_size,
            status,
            rescan,
            cancel_scan,
            get_settings,
            set_settings,
            open_items,
            reveal_item,
            copy_items,
            context_menu,
            start_drag,
            open_log,
            new_window,
            content_search,
            content_cancel,
            content_cache_info,
            content_cache_clear,
            content_rows,
            backup_settings,
            restore_settings,
            get_autostart,
            set_autostart,
            app_version
        ])
        .build(tauri::generate_context!())
        .expect("error while building FastFileSearch");
    app.run(|handle, ev| match ev {
        // Closing the last window keeps the app in the notification area.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        RunEvent::WindowEvent { label, event: tauri::WindowEvent::Destroyed, .. } => {
            handle.state::<App>().engine.close_session(session_of_label(&label));
        }
        _ => {}
    });
}
