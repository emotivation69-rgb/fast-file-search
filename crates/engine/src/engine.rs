//! The engine facade the UI talks to. Every public method returns at once:
//! searches run on the query thread, scans on their own threads, and results
//! come back through the event callback.

use crate::cancel::CancelToken;
use crate::config::{expand_env, Schedule, Settings, Target};
use crate::replace;
use crate::content::{self, ContentHit, ContentJob, ContentProgress};
use crate::fsys;
use crate::watch::{self, WatchEvent};
use crate::fsys::{now_filetime, FILETIME_UNIX_EPOCH};
use crate::persist;
use crate::scan::{self, CompiledExclusions, ScanOptions, ScanOutcome, ScanProgress, SkipReason};
use crate::query;
use crate::search::{self, Hit, Snapshot, SortKey};
use crate::segment::Segment;
use crate::textcache::{CacheInfo, TextCache};
use arc_swap::ArcSwap;
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
/// How many recent search results each window keeps, so an action on the
/// list it shows still works while a real-time refresh has just replaced it.
const KEEP_RESULTS: usize = 4;


#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A search finished; rows can now be read with [`Engine::rows`].
    SearchDone { session: u32, generation: u64, count: usize, total: usize, elapsed_ms: u64, incomplete: bool },
    /// A scan finished or the set of targets changed: run the search again.
    IndexChanged { total: usize },
    /// Scan state changed (sent at most a few times per second).
    Status(Status),
    /// Content search progress (a few times per second, and once with `done`).
    ContentProgress {
        session: u32,
        generation: u64,
        listing: bool,
        files_total: u64,
        files_done: u64,
        hits: u64,
        errors: u64,
        elapsed_ms: u64,
        current: String,
        done: bool,
        /// The query or setup could not be used.
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TargetState {
    Idle,
    Queued,
    Scanning { dirs: u64, entries: u64, skipped: u64, current: String },
    Offline { message: String },
    Failed { message: String },
    /// Last scan lost the connection part way; the previous index is kept.
    Degraded,
    Disabled,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetStatus {
    pub path: String,
    pub network: bool,
    pub entries: usize,
    /// Unix milliseconds, 0 = never.
    pub last_scan_ms: i64,
    pub skipped_last_scan: u64,
    /// Changes are being followed in real time.
    pub watching: bool,
    #[serde(flatten)]
    pub state: TargetState,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub total: usize,
    pub memory_bytes: usize,
    pub scanning: bool,
    pub targets: Vec<TargetStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub name: String,
    pub folder: String,
    pub size: u64,
    pub is_dir: bool,
    /// Unix milliseconds.
    pub modified_ms: i64,
    pub created_ms: i64,
    pub ext: String,
}

struct ResultSet {
    generation: u64,
    snapshot: Arc<Snapshot>,
    hits: Vec<Hit>,
}

struct QueryReq {
    session: u32,
    generation: u64,
    text: String,
    filter: String,
    options: query::Options,
    sort: SortKey,
    descending: bool,
    cancel: CancelToken,
}

struct RunningScan {
    cancel: CancelToken,
}

#[derive(Default)]
struct TargetInfo {
    state: Option<TargetState>, // None = idle
    skipped: u64,
    last_attempt: Option<Instant>,
}

type Callback = Arc<dyn Fn(Event) + Send + Sync>;

struct ContentRun {
    generation: u64,
    cancel: CancelToken,
    hits: Arc<Mutex<Vec<ContentHit>>>,
}

struct Inner {
    data_dir: PathBuf,
    settings: RwLock<Settings>,
    segments: Mutex<HashMap<String, Arc<Segment>>>,
    snapshot: ArcSwap<Snapshot>,
    /// Latest results per search window.
    results: Mutex<HashMap<u32, VecDeque<Arc<ResultSet>>>>,
    generation: AtomicU64,
    current_query: Mutex<HashMap<u32, CancelToken>>,
    query_tx: Sender<QueryReq>,
    running: Mutex<HashMap<String, RunningScan>>,
    info: Mutex<HashMap<String, TargetInfo>>,
    log: Mutex<Option<std::fs::File>>,
    on_event: Callback,
    content: Mutex<HashMap<u32, ContentRun>>,
    /// Real-time watchers by target key.
    watchers: Mutex<HashMap<String, CancelToken>>,
    /// When a target's watcher last failed (retried after a minute).
    watch_failed: Mutex<HashMap<String, Instant>>,
    /// Segments patched in memory but not yet saved.
    dirty: Mutex<HashSet<String>>,
    last_index_event: Mutex<Option<Instant>>,
    index_event_pending: std::sync::atomic::AtomicBool,
    /// Saved texts for content search.
    text_cache: std::sync::OnceLock<Arc<TextCache>>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

/// Whether `new` may include something `old` left out (so a rescan is needed).
fn loosened(old: &crate::config::Exclusions, new: &crate::config::Exclusions) -> bool {
    let f = |v: &[String]| v.iter().map(|x| scan::norm(&crate::config::expand_env(x))).filter(|x| !x.is_empty()).collect::<HashSet<_>>();
    let p = |v: &[String]| v.iter().map(|x| crate::segment::fold(x.trim())).filter(|x| !x.is_empty()).collect::<HashSet<_>>();
    (old.exclude_hidden && !new.exclude_hidden)
        || (old.exclude_system && !new.exclude_system)
        || !f(&old.folders).is_subset(&f(&new.folders))
        || !p(&old.patterns).is_subset(&p(&new.patterns))
}

fn key(path: &str) -> String {
    path.trim_end_matches(['\\', '/']).to_lowercase()
}

fn ft_to_ms(ft: i64) -> i64 {
    if ft <= 0 {
        0
    } else {
        (ft - FILETIME_UNIX_EPOCH) / 10_000
    }
}

impl Engine {
    /// Load settings and saved indexes from `data_dir`, then start the worker
    /// threads. Saved indexes are searchable as soon as this returns.
    pub fn start(data_dir: &Path, on_event: impl Fn(Event) + Send + Sync + 'static) -> Engine {
        let settings = Settings::load(&data_dir.join("settings.json"));
        let (query_tx, query_rx) = unbounded();
        let empty = Arc::new(Snapshot::default());
        let log = std::fs::create_dir_all(data_dir.join("logs"))
            .and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(data_dir.join("logs").join("scan.log")))
            .ok();
        let inner = Arc::new(Inner {
            data_dir: data_dir.to_path_buf(),
            settings: RwLock::new(settings),
            segments: Mutex::new(HashMap::new()),
            snapshot: ArcSwap::new(empty.clone()),
            results: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            current_query: Mutex::new(HashMap::new()),
            query_tx,
            running: Mutex::new(HashMap::new()),
            info: Mutex::new(HashMap::new()),
            log: Mutex::new(log),
            on_event: Arc::new(on_event),
            content: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            watch_failed: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            last_index_event: Mutex::new(None),
            index_event_pending: std::sync::atomic::AtomicBool::new(false),
            text_cache: std::sync::OnceLock::new(),
        });
        let engine = Engine { inner };
        engine.load_saved();
        let e = engine.clone();
        std::thread::Builder::new().name("ffs-query".into()).spawn(move || e.query_loop(query_rx)).expect("query thread");
        let e = engine.clone();
        std::thread::Builder::new().name("ffs-scheduler".into()).spawn(move || e.scheduler_loop()).expect("scheduler thread");
        engine
    }

    fn index_dir(&self) -> PathBuf {
        self.inner.data_dir.join("index")
    }

    fn load_saved(&self) {
        let targets: Vec<Target> = self.inner.settings.read().targets.clone();
        let dir = self.index_dir();
        let loaded: Vec<(String, Segment)> = std::thread::scope(|s| {
            let hs: Vec<_> = targets
                .iter()
                .filter(|t| t.enabled)
                .map(|t| {
                    let dir = &dir;
                    s.spawn(move || persist::load(dir, &t.path).ok().map(|seg| (key(&t.path), seg)))
                })
                .collect();
            hs.into_iter().filter_map(|h| h.join().ok().flatten()).collect()
        });
        {
            let mut segs = self.inner.segments.lock();
            for (k, s) in loaded {
                segs.insert(k, Arc::new(s));
            }
        }
        self.rebuild_snapshot();
        self.prune_all();
    }

    /// Drop from target `k`'s index whatever the current exclusions leave
    /// out. Returns whether anything was removed.
    fn prune_target(&self, k: &str) -> bool {
        let excl = CompiledExclusions::new(&self.inner.settings.read().exclusions);
        let Some(cur) = self.inner.segments.lock().get(k).cloned() else { return false };
        let Some(new) = watch::prune(&cur, &excl) else { return false };
        {
            let mut segs = self.inner.segments.lock();
            // Replaced meanwhile (scan or real-time patch): leave it to that.
            if !segs.get(k).is_some_and(|c| Arc::ptr_eq(c, &cur)) {
                return false;
            }
            segs.insert(k.to_string(), Arc::new(new));
        }
        self.inner.dirty.lock().insert(k.to_string());
        true
    }

    /// Apply the exclusions to every loaded index right away, so an excluded
    /// folder disappears from results without waiting for a rescan.
    fn prune_all(&self) {
        let keys: Vec<String> = self.inner.segments.lock().keys().cloned().collect();
        let mut any = false;
        for k in keys {
            any |= self.prune_target(&k);
        }
        if any {
            self.rebuild_snapshot();
            self.notify_index_changed();
        }
    }

    fn rebuild_snapshot(&self) {
        let order: Vec<String> = self.inner.settings.read().targets.iter().filter(|t| t.enabled).map(|t| key(&t.path)).collect();
        let segs = self.inner.segments.lock();
        let list: Vec<Arc<Segment>> = order.iter().filter_map(|k| segs.get(k).cloned()).collect();
        drop(segs);
        let snap = Snapshot::new(list);
        self.inner.snapshot.store(Arc::new(snap));
        self.notify_index_changed();
    }

    /// Tell the windows to search again, at most once a second: with real-time
    /// updates the index can change many times a second, and every window
    /// re-running a 1.7M-entry search each time would starve them all.
    fn notify_index_changed(&self) {
        const GAP: Duration = Duration::from_millis(1000);
        let mut last = self.inner.last_index_event.lock();
        if last.is_none_or(|t| t.elapsed() >= GAP) {
            *last = Some(Instant::now());
            drop(last);
            (self.inner.on_event)(Event::IndexChanged { total: self.inner.snapshot.load().total() });
            return;
        }
        let wait = GAP.saturating_sub(last.map(|t| t.elapsed()).unwrap_or_default());
        drop(last);
        if self.inner.index_event_pending.swap(true, Ordering::SeqCst) {
            return; // one delayed notification is already on its way
        }
        let e = self.clone();
        let _ = std::thread::Builder::new().name("ffs-notify".into()).spawn(move || {
            std::thread::sleep(wait);
            e.inner.index_event_pending.store(false, Ordering::SeqCst);
            *e.inner.last_index_event.lock() = Some(Instant::now());
            (e.inner.on_event)(Event::IndexChanged { total: e.inner.snapshot.load().total() });
        });
    }

    // ---------------------------------------------------------------- search

    /// Start a search for window `session` and return its generation number.
    /// That window's older search, if still running, is cancelled and never
    /// delivered. `filter` is the type drop-down (`""`, `file`, `folder`, `doc`...).
    pub fn search(&self, session: u32, text: &str, filter: &str, options: query::Options, sort: SortKey, descending: bool) -> u64 {
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let cancel = CancelToken::new();
        if let Some(old) = self.inner.current_query.lock().insert(session, cancel.clone()) {
            old.cancel();
        }
        let _ = self.inner.query_tx.send(QueryReq { session, generation, text: text.to_string(), filter: filter.to_string(), options, sort, descending, cancel });
        generation
    }

    /// Forget a closed window's results.
    pub fn close_session(&self, session: u32) {
        if let Some(c) = self.inner.current_query.lock().remove(&session) {
            c.cancel();
        }
        self.inner.results.lock().remove(&session);
        if let Some(r) = self.inner.content.lock().remove(&session) {
            r.cancel.cancel();
        }
    }

    // ---------------------------------------------------------------- content search

    /// Start a content search for window `session` (cancels its previous one)
    /// and return its generation. Progress and the end arrive as
    /// [`Event::ContentProgress`]; hits are read with [`Engine::content_rows`].
    pub fn content_search(&self, session: u32, file_filter: &str, text: &str, case: bool, regex: bool) -> u64 {
        self.content_search_in(session, None, true, file_filter, text, case, regex, false)
    }

    /// Like [`Engine::content_search`], in `folder` instead of the settings'
    /// folders when given. An empty `text` lists the files without reading them.
    #[allow(clippy::too_many_arguments)]
    pub fn content_search_in(&self, session: u32, folder: Option<&str>, subfolders: bool, file_filter: &str, text: &str, case: bool, regex: bool, phrase: bool) -> u64 {
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let cancel = CancelToken::new();
        let hits = Arc::new(Mutex::new(Vec::new()));
        if let Some(old) = self.inner.content.lock().insert(session, ContentRun { generation, cancel: cancel.clone(), hits: hits.clone() }) {
            old.cancel.cancel();
        }
        let job = {
            let s = self.inner.settings.read();
            let p = &s.performance;
            ContentJob {
                roots: match folder.map(str::trim).filter(|f| !f.is_empty()) {
                    Some(f) => vec![expand_env(f)],
                    None => s.content.folders.iter().map(|f| expand_env(f.trim())).filter(|f| !f.is_empty()).collect(),
                },
                file_filter: file_filter.to_string(),
                text: text.to_string(),
                case,
                regex,
                phrase,
                subfolders,
                exclusions: CompiledExclusions::new(&s.exclusions),
                filters: s.filters.clone(),
                threads: s.content.threads.clamp(1, 64),
                network_timeout: Duration::from_secs(p.network_timeout_secs.max(1)),
                probe_timeout: Duration::from_millis(p.probe_timeout_ms.max(100)),
                max_bytes: s.content.max_file_mb.max(1) << 20,
                cache: None, // opened on the search thread (reading the index takes a moment)
                indexed: {
                    let watching = self.inner.watchers.lock();
                    let segs = self.inner.segments.lock();
                    s.targets
                        .iter()
                        .filter(|t| t.enabled && t.watch && t.include_subfolders)
                        .map(|t| key(&t.path))
                        .filter(|k| watching.get(k).is_some_and(|c| !c.is_cancelled()))
                        .filter_map(|k| segs.get(&k).cloned())
                        .collect()
                },
            }
        };
        let me = self.clone();
        let _ = std::thread::Builder::new().name("ffs-content-run".into()).spawn(move || me.content_run(session, generation, job, cancel, hits));
        generation
    }

    fn content_run(&self, session: u32, generation: u64, mut job: ContentJob, cancel: CancelToken, hits: Arc<Mutex<Vec<ContentHit>>>) {
        let started = Instant::now();
        job.cache = Some(self.text_cache());
        let progress = Arc::new(ContentProgress::default());
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let emit = {
            let on_event = self.inner.on_event.clone();
            let progress = progress.clone();
            move |done: bool, error: Option<String>| {
                on_event(Event::ContentProgress {
                    session,
                    generation,
                    listing: progress.listing.load(Ordering::SeqCst),
                    files_total: progress.files_total.load(Ordering::Relaxed),
                    files_done: progress.files_done.load(Ordering::Relaxed),
                    hits: progress.hits.load(Ordering::Relaxed),
                    errors: progress.errors.load(Ordering::Relaxed),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    current: progress.current.lock().clone(),
                    done,
                    error,
                })
            }
        };
        let reporter = {
            let emit = emit.clone();
            let finished = finished.clone();
            std::thread::spawn(move || {
                while !finished.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(250));
                    if !finished.load(Ordering::SeqCst) {
                        emit(false, None);
                    }
                }
            })
        };
        self.log(&format!("content search start: files=\"{}\" text=\"{}\"", job.file_filter, job.text));
        let me = self.clone();
        let on_hit: content::HitFn = Arc::new(move |h| hits.lock().push(h));
        let on_error: content::ErrorFn = Arc::new(move |path: &str, why: &str| me.log(&format!("content skip {path}: {why}")));
        let result = content::run(&job, &cancel, progress.clone(), on_hit, on_error);
        finished.store(true, Ordering::SeqCst);
        let _ = reporter.join();
        let still_current = self.inner.content.lock().get(&session).is_some_and(|r| r.generation == generation);
        self.log(&format!(
            "content search end: {} files, {} hits, {} errors, {} ms{}",
            progress.files_done.load(Ordering::Relaxed),
            progress.hits.load(Ordering::Relaxed),
            progress.errors.load(Ordering::Relaxed),
            started.elapsed().as_millis(),
            if cancel.is_cancelled() { " (cancelled)" } else { "" }
        ));
        if still_current {
            emit(true, result.err());
        }
    }

    /// The saved texts of searched files (opened on first use).
    fn text_cache(&self) -> Arc<TextCache> {
        self.inner.text_cache.get_or_init(|| Arc::new(TextCache::open(&self.inner.data_dir.join("content")))).clone()
    }

    /// Files and bytes in the content index.
    pub fn content_cache_info(&self) -> CacheInfo {
        self.text_cache().info()
    }

    /// Delete the content index (rebuilt by the next searches).
    pub fn content_cache_clear(&self) {
        self.text_cache().clear()
    }

    pub fn content_cancel(&self, session: u32) {
        if let Some(r) = self.inner.content.lock().get(&session) {
            r.cancel.cancel();
        }
    }

    /// Full paths of content hits by index.
    pub fn content_paths(&self, session: u32, generation: u64, indices: &[usize]) -> Option<Vec<String>> {
        let hits = {
            let c = self.inner.content.lock();
            c.get(&session).filter(|r| r.generation == generation)?.hits.clone()
        };
        let h = hits.lock();
        Some(indices.iter().filter_map(|&i| h.get(i).map(|x| x.path.clone())).collect())
    }

    /// Replace `find` with `with` in the files of a content search: the rows
    /// `indices`, or all of them. Files are rewritten in place.
    #[allow(clippy::too_many_arguments)]
    pub fn content_replace(&self, session: u32, generation: u64, indices: Option<&[usize]>, find: &str, with: &str, case: bool, regex: bool) -> Result<replace::Report, String> {
        let r = replace::Replacer::new(find, with, case, regex)?;
        let paths: Vec<String> = {
            let hits = {
                let c = self.inner.content.lock();
                c.get(&session).filter(|r| r.generation == generation).ok_or("検索結果が変わりました。もう一度検索してください")?.hits.clone()
            };
            let h = hits.lock();
            match indices {
                Some(ix) => ix.iter().filter_map(|&i| h.get(i).map(|x| x.path.clone())).collect(),
                None => h.iter().map(|x| x.path.clone()).collect(),
            }
        };
        let max = self.inner.settings.read().content.max_file_mb.max(1) << 20;
        self.log(&format!("replace start: {} files, \"{find}\" -> \"{with}\"", paths.len()));
        let next = std::sync::atomic::AtomicUsize::new(0);
        let report = Mutex::new(replace::Report::default());
        let for_office: Mutex<Vec<(String, crate::extract::Kind, usize)>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(p) = paths.get(i) else { break };
                    let o = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replace::replace_file(p, &r, max))).unwrap_or(replace::Outcome::Failed("読み取りエラー".into()));
                    if let replace::Outcome::Failed(e) = &o {
                        self.log(&format!("replace failed {p}: {e}"));
                    }
                    match o {
                        replace::Outcome::NeedsOffice(kind, n) => for_office.lock().push((p.clone(), kind, n)),
                        o => report.lock().add(p, o),
                    }
                });
            }
        });
        let mut report = report.into_inner();
        // Old Office files: Word / Excel / PowerPoint on this PC do the work.
        let office = for_office.into_inner();
        if !office.is_empty() {
            match &r.plain {
                None => {
                    for (p, _, _) in &office {
                        report.add(p, replace::Outcome::Failed("旧形式（doc・xls・ppt）は正規表現での置換に対応していません".into()));
                    }
                }
                Some((find, with)) => {
                    let files: Vec<(String, crate::extract::Kind)> = office.iter().map(|(p, k, _)| (p.clone(), *k)).collect();
                    for (p, res) in crate::office::replace(&files, find, with, r.case) {
                        let n = office.iter().find(|x| x.0 == p).map(|x| x.2).unwrap_or(1);
                        match res {
                            Ok(()) => report.add(&p, replace::Outcome::Changed(n)),
                            Err(e) => {
                                self.log(&format!("replace failed {p}: {e}"));
                                report.add(&p, replace::Outcome::Failed(e));
                            }
                        }
                    }
                }
            }
        }
        self.log(&format!("replace end: {} files changed, {} replacements", report.files_changed, report.replacements));
        // Folders not watched in real time still show the new size and date.
        let dirs: HashSet<String> = paths.iter().filter_map(|p| Path::new(p).parent().map(|d| d.to_string_lossy().into_owned())).collect();
        if report.files_changed > 0 {
            let me = self.clone();
            std::thread::spawn(move || me.refresh_dirs(&dirs.into_iter().collect::<Vec<_>>()));
        }
        Ok(report)
    }

    /// Hits `start..start+count` of a content search, in the order found.
    pub fn content_rows(&self, session: u32, generation: u64, start: usize, count: usize) -> Option<Vec<ContentHit>> {
        let hits = {
            let c = self.inner.content.lock();
            let r = c.get(&session).filter(|r| r.generation == generation)?;
            r.hits.clone()
        };
        let h = hits.lock();
        let end = (start + count).min(h.len());
        Some(h.get(start.min(end)..end).unwrap_or_default().to_vec())
    }

    fn query_loop(&self, rx: Receiver<QueryReq>) {
        while let Ok(first) = rx.recv() {
            // Only the newest request of each window matters.
            let mut latest: Vec<QueryReq> = vec![first];
            while let Ok(newer) = rx.try_recv() {
                latest.retain(|r| r.session != newer.session);
                latest.push(newer);
            }
            for req in latest {
                if req.cancel.is_cancelled() {
                    continue;
                }
                let t0 = Instant::now();
                let snap = self.inner.snapshot.load_full();
                let filters = self.inner.settings.read().filters.clone();
                let q = query::compile(&req.text, &req.filter, &query::Ctx { filters: &filters, now: jiff::Zoned::now(), options: req.options });
                let Some(hits) = search::run(&snap, &q, req.sort, req.descending, &req.cancel) else { continue };
                if req.cancel.is_cancelled() {
                    continue;
                }
                let count = hits.len();
                let total = snap.total();
                {
                    let mut all = self.inner.results.lock();
                    let list = all.entry(req.session).or_default();
                    list.push_back(Arc::new(ResultSet { generation: req.generation, snapshot: snap, hits }));
                    // Keep a few older result sets: a window may act on what it
                    // shows while a newer (real-time) refresh has just finished.
                    while list.len() > KEEP_RESULTS {
                        list.pop_front();
                    }
                }
                (self.inner.on_event)(Event::SearchDone {
                    session: req.session,
                    generation: req.generation,
                    count,
                    total,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    incomplete: q.incomplete,
                });
            }
        }
    }

    fn result(&self, session: u32, generation: u64) -> Option<Arc<ResultSet>> {
        self.inner.results.lock().get(&session)?.iter().rev().find(|r| r.generation == generation).cloned()
    }

    /// Rows `start..start+count` of search `generation`. `None` when that
    /// search has been superseded (the UI should wait for the next result).
    /// Rows of the newest finished search of window `session`, whatever its
    /// generation: the window adopts it if it is newer than what it shows, so
    /// a missed or late event can never leave the list empty.
    pub fn latest_rows(&self, session: u32, start: usize, count: usize) -> Option<(u64, usize, Vec<Row>)> {
        let generation = self.inner.results.lock().get(&session)?.back()?.generation;
        let r = self.result(session, generation)?;
        let rows = self.rows(session, generation, start, count)?;
        Some((generation, r.hits.len(), rows))
    }

    pub fn rows(&self, session: u32, generation: u64, start: usize, count: usize) -> Option<Vec<Row>> {
        let r = self.result(session, generation)?;
        let end = (start + count).min(r.hits.len());
        Some(
            r.hits
                .get(start.min(end)..end)
                .unwrap_or(&[])
                .iter()
                .map(|&h| {
                    let (s, i) = r.snapshot.get(h);
                    Row {
                        name: s.name(i).to_string(),
                        folder: s.folder_path(i),
                        size: s.size[i],
                        is_dir: s.is_dir(i),
                        modified_ms: ft_to_ms(s.modified[i]),
                        created_ms: ft_to_ms(s.created[i]),
                        ext: s.ext(i).to_string(),
                    }
                })
                .collect(),
        )
    }

    /// Full paths of the given result rows (for open, copy, export).
    /// Selected rows (`None` = every hit) as CSV (UTF-8 with BOM so Excel
    /// reads Japanese correctly) or as one full path per line.
    pub fn export(&self, session: u32, generation: u64, indices: Option<&[usize]>, csv: bool) -> Option<String> {
        let r = self.result(session, generation)?;
        let picked: Box<dyn Iterator<Item = &Hit>> = match indices {
            None => Box::new(r.hits.iter()),
            Some(ix) => Box::new(ix.iter().filter_map(|&k| r.hits.get(k))),
        };
        let tz = jiff::tz::TimeZone::system();
        let date = |ft: i64| -> String {
            if ft <= 0 {
                return String::new();
            }
            jiff::Timestamp::from_millisecond(ft_to_ms(ft)).map(|t| t.to_zoned(tz.clone()).strftime("%Y/%m/%d %H:%M:%S").to_string()).unwrap_or_default()
        };
        let q = |s: &str| if s.contains([',', '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() };
        let mut out = String::new();
        if csv {
            out.push('\u{FEFF}');
            out.push_str("名前,フォルダ,フルパス,種類,サイズ(バイト),更新日時,作成日時,拡張子\r\n");
        }
        for &h in picked {
            let (s, i) = r.snapshot.get(h);
            let full = s.full_path(i);
            if csv {
                let folder = s.folder_path(i);
                let row = [
                    q(s.name(i)),
                    q(&folder),
                    q(&full),
                    (if s.is_dir(i) { "フォルダ" } else { "ファイル" }).to_string(),
                    if s.is_dir(i) { String::new() } else { s.size[i].to_string() },
                    date(s.modified[i]),
                    date(s.created[i]),
                    q(s.ext(i)),
                ];
                out.push_str(&row.join(","));
            } else {
                out.push_str(&full);
            }
            out.push_str("\r\n");
        }
        Some(out)
    }

    /// Full paths of every hit of a search ("select all").
    pub fn all_paths(&self, session: u32, generation: u64) -> Option<Vec<String>> {
        let r = self.result(session, generation)?;
        Some(r.hits.iter().map(|&h| { let (s, i) = r.snapshot.get(h); s.full_path(i) }).collect())
    }

    pub fn paths(&self, session: u32, generation: u64, indices: &[usize]) -> Option<Vec<String>> {
        let r = self.result(session, generation)?;
        Some(indices.iter().filter_map(|&k| r.hits.get(k)).map(|&h| { let (s, i) = r.snapshot.get(h); s.full_path(i) }).collect())
    }

    /// Sum of file sizes of the given result rows.
    pub fn size_of(&self, session: u32, generation: u64, indices: &[usize]) -> Option<u64> {
        let r = self.result(session, generation)?;
        Some(indices.iter().filter_map(|&k| r.hits.get(k)).map(|&h| { let (s, i) = r.snapshot.get(h); s.size[i] }).sum())
    }

    // ---------------------------------------------------------------- scans

    /// Rescan one target, or every enabled target when `path` is `None`.
    pub fn rescan(&self, path: Option<&str>) {
        let targets: Vec<Target> = self.inner.settings.read().targets.iter().filter(|t| t.enabled).cloned().collect();
        for t in targets {
            if path.is_none_or(|p| key(p) == key(&t.path)) {
                self.start_scan(t);
            }
        }
    }

    /// Cancel one running scan, or all of them.
    pub fn cancel_scan(&self, path: Option<&str>) {
        for (k, r) in self.inner.running.lock().iter() {
            if path.is_none_or(|p| key(p) == *k) {
                r.cancel.cancel();
            }
        }
    }

    fn start_scan(&self, t: Target) {
        let k = key(&t.path);
        let mut running = self.inner.running.lock();
        if running.contains_key(&k) {
            return;
        }
        let progress = Arc::new(ScanProgress::default());
        let cancel = CancelToken::new();
        running.insert(k.clone(), RunningScan { cancel: cancel.clone() });
        drop(running);
        self.inner.info.lock().entry(k.clone()).or_default().last_attempt = Some(Instant::now());
        self.set_state(&k, Some(TargetState::Queued));
        let e = self.clone();
        std::thread::Builder::new()
            .name("ffs-scan-root".into())
            .spawn(move || e.run_scan(t, k, progress, cancel))
            .expect("scan thread");
        self.emit_status();
    }

    fn run_scan(&self, t: Target, k: String, progress: Arc<ScanProgress>, cancel: CancelToken) {
        let (opts, root) = {
            let s = self.inner.settings.read();
            let p = &s.performance;
            let net = t.is_network();
            (
                ScanOptions {
                    root: t.path.clone(),
                    include_subfolders: t.include_subfolders,
                    threads: if net { p.per_share_threads.min(p.network_threads).max(1) } else { p.local_threads.max(1) },
                    timeout: net.then(|| Duration::from_secs(p.network_timeout_secs.max(1))),
                    probe_timeout: net.then(|| Duration::from_millis(p.probe_timeout_ms.max(100))),
                    exclusions: CompiledExclusions::new(&s.exclusions),
                },
                t.path.clone(),
            )
        };
        self.log(&format!("scan start {root}"));
        // Report progress while the scan runs.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticker = {
            let e = self.clone();
            let done = done.clone();
            let k = k.clone();
            let pr = progress.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    e.set_state(
                        &k,
                        Some(TargetState::Scanning {
                            dirs: pr.dirs_done.load(Ordering::Relaxed),
                            entries: pr.entries.load(Ordering::Relaxed),
                            skipped: pr.skipped.load(Ordering::Relaxed),
                            current: pr.current.lock().clone(),
                        }),
                    );
                    e.emit_status();
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
        };
        let me = self.clone();
        let outcome = scan::scan(&opts, &cancel, progress.clone(), &move |rec| {
            let why = match rec.reason {
                SkipReason::Timeout => "timeout".to_string(),
                SkipReason::Error(e) => e,
            };
            me.log(&format!("skip {} : {why}", rec.path));
        });
        done.store(true, Ordering::SeqCst);
        let _ = ticker.join();
        let skipped = progress.skipped.load(Ordering::Relaxed);
        let state = match outcome {
            ScanOutcome::Complete { segment, degraded } => {
                let had_old = self.inner.segments.lock().contains_key(&k);
                if degraded && had_old {
                    self.log(&format!("scan degraded {root}: keeping previous index"));
                    if self.prune_target(&k) {
                        self.rebuild_snapshot();
                    }
                    Some(TargetState::Degraded)
                } else {
                    let n = segment.len();
                    let seg = Arc::new(segment);
                    if let Err(e) = persist::save(&self.index_dir(), &seg) {
                        self.log(&format!("save failed {root}: {e}"));
                    }
                    // The target may have been removed while it was scanning.
                    let still_wanted = self.inner.settings.read().targets.iter().any(|x| x.enabled && key(&x.path) == k);
                    if still_wanted {
                        self.inner.segments.lock().insert(k.clone(), seg);
                        // Exclusions may have changed while it was scanning.
                        self.prune_target(&k);
                        self.rebuild_snapshot();
                    }
                    self.log(&format!("scan done {root}: {} entries, {skipped} skipped", n - 1));
                    self.inner.dirty.lock().remove(&k);
                    if degraded { Some(TargetState::Degraded) } else { None }
                }
            }
            ScanOutcome::Cancelled => {
                self.log(&format!("scan cancelled {root}"));
                None
            }
            ScanOutcome::Offline(m) => {
                self.log(&format!("offline {root}: {m}"));
                Some(TargetState::Offline { message: m })
            }
            ScanOutcome::Failed(m) => {
                self.log(&format!("failed {root}: {m}"));
                Some(TargetState::Failed { message: m })
            }
        };
        self.inner.running.lock().remove(&k);
        {
            let mut info = self.inner.info.lock();
            let i = info.entry(k).or_default();
            i.state = state;
            i.skipped = skipped;
        }
        self.ensure_watchers();
        self.emit_status();
    }

    // ---------------------------------------------------------------- real-time updates

    /// Start watchers for targets that want one and have an index; stop the rest.
    fn ensure_watchers(&self) {
        let wanted: Vec<Target> = self.inner.settings.read().targets.iter().filter(|t| t.enabled && t.watch).cloned().collect();
        let mut w = self.inner.watchers.lock();
        w.retain(|k, c| {
            let keep = wanted.iter().any(|t| key(&t.path) == *k) && !c.is_cancelled();
            if !keep {
                c.cancel();
            }
            keep
        });
        for t in wanted {
            let k = key(&t.path);
            if w.contains_key(&k) || !self.inner.segments.lock().contains_key(&k) {
                continue;
            }
            if self.inner.watch_failed.lock().get(&k).is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
                continue;
            }
            let cancel = CancelToken::new();
            w.insert(k, cancel.clone());
            let e = self.clone();
            let _ = std::thread::Builder::new().name("ffs-watch".into()).spawn(move || e.watch_target(t, cancel));
        }
    }

    fn watch_target(&self, t: Target, cancel: CancelToken) {
        let k = key(&t.path);
        let (tx, rx) = unbounded::<WatchEvent>();
        let applier = {
            let e = self.clone();
            let (t, cancel) = (t.clone(), cancel.clone());
            std::thread::Builder::new().name("ffs-watch-apply".into()).spawn(move || e.apply_loop(t, rx, cancel)).ok()
        };
        self.log(&format!("watch start {}", t.path));
        self.emit_status();
        let r = watch::watch(&t.path, &cancel, &mut |ev| {
            let _ = tx.send(ev);
        });
        drop(tx);
        if let Err(err) = r {
            self.log(&format!("watch stopped {}: {err}", t.path));
            self.inner.watch_failed.lock().insert(k.clone(), Instant::now());
            cancel.cancel();
        }
        if let Some(a) = applier {
            let _ = a.join();
        }
        let mut w = self.inner.watchers.lock();
        if w.get(&k).is_some_and(|c| c.is_cancelled()) {
            w.remove(&k);
        }
        drop(w);
        self.emit_status();
    }

    /// Collect change batches (a short quiet period, at most two seconds),
    /// then patch the target's segment with them.
    fn apply_loop(&self, t: Target, rx: Receiver<WatchEvent>, cancel: CancelToken) {
        let k = key(&t.path);
        let mut dirs: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut overflow = false;
        fn take(ev: WatchEvent, dirs: &mut Vec<String>, seen: &mut HashSet<String>, overflow: &mut bool) {
            match ev {
            WatchEvent::Changed(d) => {
                for x in d {
                    if seen.insert(watch::dir_key(&x)) {
                        dirs.push(x);
                    }
                }
            }
            WatchEvent::Overflow => *overflow = true,
            }
        }
        while let Ok(first) = rx.recv() {
            take(first, &mut dirs, &mut seen, &mut overflow);
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(2) {
                match rx.recv_timeout(Duration::from_millis(400)) {
                    Ok(ev) => take(ev, &mut dirs, &mut seen, &mut overflow),
                    Err(_) => break,
                }
            }
            // A full scan is running: wait for it, then apply what changed meanwhile.
            while self.inner.running.lock().contains_key(&k) && !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(500));
                while let Ok(ev) = rx.try_recv() {
                    take(ev, &mut dirs, &mut seen, &mut overflow);
                }
            }
            if cancel.is_cancelled() {
                return;
            }
            if overflow {
                self.log(&format!("watch overflow {}: full rescan", t.path));
                self.start_scan(t.clone());
            } else if !dirs.is_empty() {
                self.apply_changes(&t, &dirs, &cancel);
            }
            dirs.clear();
            seen.clear();
            overflow = false;
        }
    }

    fn apply_changes(&self, t: &Target, dirs: &[String], cancel: &CancelToken) {
        let k = key(&t.path);
        let Some(old) = self.inner.segments.lock().get(&k).cloned() else { return };
        let (excl, timeout) = {
            let s = self.inner.settings.read();
            (CompiledExclusions::new(&s.exclusions), t.is_network().then(|| Duration::from_secs(s.performance.network_timeout_secs.max(1))))
        };
        let scan_dir = |p: &str| {
            let opts = ScanOptions { root: p.to_string(), include_subfolders: t.include_subfolders, threads: 4, timeout, probe_timeout: None, exclusions: excl.clone() };
            match scan::scan(&opts, cancel, Arc::new(ScanProgress::default()), &|_| {}) {
                ScanOutcome::Complete { segment, .. } => Some(segment),
                _ => None,
            }
        };
        let started = Instant::now();
        let Some(new) = watch::patch(&old, dirs, &excl, &|d| fsys::list_dir(d), &scan_dir) else { return };
        let delta = new.len() as i64 - old.len() as i64;
        {
            let mut segs = self.inner.segments.lock();
            // A full scan may have replaced the segment meanwhile; its result wins.
            if !segs.get(&k).is_some_and(|cur| Arc::ptr_eq(cur, &old)) {
                return;
            }
            segs.insert(k.clone(), Arc::new(new));
        }
        self.inner.dirty.lock().insert(k);
        self.rebuild_snapshot();
        tracing::debug!("patched {} ({} folders, {delta:+} entries) in {:?}", t.path, dirs.len(), started.elapsed());
    }

    /// Save segments that were patched in memory.
    fn save_dirty(&self) {
        let keys: Vec<String> = self.inner.dirty.lock().drain().collect();
        for k in keys {
            let Some(seg) = self.inner.segments.lock().get(&k).cloned() else { continue };
            if let Err(e) = persist::save(&self.index_dir(), &seg) {
                self.log(&format!("save failed {}: {e}", seg.root));
            }
        }
    }

    /// Save pending real-time changes now (call before the app exits).
    /// Re-read folders this app just changed itself (a rename), so the index
    /// follows at once even where real-time updates are off.
    pub fn refresh_dirs(&self, dirs: &[String]) {
        let targets: Vec<Target> = self.inner.settings.read().targets.iter().filter(|t| t.enabled).cloned().collect();
        for t in targets {
            let root = scan::norm(&t.path);
            let mine: Vec<String> = dirs
                .iter()
                .filter(|d| {
                    let d = scan::norm(d);
                    d == root || d.starts_with(&format!("{root}{}", crate::segment::SEP))
                })
                .cloned()
                .collect();
            if !mine.is_empty() && !self.inner.running.lock().contains_key(&key(&t.path)) {
                self.apply_changes(&t, &mine, &CancelToken::new());
            }
        }
    }

    pub fn flush(&self) {
        self.save_dirty();
    }

    fn set_state(&self, k: &str, s: Option<TargetState>) {
        self.inner.info.lock().entry(k.to_string()).or_default().state = s;
    }

    fn log(&self, line: &str) {
        tracing::info!("{line}");
        if let Some(f) = self.inner.log.lock().as_mut() {
            let ms = ft_to_ms(now_filetime());
            let ts = jiff::Timestamp::from_millisecond(ms).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default();
            let _ = writeln!(f, "{ts} {line}");
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.inner.data_dir.join("logs").join("scan.log")
    }

    // ---------------------------------------------------------------- status

    pub fn status(&self) -> Status {
        let settings = self.inner.settings.read().clone();
        let segs = self.inner.segments.lock().clone();
        let watching: HashSet<String> = self.inner.watchers.lock().keys().cloned().collect();
        let info = self.inner.info.lock();
        let targets: Vec<TargetStatus> = settings
            .targets
            .iter()
            .map(|t| {
                let k = key(&t.path);
                let seg = segs.get(&k);
                let i = info.get(&k);
                TargetStatus {
                    path: t.path.clone(),
                    network: t.is_network(),
                    entries: seg.map(|s| s.len().saturating_sub(1)).unwrap_or(0),
                    last_scan_ms: seg.map(|s| ft_to_ms(s.scanned_at)).unwrap_or(0),
                    skipped_last_scan: i.map(|i| i.skipped).unwrap_or(0),
                    watching: watching.contains(&k),
                    state: if !t.enabled { TargetState::Disabled } else { i.and_then(|i| i.state.clone()).unwrap_or(TargetState::Idle) },
                }
            })
            .collect();
        let snap = self.inner.snapshot.load();
        Status {
            total: snap.total(),
            memory_bytes: snap.segments.iter().map(|s| s.memory_bytes()).sum(),
            scanning: !self.inner.running.lock().is_empty(),
            targets,
        }
    }

    fn emit_status(&self) {
        (self.inner.on_event)(Event::Status(self.status()));
    }

    // ---------------------------------------------------------------- settings

    pub fn settings(&self) -> Settings {
        self.inner.settings.read().clone()
    }

    /// Replace the settings, save them, drop indexes of removed or disabled
    /// targets and scan targets that have no index yet.
    // ---------------------------------------------------------------- backup / restore

    /// Write settings and every saved index to one file (a zip), so a whole
    /// setup (e.g. another site's NAS folders) can be switched back in later.
    /// Returns the number of indexes written.
    pub fn backup(&self, dest: &Path) -> Result<usize, String> {
        use zip::write::SimpleFileOptions;
        let s = self.settings();
        let tmp = dest.with_extension("ffsbak.tmp");
        let file = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let mut z = zip::ZipWriter::new(std::io::BufWriter::new(file));
        let opt = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(1)).large_file(true);
        let mut written = 0;
        let res: Result<(), String> = (|| {
            z.start_file("ffs-backup.json", opt).map_err(|e| e.to_string())?;
            let manifest = serde_json::json!({ "format": 1, "created_ms": ft_to_ms(now_filetime()), "targets": s.targets.iter().map(|t| &t.path).collect::<Vec<_>>() });
            z.write_all(manifest.to_string().as_bytes()).map_err(|e| e.to_string())?;
            z.start_file("settings.json", opt).map_err(|e| e.to_string())?;
            z.write_all(&serde_json::to_vec_pretty(&s).expect("serializable")).map_err(|e| e.to_string())?;
            for t in &s.targets {
                let name = persist::file_name_for(&t.path);
                let Ok(mut f) = std::fs::File::open(self.index_dir().join(&name)) else { continue };
                z.start_file(format!("index/{name}"), opt).map_err(|e| e.to_string())?;
                std::io::copy(&mut f, &mut z).map_err(|e| e.to_string())?;
                written += 1;
            }
            z.finish().map_err(|e| e.to_string())?.flush().map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        self.log(&format!("backup written: {} ({written} indexes)", dest.display()));
        Ok(written)
    }

    /// Replace settings and indexes with those of a backup file. Targets
    /// without an index in the backup are scanned afterwards.
    pub fn restore(&self, src: &Path) -> Result<(), String> {
        let f = std::fs::File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
        let mut z = zip::ZipArchive::new(std::io::BufReader::new(f)).map_err(|_| "バックアップファイルではありません".to_string())?;
        let settings: Settings = {
            let mut e = z.by_name("settings.json").map_err(|_| "バックアップファイルではありません（settings.json がない）".to_string())?;
            let mut t = String::new();
            std::io::Read::read_to_string(&mut e, &mut t).map_err(|e| e.to_string())?;
            serde_json::from_str(&t).map_err(|e| format!("設定が読めません: {e}"))?
        };
        // Stop everything that could write an index while we swap them.
        self.cancel_scan(None);
        for _ in 0..100 {
            if self.inner.running.lock().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let dir = self.index_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "ffi") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        for i in 0..z.len() {
            let mut e = z.by_index(i).map_err(|e| e.to_string())?;
            let Some(name) = e.name().ok().and_then(|n| n.strip_prefix("index/").map(str::to_string)) else { continue };
            // Only plain index file names: nothing may land outside the index folder.
            if !name.ends_with(".ffi") || name.contains(['/', '\\', ':']) || name.starts_with('.') {
                continue;
            }
            let tmp = dir.join(format!("{name}.tmp"));
            let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            std::io::copy(&mut e, &mut out).map_err(|e| e.to_string())?;
            drop(out);
            std::fs::rename(&tmp, dir.join(&name)).map_err(|e| e.to_string())?;
        }
        settings.save(&self.inner.data_dir.join("settings.json")).map_err(|e| e.to_string())?;
        *self.inner.settings.write() = settings.clone();
        self.inner.segments.lock().clear();
        self.inner.info.lock().clear();
        self.load_saved();
        for t in settings.targets.iter().filter(|t| t.enabled) {
            if !self.inner.segments.lock().contains_key(&key(&t.path)) {
                self.start_scan(t.clone());
            }
        }
        self.inner.dirty.lock().clear();
        self.ensure_watchers();
        self.log(&format!("restored from {}", src.display()));
        self.emit_status();
        Ok(())
    }

    pub fn set_settings(&self, s: Settings) -> std::io::Result<()> {
        s.save(&self.inner.data_dir.join("settings.json"))?;
        let old = std::mem::replace(&mut *self.inner.settings.write(), s.clone());
        let wanted: Vec<String> = s.targets.iter().filter(|t| t.enabled).map(|t| key(&t.path)).collect();
        for t in &old.targets {
            let k = key(&t.path);
            if !s.targets.iter().any(|x| key(&x.path) == k) {
                persist::remove(&self.index_dir(), &t.path);
                self.cancel_scan(Some(&t.path));
            }
        }
        self.inner.segments.lock().retain(|k, _| wanted.contains(k));
        // Reload saved indexes for targets that were re-enabled.
        for t in s.targets.iter().filter(|t| t.enabled) {
            let k = key(&t.path);
            if !self.inner.segments.lock().contains_key(&k) {
                if let Ok(seg) = persist::load(&self.index_dir(), &t.path) {
                    self.inner.segments.lock().insert(k, Arc::new(seg));
                }
            }
        }
        self.rebuild_snapshot();
        // New exclusions take effect at once on what is indexed; a rescan is
        // only needed when something that was excluded may now be included.
        let loosened = loosened(&old.exclusions, &s.exclusions);
        if old.exclusions != s.exclusions {
            let me = self.clone();
            std::thread::spawn(move || me.prune_all());
        }
        for t in s.targets.iter().filter(|t| t.enabled) {
            if loosened || !self.inner.segments.lock().contains_key(&key(&t.path)) {
                self.start_scan(t.clone());
            }
        }
        self.ensure_watchers();
        self.emit_status();
        Ok(())
    }

    // ---------------------------------------------------------------- schedule

    fn scheduler_loop(&self) {
        // First pass right away: scan anything without an index.
        loop {
            let targets: Vec<Target> = self.inner.settings.read().targets.iter().filter(|t| t.enabled).cloned().collect();
            let now = jiff::Zoned::now();
            for t in targets {
                let k = key(&t.path);
                let last = self.inner.segments.lock().get(&k).map(|s| s.scanned_at);
                // An offline or failed target keeps its old scan time, so wait
                // 10 minutes between attempts instead of retrying every pass.
                let backoff = self.inner.info.lock().get(&k).is_some_and(|i| {
                    matches!(i.state, Some(TargetState::Offline { .. } | TargetState::Failed { .. } | TargetState::Degraded))
                        && i.last_attempt.is_some_and(|a| a.elapsed() < Duration::from_secs(600))
                });
                if !backoff && is_due(&t.schedule, last, &now) {
                    self.start_scan(t);
                }
            }
            self.ensure_watchers();
            self.save_dirty();
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}

/// Whether a target should be scanned now. `last` is the FILETIME of the last
/// complete scan; a target that was never scanned is always due.
fn is_due(schedule: &Schedule, last: Option<i64>, now: &jiff::Zoned) -> bool {
    let Some(last) = last else { return true };
    let last_ms = ft_to_ms(last);
    let now_ms = now.timestamp().as_millisecond();
    match schedule {
        Schedule::Never => false,
        Schedule::Interval { hours } => now_ms - last_ms >= (*hours as i64).max(1) * 3_600_000,
        Schedule::Daily { hour, minute } => {
            let Ok(today) = now.date().at(*hour as i8, *minute as i8, 0, 0).to_zoned(now.time_zone().clone()) else { return false };
            let slot = if today.timestamp() <= now.timestamp() { today } else { match today.yesterday() { Ok(y) => y, Err(_) => return false } };
            last_ms < slot.timestamp().as_millisecond()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Exclusions;
    use crate::fsys::unix_to_filetime;

    fn zoned(s: &str) -> jiff::Zoned {
        s.parse().unwrap()
    }

    fn ft_of(z: &jiff::Zoned) -> i64 {
        unix_to_filetime(z.timestamp().as_second(), 0)
    }

    #[test]
    fn backup_and_restore() {
        let data = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        std::fs::write(files.path().join("needle.txt"), "x").unwrap();
        let root = files.path().to_string_lossy().to_string();
        let e = Engine::start(data.path(), |_| {});
        let mut s = e.settings();
        s.targets = vec![Target { path: root.clone(), enabled: true, include_subfolders: true, schedule: Schedule::Never, watch: false }];
        e.set_settings(s).unwrap();
        for _ in 0..200 {
            if e.status().total == 1 && !e.status().scanning {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let bak = data.path().join("site-a.ffsbak");
        assert_eq!(e.backup(&bak).unwrap(), 1);

        // Switch to another setup, then restore the first one.
        let mut other = e.settings();
        other.targets.clear();
        e.set_settings(other).unwrap();
        assert_eq!(e.status().total, 0);
        e.restore(&bak).unwrap();
        assert_eq!(e.settings().targets[0].path, root);
        assert_eq!(e.status().total, 1, "index restored without rescanning");
        assert!(e.restore(&files.path().join("needle.txt")).is_err());
    }

    #[test]
    fn daily_schedule() {
        let d = Schedule::Daily { hour: 3, minute: 0 };
        let now = zoned("2026-12-17T10:00:00+09:00[Asia/Tokyo]");
        assert!(is_due(&d, Some(ft_of(&zoned("2026-12-17T02:59:00+09:00[Asia/Tokyo]"))), &now));
        assert!(!is_due(&d, Some(ft_of(&zoned("2026-12-17T03:01:00+09:00[Asia/Tokyo]"))), &now));
        let early = zoned("2026-12-17T02:00:00+09:00[Asia/Tokyo]");
        assert!(!is_due(&d, Some(ft_of(&zoned("2026-12-16T03:05:00+09:00[Asia/Tokyo]"))), &early));
        assert!(is_due(&d, None, &now));
        assert!(!is_due(&Schedule::Never, Some(0), &now));
    }

    #[test]
    fn end_to_end_scan_and_search() {
        let data = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tree.path().join("sub")).unwrap();
        std::fs::write(tree.path().join("sub/見積書.xlsx"), b"abc").unwrap();
        std::fs::write(tree.path().join("readme.txt"), b"a").unwrap();
        let s = Settings {
            targets: vec![Target { path: tree.path().to_string_lossy().into(), enabled: true, include_subfolders: true, schedule: Schedule::Never, watch: false }],
            exclusions: Exclusions { exclude_hidden: false, exclude_system: false, folders: vec![], patterns: vec![] },
            ..Settings::default()
        };
        s.save(&data.path().join("settings.json")).unwrap();

        let (tx, rx) = unbounded::<Event>();
        let eng = Engine::start(data.path(), move |e| { let _ = tx.send(e); });
        // The scheduler scans the target because it has no index yet.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Event::IndexChanged { total }) = rx.recv_timeout(Duration::from_millis(200)) {
                if total == 3 {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "scan did not finish");
        }
        let g = eng.search(1, "見積 ext:xlsx", "", Default::default(), SortKey::Name, false);
        loop {
            if let Ok(Event::SearchDone { generation, count, .. }) = rx.recv_timeout(Duration::from_secs(5)) {
                if generation == g {
                    assert_eq!(count, 1);
                    break;
                }
            }
        }
        let rows = eng.rows(1, g, 0, 10).unwrap();
        assert_eq!(rows[0].name, "見積書.xlsx");
        assert_eq!(rows[0].size, 3);
        assert!(rows[0].folder.ends_with("sub"));
        assert!(eng.rows(1, g + 1, 0, 10).is_none());
        assert!(eng.rows(2, g, 0, 10).is_none());

        // Restart: the saved index is searchable immediately, before any scan.
        drop(eng);
        let eng2 = Engine::start(data.path(), |_| {});
        assert_eq!(eng2.status().total, 3);
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;

    #[test]
    fn csv_and_text_export() {
        let data = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        std::fs::write(files.path().join("見積,A.txt"), "x").unwrap();
        std::fs::write(files.path().join("b.txt"), "xy").unwrap();
        let e = Engine::start(data.path(), |_| {});
        let mut s = e.settings();
        s.targets = vec![Target { path: files.path().to_string_lossy().into(), enabled: true, include_subfolders: true, schedule: Schedule::Never, watch: false }];
        e.set_settings(s).unwrap();
        for _ in 0..200 {
            if e.status().total == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let g = e.search(0, "", "", query::Options::default(), SortKey::Name, false);
        let mut ok = false;
        for _ in 0..200 {
            if e.result(0, g).is_some() {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ok);
        let csv = e.export(0, g, None, true).unwrap();
        assert!(csv.starts_with("\u{FEFF}名前,"));
        assert!(csv.contains("\"見積,A.txt\""), "{csv}");
        assert_eq!(csv.lines().count(), 3);
        let txt = e.export(0, g, Some(&[1]), false).unwrap();
        assert_eq!(txt.lines().count(), 1);
        // A newer search must not invalidate the list the window still shows.
        let g2 = e.search(0, "b", "", query::Options::default(), SortKey::Name, false);
        for _ in 0..200 {
            if e.result(0, g2).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(e.latest_rows(0, 0, 10).unwrap().0, g2);
        assert_eq!(e.all_paths(0, g).map(|p| p.len()), Some(2));

        // Adding an excluded folder drops it from results at once.
        std::fs::create_dir(files.path().join("Backup")).unwrap();
        std::fs::write(files.path().join("Backup").join("b2.txt"), "z").unwrap();
        e.rescan(None);
        for _ in 0..300 {
            if e.status().total == 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(e.status().total, 4);
        let mut s = e.settings();
        s.exclusions.folders.push(files.path().join("BACKUP").to_string_lossy().into());
        e.set_settings(s).unwrap();
        for _ in 0..300 {
            if e.status().total == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(e.status().total, 2);
        assert!(txt.trim_end().ends_with("見積,A.txt"), "{txt}");
    }
}
