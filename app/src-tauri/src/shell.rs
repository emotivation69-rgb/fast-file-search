//! Windows shell integration: open, reveal, and the Explorer context menu with
//! our own items (open folder, copy name, copy full path) on top.

/// What the user picked from the parts of the menu we own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OwnCommand {
    Open,
    OpenFolder,
    CopyName,
    CopyPath,
    ExportCsv,
    ExportText,
    /// Start editing the name in the list (the shell's own rename only works in Explorer).
    Rename,
    /// Content tab: replace the search text in the selected files.
    ReplaceSelected,
}

pub fn copy_text(text: &str) {
    if let Ok(mut c) = arboard::Clipboard::new() {
        let _ = c.set_text(text.to_string());
    }
}

#[cfg(windows)]
mod imp {
    use super::OwnCommand;
    use std::cell::RefCell;
    use windows::core::{Interface, PCSTR, PCWSTR, PSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, ILFindLastID, IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, RemoveWindowSubclass, SHBindToParent,
        SHParseDisplayName, SetWindowSubclass, ShellExecuteW, CMF_CANRENAME, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFO,
        CMINVOKECOMMANDINFOEX, GCS_VERBW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreatePopupMenu, DestroyMenu, GET_MENU_DEFAULT_ITEM_FLAGS, GetCursorPos, GetMenuDefaultItem, InsertMenuW, SetForegroundWindow, TrackPopupMenuEx, MF_BYPOSITION, MF_SEPARATOR,
        MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn com_init() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
    }

