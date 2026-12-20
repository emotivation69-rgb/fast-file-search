//! "File name conversion" tab: list one folder, rename many items at once,
//! and set modification times.

use crate::config::TypeFilter;
use crate::content::normalize_filter;
use crate::fsys::{self, FILETIME_UNIX_EPOCH};
use crate::query;
use crate::segment::{RawEntry, Segment, ATTR_DIR, ATTR_HIDDEN};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    Name,
    Created,
    Modified,
    /// Date taken (EXIF), for photos.
    Shot,
    /// Track number (ID3 tag), for MP3.
    Track,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub name: String,
    pub created_ms: i64,
    pub modified_ms: i64,
    /// The sort value shown next to the name (date taken, track), if any.
    pub key: Option<String>,
}

pub struct ListOptions<'a> {
    pub dir: &'a str,
    pub folders: bool,
    pub exclude_hidden: bool,
    /// Same syntax as the content tab's file box (`.jpg .png`, `*.mp3`, `見積*`).
    pub filter: &'a str,
    pub sort: SortBy,
    pub descending: bool,
    pub filters: &'a [TypeFilter],
}

fn ms(ft: i64) -> i64 {
    if ft > 0 {
        (ft - FILETIME_UNIX_EPOCH) / 10_000
    } else {
        0
    }
}

/// Items of `dir` (not its subfolders), filtered and sorted.
pub fn list(o: &ListOptions) -> Result<Vec<Item>, String> {
    let entries = fsys::list_dir(o.dir).map_err(|e| format!("フォルダを開けません: {e}"))?;
    let mut seg = Segment::new(o.dir);
    let mut kept: Vec<RawEntry> = Vec::new();
    for e in entries {
        if e.name == "." || e.name == ".." {
            continue;
        }
        let is_dir = e.attrs & ATTR_DIR != 0;
        if is_dir != o.folders || (o.exclude_hidden && e.attrs & ATTR_HIDDEN != 0) {
            continue;
        }
        seg.push(0, &e);
        kept.push(e);
    }
    let cx = query::Ctx { filters: o.filters, now: jiff::Zoned::now(), options: query::Options::default() };
    let q = query::compile(&normalize_filter(o.filter), "", &cx);
    let mut items: Vec<(Item, SortKey)> = kept
        .into_iter()
        .enumerate()
        .filter(|(i, _)| q.matches(&seg, i + 1))
        .map(|(_, e)| {
            let path = Path::new(o.dir).join(&e.name);
            let (key, shown) = match o.sort {
                SortBy::Name => (SortKey::None, None),
                SortBy::Created => (SortKey::Num(e.created), None),
                SortBy::Modified => (SortKey::Num(e.modified), None),
                SortBy::Shot => match date_taken(&path) {
                    Some((ms, text)) => (SortKey::Num(ms), Some(text)),
                    None => (SortKey::None, None),
                },
                SortBy::Track => match mp3_track(&path) {
                    Some(n) => (SortKey::Num(n as i64), Some(format!("トラック {n}"))),
                    None => (SortKey::None, None),
                },
            };
            (Item { name: e.name, created_ms: ms(e.created), modified_ms: ms(e.modified), key: shown }, key)
        })
        .collect();
    items.sort_by(|(a, ka), (b, kb)| {
        let by_key = match (ka, kb) {
            (SortKey::Num(x), SortKey::Num(y)) => if o.descending { y.cmp(x) } else { x.cmp(y) },
            // Items without the value go last, by name.
            (SortKey::Num(_), SortKey::None) => Ordering::Less,
            (SortKey::None, SortKey::Num(_)) => Ordering::Greater,
            _ => Ordering::Equal,
        };
        by_key.then_with(|| {
            let n = natural_cmp(&a.name, &b.name);
            if o.descending && o.sort == SortBy::Name {
                n.reverse()
            } else {
                n
            }
        })
    });
    Ok(items.into_iter().map(|(i, _)| i).collect())
}

enum SortKey {
    None,
    Num(i64),
}

