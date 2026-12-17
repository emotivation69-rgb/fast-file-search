//! Parallel crawler with timeouts for network shares.
//!
//! Workers list directories; a single collector thread owns the segment being
//! built and assigns ids. A watchdog abandons any listing that runs past the
//! timeout (asks the OS to cancel the blocked call, and starts a replacement
//! worker), so one hung SMB folder never stalls the scan, the search or the UI.

use crate::cancel::CancelToken;
use crate::config::{expand_env, is_unc, Exclusions};
use crate::fsys::{self, ATTR_REPARSE};
use crate::segment::{fold, RawEntry, Segment, ATTR_DIR, ATTR_HIDDEN, ATTR_SYSTEM, SEP};
use crate::wildcard;
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub root: String,
    pub include_subfolders: bool,
    pub threads: usize,
    /// `Some` for network roots: listings slower than this are abandoned.
    pub timeout: Option<Duration>,
    /// `Some` for network roots: TCP 445 probe before crawling.
    pub probe_timeout: Option<Duration>,
    pub exclusions: CompiledExclusions,
}

#[derive(Debug, Default)]
pub struct ScanProgress {
    pub dirs_done: AtomicU64,
    pub entries: AtomicU64,
    pub skipped: AtomicU64,
    pub current: Mutex<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SkipReason {
    Timeout,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct SkipRecord {
    pub path: String,
    pub reason: SkipReason,
}

#[derive(Debug)]
pub enum ScanOutcome {
    /// `degraded` means some folders timed out or the connection failed part
    /// way; the caller should keep the previous complete segment if it has one.
    Complete { segment: Segment, degraded: bool },
    Cancelled,
    Offline(String),
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct CompiledExclusions {
    hidden: bool,
    system: bool,
    folders: Vec<String>,
    patterns: Vec<String>,
}

impl CompiledExclusions {
    pub fn new(e: &Exclusions) -> Self {
        CompiledExclusions {
            hidden: e.exclude_hidden,
            system: e.exclude_system,
            folders: e.folders.iter().map(|f| norm(&expand_env(f))).filter(|f| !f.is_empty()).collect(),
            patterns: e.patterns.iter().map(|p| fold(p.trim())).filter(|p| !p.is_empty()).collect(),
        }
    }

    /// Whether `entry`, whose full path is `full`, is left out of the index.
    pub fn excluded(&self, entry: &RawEntry, full: &str) -> bool {
        if self.hidden && entry.attrs & ATTR_HIDDEN != 0 {
            return true;
        }
        if self.system && entry.attrs & ATTR_SYSTEM != 0 {
            return true;
        }
        if !self.patterns.is_empty() {
            let n = fold(&entry.name);
            if self.patterns.iter().any(|p| wildcard::matches(p, &n)) {
                return true;
            }
        }
        if entry.attrs & ATTR_DIR != 0 && !self.folders.is_empty() {
            let f = norm(full);
            if self.folders.iter().any(|x| *x == f) {
                return true;
            }
        }
        false
    }

    /// The root itself may sit inside an excluded folder.
    pub fn root_excluded(&self, root: &str) -> bool {
        let r = norm(root);
        self.folders.iter().any(|x| r == *x || r.starts_with(&format!("{x}{SEP}")))
    }
}

/// Folded path with one separator style and no trailing separator.
pub fn norm(p: &str) -> String {
    let s: String = p.chars().map(|c| if c == '/' || c == '\\' { SEP } else { c }).collect();
    fold(s.trim_end_matches(SEP))
}

pub fn join(dir: &str, name: &str) -> String {
    let mut s = String::with_capacity(dir.len() + name.len() + 1);
    s.push_str(dir.trim_end_matches(['\\', '/']));
    s.push(SEP);
    s.push_str(name);
    s
}

/// Host part of `\\host\share`.
pub fn unc_host(p: &str) -> Option<&str> {
    if !is_unc(p) {
        return None;
    }
    p[2..].split(['\\', '/']).next().filter(|h| !h.is_empty())
}

/// TCP connect to port 445 with a short timeout: fails fast for an offline NAS
/// instead of letting the first SMB call wait for tens of seconds.
pub fn probe_smb(host: &str, timeout: Duration) -> Result<(), String> {
    let addrs: Vec<_> = (host, 445u16).to_socket_addrs().map_err(|e| format!("{host}: {e}"))?.collect();
    let mut last = format!("{host}: no address");
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(_) => return Ok(()),
            Err(e) => last = format!("{host}: {e}"),
        }
    }
    Err(last)
}

struct Task {
    id: u32,
    path: String,
    /// Set by whoever finishes this task first: the worker or the watchdog.
    claimed: Arc<AtomicBool>,
}

enum Msg {
    Listed { parent: u32, path: String, children: Vec<RawEntry> },
    Skipped { path: String, reason: SkipReason },
}

/// What a worker is doing right now, for the watchdog.
#[derive(Default)]
struct Slot {
    busy_since_ms: AtomicU64, // 0 = idle
    tid: AtomicU32,
    claimed: Mutex<Option<(Arc<AtomicBool>, String)>>,
    abandoned: AtomicBool,
}

struct Shared {
    tasks: Receiver<Task>,
    results: Sender<Msg>,
    cancel: CancelToken,
    progress: Arc<ScanProgress>,
    started: Instant,
    slots: Mutex<Vec<Arc<Slot>>>,
    live_workers: AtomicUsize,
}

fn spawn_worker(shared: &Arc<Shared>) {
    let slot = Arc::new(Slot::default());
    shared.slots.lock().push(slot.clone());
    shared.live_workers.fetch_add(1, Ordering::SeqCst);
    let sh = shared.clone();
    std::thread::Builder::new()
        .name("ffs-scan".into())
        .spawn(move || {
            slot.tid.store(fsys::current_thread_id(), Ordering::SeqCst);
            while let Ok(task) = sh.tasks.recv() {
                if sh.cancel.is_cancelled() {
                    if !task.claimed.swap(true, Ordering::SeqCst) {
                        let _ = sh.results.send(Msg::Skipped { path: task.path, reason: SkipReason::Error("cancelled".into()) });
                    }
                    continue;
                }
                *slot.claimed.lock() = Some((task.claimed.clone(), task.path.clone()));
                slot.busy_since_ms.store(sh.started.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
                *sh.progress.current.lock() = task.path.clone();
                let res = fsys::list_dir(&task.path);
                slot.busy_since_ms.store(0, Ordering::SeqCst);
                *slot.claimed.lock() = None;
                if task.claimed.swap(true, Ordering::SeqCst) {
                    // The watchdog gave up on this listing and replaced us.
                    break;
                }
                let msg = match res {
                    Ok(children) => Msg::Listed { parent: task.id, path: task.path, children },
                    Err(e) => Msg::Skipped { path: task.path, reason: SkipReason::Error(e.to_string()) },
                };
                if sh.results.send(msg).is_err() {
                    break;
                }
                if slot.abandoned.load(Ordering::SeqCst) {
                    break;
                }
            }
            sh.live_workers.fetch_sub(1, Ordering::SeqCst);
        })
        .expect("spawn scan worker");
}

/// Scan one root. Blocks the calling thread (run it on a scan thread).
pub fn scan(opts: &ScanOptions, cancel: &CancelToken, progress: Arc<ScanProgress>, on_skip: &(dyn Fn(SkipRecord) + Sync)) -> ScanOutcome {
    if let (Some(pt), Some(host)) = (opts.probe_timeout, unc_host(&opts.root)) {
        if let Err(e) = probe_smb(host, pt) {
            return ScanOutcome::Offline(e);
        }
    }
    if opts.exclusions.root_excluded(&opts.root) {
        return ScanOutcome::Failed("root is inside an excluded folder".into());
    }

    let (task_tx, task_rx) = unbounded::<Task>();
    let (res_tx, res_rx) = unbounded::<Msg>();
    let shared = Arc::new(Shared {
        tasks: task_rx,
        results: res_tx,
        cancel: cancel.clone(),
        progress: progress.clone(),
        started: Instant::now(),
        slots: Mutex::new(Vec::new()),
        live_workers: AtomicUsize::new(0),
    });
    for _ in 0..opts.threads.max(1) {
        spawn_worker(&shared);
    }

    let done = Arc::new(AtomicBool::new(false));
    let watchdog = opts.timeout.map(|limit| {
        let sh = shared.clone();
        let done = done.clone();
        std::thread::Builder::new()
            .name("ffs-watchdog".into())
            .spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                    let now = sh.started.elapsed().as_millis() as u64 + 1;
                    let slots: Vec<Arc<Slot>> = sh.slots.lock().clone();
                    for slot in slots {
                        let since = slot.busy_since_ms.load(Ordering::SeqCst);
                        if since == 0 || slot.abandoned.load(Ordering::SeqCst) || now - since < limit.as_millis() as u64 {
                            continue;
                        }
                        let Some((claimed, path)) = slot.claimed.lock().clone() else { continue };
                        if claimed.swap(true, Ordering::SeqCst) {
                            continue;
                        }
                        slot.abandoned.store(true, Ordering::SeqCst);
                        fsys::cancel_thread_io(slot.tid.load(Ordering::SeqCst));
                        let _ = sh.results.send(Msg::Skipped { path, reason: SkipReason::Timeout });
                        spawn_worker(&sh);
                    }
                    sh.slots.lock().retain(|s| !s.abandoned.load(Ordering::SeqCst));
                }
            })
            .expect("spawn watchdog")
    });

    // Collector: this thread.
    let mut seg = Segment::new(&opts.root);
    let mut pending: usize = 1;
    let mut degraded = false;
    let root_path = opts.root.clone();
    let _ = task_tx.send(Task { id: 0, path: root_path, claimed: Arc::new(AtomicBool::new(false)) });
    while pending > 0 {
        if cancel.is_cancelled() {
            // Do not wait for listings still in flight (a hung share could hold
            // them for the whole timeout); their results are simply dropped.
            break;
        }
        let msg = match res_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(m) => m,
            Err(_) => continue,
        };
        match msg {
            Msg::Listed { parent, path, children } => {
                for c in children {
                    let full = join(&path, &c.name);
                    if opts.exclusions.excluded(&c, &full) {
                        continue;
                    }
                    let id = seg.push(parent, &c);
                    let recurse = c.attrs & ATTR_DIR != 0 && c.attrs & ATTR_REPARSE == 0 && opts.include_subfolders;
                    if recurse && !cancel.is_cancelled() {
                        pending += 1;
                        let _ = task_tx.send(Task { id, path: full, claimed: Arc::new(AtomicBool::new(false)) });
                    }
                }
                progress.dirs_done.fetch_add(1, Ordering::Relaxed);
                progress.entries.store(seg.len() as u64, Ordering::Relaxed);
            }
            Msg::Skipped { path, reason } => {
                let cancelled = cancel.is_cancelled();
                if !cancelled {
                    if reason == SkipReason::Timeout || is_connection_error(&reason) {
                        degraded = true;
                    }
                    progress.skipped.fetch_add(1, Ordering::Relaxed);
                    on_skip(SkipRecord { path, reason });
                }
            }
        }
        pending -= 1;
    }
    done.store(true, Ordering::SeqCst);
    drop(task_tx);
    if let Some(w) = watchdog {
        let _ = w.join();
    }
    if cancel.is_cancelled() {
        return ScanOutcome::Cancelled;
    }
    if seg.len() == 1 && degraded {
        return ScanOutcome::Failed("root could not be listed".into());
    }
    seg.scanned_at = fsys::now_filetime();
    ScanOutcome::Complete { segment: seg, degraded }
}

