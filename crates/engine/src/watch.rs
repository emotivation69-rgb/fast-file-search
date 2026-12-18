//! Real-time updates: the OS reports which folders changed (ReadDirectoryChangesW
//! on Windows, which works for local drives and SMB shares without admin
//! rights), and only those folders are listed again and patched into a new
//! segment. A full rescan is needed only when the OS buffer overflowed.

use crate::cancel::CancelToken;
use crate::fsys::ATTR_REPARSE;
use crate::scan::{join, norm, CompiledExclusions};
use crate::segment::{fold, RawEntry, Segment, ATTR_DIR, NO_PARENT, SEP};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub enum WatchEvent {
    /// Folders (full paths) whose direct contents changed.
    Changed(Vec<String>),
    /// Too many changes at once: the folder tree must be scanned again.
    Overflow,
}

/// Block, calling `on_event` for every batch of changes below `root`, until
/// `cancel` is set (Ok) or watching fails (Err, e.g. the share went away).
pub fn watch(root: &str, cancel: &CancelToken, on_event: &mut dyn FnMut(WatchEvent)) -> std::io::Result<()> {
    imp::watch(root, cancel, on_event)
}

/// Children of every entry, as one flat array (CSR): children of `p` are
/// `kids[start[p]..start[p + 1]]`.
struct Children {
    start: Vec<u32>,
    kids: Vec<u32>,
}

