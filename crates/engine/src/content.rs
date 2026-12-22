//! Content search ("grep"): list the content-search folders, pick files with
//! the file-name query, then read and search them on a worker pool.
//!
//! Like the scanner, a watchdog abandons any read that runs past the timeout
//! (a hung SMB share, or a PDF that takes forever to parse) and starts a
//! replacement worker, so one bad file never stalls the search.

use crate::cancel::CancelToken;
use crate::config::{is_unc, TypeFilter};
use crate::extract;
use crate::fsys;
use crate::query;
use crate::segment::{self, Segment};
use crate::textcache::TextCache;
use crate::scan::{self, CompiledExclusions, ScanOptions, ScanOutcome, ScanProgress};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Lines kept per file for the preview.
pub const MAX_LINES: usize = 20;
const SNIPPET_CHARS: usize = 200;

#[derive(Debug, Clone)]
pub struct ContentJob {
    pub roots: Vec<String>,
    /// File-name query (Everything syntax); `.xls .docx` is accepted as `ext:xls;docx`.
    pub file_filter: String,
    /// What to look for inside the files.
    pub text: String,
    pub case: bool,
    pub regex: bool,
    /// The text is one string (may span lines), not words.
    pub phrase: bool,
    /// Search the folders' subfolders too.
    pub subfolders: bool,
    pub exclusions: CompiledExclusions,
    pub filters: Vec<TypeFilter>,
    pub threads: usize,
    pub network_timeout: Duration,
    pub probe_timeout: Duration,
    pub max_bytes: u64,
    /// Saved texts of files read before (None: always read the files).
    pub cache: Option<Arc<TextCache>>,
    /// Up-to-date file-name indexes (targets kept current in real time): a
    /// folder inside one is listed from it instead of crawling the disk.
    pub indexed: Vec<Arc<Segment>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContentHit {
    pub path: String,
    pub name: String,
    pub folder: String,
    pub size: u64,
    pub modified_ms: i64,
    /// Number of matching lines.
    pub count: u32,
    /// (line number from 1, text) of the first matching lines.
    pub lines: Vec<(u32, String)>,
}

#[derive(Debug, Default)]
pub struct ContentProgress {
    pub listing: AtomicBool,
    pub files_total: AtomicU64,
    pub files_done: AtomicU64,
    pub hits: AtomicU64,
    pub errors: AtomicU64,
    pub current: Mutex<String>,
}

// ---------------------------------------------------------------- matching

pub struct Matcher {
    pos: Vec<Regex>,
    neg: Vec<Regex>,
}

/// What a content run does with each file.
enum Mode {
    /// No text given: list the files without reading them.
    List,
    Search(Matcher),
}

impl Matcher {
    /// Space-separated words must all appear (anywhere in the file); `"..."`
    /// keeps a phrase together; `-word` / `!word` must not appear. In regex
    /// mode the whole text is one regular expression.
    pub fn new(text: &str, case: bool, regex: bool) -> Result<Matcher, String> {
        Matcher::with_phrase(text, case, regex, false)
    }

    /// `phrase`: the whole text is one string to find; a line break in it
    /// matches either line ending.
    pub fn with_phrase(text: &str, case: bool, regex: bool, phrase: bool) -> Result<Matcher, String> {
        let build = |p: &str| RegexBuilder::new(p).case_insensitive(!case).size_limit(50 << 20).build().map_err(|e| format!("正規表現の誤り: {e}"));
        let mut m = Matcher { pos: Vec::new(), neg: Vec::new() };
        if phrase && !regex {
            let t = text.replace("\r\n", "\n");
            if !t.trim().is_empty() {
                m.pos.push(build(&t.split('\n').map(regex::escape).collect::<Vec<_>>().join(r"\r?\n"))?);
            }
        } else if regex {
            if !text.trim().is_empty() {
                m.pos.push(build(text.trim())?);
            }
        } else {
            for (neg, word) in terms(text) {
                let r = build(&regex::escape(&word))?;
                if neg {
                    m.neg.push(r)
                } else {
                    m.pos.push(r)
                }
            }
        }
        if m.pos.is_empty() {
            return Err("探す文字列を入力してください".into());
        }
        Ok(m)
    }