    pub fn open(path: &str) {
        com_init();
        // We run as administrator; a file opened directly would start its
        // program (Excel, an editor...) as administrator too. Ask the desktop
        // (Explorer, running with normal rights) to open it instead.
        if unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() } && unelevated::open(path).is_ok() {
            return;
        }
        let (verb, file) = (wide("open"), wide(path));
        unsafe {
            ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(file.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }

    /// "Open" through Explorer's own process (Raymond Chen's technique): the
    /// desktop folder view hands out IShellDispatch2, whose ShellExecute runs
    /// in Explorer with the user's normal rights.
    mod unelevated {
        use windows::core::{Interface, BSTR};
        use windows::Win32::System::Com::{CoCreateInstance, IDispatch, IServiceProvider, CLSCTX_LOCAL_SERVER};
        use windows::Win32::System::Variant::VARIANT;
        use windows::Win32::UI::Shell::{
            IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellView, IShellWindows, ShellWindows, SID_STopLevelBrowser, SVGIO_BACKGROUND,
            SWC_DESKTOP, SWFO_NEEDDISPATCH,
        };

        pub fn open(path: &str) -> windows::core::Result<()> {
            unsafe {
                let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
                let loc = VARIANT::from(0i32); // CSIDL_DESKTOP
                let empty = VARIANT::default();
                let mut hwnd = 0i32;
                let disp: IDispatch = windows.FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH)?;
                let sp: IServiceProvider = disp.cast()?;
                let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser)?;
                let view: IShellView = browser.QueryActiveShellView()?;
                let bg: IDispatch = view.GetItemObject(SVGIO_BACKGROUND)?;
                let folder_view: IShellFolderViewDual = bg.cast()?;
                let app: IShellDispatch2 = folder_view.Application()?.cast()?;
                app.ShellExecute(&BSTR::from(path), &VARIANT::from(""), &VARIANT::from(""), &VARIANT::from("open"), &VARIANT::from(1i32))
            }
        }
    }

    pub fn reveal(path: &str) {
        use std::os::windows::process::CommandExt;
        // raw_arg keeps the quotes exactly as explorer expects them.
        let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{path}\"")).spawn();
    }

    thread_local! {
        static ACTIVE: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
    }

    /// Forwards owner-drawn and submenu messages ("送る", icons) to the shell menu.
    unsafe extern "system" fn subclass(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
        if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
            let handled = ACTIVE.with(|a| {
                let a = a.borrow();
                let cm = a.as_ref()?;
                if let Ok(cm3) = cm.cast::<IContextMenu3>() {
                    let mut res = LRESULT(0);
                    if unsafe { cm3.HandleMenuMsg2(msg, wp, lp, Some(&mut res)) }.is_ok() {
                        return Some(res);
                    }
                } else if let Ok(cm2) = cm.cast::<IContextMenu2>() {
                    if unsafe { cm2.HandleMenuMsg(msg, wp, lp) }.is_ok() {
                        return Some(LRESULT(0));
                    }
                }
                None
            });
            if let Some(r) = handled {
                return r;
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
    }

    /// CMIC_MASK_UNICODE (not exported by the windows crate).
    const CMIC_MASK_UNICODE: u32 = 0x4000;
    const ID_OPEN: u32 = 1;
    const ID_FOLDER: u32 = 2;
    const ID_NAME: u32 = 3;
    const ID_PATH: u32 = 4;
    const ID_CSV: u32 = 5;
    const ID_TXT: u32 = 6;
    const ID_RENAME: u32 = 7;
    const ID_REPLACE: u32 = 8;
    const SHELL_FIRST: u32 = 1000;

    /// Show the menu at the mouse position. Must run on the window's UI thread.
    /// Shell commands run here; our own commands are returned to the caller.
    pub fn context_menu(hwnd_raw: isize, paths: &[String], content: bool) -> Option<OwnCommand> {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        com_init();
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
            let mut cm: Option<IContextMenu> = None;

            // The Explorer menu needs every item to share one folder; with mixed
            // folders it is built for the first item only.
            let first_parent = std::path::Path::new(&paths[0]).parent().map(|p| p.to_path_buf());
            let same_parent: Vec<&String> =
                paths.iter().filter(|p| std::path::Path::new(p.as_str()).parent().map(|x| x.to_path_buf()) == first_parent).take(256).collect();
            for p in &same_parent {
                let w = wide(p);
                let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
                if SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None).is_ok() && !pidl.is_null() {
                    pidls.push(pidl);
                }
            }
            if let Some(&first) = pidls.first() {
                if let Ok(folder) = SHBindToParent::<IShellFolder>(first, None) {
                    let children: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| ILFindLastID(p) as *const ITEMIDLIST).collect();
                    if let Ok(c) = folder.GetUIObjectOf::<IContextMenu>(hwnd, &children, None) {
                        if c.QueryContextMenu(menu, 0, SHELL_FIRST, 0x7FFF, if paths.len() == 1 { CMF_NORMAL | CMF_CANRENAME } else { CMF_NORMAL }).is_ok() {
                            cm = Some(c);
                        }
                    }
                }
            }

            // Our items, laid out like Everything: after the shell's bold
            // default item (usually 開く), or at the top when there is none.
            let has_default = cm.is_some() && GetMenuDefaultItem(menu, 1, GET_MENU_DEFAULT_ITEM_FLAGS(0)) != u32::MAX;
            let mut pos = if has_default { 1 } else { 0 };
            let mut add = |id: u32, text: &str| {
                let t = wide(text);
                let flags = if id == 0 { MF_BYPOSITION | MF_SEPARATOR } else { MF_BYPOSITION | MF_STRING };
                let _ = InsertMenuW(menu, pos, flags, id as usize, PCWSTR(if id == 0 { std::ptr::null() } else { t.as_ptr() }));
                pos += 1;
            };
            if !has_default {
                add(ID_OPEN, "開く(&O)");
            }
            add(ID_FOLDER, "フォルダを開く(&O)");
            add(0, "");
            add(ID_NAME, "名前をコピー");
            add(ID_PATH, "フルパスをクリップボードにコピー(&F)");
            if cm.is_none() && paths.len() == 1 {
                add(ID_RENAME, "名前の変更(&M)");
            }
            add(0, "");
            if content {
                add(ID_REPLACE, "選択行を置換…");
                add(0, "");
            }
            add(ID_CSV, "選択項目を CSV で書き出し…");
            add(ID_TXT, "選択項目をテキストで書き出し（フルパス）…");
            if cm.is_some() {
                add(0, "");
            }

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            ACTIVE.with(|a| *a.borrow_mut() = cm.clone());
            let _ = SetWindowSubclass(hwnd, Some(subclass), 0xFF5, 0);
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, pt.x, pt.y, hwnd, None).0 as u32;
            let _ = RemoveWindowSubclass(hwnd, Some(subclass), 0xFF5);
            ACTIVE.with(|a| *a.borrow_mut() = None);

            let mut own = None;
            match cmd {
                ID_OPEN => own = Some(OwnCommand::Open),
                ID_FOLDER => own = Some(OwnCommand::OpenFolder),
                ID_NAME => own = Some(OwnCommand::CopyName),
                ID_PATH => own = Some(OwnCommand::CopyPath),
                ID_CSV => own = Some(OwnCommand::ExportCsv),
                ID_TXT => own = Some(OwnCommand::ExportText),
                ID_RENAME => own = Some(OwnCommand::Rename),
                ID_REPLACE => own = Some(OwnCommand::ReplaceSelected),
                c if c >= SHELL_FIRST => {
                    if let Some(cm) = &cm {
                        let off = (c - SHELL_FIRST) as usize;
                        // The shell's own 開く would start the program as administrator.
                        let mut verb = [0u16; 64];
                        let verb = if cm.GetCommandString(off, GCS_VERBW, None, PSTR(verb.as_mut_ptr().cast()), verb.len() as u32).is_ok() {
                            String::from_utf16_lossy(&verb[..verb.iter().position(|&c| c == 0).unwrap_or(0)])
                        } else {
                            String::new()
                        };
                        let is_open = verb.eq_ignore_ascii_case("open") && windows::Win32::UI::Shell::IsUserAnAdmin().as_bool();
                        // The shell's 名前の変更 does nothing outside Explorer: edit in our list instead.
                        let is_rename = verb.eq_ignore_ascii_case("rename");
                        if is_open || is_rename {
                            own = Some(if is_rename { OwnCommand::Rename } else { OwnCommand::Open });
                            let _ = DestroyMenu(menu);
                            for p in pidls {
                                CoTaskMemFree(Some(p as *const core::ffi::c_void));
                            }
                            return own;
                        }
                        let info = CMINVOKECOMMANDINFOEX {
                            cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                            fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                            hwnd,
                            lpVerb: PCSTR(off as *const u8),
                            lpVerbW: PCWSTR(off as *const u16),
                            nShow: SW_SHOWNORMAL.0,
                            ptInvoke: pt,
                            ..Default::default()
                        };
                        let _ = cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
                    }
                }
                _ => {}
            }
            let _ = DestroyMenu(menu);
            for p in pidls {
                CoTaskMemFree(Some(p as *const core::ffi::c_void));
            }
            own
        }
    }
}

