//! Parallel search over an index snapshot.
//!
//! Phase 1 syntax: space separated terms are ANDed; `"..."` keeps spaces;
//! `*` and `?` match the whole name; a term containing `\` or `/` is matched
//! against the full path; `!term` or `-term` excludes. The full Everything
//! compatible grammar replaces [`Query::parse`] in Phase 2.

use crate::cancel::CancelToken;
use crate::segment::{fold, Segment, SEP};
use crate::wildcard;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::sync::{Arc, OnceLock};

/// Index of one entry across the snapshot: segment number in the high half.
pub type Hit = u64;

#[inline]
pub fn hit(seg: usize, idx: usize) -> Hit {
    ((seg as u64) << 32) | idx as u64
}

#[inline]
pub fn unhit(h: Hit) -> (usize, usize) {
    ((h >> 32) as usize, (h & 0xffff_ffff) as usize)
}

/// Everything the searches can see, swapped in whole when a scan completes.
#[derive(Default)]
pub struct Snapshot {
    pub segments: Vec<Arc<Segment>>,
    name_order: OnceLock<Arc<Vec<Hit>>>,
}

impl Snapshot {
    pub fn new(segments: Vec<Arc<Segment>>) -> Self {
        Snapshot { segments, name_order: OnceLock::new() }
    }

    pub fn total(&self) -> usize {
        // The root entry of each segment is not counted as an item.
        self.segments.iter().map(|s| s.len().saturating_sub(1)).sum()
    }

    pub fn get(&self, h: Hit) -> (&Segment, usize) {
        let (s, i) = unhit(h);
        (&self.segments[s], i)
    }

    /// Every entry ordered by name, built once per snapshot (in parallel) and
    /// reused, so name-sorted results come out sorted with no sort at all.
    pub fn name_order(&self) -> Arc<Vec<Hit>> {
        self.name_order
            .get_or_init(|| {
                let mut all: Vec<Hit> = self
                    .segments
                    .iter()
                    .enumerate()
                    .flat_map(|(s, seg)| (1..seg.len()).map(move |i| hit(s, i)))
                    .collect();
                all.par_sort_unstable_by(|&a, &b| self.cmp(a, b, SortKey::Name));
                Arc::new(all)
            })
            .clone()
    }