    /// `None` if the file does not match; else the matching lines.
    pub fn search(&self, text: &str) -> Option<(u32, Vec<(u32, String)>)> {
        if !self.pos.iter().all(|r| r.is_match(text)) || self.neg.iter().any(|r| r.is_match(text)) {
            return None;
        }
        let mut count = 0u32;
        let mut lines = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let found = self.pos.iter().filter_map(|r| r.find(line)).min_by_key(|m| m.start());
            if let Some(m) = found {
                count += 1;
                if lines.len() < MAX_LINES {
                    lines.push((n as u32 + 1, snippet(line, m.start())));
                }
            }
        }
        // A regex spanning lines can match the file without matching any one line.
        Some((count.max(1), lines))
    }
}

fn terms(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&c) = chars.peek() else { break };
        let mut neg = false;
        if c == '-' || c == '!' {
            chars.next();
            match chars.peek() {
                Some(n) if !n.is_whitespace() => neg = true,
                _ => {
                    out.push((false, c.to_string()));
                    continue;
                }
            }
        }
        let mut word = String::new();
        let mut quoted = false;
        while let Some(&c) = chars.peek() {
            if c == '"' {
                quoted = !quoted;
                chars.next();
                continue;
            }
            if c.is_whitespace() && !quoted {
                break;
            }
            word.push(c);
            chars.next();
        }
        if !word.is_empty() {
            out.push((neg, word));
        }
    }
    out
}

/// The line around byte `at`, shortened to about SNIPPET_CHARS characters.
fn snippet(line: &str, at: usize) -> String {
    let line_trim = line.trim_end();
    if line_trim.chars().count() <= SNIPPET_CHARS {
        return line_trim.trim_start().replace('\t', "  ");
    }
    let before: Vec<(usize, char)> = line_trim[..at].char_indices().collect();
    let start = if before.len() > 60 { before[before.len() - 60].0 } else { 0 };
    let mut s = String::new();
    if start > 0 {
        s.push('…');
    }
    let mut n = 0;
    for c in line_trim[start..].chars() {
        if n >= SNIPPET_CHARS {
            s.push('…');
            break;
        }
        s.push(if c == '\t' { ' ' } else { c });
        n += 1;
    }
    s
}

/// `.xls .docx` / `:.xls` / `xls;docx` style shortcuts become `ext:`; anything
/// else is passed through as an Everything query.
pub fn normalize_filter(f: &str) -> String {
    let mut exts = Vec::new();
    let mut rest = Vec::new();
    for tok in f.split_whitespace() {
        let t = tok.trim_start_matches(':');
        let parts: Vec<&str> = t.split([';', ',']).filter(|p| !p.is_empty()).collect();
        let is_ext_list = !parts.is_empty() && t.starts_with('.') && parts.iter().all(|p| p.trim_start_matches('.').chars().all(|c| c.is_alphanumeric()) && p.starts_with('.'));
        if is_ext_list {
            exts.extend(parts.iter().map(|p| p.trim_start_matches('.').to_string()));
        } else {
            rest.push(tok.to_string());
        }
    }
    if !exts.is_empty() {
        rest.insert(0, format!("ext:{}", exts.join(";")));
    }
    rest.join(" ")
}

// ---------------------------------------------------------------- listing