/// Explorer-like order: digits compare as numbers, case is ignored.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = x.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    x.next();
                }
                let mut nb = String::new();
                while let Some(c) = y.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    y.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Date taken from EXIF (local time, as the camera wrote it): (ms, "2024/05/03 10:20:30").
pub fn date_taken(path: &Path) -> Option<(i64, String)> {
    let f = std::fs::File::open(path).ok()?;
    let exif = exif::Reader::new().read_from_container(&mut std::io::BufReader::new(f)).ok()?;
    let field = exif.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY).or_else(|| exif.get_field(exif::Tag::DateTime, exif::In::PRIMARY))?;
    let exif::Value::Ascii(ref v) = field.value else { return None };
    let s = String::from_utf8_lossy(v.first()?).to_string();
    // "YYYY:MM:DD HH:MM:SS"
    let num = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.trim().parse::<i32>().ok());
    let (y, mo, d, h, mi, se) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13).unwrap_or(0), num(14..16).unwrap_or(0), num(17..19).unwrap_or(0));
    let dt = jiff::civil::DateTime::new(y as i16, mo as i8, d as i8, h as i8, mi as i8, se as i8, 0).ok()?;
    let ms = dt.to_zoned(jiff::tz::TimeZone::system()).ok()?.timestamp().as_millisecond();
    Some((ms, format!("{y:04}/{mo:02}/{d:02} {h:02}:{mi:02}:{se:02}")))
}

/// Track number from an MP3's ID3v2 tag (TRCK, "3/12" -> 3), else ID3v1.1.
pub fn mp3_track(path: &Path) -> Option<u32> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = vec![0u8; 512 * 1024];
    let n = f.read(&mut head).ok()?;
    head.truncate(n);
    if let Some(t) = id3v2_track(&head) {
        return Some(t);
    }
    let len = f.seek(SeekFrom::End(0)).ok()?;
    if len >= 128 {
        let mut tail = [0u8; 128];
        f.seek(SeekFrom::End(-128)).ok()?;
        f.read_exact(&mut tail).ok()?;
        if &tail[..3] == b"TAG" && tail[125] == 0 && tail[126] != 0 {
            return Some(tail[126] as u32);
        }
    }
    None
}

fn syncsafe(b: &[u8]) -> usize {
    b.iter().fold(0usize, |a, &x| (a << 7) | (x & 0x7F) as usize)
}

fn id3v2_track(b: &[u8]) -> Option<u32> {
    if b.len() < 10 || &b[..3] != b"ID3" {
        return None;
    }
    let ver = b[3];
    let size = syncsafe(&b[6..10]);
    let end = (10 + size).min(b.len());
    let mut p = 10;
    if b[5] & 0x40 != 0 && ver >= 3 {
        let ext = if ver == 4 { syncsafe(b.get(10..14)?) } else { u32::from_be_bytes(b.get(10..14)?.try_into().ok()?) as usize + 4 };
        p += ext;
    }
    let (id_len, hdr) = if ver == 2 { (3, 6) } else { (4, 10) };
    while p + hdr <= end {
        let id = &b[p..p + id_len];
        if id[0] == 0 {
            break;
        }
        let fsize = match ver {
            2 => ((b[p + 3] as usize) << 16) | ((b[p + 4] as usize) << 8) | b[p + 5] as usize,
            3 => u32::from_be_bytes(b[p + 4..p + 8].try_into().ok()?) as usize,
            _ => syncsafe(&b[p + 4..p + 8]),
        };
        let body = b.get(p + hdr..(p + hdr + fsize).min(end))?;
        if id == b"TRCK" || id == b"TRK" {
            let text = decode_id3_text(body);
            let digits: String = text.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
            return digits.parse().ok();
        }
        p += hdr + fsize;
    }
    None
}

fn decode_id3_text(b: &[u8]) -> String {
    let Some((&enc, rest)) = b.split_first() else { return String::new() };
    match enc {
        1 => encoding_rs::UTF_16LE.decode_with_bom_removal(rest).0.trim_end_matches('\0').to_string(),
        2 => encoding_rs::UTF_16BE.decode_without_bom_handling(rest).0.trim_end_matches('\0').to_string(),
        3 => String::from_utf8_lossy(rest).trim_end_matches('\0').to_string(),
        _ => rest.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect(),
    }
}