/// Explorer's keyboard commands on a selection: Ctrl+C / Ctrl+X put the
/// files themselves on the clipboard, Delete / Shift+Delete go through the
/// Windows file operation (its own confirmations, recycle bin, progress).
#[cfg(windows)]
pub mod fileops {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HANDLE, HWND, POINT};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, IDataObject, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHMultiFileProperties, SHParseDisplayName, BHID_DataObject, DROPFILES, FILEOPERATION_FLAGS, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_WANTNUKEWARNING,
    };

    /// Files on the clipboard, as Explorer puts them: paste in Explorer copies
    /// (or moves, when `cut`).
    pub fn set_clipboard_files(hwnd_raw: isize, paths: &[String], cut: bool) -> Result<(), String> {
        // DROPFILES header, then each path in UTF-16 with a NUL, then a final NUL.
        let mut wide: Vec<u16> = Vec::new();
        for p in paths {
            wide.extend(p.encode_utf16());
            wide.push(0);
        }
        wide.push(0);
        let header = std::mem::size_of::<DROPFILES>();
        unsafe {
            let size = header + wide.len() * 2;
            let h = GlobalAlloc(GMEM_MOVEABLE, size).map_err(|e| e.to_string())?;
            let ptr = GlobalLock(h) as *mut u8;
            if ptr.is_null() {
                return Err("clipboard memory".into());
            }
            let df = DROPFILES { pFiles: header as u32, pt: POINT::default(), fNC: false.into(), fWide: true.into() };
            std::ptr::write_unaligned(ptr as *mut DROPFILES, df);
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(header), wide.len() * 2);
            let _ = GlobalUnlock(h);

            let effect = GlobalAlloc(GMEM_MOVEABLE, 4).map_err(|e| e.to_string())?;
            let ep = GlobalLock(effect) as *mut u32;
            if !ep.is_null() {
                // DROPEFFECT_MOVE = 2 (cut), DROPEFFECT_COPY = 1.
                *ep = if cut { 2 } else { 1 };
            }
            let _ = GlobalUnlock(effect);

            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(Some(HWND(hwnd_raw as *mut core::ffi::c_void))).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            if !opened {
                return Err("クリップボードを開けませんでした".into());
            }
            let _ = EmptyClipboard();
            let r = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h.0)));
            let fmt = RegisterClipboardFormatW(w!("Preferred DropEffect"));
            let _ = SetClipboardData(fmt, Some(HANDLE(effect.0)));
            let _ = CloseClipboard();
            r.map(|_| ()).map_err(|e| e.to_string())
        }
    }

    fn item_array(paths: &[String]) -> Option<(IShellItemArray, Vec<*mut ITEMIDLIST>)> {
        unsafe {
            let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
            for p in paths {
                let w: Vec<u16> = p.encode_utf16().chain(Some(0)).collect();
                let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
                if SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None).is_ok() && !pidl.is_null() {
                    pidls.push(pidl);
                }
            }
            let ids: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const ITEMIDLIST).collect();
            match SHCreateShellItemArrayFromIDLists(&ids) {
                Ok(a) if !ids.is_empty() => Some((a, pidls)),
                _ => {
                    free(pidls);
                    None
                }
            }
        }
    }

    fn free(pidls: Vec<*mut ITEMIDLIST>) {
        for p in pidls {
            unsafe { CoTaskMemFree(Some(p as *const core::ffi::c_void)) };
        }
    }

    /// Delete like Explorer: to the recycle bin, or for good with `permanent`
    /// (Shift+Delete). Windows asks for confirmation as it does in Explorer.
    /// Blocks until done; call from a worker thread. Returns false if the user
    /// cancelled or nothing was deleted.
    pub fn delete(hwnd_raw: isize, paths: &[String], permanent: bool) -> Result<bool, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
            let _ = op.SetOwnerWindow(HWND(hwnd_raw as *mut core::ffi::c_void));
            let flags = if permanent { FOF_WANTNUKEWARNING } else { FILEOPERATION_FLAGS(FOF_ALLOWUNDO.0 | FOFX_RECYCLEONDELETE.0 | FOF_WANTNUKEWARNING.0) };
            op.SetOperationFlags(flags).map_err(|e| e.to_string())?;
            let Some((arr, pidls)) = item_array(paths) else { return Err("項目が見つかりません".into()) };
            let r = op.DeleteItems(&arr).and_then(|_| op.PerformOperations());
            free(pidls);
            let aborted = op.GetAnyOperationsAborted().map(|b| b.as_bool()).unwrap_or(false);
            match r {
                Ok(()) => Ok(!aborted),
                // Cancelled in the confirmation: not an error.
                Err(e) if e.code().0 as u32 == 0x8007_04C7 => Ok(false),
                Err(e) => Err(e.message().to_string()),
            }
        }
    }

    /// The Properties window of the items (Alt+Enter). Call on the UI thread.
    pub fn properties(paths: &[String]) {
        unsafe {
            if let Some((arr, pidls)) = item_array(paths) {
                if let Ok(data) = arr.BindToHandler::<_, IDataObject>(None::<&windows::Win32::System::Com::IBindCtx>, &BHID_DataObject) {
                    let _ = SHMultiFileProperties(&data, 0);
                }
                free(pidls);
            }
        }
    }
}

