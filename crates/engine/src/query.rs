//! Everything compatible query language.
//!
//! ```text
//! query    := and
//! and      := or ( <space> or )*          space = AND, the weakest operator
//! or       := not ( '|' not )*            '|' binds tighter than space
//! not      := ('!' | '-')* term
//! term     := '<' query '>' | word
//! word     := [modifier ':']* ( function ':' value | text )
//! ```
//!
//! Modifiers: `case:` `nocase:` `regex:` `ww:`/`wholeword:` `path:` `file:` `folder:`.
//! Functions: `ext:` `size:` `dm:`/`datemodified:`/`date:` `dc:`/`datecreated:`
//! `empty:` `parent:`/`infolder:` and one macro per type filter (`doc:`, `pic:`, ...).
//!
//! Every value is turned into a range up front, so evaluation is plain
//! comparisons. AND children are sorted cheapest first.

use crate::config::TypeFilter;
use crate::fsys::unix_to_filetime;
use crate::segment::{fold, Segment, SEP};
use crate::wildcard;
use regex::Regex;
use std::collections::HashSet;

#[derive(Debug, Clone)]
pub enum Matcher {
    Substring { needle: String, case: bool },
    Wildcard { pattern: String, case: bool },
    Regex(Regex),
}

impl Matcher {
    fn test(&self, original: &str, folded: &str) -> bool {
        match self {
            Matcher::Substring { needle, case: false } => memchr::memmem::find(folded.as_bytes(), needle.as_bytes()).is_some(),
            Matcher::Substring { needle, case: true } => memchr::memmem::find(original.as_bytes(), needle.as_bytes()).is_some(),
            Matcher::Wildcard { pattern, case: false } => wildcard::matches(pattern, folded),
            Matcher::Wildcard { pattern, case: true } => wildcard::matches(pattern, original),
            Matcher::Regex(r) => r.is_match(original),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Pred {
    Name(Matcher),
    Path(Matcher),
    IsDir,
    IsFile,
    /// Lower-case extensions; an empty set means "no extension".
    Ext(HashSet<String>),
    /// Inclusive byte range, files only.
    Size(u64, u64),
    /// Half-open FILETIME range `[lo, hi)`.
    Modified(i64, i64),
    Created(i64, i64),
    EmptyFolder,
    /// Folded full path of the containing folder.
    Parent(String),
    True,
    False,
}

#[derive(Debug, Clone)]
pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Pred(Pred),
}

#[derive(Debug, Clone)]
pub struct Compiled {
    pub root: Node,
    /// Some part could not be understood yet (e.g. `size:>` while typing); it was ignored.
    pub incomplete: bool,
}

impl Compiled {
    pub fn matches_all(&self) -> bool {
        matches!(&self.root, Node::And(v) if v.is_empty()) || matches!(&self.root, Node::Pred(Pred::True))
    }

    #[inline]
    pub fn matches(&self, seg: &Segment, i: usize) -> bool {
        let mut cx = Cx { seg, i, path: None };
        eval(&self.root, &mut cx)
    }
}

struct Cx<'a> {
    seg: &'a Segment,
    i: usize,
    path: Option<(String, String)>,
}

impl Cx<'_> {
    fn path(&mut self) -> &(String, String) {
        if self.path.is_none() {
            let p = self.seg.full_path(self.i);
            let f = fold(&p);
            self.path = Some((p, f));
        }
        self.path.as_ref().unwrap()
    }
}

