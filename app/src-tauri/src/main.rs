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
fn content_search(window: Window, app: State<App>, files: String, text: String, case: bool, regex: bool) -> u64 {
    app.engine.content_search(session_of(&window), &files, &text, case, regex)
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
            let pick = shell::context_menu(hwnd, &p);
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

/// Sign-in start through Task Scheduler: an app that runs as administrator
/// is skipped by the Run registry key, but a task with "highest privileges"
/// starts it without a UAC prompt.
#[cfg(windows)]
mod autostart {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const TASK: &str = "FastFileSearch 常駐";
    const NO_WINDOW: u32 = 0x0800_0000;

    fn schtasks(args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("schtasks.exe").args(args).creation_flags(NO_WINDOW).output()
    }

    pub fn enabled() -> bool {
        schtasks(&["/Query", "/TN", TASK]).is_ok_and(|o| o.status.success())
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    pub fn set(on: bool) -> Result<(), String> {
        if !on {
            if !enabled() {
                return Ok(());
            }
            let o = schtasks(&["/Delete", "/TN", TASK, "/F"]).map_err(|e| e.to_string())?;
            return if o.status.success() { Ok(()) } else { Err(format!("自動起動を解除できませんでした（schtasks {}）", o.status)) };
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
        // XML rather than /SC ONLOGON: that default stops the task after 3 days
        // and on battery power.
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>FastFileSearch をサインイン時にタスクトレイへ常駐させます</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId><Delay>PT10S</Delay></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command><Arguments>--tray</Arguments></Exec></Actions>
</Task>
"#,
            user = xml_escape(&user),
            exe = xml_escape(&exe.to_string_lossy()),
        );
        let path = std::env::temp_dir().join("FastFileSearch-autostart.xml");
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(xml.encode_utf16().flat_map(|u| u.to_le_bytes()));
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        let o = schtasks(&["/Create", "/TN", TASK, "/XML", &path.to_string_lossy(), "/F"]).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&path);
        if o.status.success() { Ok(()) } else { Err(format!("自動起動を登録できませんでした（schtasks {}）。管理者として実行しているか確認してください。", o.status)) }
    }
}

#[cfg(not(windows))]
mod autostart {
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
    static HANDLE: OnceLock<AppHandle> = OnceLock::new();
    let app = tauri::Builder::default()
        // A second launch (or a shortcut click) opens a new window in the running app.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| open_search_window(app)))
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