impl Children {
    fn new(seg: &Segment) -> Self {
        let n = seg.len();
        let mut start = vec![0u32; n + 1];
        for i in 1..n {
            let p = seg.parent[i];
            if p != NO_PARENT {
                start[p as usize + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut fill = start.clone();
        let mut kids = vec![0u32; start[n] as usize];
        for i in 1..n {
            let p = seg.parent[i];
            if p != NO_PARENT {
                kids[fill[p as usize] as usize] = i as u32;
                fill[p as usize] += 1;
            }
        }
        Children { start, kids }
    }

    fn of(&self, p: usize) -> &[u32] {
        &self.kids[self.start[p] as usize..self.start[p + 1] as usize]
    }
}

/// Index of the deepest existing entry on the way to `path` (the root if
/// nothing deeper matches). `None` if `path` is not below the segment's root.
fn resolve(seg: &Segment, ch: &Children, path: &str) -> Option<usize> {
    let root = norm(&seg.root);
    let p = norm(path);
    let rest = if p == root {
        ""
    } else {
        let prefix = if root.ends_with(SEP) { root.clone() } else { format!("{root}{SEP}") };
        p.strip_prefix(&prefix)?
    };
    let mut cur = 0usize;
    for comp in rest.split(SEP).filter(|c| !c.is_empty()) {
        match ch.of(cur).iter().find(|&&k| seg.folded_name(k as usize) == comp && seg.is_dir(k as usize)) {
            Some(&k) => cur = k as usize,
            None => break, // new folder: list its nearest existing parent instead
        }
    }
    Some(cur)
}

enum Add {
    Entry { parent: u32, entry: RawEntry, sub: Option<Segment> },
}

/// Apply changes in `dirs` to `old`. Each folder is listed again (not
/// recursively); new subfolders are scanned whole through `scan_dir`.
/// Returns `None` when nothing differs.
/// `old` without the entries that `excl` leaves out (and everything under
/// them), or `None` when nothing is excluded. Applied whenever exclusions
/// change, so they take effect at once, without waiting for a rescan.
pub fn prune(old: &Segment, excl: &CompiledExclusions) -> Option<Segment> {
    let n = old.len();
    let mut removed = vec![false; n];
    let mut any = false;
    for i in 1..n {
        let p = old.parent[i];
        if p != NO_PARENT && removed[p as usize] {
            removed[i] = true;
            continue;
        }
        let e = RawEntry { name: old.name(i).to_string(), size: old.size[i], modified: old.modified[i], created: old.created[i], attrs: old.attrs[i] };
        let full = if old.is_dir(i) { old.full_path(i) } else { String::new() };
        if excl.excluded(&e, &full) {
            removed[i] = true;
            any = true;
        }
    }
    if !any {
        return None;
    }
    let mut seg = Segment { root: old.root.clone(), scanned_at: old.scanned_at, ..Default::default() };
    let mut new_id = vec![NO_PARENT; n];
    for i in 0..n {
        if removed[i] {
            continue;
        }
        let p = old.parent[i];
        let np = if p == NO_PARENT { NO_PARENT } else { new_id[p as usize] };
        new_id[i] = seg.push_from(old, i, np, None);
    }
    Some(seg)
}

pub fn patch(old: &Segment, dirs: &[String], excl: &CompiledExclusions, list: &dyn Fn(&str) -> std::io::Result<Vec<RawEntry>>, scan_dir: &dyn Fn(&str) -> Option<Segment>) -> Option<Segment> {
    let ch = Children::new(old);
    let mut targets: Vec<usize> = dirs.iter().filter(|d| !excl.root_excluded(d)).filter_map(|d| resolve(old, &ch, d)).collect();
    targets.sort_unstable();
    targets.dedup();

    let n = old.len();
    let mut removed = vec![false; n];
    let mut meta: HashMap<usize, RawEntry> = HashMap::new();
    let mut adds: Vec<Add> = Vec::new();
    for &d in &targets {
        if !old.is_dir(d) {
            continue;
        }
        let path = old.full_path(d);
        let Ok(listing) = list(&path) else { continue }; // gone: its parent's listing removes it
        let existing: HashMap<&str, usize> = ch.of(d).iter().map(|&k| (old.name(k as usize), k as usize)).collect();
        let mut seen: HashSet<usize> = HashSet::new();
        for e in listing {
            let full = join(&path, &e.name);
            if excl.excluded(&e, &full) {
                continue;
            }
            let is_dir = e.attrs & ATTR_DIR != 0;
            match existing.get(e.name.as_str()) {
                Some(&k) if old.is_dir(k) == is_dir => {
                    seen.insert(k);
                    let same = old.size[k] == e.size && old.modified[k] == e.modified && old.created[k] == e.created && old.attrs[k] == e.attrs;
                    if !same {
                        meta.insert(k, e);
                    }
                }
                _ => {
                    let sub = if is_dir && e.attrs & ATTR_REPARSE == 0 { scan_dir(&full) } else { None };
                    adds.push(Add::Entry { parent: d as u32, entry: e, sub });
                }
            }
        }
        for &k in ch.of(d) {
            if !seen.contains(&(k as usize)) {
                removed[k as usize] = true;
            }
        }
    }
    if adds.is_empty() && meta.is_empty() && !removed.iter().any(|&r| r) {
        return None;
    }

    // Parents always come before their children, so one pass spreads removals.
    for i in 1..n {
        let p = old.parent[i];
        if p != NO_PARENT && removed[p as usize] {
            removed[i] = true;
        }
    }
    let mut seg = Segment { root: old.root.clone(), scanned_at: old.scanned_at, ..Default::default() };
    let mut new_id = vec![NO_PARENT; n];
    for i in 0..n {
        if removed[i] {
            continue;
        }
        let p = old.parent[i];
        let np = if p == NO_PARENT { NO_PARENT } else { new_id[p as usize] };
        new_id[i] = seg.push_from(old, i, np, meta.get(&i));
    }
    for Add::Entry { parent, entry, sub } in adds {
        let np = new_id[parent as usize];
        if np == NO_PARENT {
            continue;
        }
        let id = seg.push(np, &entry);
        if let Some(sub) = sub {
            let mut map = vec![NO_PARENT; sub.len()];
            map[0] = id;
            for j in 1..sub.len() {
                let sp = sub.parent[j];
                if sp == NO_PARENT || map[sp as usize] == NO_PARENT {
                    continue;
                }
                map[j] = seg.push_from(&sub, j, map[sp as usize], None);
            }
        }
    }
    Some(seg)
}

/// Folder part of a path relative to the watched root ("" = the root).
pub fn parent_of(rel: &str) -> &str {
    match rel.rfind(['\\', '/']) {
        Some(p) => &rel[..p],
        None => "",
    }
}

/// Full path of a changed folder from the root and a relative file path.
pub fn changed_dir(root: &str, rel_file: &str) -> String {
    let parent = parent_of(rel_file);
    if parent.is_empty() {
        root.to_string()
    } else {
        join(root, parent)
    }
}

/// Folded, for de-duplicating change batches.
pub fn dir_key(p: &str) -> String {
    fold(p)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, INVALID_HANDLE_VALUE, WAIT_TIMEOUT};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::CreateEventW;
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};

    struct Handle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn long(p: &str) -> Vec<u16> {
        let p = p.replace('/', "\\");
        let l = if p.starts_with(r"\\?\") {
            p
        } else if let Some(rest) = p.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{rest}")
        } else {
            format!(r"\\?\{p}")
        };
        l.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn watch(root: &str, cancel: &CancelToken, on_event: &mut dyn FnMut(WatchEvent)) -> io::Result<()> {
        let path = long(root);
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let h = Handle(h);
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err(io::Error::last_os_error());
        }
        let ev = Handle(ev);
        // 64 KB: the most a network share can return in one notification.
        let mut buf = vec![0u32; 16 * 1024];
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_CREATION
            | FILE_NOTIFY_CHANGE_ATTRIBUTES;
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = ev.0;
            let ok = unsafe { ReadDirectoryChangesW(h.0, buf.as_mut_ptr().cast(), (buf.len() * 4) as u32, 1, filter, std::ptr::null_mut(), &mut ov, None) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut got = 0u32;
            loop {
                let r = unsafe { GetOverlappedResultEx(h.0, &ov, &mut got, 500, 0) };
                if r != 0 {
                    break;
                }
                let err = unsafe { GetLastError() };
                if err == WAIT_TIMEOUT {
                    if cancel.is_cancelled() {
                        unsafe {
                            CancelIoEx(h.0, &ov);
                            GetOverlappedResult(h.0, &ov, &mut got, 1);
                        }
                        return Ok(());
                    }
                    continue;
                }
                if err == ERROR_NOTIFY_ENUM_DIR {
                    got = 0;
                    break;
                }
                if err == ERROR_OPERATION_ABORTED && cancel.is_cancelled() {
                    return Ok(());
                }
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            if got == 0 {
                on_event(WatchEvent::Overflow);
                continue;
            }
            let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), got as usize) };
            let mut dirs: Vec<String> = Vec::new();
            let mut seen = HashSet::new();
            let mut off = 0usize;
            loop {
                let rd = |o: usize| u32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
                if off + 12 > bytes.len() {
                    break;
                }
                let next = rd(off) as usize;
                let len = rd(off + 8) as usize;
                let name_bytes = &bytes[(off + 12).min(bytes.len())..(off + 12 + len).min(bytes.len())];
                let units: Vec<u16> = name_bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let rel = String::from_utf16_lossy(&units);
                let d = changed_dir(root, &rel);
                if seen.insert(dir_key(&d)) {
                    dirs.push(d);
                }
                if next == 0 {
                    break;
                }
                off += next;
            }
            if !dirs.is_empty() {
                on_event(WatchEvent::Changed(dirs));
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    /// No change notifications here (tests drive [`patch`] directly).
    pub fn watch(_root: &str, cancel: &CancelToken, _on_event: &mut dyn FnMut(WatchEvent)) -> std::io::Result<()> {
        while !cancel.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsys;
    use crate::scan::{self, ScanOptions, ScanOutcome, ScanProgress};
    use std::sync::Arc;

    fn full_scan(root: &str) -> Segment {
        let opts = ScanOptions { root: root.into(), include_subfolders: true, threads: 2, timeout: None, probe_timeout: None, exclusions: CompiledExclusions::default() };
        match scan::scan(&opts, &CancelToken::new(), Arc::new(ScanProgress::default()), &|_| {}) {
            ScanOutcome::Complete { segment, .. } => segment,
            o => panic!("{o:?}"),
        }
    }

    fn paths(s: &Segment) -> Vec<String> {
        let mut v: Vec<String> = (1..s.len()).map(|i| format!("{}{}", s.full_path(i), if s.is_dir(i) { "/" } else { "" })).collect();
        v.sort();
        v
    }

    #[test]
    fn patches_match_a_full_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let p = |r: &str| dir.path().join(r);
        std::fs::create_dir_all(p("a/b")).unwrap();
        std::fs::write(p("a/one.txt"), "1").unwrap();
        std::fs::write(p("a/b/two.txt"), "2").unwrap();
        std::fs::write(p("gone.txt"), "x").unwrap();
        std::fs::create_dir_all(p("old/deep")).unwrap();
        std::fs::write(p("old/deep/f.txt"), "x").unwrap();
        let before = full_scan(&root);

        // Changes: add a file, grow a file, delete a file, delete a tree, add a tree.
        std::fs::write(p("a/new.txt"), "new").unwrap();
        std::fs::write(p("a/one.txt"), "1111").unwrap();
        std::fs::remove_file(p("gone.txt")).unwrap();
        std::fs::remove_dir_all(p("old")).unwrap();
        std::fs::create_dir_all(p("fresh/x")).unwrap();
        std::fs::write(p("fresh/x/y.txt"), "y").unwrap();

        let dirs = vec![p("a").to_string_lossy().to_string(), root.clone(), p("fresh/x").to_string_lossy().to_string()];
        let after = patch(&before, &dirs, &CompiledExclusions::default(), &|d| fsys::list_dir(d), &|d| Some(full_scan(d))).unwrap();
        assert_eq!(paths(&after), paths(&full_scan(&root)));
        let one = (0..after.len()).find(|&i| after.name(i) == "one.txt").unwrap();
        assert_eq!(after.size[one], 4);
        assert_eq!(after.scanned_at, before.scanned_at);
        // Child counts are rebuilt.
        let a = (0..after.len()).find(|&i| after.name(i) == "a").unwrap();
        assert_eq!(after.child_count[a], 3);

        // Nothing changed: the same entries again. (NTFS may still update a
        // folder's time or a size in its directory listing a moment later, so
        // a second patch can legitimately refresh metadata.)
        if let Some(again) = patch(&after, &dirs, &CompiledExclusions::default(), &|d| fsys::list_dir(d), &|d| Some(full_scan(d))) {
            assert_eq!(paths(&again), paths(&after));
        }
    }

    #[test]
    fn changed_dir_paths() {
        assert_eq!(changed_dir("/r", "a.txt"), "/r");
        assert_eq!(changed_dir("/r", "x/y/a.txt"), join("/r", "x/y"));
}
}

#[cfg(test)]
mod stress {
    use super::*;
    use crate::cancel::CancelToken;
    use crate::fsys;
    use crate::scan::{self, ScanOptions, ScanOutcome, ScanProgress};
    use std::sync::Arc;