fn eval(n: &Node, cx: &mut Cx) -> bool {
    match n {
        Node::And(v) => v.iter().all(|c| eval(c, cx)),
        Node::Or(v) => v.iter().any(|c| eval(c, cx)),
        Node::Not(c) => !eval(c, cx),
        Node::Pred(p) => {
            let (s, i) = (cx.seg, cx.i);
            match p {
                Pred::Name(m) => m.test(s.name(i), s.folded_name(i)),
                Pred::Path(m) => {
                    let (o, f) = cx.path();
                    m.test(o, f)
                }
                Pred::IsDir => s.is_dir(i),
                Pred::IsFile => !s.is_dir(i),
                Pred::Ext(set) => !s.is_dir(i) && (if set.is_empty() { s.ext(i).is_empty() } else { set.contains(s.ext(i)) }),
                Pred::Size(lo, hi) => !s.is_dir(i) && s.size[i] >= *lo && s.size[i] <= *hi,
                Pred::Modified(lo, hi) => s.modified[i] > 0 && s.modified[i] >= *lo && s.modified[i] < *hi,
                Pred::Created(lo, hi) => s.created[i] > 0 && s.created[i] >= *lo && s.created[i] < *hi,
                Pred::EmptyFolder => s.is_dir(i) && s.child_count[i] == 0,
                Pred::Parent(p) => fold(&s.folder_path(i)) == *p,
                Pred::True => true,
                Pred::False => false,
            }
        }
    }
}

fn cost(n: &Node) -> u32 {
    match n {
        Node::Pred(p) => match p {
            Pred::True | Pred::False | Pred::IsDir | Pred::IsFile | Pred::EmptyFolder | Pred::Size(..) | Pred::Modified(..) | Pred::Created(..) => 0,
            Pred::Ext(_) => 1,
            Pred::Name(Matcher::Regex(_)) => 4,
            Pred::Name(_) => 2,
            Pred::Parent(_) => 5,
            Pred::Path(_) => 6,
        },
        Node::Not(c) => cost(c),
        Node::And(v) | Node::Or(v) => v.iter().map(cost).max().unwrap_or(0) + 1,
    }
}

// ------------------------------------------------------------------ lexer

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Or,
    Not,
    Open,
    Close,
    Space,
}

fn lex(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c.is_whitespace() {
            if out.last() != Some(&Tok::Space) {
                out.push(Tok::Space);
            }
            i += 1;
            continue;
        }
        match c {
            '|' => {
                out.push(Tok::Or);
                i += 1;
                continue;
            }
            '<' => {
                out.push(Tok::Open);
                i += 1;
                continue;
            }
            '>' => {
                out.push(Tok::Close);
                i += 1;
                continue;
            }
            '!' => {
                out.push(Tok::Not);
                i += 1;
                continue;
            }
            '-' if i + 1 < cs.len() && !cs[i + 1].is_whitespace() && !cs[i + 1].is_ascii_digit() && at_word_start(&out) => {
                out.push(Tok::Not);
                i += 1;
                continue;
            }
            _ => {}
        }
        // A word runs to whitespace, '|' or a closing '>'. Inside quotes
        // everything is literal; after a ':' the comparison characters
        // '<' and '>' belong to the value (size:<1mb, dm:>=2026-12-01).
        let mut w = String::new();
        let mut quoted = false;
        let mut seen_colon = false;
        while i < cs.len() {
            let c = cs[i];
            if c == '"' {
                quoted = !quoted;
                w.push('"');
                i += 1;
                continue;
            }
            if !quoted {
                if c.is_whitespace() || c == '|' {
                    break;
                }
                if c == '>' || c == '<' {
                    let value_op = seen_colon && (w.ends_with(':') || w.ends_with('<') || w.ends_with('>'));
                    if !value_op {
                        break;
                    }
                }
                if c == ':' {
                    seen_colon = true;
                }
            }
            w.push(c);
            i += 1;
        }
        out.push(Tok::Word(w));
    }
    out
}

fn at_word_start(out: &[Tok]) -> bool {
    matches!(out.last(), None | Some(Tok::Space | Tok::Or | Tok::Open | Tok::Not))
}

// ------------------------------------------------------------------ parser

pub struct Ctx<'a> {
    pub filters: &'a [TypeFilter],
    pub now: jiff::Zoned,
    pub options: Options,
}

/// Search option buttons: defaults applied to every text term.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Options {
    #[serde(default)]
    pub case: bool,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub path: bool,
    #[serde(default)]
    pub whole_word: bool,
}

struct P<'a> {
    toks: Vec<Tok>,
    pos: usize,
    cx: &'a Ctx<'a>,
    incomplete: bool,
}