/// Errors that mean the share went away, as opposed to one folder being unreadable.
fn is_connection_error(r: &SkipReason) -> bool {
    match r {
        SkipReason::Timeout => true,
        SkipReason::Error(e) => {
            let e = e.to_ascii_lowercase();
            // ERROR_BAD_NETPATH 53, ERROR_NETNAME_DELETED 64, ERROR_UNEXP_NET_ERR 59, ERROR_SEM_TIMEOUT 121, ERROR_OPERATION_ABORTED 995
            ["os error 53)", "os error 64)", "os error 59)", "os error 121)", "os error 995)"].iter().any(|c| e.contains(c))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Exclusions;
    use std::fs;

    fn opts(root: &str, ex: Exclusions) -> ScanOptions {
        ScanOptions {
            root: root.into(),
            include_subfolders: true,
            threads: 4,
            timeout: Some(Duration::from_secs(5)),
            probe_timeout: None,
            exclusions: CompiledExclusions::new(&ex),
        }
    }

    fn no_ex() -> Exclusions {
        Exclusions { exclude_hidden: false, exclude_system: false, folders: vec![], patterns: vec![] }
    }

    #[test]
    fn scans_tree_with_exclusions() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        for d in ["a/b/c", "a/skip/deep", "node_modules/x"] {
            fs::create_dir_all(r.join(d)).unwrap();
        }
        fs::write(r.join("a/b/c/report.pdf"), b"12345").unwrap();
        fs::write(r.join("a/skip/deep/hidden.txt"), b"1").unwrap();
        fs::write(r.join("a/note.tmp"), b"1").unwrap();
        let root = r.to_str().unwrap();

        let mut ex = no_ex();
        ex.folders = vec![r.join("a/skip").to_string_lossy().into_owned()];
        ex.patterns = vec!["node_modules".into(), "*.TMP".into()];
        let out = scan(&opts(root, ex), &CancelToken::new(), Arc::new(ScanProgress::default()), &|_| {});
        let ScanOutcome::Complete { segment: s, degraded } = out else { panic!("{out:?}") };
        assert!(!degraded);
        let names: Vec<&str> = (1..s.len()).map(|i| s.name(i)).collect();
        assert!(names.contains(&"report.pdf"));
        assert!(names.contains(&"b") && names.contains(&"c"));
        assert!(!names.contains(&"skip") && !names.contains(&"hidden.txt"));
        assert!(!names.contains(&"node_modules") && !names.contains(&"note.tmp"));
        let i = (0..s.len()).find(|&i| s.name(i) == "report.pdf").unwrap();
        assert_eq!(s.size[i], 5);
        assert!(s.full_path(i).ends_with(&format!("a{0}b{0}c{0}report.pdf", SEP)));
    }

    #[test]
    fn missing_root_reports_skip() {
        let skips = Mutex::new(vec![]);
        let out = scan(&opts("/definitely/not/here", no_ex()), &CancelToken::new(), Arc::new(ScanProgress::default()), &|s| skips.lock().push(s));
        assert!(matches!(out, ScanOutcome::Complete { .. }));
        assert_eq!(skips.lock().len(), 1);
    }

    #[test]
    fn cancel_stops_scan() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..50 {
            fs::create_dir_all(t.path().join(format!("d{i}/e"))).unwrap();
        }
        let c = CancelToken::new();
        c.cancel();
        let out = scan(&opts(t.path().to_str().unwrap(), no_ex()), &c, Arc::new(ScanProgress::default()), &|_| {});
        assert!(matches!(out, ScanOutcome::Cancelled));
    }

    #[test]
    fn unc_host_parsing() {
        assert_eq!(unc_host(r"\\192.168.69.231\Apri"), Some("192.168.69.231"));
        assert_eq!(unc_host(r"C:\x"), None);
    }

    #[test]
    fn offline_host_fails_fast() {
        // TEST-NET-1 address: never routable, so the probe must time out quickly.
        let t0 = Instant::now();
        let mut o = opts(r"\\192.0.2.1\share", no_ex());
        o.probe_timeout = Some(Duration::from_millis(300));
        let out = scan(&o, &CancelToken::new(), Arc::new(ScanProgress::default()), &|_| {});
        assert!(matches!(out, ScanOutcome::Offline(_)), "{out:?}");
        assert!(t0.elapsed() < Duration::from_secs(3));
    }
}