    fn full_scan(root: &str) -> Segment {
        let opts = ScanOptions { root: root.into(), include_subfolders: true, threads: 2, timeout: None, probe_timeout: None, exclusions: CompiledExclusions::default() };
        match scan::scan(&opts, &CancelToken::new(), Arc::new(ScanProgress::default()), &|_| {}) {
            ScanOutcome::Complete { segment, .. } => segment,
            o => panic!("{o:?}"),
        }
    }

    fn check(s: &Segment) {
        for i in 1..s.len() {
            assert!((s.parent[i] as usize) < i, "parent after child at {i}");
            assert!(s.is_dir(s.parent[i] as usize));
            let _ = (s.full_path(i), s.folder_path(i), s.ext(i));
        }
        for i in 0..s.len() {
            let n = (1..s.len()).filter(|&j| s.parent[j] as usize == i).count() as u32;
            assert_eq!(s.child_count[i], n);
        }
    }

    fn paths(s: &Segment) -> Vec<String> {
        let mut v: Vec<String> = (1..s.len()).map(|i| s.full_path(i)).collect();
        v.sort();
        v
    }

    #[test]
    fn random_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        let mut seg = full_scan(&root);
        let mut x: u64 = 12345;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for round in 0..300 {
            let mut changed = Vec::new();
            for _ in 0..1 + rnd(4) {
                let all: Vec<std::path::PathBuf> = walk(dir.path());
                let dirs: Vec<&std::path::PathBuf> = all.iter().filter(|p| p.is_dir()).collect();
                let base = if dirs.is_empty() || rnd(3) == 0 { dir.path().to_path_buf() } else { dirs[rnd(dirs.len() as u64) as usize].clone() };
                match rnd(6) {
                    0 | 1 => {
                        let p = base.join(format!("f{}_{round}.txt", rnd(5)));
                        std::fs::write(&p, vec![b'x'; rnd(100) as usize]).unwrap();
                        changed.push(base.clone());
                    }
                    2 => {
                        let p = base.join(format!("d{}_{round}", rnd(5)));
                        std::fs::create_dir_all(p.join("in")).unwrap();
                        std::fs::write(p.join("in").join("C225w.txt"), "y").unwrap();
                        changed.push(base.clone());
                        if rnd(2) == 0 {
                            changed.push(p.join("in")); // inner change also reported
                        }
                    }
                    3 if !all.is_empty() => {
                        let p = &all[rnd(all.len() as u64) as usize];
                        if p.is_dir() { std::fs::remove_dir_all(p).ok(); } else { std::fs::remove_file(p).ok(); }
                        changed.push(p.parent().unwrap().to_path_buf());
                    }
                    4 if !all.is_empty() => {
                        let p = &all[rnd(all.len() as u64) as usize];
                        let to = p.with_file_name(format!("ren{round}"));
                        if std::fs::rename(p, &to).is_ok() {
                            changed.push(p.parent().unwrap().to_path_buf());
                        }
                    }
                    _ => {}
                }
            }
            let dirs: Vec<String> = changed.iter().map(|p| p.to_string_lossy().to_string()).collect();
            if let Some(n) = patch(&seg, &dirs, &CompiledExclusions::default(), &|d| fsys::list_dir(d), &|d| Some(full_scan(d))) {
                seg = n;
            }
            check(&seg);
            assert_eq!(paths(&seg), paths(&full_scan(&root)), "round {round}");
        }
    }

    fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(p).unwrap().flatten() {
            let q = e.path();
            if q.is_dir() {
                out.extend(walk(&q));
            }
            out.push(q);
        }
        out
    }
}