impl P<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn skip_space(&mut self) {
        while self.peek() == Some(&Tok::Space) {
            self.pos += 1;
        }
    }
    fn and(&mut self) -> Node {
        let mut v = Vec::new();
        loop {
            self.skip_space();
            match self.peek() {
                None | Some(Tok::Close) => break,
                Some(Tok::Or) => {
                    self.pos += 1; // stray '|'
                }
                _ => v.push(self.or()),
            }
        }
        Node::And(v)
    }
    fn or(&mut self) -> Node {
        let mut v = vec![self.not()];
        loop {
            // `a | b` and `a|b` both mean OR.
            let save = self.pos;
            self.skip_space();
            if self.peek() == Some(&Tok::Or) {
                self.pos += 1;
                self.skip_space();
                match self.peek() {
                    None | Some(Tok::Close) => break,
                    _ => v.push(self.not()),
                }
            } else {
                self.pos = save;
                break;
            }
        }
        if v.len() == 1 { v.pop().unwrap() } else { Node::Or(v) }
    }
    fn not(&mut self) -> Node {
        if self.peek() == Some(&Tok::Not) {
            self.pos += 1;
            match self.peek() {
                None | Some(Tok::Space) | Some(Tok::Close) => Node::Pred(Pred::True),
                _ => Node::Not(Box::new(self.not())),
            }
        } else {
            self.term()
        }
    }
    fn term(&mut self) -> Node {
        match self.peek().cloned() {
            Some(Tok::Open) => {
                self.pos += 1;
                let n = self.and();
                if self.peek() == Some(&Tok::Close) {
                    self.pos += 1;
                }
                n
            }
            Some(Tok::Word(w)) => {
                self.pos += 1;
                self.word(&w)
            }
            _ => {
                self.pos += 1;
                Node::Pred(Pred::True)
            }
        }
    }

    fn word(&mut self, w: &str) -> Node {
        let o = self.cx.options;
        let mut case = o.case;
        let mut regex = o.regex;
        let mut whole = o.whole_word;
        let mut path = o.path;
        let mut kind: Option<Pred> = None;
        let mut rest = w;
        loop {
            let Some((head, tail)) = split_fn(rest) else { break };
            match head.as_str() {
                "case" => case = true,
                "nocase" => case = false,
                "regex" => regex = true,
                "ww" | "wholeword" | "wholewords" => whole = true,
                "path" => path = true,
                "file" | "files" => kind = Some(Pred::IsFile),
                "folder" | "folders" => kind = Some(Pred::IsDir),
                "ext" => return self.with_kind(kind, ext_pred(tail)),
                "size" => return self.with_kind(kind, self.size_pred(tail)),
                "dm" | "datemodified" | "date" => return self.with_kind(kind, self.date_pred(tail, true)),
                "dc" | "datecreated" => return self.with_kind(kind, self.date_pred(tail, false)),
                "empty" => return self.with_kind(kind, Some(Pred::EmptyFolder)),
                "parent" | "infolder" => {
                    let p = unquote(tail);
                    let p = fold(p.trim_end_matches(['\\', '/'])).replace(['\\', '/'], &SEP.to_string());
                    return self.with_kind(kind, if p.is_empty() { None } else { Some(Pred::Parent(p)) });
                }
                h => match self.cx.filters.iter().find(|f| f.macro_name == h) {
                    Some(f) => {
                        let ext = Node::Pred(Pred::Ext(f.extensions.iter().map(|e| fold(e)).collect()));
                        let text = self.text(tail, case, regex, whole, path);
                        return Node::And([Some(ext), text].into_iter().flatten().collect());
                    }
                    // Not a known prefix: `12:30` or `C:\...` are plain text.
                    None => break,
                },
            }
            rest = tail;
        }
        let text = self.text(rest, case, regex, whole, path);
        let nodes: Vec<Node> = [kind.map(Node::Pred), text].into_iter().flatten().collect();
        match nodes.len() {
            0 => Node::Pred(Pred::True),
            1 => nodes.into_iter().next().unwrap(),
            _ => Node::And(nodes),
        }
    }

    fn with_kind(&mut self, kind: Option<Pred>, p: Option<Pred>) -> Node {
        let p = match p {
            Some(p) => Node::Pred(p),
            None => {
                self.incomplete = true;
                Node::Pred(Pred::True)
            }
        };
        match kind {
            Some(k) => Node::And(vec![Node::Pred(k), p]),
            None => p,
        }
    }

    fn text(&mut self, raw: &str, case: bool, regex: bool, whole: bool, path: bool) -> Option<Node> {
        let t = unquote(raw);
        if t.is_empty() {
            return None;
        }
        let on_path = path || t.contains(['\\', '/']);
        let m = if regex || whole {
            let body = if regex { t.to_string() } else { format!(r"\b{}\b", regex::escape(t)) };
            let pat = if case { body } else { format!("(?i){body}") };
            match Regex::new(&pat) {
                Ok(r) => Matcher::Regex(r),
                Err(_) => {
                    self.incomplete = true;
                    return None;
                }
            }
        } else {
            let t = if on_path { t.replace(['\\', '/'], &SEP.to_string()) } else { t.to_string() };
            let t = if case { t } else { fold(&t) };
            if wildcard::has_wildcard(&t) {
                Matcher::Wildcard { pattern: t, case }
            } else {
                Matcher::Substring { needle: t, case }
            }
        };
        Some(Node::Pred(if on_path { Pred::Path(m) } else { Pred::Name(m) }))
    }

    fn size_pred(&self, v: &str) -> Option<Pred> {
        let v = unquote(v).trim().to_ascii_lowercase();
        let named = match v.as_str() {
            "empty" => Some((0, 0)),
            "tiny" => Some((0, 10 * KB)),
            "small" => Some((10 * KB + 1, 100 * KB)),
            "medium" => Some((100 * KB + 1, MB)),
            "large" => Some((MB + 1, 16 * MB)),
            "huge" => Some((16 * MB + 1, 128 * MB)),
            "gigantic" => Some((128 * MB + 1, u64::MAX)),
            _ => None,
        };
        if let Some((lo, hi)) = named {
            return Some(Pred::Size(lo, hi));
        }
        let (op, rest) = split_op(&v);
        if let Some((a, b)) = rest.split_once("..") {
            let (a, b) = (parse_size(a)?, parse_size(b)?);
            return Some(Pred::Size(a.min(b), a.max(b)));
        }
        let n = parse_size(rest)?;
        Some(match op {
            Op::Eq => Pred::Size(n, n),
            Op::Gt => Pred::Size(n.saturating_add(1), u64::MAX),
            Op::Ge => Pred::Size(n, u64::MAX),
            Op::Lt => {
                if n == 0 {
                    Pred::False
                } else {
                    Pred::Size(0, n - 1)
                }
            }
            Op::Le => Pred::Size(0, n),
        })
    }

    fn date_pred(&self, v: &str, modified: bool) -> Option<Pred> {
        let v = unquote(v).trim().to_ascii_lowercase();
        let (op, rest) = split_op(&v);
        let (lo, hi) = if let Some((a, b)) = rest.split_once("..") {
            let (a, b) = (parse_date(a, &self.cx.now)?, parse_date(b, &self.cx.now)?);
            (a.0.min(b.0), a.1.max(b.1))
        } else {
            let (s, e) = parse_date(rest, &self.cx.now)?;
            match op {
                Op::Eq => (s, e),
                Op::Gt => (e, i64::MAX),
                Op::Ge => (s, i64::MAX),
                Op::Lt => (i64::MIN, s),
                Op::Le => (i64::MIN, e),
            }
        };
        Some(if modified { Pred::Modified(lo, hi) } else { Pred::Created(lo, hi) })
    }
}

