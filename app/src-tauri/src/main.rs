// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Thin Tauri shell around `ffs-engine`. Every command returns immediately:
//! the engine does its work on its own threads and reports through events.

use ffs_engine::config::Settings;
use ffs_engine::{Engine, Event, Row, SortKey, Status};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager, State};

struct App {
    engine: Engine,
}

#[tauri::command]
fn search(app: State<App>, text: String, sort: SortKey, descending: bool) -> u64 {
    app.engine.search(&text, sort, descending)
}

#[tauri::command]
fn rows(app: State<App>, generation: u64, start: usize, count: usize) -> Option<Vec<Row>> {
    app.engine.rows(generation, start, count.min(2000))
}

#[tauri::command]
fn selection_size(app: State<App>, generation: u64, indices: Vec<usize>) -> Option<u64> {
    app.engine.size_of(generation, &indices)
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

#[tauri::command]
fn set_settings(app: State<App>, settings: Settings) -> Result<(), String> {
    app.engine.set_settings(settings).map_err(|e| e.to_string())
}

/// Open the selected items with their default program (or Explorer for folders).
#[tauri::command]
fn open_items(app: State<App>, generation: u64, indices: Vec<usize>) -> Result<(), String> {
    let paths = app.engine.paths(generation, &indices).ok_or("results changed")?;
    // Opening a file on a slow share can block inside the shell: never on the UI thread.
    std::thread::spawn(move || {
        for p in paths.iter().take(32) {
            shell::open(p);
        }
    });
    Ok(())
}

#[tauri::command]
fn reveal_item(app: State<App>, generation: u64, index: usize) -> Result<(), String> {
    let p = app.engine.paths(generation, &[index]).and_then(|v| v.into_iter().next()).ok_or("results changed")?;
    std::thread::spawn(move || shell::reveal(&p));
    Ok(())
}

#[tauri::command]
fn open_log(app: State<App>) {
    let p = app.engine.log_path().to_string_lossy().into_owned();
    std::thread::spawn(move || shell::open(&p));
}

mod shell {
    #[cfg(windows)]
    pub fn open(path: &str) {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (verb, file) = (w("open"), w(path));
        unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL);
        }
    }

    #[cfg(windows)]
    pub fn reveal(path: &str) {
        use std::os::windows::process::CommandExt;
        // raw_arg keeps the quotes exactly as explorer expects them.
        let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{path}\"")).spawn();
    }

    #[cfg(not(windows))]
    pub fn open(path: &str) {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }

    #[cfg(not(windows))]
    pub fn reveal(path: &str) {
        let dir = std::path::Path::new(path).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

fn main() {
    static HANDLE: OnceLock<AppHandle> = OnceLock::new();
    tauri::Builder::default()
        .setup(|app| {
            HANDLE.set(app.handle().clone()).ok();
            let data_dir = app.path().app_local_data_dir()?;
            let engine = Engine::start(&data_dir, |ev: Event| {
                if let Some(h) = HANDLE.get() {
                    let _ = h.emit("engine", ev);
                }
            });
            app.manage(App { engine });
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
            open_log
        ])
        .run(tauri::generate_context!())
        .expect("error while running FastFileSearch");
}