#[cfg(not(windows))]
pub mod fileops {
    pub fn set_clipboard_files(_hwnd: isize, _paths: &[String], _cut: bool) -> Result<(), String> {
        Err("Windows only".into())
    }
    pub fn delete(_hwnd: isize, _paths: &[String], _permanent: bool) -> Result<bool, String> {
        Err("Windows only".into())
    }
    pub fn properties(_paths: &[String]) {}
}

#[cfg(windows)]
mod drag {
    use std::sync::Once;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
    use windows::Win32::System::Ole::{IDropSource, OleInitialize, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{SHCreateShellItemArrayFromIDLists, SHDoDragDrop, SHParseDisplayName, BHID_DataObject};

    static OLE: Once = Once::new();

    /// Drag files out to Explorer, the desktop or another app, exactly like
    /// dragging from Explorer: same volume moves, other volume copies, Shift and
    /// Ctrl change it. Must run on the window's UI thread while the button is down.
    pub fn drag_out(hwnd_raw: isize, paths: &[String]) {
        let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
        unsafe {
            // Drag and drop needs OLE (not just COM) on this thread.
            OLE.call_once(|| {
                let _ = OleInitialize(None);
            });
            let mut pidls: Vec<*mut ITEMIDLIST> = Vec::new();
            for p in paths {
                let w: Vec<u16> = p.encode_utf16().chain(Some(0)).collect();
                let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
                if SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None).is_ok() && !pidl.is_null() {
                    pidls.push(pidl);
                }
            }
            if !pidls.is_empty() {
                // A shell item array takes absolute IDs, so items may come from
                // different folders (like Explorer's own search results).
                let items: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const ITEMIDLIST).collect();
                if let Ok(arr) = SHCreateShellItemArrayFromIDLists(&items) {
                    if let Ok(data) = arr.BindToHandler::<_, IDataObject>(None::<&windows::Win32::System::Com::IBindCtx>, &BHID_DataObject) {
                        // The shell supplies the drag image and the default drop source.
                        let _ = SHDoDragDrop(Some(hwnd), &data, None::<&IDropSource>, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK);
                    }
                }
            }
            for p in pidls {
                CoTaskMemFree(Some(p as *const core::ffi::c_void));
            }
        }
    }
}

#[cfg(windows)]
pub use drag::drag_out;

#[cfg(not(windows))]
pub fn drag_out(_hwnd: isize, _paths: &[String]) {}

#[cfg(not(windows))]
mod imp {
    use super::OwnCommand;

    pub fn open(path: &str) {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }

    pub fn reveal(path: &str) {
        let dir = std::path::Path::new(path).parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }

    pub fn context_menu(_hwnd: isize, _paths: &[String], _content: bool) -> Option<OwnCommand> {
        None
    }
}

pub use imp::{context_menu, open, reveal};