/// The files in `root` (and below, with `subfolders`) according to `seg`, or
/// None when `root` is not inside it.
fn indexed_files(seg: &Segment, root: &str, subfolders: bool) -> Option<Vec<usize>> {
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (top, want) = (norm(&seg.root), norm(root));
    let rest = if want == top { "" } else { want.strip_prefix(&format!("{top}\\"))? };
    let mut node = 0usize;
    for comp in rest.split('\\').filter(|c| !c.is_empty()) {
        let f = segment::fold(comp);
        node = (1..seg.len()).find(|&i| seg.parent[i] as usize == node && seg.is_dir(i) && seg.folded_name(i) == f)?;
    }
    let mut inside = vec![false; seg.len()];
    inside[node] = true;
    let mut out = Vec::new();
    for i in node + 1..seg.len() {
        let p = seg.parent[i] as usize;
        if p >= i {
            return None; // not in parent-first order: crawl instead
        }
        if !inside[p] {
            continue;
        }
        if seg.is_dir(i) {
            inside[i] = subfolders;
        } else {
            out.push(i);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- reading

struct Task {
    path: String,
    name: String,
    folder: String,
    ext: String,
    size: u64,
    modified_ms: i64,
    network: bool,
}

struct Slot {
    tid: AtomicU32,
    busy_since_ms: AtomicU64,
    network: AtomicBool,
    abandoned: AtomicBool,
    path: Mutex<String>,
}

pub type HitFn = Arc<dyn Fn(ContentHit) + Send + Sync>;
/// Called with a path and the reason it could not be searched.
pub type ErrorFn = Arc<dyn Fn(&str, &str) + Send + Sync>;

struct Shared {
    tasks: Receiver<Task>,
    mode: Mode,
    cancel: CancelToken,
    progress: Arc<ContentProgress>,
    max_bytes: u64,
    started: Instant,
    on_hit: HitFn,
    on_error: ErrorFn,
    cache: Option<Arc<TextCache>>,
}

fn read_capped(path: &str, max: u64) -> std::io::Result<Vec<u8>> {
    let f = std::fs::File::open(long_path(path))?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(windows)]
pub(crate) fn long_path(p: &str) -> String {
    if p.starts_with(r"\\?\") {
        p.to_string()
    } else if let Some(rest) = p.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{p}")
    }
}

#[cfg(not(windows))]
pub(crate) fn long_path(p: &str) -> String {
    p.to_string()
}

fn process(sh: &Shared, slot: &Slot, t: &Task) {
    let matcher = match &sh.mode {
        Mode::Search(m) => m,
        Mode::List => {
            sh.progress.hits.fetch_add(1, Ordering::Relaxed);
            (sh.on_hit)(ContentHit { path: t.path.clone(), name: t.name.clone(), folder: t.folder.clone(), size: t.size, modified_ms: t.modified_ms, count: 0, lines: Vec::new() });
            return;
        }
    };
    let kind = extract::kind_of(&t.ext);
    if kind == extract::Kind::Skip {
        return;
    }
    if t.size > sh.max_bytes && kind != extract::Kind::Text {
        // A truncated Office/PDF file cannot be opened: skip it whole.
        return;
    }
    let fail = |e: &str| {
        if !slot.abandoned.load(Ordering::SeqCst) {
            sh.progress.errors.fetch_add(1, Ordering::Relaxed);
            (sh.on_error)(&t.path, e);
        }
    };
    // Office/PDF text is costly to get, and so is anything on a share: keep it.
    let cache = sh.cache.as_ref().filter(|_| kind != extract::Kind::Text || t.network);
    let saved = cache.and_then(|c| c.get(&t.path, t.size, t.modified_ms));
    let text = match saved {
        Some(Some(text)) => text,
        Some(None) => return,
        None => {
            let bytes = match read_capped(&t.path, sh.max_bytes) {
                Ok(b) => b,
                Err(e) => return fail(&e.to_string()),
            };
            if sh.cancel.is_cancelled() || slot.abandoned.load(Ordering::SeqCst) {
                return;
            }
            let text = match extract::extract(kind, &bytes) {
                Ok(t) => t,
                Err(e) => return fail(&e),
            };
            drop(bytes);
            if let Some(c) = cache {
                if !slot.abandoned.load(Ordering::SeqCst) && (t.size <= sh.max_bytes) {
                    c.put(&t.path, t.size, t.modified_ms, text.as_deref());
                }
            }
            match text {
                Some(t) => t,
                None => return,
            }
        }
    };
    if let Some((count, lines)) = matcher.search(&text) {
        if slot.abandoned.load(Ordering::SeqCst) || sh.cancel.is_cancelled() {
            return;
        }
        sh.progress.hits.fetch_add(1, Ordering::Relaxed);
        (sh.on_hit)(ContentHit { path: t.path.clone(), name: t.name.clone(), folder: t.folder.clone(), size: t.size, modified_ms: t.modified_ms, count, lines });
    }
}

fn worker(sh: Arc<Shared>, slot: Arc<Slot>) {
    slot.tid.store(fsys::current_thread_id(), Ordering::SeqCst);
    while let Ok(t) = sh.tasks.recv() {
        if !sh.cancel.is_cancelled() {
            *sh.progress.current.lock() = t.path.clone();
            *slot.path.lock() = t.path.clone();
            slot.network.store(t.network, Ordering::SeqCst);
            slot.busy_since_ms.store(sh.started.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
            // The PDF parser can panic on broken files; never lose the worker.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| process(&sh, &slot, &t)));
            slot.busy_since_ms.store(0, Ordering::SeqCst);
        }
        if slot.abandoned.load(Ordering::SeqCst) {
            return; // the watchdog already counted this file and replaced us
        }
        sh.progress.files_done.fetch_add(1, Ordering::Relaxed);
    }
}

fn spawn_worker(sh: &Arc<Shared>, slots: &Mutex<Vec<Arc<Slot>>>) {
    let slot = Arc::new(Slot { tid: AtomicU32::new(0), busy_since_ms: AtomicU64::new(0), network: AtomicBool::new(false), abandoned: AtomicBool::new(false), path: Mutex::new(String::new()) });
    slots.lock().push(slot.clone());
    let sh = sh.clone();
    // Not scoped: a reader stuck in the OS forever must not hold up the search.
    let _ = std::thread::Builder::new().name("ffs-content".into()).spawn(move || worker(sh, slot));
}

/// Run a content search; returns when every file was searched, timed out or
/// the search was cancelled. Hits are delivered through `on_hit` as they are
/// found. Returns an error only for an unusable query or setup.
pub fn run(job: &ContentJob, cancel: &CancelToken, progress: Arc<ContentProgress>, on_hit: HitFn, on_error: ErrorFn) -> Result<(), String> {
    let mode = if job.text.trim().is_empty() { Mode::List } else { Mode::Search(Matcher::with_phrase(&job.text, job.case, job.regex, job.phrase)?) };
    if job.roots.is_empty() {
        return Err("中身検索の対象フォルダが設定されていません（設定 → 中身検索フォルダ）".into());
    }
    let cx = query::Ctx { filters: &job.filters, now: jiff::Zoned::now(), options: query::Options::default() };
    let filter = query::compile(&normalize_filter(&job.file_filter), "file", &cx);

    let (tx, rx): (Sender<Task>, Receiver<Task>) = unbounded();
    let sh = Arc::new(Shared { tasks: rx, mode, cancel: cancel.clone(), progress: progress.clone(), max_bytes: job.max_bytes, started: Instant::now(), on_hit, on_error: on_error.clone(), cache: job.cache.clone() });
    let local_timeout = Duration::from_secs(120); // CPU-bound parsing of a single local file
    let slots: Mutex<Vec<Arc<Slot>>> = Mutex::new(Vec::new());
    for _ in 0..job.threads.max(1) {
        spawn_worker(&sh, &slots);
    }
    progress.listing.store(true, Ordering::SeqCst);

    std::thread::scope(|s| {
        // Listing: one crawl per root, in parallel; files are queued as each root finishes.
        s.spawn(|| {
            std::thread::scope(|ls| {
                for root in &job.roots {
                    let tx = tx.clone();
                    let (filter, progress, on_error) = (&filter, &progress, &on_error);
                    ls.spawn(move || {
                        let net = is_unc(root);
                        let send = |seg: &Segment, i: usize| {
                            if seg.is_dir(i) || !filter.matches(seg, i) {
                                return;
                            }
                            progress.files_total.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.send(Task {
                                path: seg.full_path(i),
                                name: seg.name(i).to_string(),
                                folder: seg.folder_path(i),
                                ext: seg.ext(i).to_lowercase(),
                                size: seg.size[i],
                                modified_ms: if seg.modified[i] > 0 { (seg.modified[i] - fsys::FILETIME_UNIX_EPOCH) / 10_000 } else { 0 },
                                network: net,
                            });
                        };
                        if let Some((seg, files)) = job.indexed.iter().find_map(|seg| indexed_files(seg, root, job.subfolders).map(|f| (seg, f))) {
                            for i in files {
                                if cancel.is_cancelled() {
                                    return;
                                }
                                send(seg, i);
                            }
                            return;
                        }
                        let opts = ScanOptions {
                            root: root.clone(),
                            include_subfolders: job.subfolders,
                            threads: if net { 4 } else { 8 },
                            timeout: net.then_some(job.network_timeout),
                            probe_timeout: net.then_some(job.probe_timeout),
                            exclusions: job.exclusions.clone(),
                        };
                        match scan::scan(&opts, cancel, Arc::new(ScanProgress::default()), &|_| {}) {
                            ScanOutcome::Complete { segment: seg, .. } => {
                                for i in 1..seg.len() {
                                    if cancel.is_cancelled() {
                                        return;
                                    }
                                    send(&seg, i);
                                }
                            }
                            ScanOutcome::Offline(e) | ScanOutcome::Failed(e) => {
                                progress.errors.fetch_add(1, Ordering::Relaxed);
                                on_error(root, &e);
                            }
                            ScanOutcome::Cancelled => {}
                        }
                    });
                }
            });
            drop(tx);
            progress.listing.store(false, Ordering::SeqCst);
        });

        // Watchdog: runs until every queued file is accounted for.
        let mut spawned_extra = 0;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            let listing = progress.listing.load(Ordering::SeqCst);
            if !listing && progress.files_done.load(Ordering::Relaxed) >= progress.files_total.load(Ordering::Relaxed) {
                break;
            }
            let now = sh.started.elapsed().as_millis() as u64 + 1;
            let list: Vec<Arc<Slot>> = slots.lock().clone();
            for slot in list {
                let since = slot.busy_since_ms.load(Ordering::SeqCst);
                if since == 0 || slot.abandoned.load(Ordering::SeqCst) {
                    continue;
                }
                let limit = if slot.network.load(Ordering::SeqCst) { job.network_timeout } else { local_timeout };
                if now - since >= limit.as_millis() as u64 || (cancel.is_cancelled() && now - since >= 1500) {
                    slot.abandoned.store(true, Ordering::SeqCst);
                    fsys::cancel_thread_io(slot.tid.load(Ordering::SeqCst));
                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                    if !cancel.is_cancelled() {
                        progress.errors.fetch_add(1, Ordering::Relaxed);
                        on_error(&slot.path.lock().clone(), "タイムアウト（読み取りを打ち切りました）");
                    }
                    if spawned_extra < 256 {
                        spawned_extra += 1;
                        spawn_worker(&sh, &slots);
                    }
                }
            }
        }
    });
    if let Some(c) = &job.cache {
        c.save();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn term_parsing() {
        assert_eq!(terms(r#"見積 "add on" -draft - x"#), vec![(false, "見積".into()), (false, "add on".into()), (true, "draft".into()), (false, "-".into()), (false, "x".into())]);
    }

    #[test]
    fn matcher_lines() {
        let m = Matcher::new("invoice 2024", false, false).unwrap();
        let text = "Header\nINVOICE no 1\nyear 2024\nother";
        let (count, lines) = m.search(text).unwrap();
        assert_eq!(count, 2);
        assert_eq!(lines[0], (2, "INVOICE no 1".into()));
        assert!(Matcher::new("invoice", true, false).unwrap().search(text).is_none());
        assert!(Matcher::new("invoice -other", false, false).unwrap().search(text).is_none());
        assert!(Matcher::new(r"no \d+", false, true).unwrap().search(text).is_some());
        assert!(Matcher::new("", false, false).is_err());
        assert!(Matcher::new("(", false, true).is_err());
    }

    #[test]
    fn filter_shortcuts() {
        assert_eq!(normalize_filter(":.xls .docx"), "ext:xls;docx");
        assert_eq!(normalize_filter(".xlsx;.csv 見積"), "ext:xlsx;csv 見積");
        assert_eq!(normalize_filter("*.txt"), "*.txt");
        assert_eq!(normalize_filter(""), "");
    }

    #[test]
    fn end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().to_string();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "first\n見積金額 100\n").unwrap();
        let (sj, _, _) = encoding_rs::SHIFT_JIS.encode("見積書\n");
        std::fs::write(dir.path().join("sub").join("b.csv"), &sj).unwrap();
        std::fs::write(dir.path().join("c.txt"), "nothing").unwrap();
        std::fs::write(dir.path().join("d.bin"), [b"\0\0".as_slice(), "見積".as_bytes()].concat()).unwrap();
        let job = ContentJob {
            roots: vec![root.clone()],
            file_filter: String::new(),
            text: "見積".into(),
            case: false,
            regex: false,
            phrase: false,
            subfolders: true,
            exclusions: CompiledExclusions::default(),
            filters: crate::config::default_filters(),
            threads: 3,
            network_timeout: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(1),
            max_bytes: 1 << 20,
            cache: None,
            indexed: Vec::new(),
        };
        let hits = Arc::new(Mutex::new(Vec::new()));
        let progress = Arc::new(ContentProgress::default());
        let h = hits.clone();
        run(&job, &CancelToken::new(), progress.clone(), Arc::new(move |x| h.lock().push(x)), Arc::new(|_: &str, _: &str| {})).unwrap();
        let mut names: Vec<String> = hits.lock().iter().map(|h| h.name.clone()).collect();
        names.sort();
        assert_eq!(names, vec!["a.txt", "b.csv"]);
        assert_eq!(progress.files_total.load(Ordering::Relaxed), 4);
        let a = hits.lock().iter().find(|h| h.name == "a.txt").cloned().unwrap();
        assert_eq!(a.lines, vec![(2, "見積金額 100".into())]);

        let job2 = ContentJob { file_filter: ".csv".into(), ..job };
        let hits2 = Arc::new(Mutex::new(Vec::new()));
        let h = hits2.clone();
        run(&job2, &CancelToken::new(), Arc::new(ContentProgress::default()), Arc::new(move |x: ContentHit| h.lock().push(x.name)), Arc::new(|_: &str, _: &str| {})).unwrap();
        assert_eq!(*hits2.lock(), vec!["b.csv".to_string()]);

        // No text: list the files; without subfolders only the top folder.
        let job3 = ContentJob { file_filter: String::new(), text: String::new(), subfolders: false, ..job2 };
        let hits3 = Arc::new(Mutex::new(Vec::new()));
        let h = hits3.clone();
        run(&job3, &CancelToken::new(), Arc::new(ContentProgress::default()), Arc::new(move |x: ContentHit| h.lock().push(x.name)), Arc::new(|_: &str, _: &str| {})).unwrap();
        let mut got = hits3.lock().clone();
        got.sort();
        assert_eq!(got, vec!["a.txt", "c.txt", "d.bin"]);

        // With an up-to-date index the files are listed from it, not the disk.
        let opts = ScanOptions { root: root.clone(), include_subfolders: true, threads: 2, timeout: None, probe_timeout: None, exclusions: CompiledExclusions::default() };
        let ScanOutcome::Complete { segment: seg, .. } = scan::scan(&opts, &CancelToken::new(), Arc::new(ScanProgress::default()), &|_| {}) else { panic!("scan") };
        std::fs::write(dir.path().join("sub").join("new.txt"), "見積").unwrap(); // not in the index
        let sub = dir.path().join("sub").to_string_lossy().to_string();
        let names = |v: Vec<usize>| -> Vec<String> { let mut n: Vec<String> = v.into_iter().map(|i| seg.name(i).to_string()).collect(); n.sort(); n };
        assert_eq!(names(indexed_files(&seg, &sub.to_uppercase(), true).unwrap()), vec!["b.csv"]);
        assert_eq!(names(indexed_files(&seg, &root, false).unwrap()), vec!["a.txt", "c.txt", "d.bin"]);
        assert_eq!(indexed_files(&seg, &root, true).unwrap().len(), 4);
        assert!(indexed_files(&seg, &format!("{root}/nope"), true).is_none());
        let job4 = ContentJob { roots: vec![sub], text: "見積".into(), subfolders: true, indexed: vec![Arc::new(seg)], ..job3 };
        let hits4 = Arc::new(Mutex::new(Vec::new()));
        let h = hits4.clone();
        run(&job4, &CancelToken::new(), Arc::new(ContentProgress::default()), Arc::new(move |x: ContentHit| h.lock().push(x.name)), Arc::new(|_: &str, _: &str| {})).unwrap();
        assert_eq!(*hits4.lock(), vec!["b.csv".to_string()]);
    }
}