const KB: u64 = 1024;
const MB: u64 = 1024 * 1024;

/// `name:rest` when `name` is a plain word (letters only). `C:\x` and `12:30`
/// are not functions: a one-letter head is a drive letter.
fn split_fn(w: &str) -> Option<(String, &str)> {
    if w.starts_with('"') {
        return None;
    }
    let (h, t) = w.split_once(':')?;
    if h.len() < 2 || !h.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((h.to_ascii_lowercase(), t))
}

fn unquote(s: &str) -> &str {
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    // A quote in the middle (`path:"C:\a b"x`) is simply dropped by the lexer's
    // caller; keep the common forms cheap.
    s
}

fn ext_pred(v: &str) -> Option<Pred> {
    let set: HashSet<String> = unquote(v)
        .split([';', ','])
        .map(|e| fold(e.trim().trim_start_matches("*.").trim_start_matches('.')))
        .filter(|e| !e.is_empty())
        .collect();
    Some(Pred::Ext(set))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

fn split_op(v: &str) -> (Op, &str) {
    for (p, op) in [(">=", Op::Ge), ("<=", Op::Le), (">", Op::Gt), ("<", Op::Lt), ("=", Op::Eq)] {
        if let Some(r) = v.strip_prefix(p) {
            return (op, r.trim());
        }
    }
    (Op::Eq, v)
}

/// `100`, `100b`, `1.5mb`, `2g`. Binary units: 1kb = 1024 bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().ok()?;
    let mul: u64 = match unit.trim() {
        "" | "b" => 1,
        "k" | "kb" => KB,
        "m" | "mb" => MB,
        "g" | "gb" => 1024 * MB,
        "t" | "tb" => 1024 * 1024 * MB,
        _ => return None,
    };
    Some((n * mul as f64).round() as u64)
}