    fn cmp(&self, a: Hit, b: Hit, key: SortKey) -> Ordering {
        let (sa, ia) = self.get(a);
        let (sb, ib) = self.get(b);
        let by_name = || sa.folded_name(ia).cmp(sb.folded_name(ib)).then_with(|| sa.name(ia).cmp(sb.name(ib)));
        match key {
            SortKey::Name => by_name(),
            SortKey::Path => sa.folder_path(ia).to_lowercase().cmp(&sb.folder_path(ib).to_lowercase()).then_with(by_name),
            SortKey::Size => sa.size[ia].cmp(&sb.size[ib]).then_with(by_name),
            SortKey::Modified => sa.modified[ia].cmp(&sb.modified[ib]).then_with(by_name),
            SortKey::Created => sa.created[ia].cmp(&sb.created[ib]).then_with(by_name),
            SortKey::Ext => sa.ext(ia).cmp(sb.ext(ib)).then_with(by_name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    #[default]
    Name,
    Path,
    Size,
    Modified,
    Created,
    Ext,
}

#[derive(Debug, Clone, PartialEq)]
enum Term {
    Contains(String),
    Wildcard(String),
    PathContains(String),
    PathWildcard(String),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Query {
    must: Vec<Term>,
    must_not: Vec<Term>,
}

impl Query {
    pub fn parse(text: &str) -> Query {
        let mut q = Query::default();
        for raw in split_terms(text) {
            let (neg, t) = match raw.strip_prefix('!').or_else(|| raw.strip_prefix('-')) {
                Some(rest) if !rest.is_empty() => (true, rest.to_string()),
                _ => (false, raw),
            };
            let t = fold(&t);
            if t.is_empty() {
                continue;
            }
            let is_path = t.contains(['\\', '/']);
            let t = if is_path { t.replace(['\\', '/'], &SEP.to_string()) } else { t };
            let term = match (is_path, wildcard::has_wildcard(&t)) {
                (false, false) => Term::Contains(t),
                (false, true) => Term::Wildcard(t),
                (true, false) => Term::PathContains(t),
                (true, true) => Term::PathWildcard(t),
            };
            if neg {
                q.must_not.push(term)
            } else {
                q.must.push(term)
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        self.must.is_empty() && self.must_not.is_empty()
    }

    fn matches(&self, seg: &Segment, i: usize) -> bool {
        // Cheap name terms first, path terms (which build a string) last.
        let name = seg.folded_name(i);
        let mut path: Option<String> = None;
        let mut test = |t: &Term| match t {
            Term::Contains(s) => memchr::memmem::find(name.as_bytes(), s.as_bytes()).is_some(),
            Term::Wildcard(p) => wildcard::matches(p, name),
            Term::PathContains(s) => {
                let p = path.get_or_insert_with(|| fold(&seg.full_path(i)));
                memchr::memmem::find(p.as_bytes(), s.as_bytes()).is_some()
            }
            Term::PathWildcard(w) => wildcard::matches(w, path.get_or_insert_with(|| fold(&seg.full_path(i)))),
        };
        self.must.iter().all(&mut test) && !self.must_not.iter().any(&mut test)
    }
}

fn split_terms(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

const CHUNK: usize = 16 * 1024;

/// Run `query`, sorted by `key`. Returns `None` when cancelled part way.
pub fn run(snap: &Snapshot, query: &Query, key: SortKey, descending: bool, cancel: &CancelToken) -> Option<Vec<Hit>> {
    let mut hits: Vec<Hit> = if key == SortKey::Name {
        let order = snap.name_order();
        if query.is_empty() {
            order.as_ref().clone()
        } else {
            let parts: Vec<Option<Vec<Hit>>> = order
                .par_chunks(CHUNK)
                .map(|chunk| {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    Some(chunk.iter().copied().filter(|&h| { let (s, i) = snap.get(h); query.matches(s, i) }).collect())
                })
                .collect();
            flatten(parts)?
        }
    } else {
        let ranges: Vec<(usize, usize, usize)> = snap
            .segments
            .iter()
            .enumerate()
            .flat_map(|(s, seg)| (1..seg.len()).step_by(CHUNK).map(move |a| (s, a, (a + CHUNK).min(seg.len()))))
            .collect();
        let parts: Vec<Option<Vec<Hit>>> = ranges
            .par_iter()
            .map(|&(s, a, b)| {
                if cancel.is_cancelled() {
                    return None;
                }
                let seg = &snap.segments[s];
                Some((a..b).filter(|&i| query.matches(seg, i)).map(|i| hit(s, i)).collect())
            })
            .collect();
        let mut v = flatten(parts)?;
        if cancel.is_cancelled() {
            return None;
        }
        v.par_sort_unstable_by(|&a, &b| snap.cmp(a, b, key));
        v
    };
    if cancel.is_cancelled() {
        return None;
    }
    if descending {
        hits.reverse();
    }
    Some(hits)
}

fn flatten(parts: Vec<Option<Vec<Hit>>>) -> Option<Vec<Hit>> {
    let mut n = 0;
    for p in &parts {
        n += p.as_ref()?.len();
    }
    let mut out = Vec::with_capacity(n);
    for p in parts {
        out.extend(p?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{RawEntry, ATTR_DIR};

    fn snap() -> Snapshot {
        let mut s = Segment::new("C:");
        let e = |n: &str, size: u64, a: u32| RawEntry { name: n.into(), size, modified: size as i64, created: 0, attrs: a };
        let docs = s.push(0, &e("Docs", 0, ATTR_DIR));
        s.push(docs, &e("見積書 2026.xlsx", 300, 0));
        s.push(docs, &e("report.pdf", 100, 0));
        let bk = s.push(0, &e("backup", 0, ATTR_DIR));
        s.push(bk, &e("report.pdf", 200, 0));
        Snapshot::new(vec![Arc::new(s)])
    }

    fn names(sn: &Snapshot, q: &str, key: SortKey, desc: bool) -> Vec<String> {
        run(sn, &Query::parse(q), key, desc, &CancelToken::new())
            .unwrap()
            .into_iter()
            .map(|h| { let (s, i) = sn.get(h); format!("{}|{}", s.name(i), s.size[i]) })
            .collect()
    }

    #[test]
    fn and_not_wildcard_path() {
        let sn = snap();
        assert_eq!(sn.total(), 5);
        assert_eq!(names(&sn, "REPORT", SortKey::Size, false), vec!["report.pdf|100", "report.pdf|200"]);
        assert_eq!(names(&sn, "report !\\backup\\", SortKey::Name, false), vec!["report.pdf|100"]);
        assert_eq!(names(&sn, "*.pdf", SortKey::Size, true), vec!["report.pdf|200", "report.pdf|100"]);
        assert_eq!(names(&sn, "\"見積書 2026\"", SortKey::Name, false), vec!["見積書 2026.xlsx|300"]);
        assert_eq!(names(&sn, "docs\\report", SortKey::Name, false), vec!["report.pdf|100"]);
        assert_eq!(names(&sn, "", SortKey::Name, false).len(), 5);
    }

    #[test]
    fn cancelled_returns_none() {
        let sn = snap();
        let c = CancelToken::new();
        c.cancel();
        assert!(run(&sn, &Query::parse("x"), SortKey::Size, false, &c).is_none());
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use crate::segment::{RawEntry, ATTR_DIR};
    use std::time::Instant;

    /// `cargo test --release -p ffs-engine bench_one_million -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_one_million() {
        let mut s = Segment::new("C:");
        let words = ["report", "見積書", "invoice", "photo", "backup", "draft", "最終版", "data"];
        let mut dirs = vec![0u32];
        for i in 0..1_000_000u32 {
            let parent = dirs[(i as usize * 7919) % dirs.len()];
            let w = words[i as usize % words.len()];
            if i % 20 == 0 {
                dirs.push(s.push(parent, &RawEntry { name: format!("{w}_{i}"), size: 0, modified: i as i64, created: 0, attrs: ATTR_DIR }));
            } else {
                s.push(parent, &RawEntry { name: format!("{w}_{i}.pdf"), size: i as u64 * 31 % 100_000, modified: i as i64, created: 0, attrs: 0 });
            }
        }
        let sn = Snapshot::new(vec![Arc::new(s)]);
        let t = Instant::now();
        sn.name_order();
        println!("name order build: {:?}", t.elapsed());
        for (q, k) in [("", SortKey::Name), ("report", SortKey::Name), ("見積 12", SortKey::Name), ("*.pdf", SortKey::Size), ("ph", SortKey::Modified), ("zzz", SortKey::Name)] {
            let t = Instant::now();
            let n = run(&sn, &Query::parse(q), k, false, &CancelToken::new()).unwrap().len();
            println!("{q:>10} {k:?}: {n} hits in {:?}", t.elapsed());
        }
    }
}