// ---------------------------------------------------------------- rename

#[derive(Debug, Clone, Default, Serialize)]
pub struct RenameReport {
    /// (old, new) pairs that were renamed, in order (for undo).
    pub done: Vec<(String, String)>,
    /// (old name, reason)
    pub failed: Vec<(String, String)>,
}

/// Why `name` cannot be a file name on Windows, if it cannot.
pub fn invalid_name(name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return Some("空の名前は付けられません".into());
    }
    if let Some(c) = name.chars().find(|c| r#"\/:*?"<>|"#.contains(*c) || (*c as u32) < 32) {
        return Some(format!("使えない文字「{}」が入っています", if (c as u32) < 32 { "制御文字".to_string() } else { c.to_string() }));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Some("名前の最後にスペースやピリオドは使えません".into());
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9"];
    if reserved.contains(&stem.as_str()) {
        return Some(format!("「{stem}」は Windows の予約名のため使えません"));
    }
    None
}

/// Check every new name before anything is renamed: all problems at once.
/// `existing` is every name in the folder (files and folders).
pub fn check(pairs: &[(String, String)], existing: &[String]) -> Vec<(String, String)> {
    let mut problems = Vec::new();
    let fold = |s: &str| s.to_lowercase();
    let changing: std::collections::HashSet<String> = pairs.iter().filter(|(o, n)| o != n).map(|(o, _)| fold(o)).collect();
    let mut seen: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
    for (old, new) in pairs {
        if old == new {
            seen.insert(fold(new), old);
            continue;
        }
        if let Some(why) = invalid_name(new) {
            problems.push((old.clone(), format!("{new}: {why}")));
            continue;
        }
        let k = fold(new);
        if let Some(other) = seen.get(&k) {
            problems.push((old.clone(), format!("「{new}」が「{other}」と同じ名前になります")));
            continue;
        }
        seen.insert(k.clone(), old);
        // Taken by an item that stays (not renamed away, and not this item itself).
        if k != fold(old) && existing.iter().any(|e| fold(e) == k) && !changing.contains(&k) {
            problems.push((old.clone(), format!("「{new}」という名前の項目がすでにあります")));
        }
    }
    problems
}

/// Rename `old -> new` inside `dir`, all or nothing on the checks; swaps and
/// chains (a->b, b->a) work because every item goes through a temporary name.
pub fn apply(dir: &str, pairs: &[(String, String)]) -> Result<RenameReport, String> {
    let existing: Vec<String> = fsys::list_dir(dir).map_err(|e| format!("フォルダを開けません: {e}"))?.into_iter().map(|e| e.name).collect();
    let problems = check(pairs, &existing);
    if !problems.is_empty() {
        let lines: Vec<String> = problems.iter().take(20).map(|(o, why)| format!("{o} → {why}")).collect();
        return Err(format!("名前を変更できません（{} 件）。何も変更していません。\n{}", problems.len(), lines.join("\n")));
    }
    let base = Path::new(dir);
    let mut report = RenameReport::default();
    let tag = format!("{}-{}", std::process::id(), fsys::now_filetime());
    let mut staged: Vec<(String, String, std::path::PathBuf)> = Vec::new();
    for (i, (old, new)) in pairs.iter().enumerate().filter(|(_, (o, n))| o != n) {
        let tmp = base.join(format!(".ffs-rename-{tag}-{i}"));
        match std::fs::rename(base.join(old), &tmp) {
            Ok(()) => staged.push((old.clone(), new.clone(), tmp)),
            Err(e) => report.failed.push((old.clone(), e.to_string())),
        }
    }
    for (old, new, tmp) in staged {
        match std::fs::rename(&tmp, base.join(&new)) {
            Ok(()) => report.done.push((old, new)),
            Err(e) => {
                // Put it back under its old name.
                let _ = std::fs::rename(&tmp, base.join(&old));
                report.failed.push((old, e.to_string()));
            }
        }
    }
    Ok(report)
}