fn ft(z: &jiff::Zoned) -> i64 {
    let ts = z.timestamp();
    unix_to_filetime(ts.as_second(), ts.subsec_nanosecond().max(0) as u32)
}

/// A date expression as a half-open FILETIME range in local time.
pub fn parse_date(s: &str, now: &jiff::Zoned) -> Option<(i64, i64)> {
    use jiff::civil::Date;
    use jiff::ToSpan;
    let s = s.trim();
    let tz = now.time_zone().clone();
    let day = |d: Date| -> Option<jiff::Zoned> { d.to_zoned(tz.clone()).ok() };
    let today = now.date();
    let range = |a: Date, b: Date| -> Option<(i64, i64)> { Some((ft(&day(a)?), ft(&day(b)?))) };
    let week_start = today.checked_sub((today.weekday().to_monday_zero_offset() as i64).days()).ok()?;
    let month_start = today.first_of_month();
    let year_start = Date::new(today.year(), 1, 1).ok()?;
    match s {
        "today" => return range(today, today.tomorrow().ok()?),
        "yesterday" => return range(today.yesterday().ok()?, today),
        "thisweek" => return range(week_start, week_start.checked_add(1.week()).ok()?),
        "lastweek" => return range(week_start.checked_sub(1.week()).ok()?, week_start),
        "thismonth" => return range(month_start, month_start.checked_add(1.month()).ok()?),
        "lastmonth" => return range(month_start.checked_sub(1.month()).ok()?, month_start),
        "thisyear" => return range(year_start, year_start.checked_add(1.year()).ok()?),
        "lastyear" => return range(year_start.checked_sub(1.year()).ok()?, year_start),
        _ => {}
    }
    // last7days, last30days, past2weeks, last12hours ...
    if let Some(r) = s.strip_prefix("last").or_else(|| s.strip_prefix("past")) {
        let split = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
        let (n, unit) = r.split_at(split);
        let n: i64 = n.parse().ok()?;
        let span = match unit.trim_end_matches('s') {
            "minute" | "min" => n.minutes(),
            "hour" => n.hours(),
            "day" => n.days(),
            "week" => n.weeks(),
            "month" => n.months(),
            "year" => n.years(),
            _ => return None,
        };
        let from = now.checked_sub(span).ok()?;
        return Some((ft(&from), i64::MAX));
    }
    // Absolute: YYYY, YYYY-MM, YYYY-MM-DD, optional THH:MM[:SS]; '/' or '.' also accepted.
    let s = s.replace(['/', '.'], "-");
    let (dpart, tpart) = match s.split_once(['t', ' ']) {
        Some((d, t)) => (d.to_string(), Some(t.to_string())),
        None => (s.clone(), None),
    };
    let nums: Vec<&str> = dpart.split('-').collect();
    let y: i16 = nums.first()?.parse().ok()?;
    if !(1601..=9999).contains(&y) {
        return None;
    }
    match (nums.len(), tpart) {
        (1, None) => {
            let a = Date::new(y, 1, 1).ok()?;
            range(a, a.checked_add(1.year()).ok()?)
        }
        (2, None) => {
            let a = Date::new(y, nums[1].parse().ok()?, 1).ok()?;
            range(a, a.checked_add(1.month()).ok()?)
        }
        (3, None) => {
            let a = Date::new(y, nums[1].parse().ok()?, nums[2].parse().ok()?).ok()?;
            range(a, a.tomorrow().ok()?)
        }
        (3, Some(t)) => {
            let d = Date::new(y, nums[1].parse().ok()?, nums[2].parse().ok()?).ok()?;
            let tp: Vec<&str> = t.split(':').collect();
            let h: i8 = tp.first()?.parse().ok()?;
            let m: i8 = tp.get(1).map(|x| x.parse()).unwrap_or(Ok(0)).ok()?;
            let sec: i8 = tp.get(2).map(|x| x.parse()).unwrap_or(Ok(0)).ok()?;
            let z = d.at(h, m, sec, 0).to_zoned(tz.clone()).ok()?;
            // The resolution is what was written: a minute (or a second).
            let len = if tp.len() >= 3 { 1.second() } else { 1.minute() };
            let end = z.checked_add(len).ok()?;
            Some((ft(&z), ft(&end)))
        }
        _ => None,
    }
}

fn sort_and(n: Node) -> Node {
    match n {
        Node::And(v) => {
            let mut v: Vec<Node> = v.into_iter().map(sort_and).collect();
            v.sort_by_key(cost);
            Node::And(v)
        }
        Node::Or(v) => Node::Or(v.into_iter().map(sort_and).collect()),
        Node::Not(c) => Node::Not(Box::new(sort_and(*c))),
        p => p,
    }
}

/// Parse `text`, and AND it with the drop-down type filter `filter` (a macro
/// name such as `doc`, or `file` / `folder`; empty = everything).
pub fn compile(text: &str, filter: &str, cx: &Ctx) -> Compiled {
    let mut p = P { toks: lex(text), pos: 0, cx, incomplete: false };
    let mut root = p.and();
    // Unbalanced '>' at top level: keep going with what follows.
    while p.pos < p.toks.len() {
        p.pos += 1;
        if let Node::And(v) = &mut root {
            if let Node::And(more) = p.and() {
                v.extend(more);
            }
        }
    }
    let extra = match filter {
        "" | "all" => None,
        "file" => Some(Node::Pred(Pred::IsFile)),
        "folder" => Some(Node::Pred(Pred::IsDir)),
        f => cx.filters.iter().find(|x| x.macro_name == f).map(|x| Node::Pred(Pred::Ext(x.extensions.iter().map(|e| fold(e)).collect()))),
    };
    if let (Some(e), Node::And(v)) = (extra, &mut root) {
        v.push(e);
    }
    Compiled { root: sort_and(root), incomplete: p.incomplete }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_filters;
    use crate::segment::{RawEntry, ATTR_DIR};

    fn now() -> jiff::Zoned {
        "2026-12-17T10:00:00+09:00[Asia/Tokyo]".parse().unwrap()
    }

    fn ftz(s: &str) -> i64 {
        ft(&s.parse::<jiff::Zoned>().unwrap())
    }

    fn seg() -> Segment {
        let mut s = Segment::new("C:");
        let e = |n: &str, size: u64, m: &str, a: u32| RawEntry { name: n.into(), size, modified: ftz(m), created: ftz(m), attrs: a };
        let t0 = "2026-12-01T09:00:00+09:00[Asia/Tokyo]";
        let docs = s.push(0, &e("Docs", 0, t0, ATTR_DIR));
        s.push(docs, &e("Report 2026.pdf", 2 * MB, "2026-12-16T12:00:00+09:00[Asia/Tokyo]", 0));
        s.push(docs, &e("budget.xlsx", 100 * KB, "2026-12-08T00:00:30+09:00[Asia/Tokyo]", 0));
        s.push(docs, &e("empty.txt", 0, "2026-11-30T23:59:00+09:00[Asia/Tokyo]", 0));
        let bk = s.push(0, &e("backup", 0, t0, ATTR_DIR));
        s.push(bk, &e("report-old.doc", 500, "2025-05-05T05:00:00+09:00[Asia/Tokyo]", 0));
        s.push(0, &e("EmptyDir", 0, t0, ATTR_DIR));
        s.push(0, &e("photo.JPG", 3 * MB, "2026-12-17T08:00:00+09:00[Asia/Tokyo]", 0));
        s
    }

    fn q(text: &str) -> Vec<String> {
        qf(text, "")
    }

    fn qf(text: &str, filter: &str) -> Vec<String> {
        let s = seg();
        let filters = default_filters();
        let c = compile(text, filter, &Ctx { filters: &filters, now: now(), options: Options::default() });
        (1..s.len()).filter(|&i| c.matches(&s, i)).map(|i| s.name(i).to_string()).collect()
    }

    #[test]
    fn boolean_operators() {
        assert_eq!(q("report"), vec!["Report 2026.pdf", "report-old.doc"]);
        assert_eq!(q("report !old"), vec!["Report 2026.pdf"]);
        assert_eq!(q("report -old"), vec!["Report 2026.pdf"]);
        assert_eq!(q("*.pdf | *.doc"), vec!["Report 2026.pdf", "report-old.doc"]);
        assert_eq!(q("*.pdf|*.xlsx"), vec!["Report 2026.pdf", "budget.xlsx"]);
        // OR binds tighter than AND (Everything): report AND (pdf OR doc).
        assert_eq!(q("report *.pdf|*.xlsx"), vec!["Report 2026.pdf"]);
        assert_eq!(q("<budget | photo> !*.jpg"), vec!["budget.xlsx"]);
        assert_eq!(q("\"report 2026\""), vec!["Report 2026.pdf"]);
        assert_eq!(q("case:report"), vec!["report-old.doc"]);
        assert_eq!(q("regex:^b.*x$"), vec!["budget.xlsx"]);
        assert_eq!(q("ww:report"), vec!["Report 2026.pdf", "report-old.doc"]);
        assert_eq!(q("2026-12"), Vec::<String>::new()); // a plain word, not a date
    }

    #[test]
    fn kinds_ext_path() {
        assert_eq!(q("folder:"), vec!["Docs", "backup", "EmptyDir"]);
        assert_eq!(q("folder:doc"), vec!["Docs"]);
        assert_eq!(q("file:doc"), vec!["report-old.doc"]);
        assert_eq!(q("ext:pdf;xlsx"), vec!["Report 2026.pdf", "budget.xlsx"]);
        assert_eq!(q("ext:jpg"), vec!["photo.JPG"]);
        assert_eq!(q("path:backup"), vec!["backup", "report-old.doc"]);
        assert_eq!(q("docs\\b"), vec!["budget.xlsx"]);
        assert_eq!(q("empty:"), vec!["EmptyDir"]);
        assert_eq!(q("parent:c:\\docs"), vec!["Report 2026.pdf", "budget.xlsx", "empty.txt"]);
        assert_eq!(q("pic:"), vec!["photo.JPG"]);
        assert_eq!(q("doc: report"), vec!["Report 2026.pdf", "report-old.doc"]);
    }

    #[test]
    fn sizes() {
        assert_eq!(q("size:0"), vec!["empty.txt"]);
        assert_eq!(q("size:100kb"), vec!["budget.xlsx"]);
        assert_eq!(q("size:>1mb"), vec!["Report 2026.pdf", "photo.JPG"]);
        assert_eq!(q("size:>=100KB size:<1mb"), vec!["budget.xlsx"]);
        assert_eq!(q("size:<=500b"), vec!["empty.txt", "report-old.doc"]);
        assert_eq!(q("size:1mb..2mb"), vec!["Report 2026.pdf"]);
        assert_eq!(q("size:empty"), vec!["empty.txt"]);
    }

    #[test]
    fn dates() {
        assert_eq!(q("dm:2026-12-16"), vec!["Report 2026.pdf"]);
        assert_eq!(q("dm:2026-12"), vec!["Docs", "Report 2026.pdf", "budget.xlsx", "backup", "EmptyDir", "photo.JPG"]);
        assert_eq!(q("file: dm:>=2026-12-01"), vec!["Report 2026.pdf", "budget.xlsx", "photo.JPG"]);
        assert_eq!(q("file: dm:<2026-12-01"), vec!["empty.txt", "report-old.doc"]);
        assert_eq!(q("file: dm:<=2026-11-30"), vec!["empty.txt", "report-old.doc"]);
        assert_eq!(q("file: dm:>2026-12-16"), vec!["photo.JPG"]);
        assert_eq!(q("file: dm:2026-12-01..2026-12-16"), vec!["Report 2026.pdf", "budget.xlsx"]);
        assert_eq!(q("dm:today"), vec!["photo.JPG"]);
        assert_eq!(q("date:yesterday"), vec!["Report 2026.pdf"]);
        assert_eq!(q("file: dm:thisweek"), vec!["Report 2026.pdf", "photo.JPG"]); // week starts Monday 12-14
        assert_eq!(q("file: dm:last7days"), vec!["Report 2026.pdf", "photo.JPG"]);
        assert_eq!(q("file: dm:last30days"), vec!["Report 2026.pdf", "budget.xlsx", "empty.txt", "photo.JPG"]);
        assert_eq!(q("file: dm:thismonth"), vec!["Report 2026.pdf", "budget.xlsx", "photo.JPG"]);
        assert_eq!(q("file: dm:>=2026-12-08T00:00 dm:<2026-12-09"), vec!["budget.xlsx"]);
        assert_eq!(q("dc:2025"), vec!["report-old.doc"]);
    }

    #[test]
    fn drop_down_filter_and_incomplete() {
        assert_eq!(qf("report", "doc"), vec!["Report 2026.pdf", "report-old.doc"]);
        assert_eq!(qf("", "folder"), vec!["Docs", "backup", "EmptyDir"]);
        let filters = default_filters();
        let c = compile("report size:>", "", &Ctx { filters: &filters, now: now(), options: Options::default() });
        assert!(c.incomplete);
        let c = compile("report size:>1mb", "", &Ctx { filters: &filters, now: now(), options: Options::default() });
        assert!(!c.incomplete);
        assert_eq!(q("report size:>"), vec!["Report 2026.pdf", "report-old.doc"]);
    }

    #[test]
    fn option_buttons() {
        let s = seg();
        let filters = default_filters();
        let run = |t: &str, o: Options| -> Vec<String> {
            let c = compile(t, "", &Ctx { filters: &filters, now: now(), options: o });
            (1..s.len()).filter(|&i| c.matches(&s, i)).map(|i| s.name(i).to_string()).collect()
        };
        assert_eq!(run("Report", Options { case: true, ..Default::default() }), vec!["Report 2026.pdf"]);
        assert_eq!(run("^r.*doc$", Options { regex: true, ..Default::default() }), vec!["report-old.doc"]);
        assert_eq!(run("docs", Options { path: true, ..Default::default() }), vec!["Docs", "Report 2026.pdf", "budget.xlsx", "empty.txt"]);
        assert_eq!(run("nocase:report", Options { case: true, ..Default::default() }).len(), 2);
    }

    #[test]
    fn drive_paths_are_text() {
        let s = seg();
        let filters = default_filters();
        let c = compile("c:\\docs\\report", "", &Ctx { filters: &filters, now: now(), options: Options::default() });
        let hits: Vec<_> = (1..s.len()).filter(|&i| c.matches(&s, i)).map(|i| s.name(i).to_string()).collect();
        assert_eq!(hits, vec!["Report 2026.pdf"]);
    }
}