/// Set the modification time of items in `dir`: (name, ms since 1970).
/// Returns the failures.
pub fn set_modified(dir: &str, items: &[(String, i64)]) -> Vec<(String, String)> {
    let mut failed = Vec::new();
    for (name, ms) in items {
        let t = filetime::FileTime::from_unix_time(ms.div_euclid(1000), (ms.rem_euclid(1000) * 1_000_000) as u32);
        if let Err(e) = filetime::set_file_mtime(Path::new(dir).join(name), t) {
            failed.push((name.clone(), e.to_string()));
        }
    }
    failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["b10.txt", "B2.txt", "a.txt", "b1.txt", "b02.txt"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["a.txt", "b1.txt", "B2.txt", "b02.txt", "b10.txt"]);
    }

    #[test]
    fn names_are_checked_first() {
        assert!(invalid_name("a?b").is_some());
        assert!(invalid_name("con.txt").is_some());
        assert!(invalid_name("ok .txt").is_none());
        assert!(invalid_name("end.").is_some());
        let existing: Vec<String> = ["a.txt", "b.txt", "c.txt"].iter().map(|s| s.to_string()).collect();
        let p = |o: &str, n: &str| (o.to_string(), n.to_string());
        // Swap is fine; taking a staying item's name or a duplicate is not.
        assert!(check(&[p("a.txt", "b.txt"), p("b.txt", "a.txt")], &existing).is_empty());
        assert_eq!(check(&[p("a.txt", "C.TXT")], &existing).len(), 1);
        assert_eq!(check(&[p("a.txt", "x.txt"), p("b.txt", "X.txt")], &existing).len(), 1);
        assert!(check(&[p("a.txt", "A.txt")], &existing).is_empty());
    }

    #[test]
    fn list_sort_rename_and_times() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_string_lossy().into_owned();
        for n in ["t10.mp3", "t2.mp3", "note.txt"] {
            std::fs::write(d.path().join(n), "x").unwrap();
        }
        std::fs::create_dir(d.path().join("sub")).unwrap();
        // ID3v2.3 with TRCK "1/2" on t10.mp3: track order puts it first.
        let mut tag = b"ID3\x03\x00\x00\x00\x00\x00\x0ETRCK\x00\x00\x00\x04\x00\x00\x001/2".to_vec();
        tag.extend_from_slice(b"audio");
        std::fs::write(d.path().join("t10.mp3"), &tag).unwrap();
        let filters = crate::config::default_filters();
        let opts = |sort, filter: &'static str, folders| ListOptions { dir: &dir, folders, exclude_hidden: true, filter, sort, descending: false, filters: &filters };
        let names = |v: Vec<Item>| v.into_iter().map(|i| i.name).collect::<Vec<_>>();
        assert_eq!(names(list(&opts(SortBy::Name, "", false)).unwrap()), vec!["note.txt", "t2.mp3", "t10.mp3"]);
        assert_eq!(names(list(&opts(SortBy::Name, ".mp3", false)).unwrap()), vec!["t2.mp3", "t10.mp3"]);
        assert_eq!(names(list(&opts(SortBy::Track, ".mp3", false)).unwrap()), vec!["t10.mp3", "t2.mp3"]);
        assert_eq!(names(list(&opts(SortBy::Name, "", true)).unwrap()), vec!["sub"]);

        let r = apply(&dir, &[("t2.mp3".into(), "t10.mp3".into()), ("t10.mp3".into(), "t2.mp3".into()), ("note.txt".into(), "メモ.txt".into())]).unwrap();
        assert_eq!(r.done.len(), 3, "{:?}", r.failed);
        assert_eq!(std::fs::read(d.path().join("t2.mp3")).unwrap()[..3], *b"ID3");
        assert!(d.path().join("メモ.txt").exists());
        assert!(apply(&dir, &[("メモ.txt".into(), "t2.mp3".into())]).is_err());

        let when = 1_600_000_000_000i64;
        assert!(set_modified(&dir, &[("メモ.txt".into(), when)]).is_empty());
        let m = std::fs::metadata(d.path().join("メモ.txt")).unwrap().modified().unwrap();
        assert_eq!(m.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64, when);
    }
}
