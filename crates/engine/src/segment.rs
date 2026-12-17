//! Column-oriented storage for one indexed root (a drive, a folder or a UNC share).
//!
//! A segment is immutable once built. Rescans build a new segment in the
//! background and swap it in atomically, so searches never take a lock.

/// No parent (the root entry of a segment).
pub const NO_PARENT: u32 = u32::MAX;

pub const ATTR_DIR: u32 = 0x10; // same bit as FILE_ATTRIBUTE_DIRECTORY
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Segment {
    /// Path of the indexed root as the user configured it, e.g. `C:\` or `\\nas\share`.
    pub root: String,
    /// When the scan that produced this segment finished (FILETIME).
    pub scanned_at: i64,
    /// Original names, concatenated (UTF-8).
    pub names: String,
    pub name_off: Vec<u32>,
    pub name_len: Vec<u16>,
    /// Case-folded names, concatenated, used for case-insensitive matching.
    pub folded: String,
    pub folded_off: Vec<u32>,
    pub folded_len: Vec<u16>,
    pub parent: Vec<u32>,
    pub size: Vec<u64>,
    /// Last write time (FILETIME, 100ns ticks since 1601-01-01 UTC).
    pub modified: Vec<i64>,
    /// Creation time (FILETIME).
    pub created: Vec<i64>,
    pub attrs: Vec<u32>,
    pub child_count: Vec<u32>,
}

/// One entry as gathered by the scanner, before it is stored in a segment.
#[derive(Debug, Clone)]
pub struct RawEntry {
    pub name: String,
    pub size: u64,
    pub modified: i64,
    pub created: i64,
    pub attrs: u32,
}

impl Segment {
    pub fn new(root: &str) -> Self {
        let mut s = Segment { root: root.to_string(), ..Default::default() };
        // Entry 0 is the root folder itself; its name is the root path.
        s.push(
            NO_PARENT,
            &RawEntry { name: root.trim_end_matches(['\\', '/']).to_string(), size: 0, modified: 0, created: 0, attrs: ATTR_DIR },
        );
        s
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    pub fn push(&mut self, parent: u32, e: &RawEntry) -> u32 {
        let id = self.parent.len() as u32;
        let name = truncate_u16(&e.name);
        self.name_off.push(self.names.len() as u32);
        self.name_len.push(name.len() as u16);
        self.names.push_str(name);
        let folded = fold(name);
        let folded = truncate_u16(&folded);
        self.folded_off.push(self.folded.len() as u32);
        self.folded_len.push(folded.len() as u16);
        self.folded.push_str(folded);
        self.parent.push(parent);
        self.size.push(e.size);
        self.modified.push(e.modified);
        self.created.push(e.created);
        self.attrs.push(e.attrs);
        self.child_count.push(0);
        if parent != NO_PARENT {
            self.child_count[parent as usize] += 1;
        }
        id
    }

    /// Copy entry `i` of `src` under `parent`, keeping its names (no re-folding).
    /// `meta` replaces size, times and attributes when given.
    pub fn push_from(&mut self, src: &Segment, i: usize, parent: u32, meta: Option<&RawEntry>) -> u32 {
        let id = self.parent.len() as u32;
        let name = src.name(i);
        self.name_off.push(self.names.len() as u32);
        self.name_len.push(name.len() as u16);
        self.names.push_str(name);
        let folded = src.folded_name(i);
        self.folded_off.push(self.folded.len() as u32);
        self.folded_len.push(folded.len() as u16);
        self.folded.push_str(folded);
        self.parent.push(parent);
        match meta {
            Some(e) => {
                self.size.push(e.size);
                self.modified.push(e.modified);
                self.created.push(e.created);
                self.attrs.push(e.attrs);
            }
            None => {
                self.size.push(src.size[i]);
                self.modified.push(src.modified[i]);
                self.created.push(src.created[i]);
                self.attrs.push(src.attrs[i]);
            }
        }
        self.child_count.push(0);
        if parent != NO_PARENT {
            self.child_count[parent as usize] += 1;
        }
        id
    }

    #[inline]
    pub fn name(&self, i: usize) -> &str {
        let o = self.name_off[i] as usize;
        &self.names[o..o + self.name_len[i] as usize]
    }

    #[inline]
    pub fn folded_name(&self, i: usize) -> &str {
        let o = self.folded_off[i] as usize;
        &self.folded[o..o + self.folded_len[i] as usize]
    }

    #[inline]
    pub fn is_dir(&self, i: usize) -> bool {
        self.attrs[i] & ATTR_DIR != 0
    }

    /// Folder that contains entry `i` (full path), without a trailing separator.
    pub fn folder_path(&self, i: usize) -> String {
        let p = self.parent[i];
        if p == NO_PARENT {
            return String::new();
        }
        self.full_path(p as usize)
    }

    /// Full path of entry `i`.
    pub fn full_path(&self, i: usize) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(16);
        let mut cur = i as u32;
        while cur != NO_PARENT {
            parts.push(self.name(cur as usize));
            cur = self.parent[cur as usize];
        }
        let mut out = String::with_capacity(parts.iter().map(|p| p.len() + 1).sum());
        for (k, p) in parts.iter().rev().enumerate() {
            if k > 0 {
                out.push(SEP);
            }
            out.push_str(p);
        }
        out
    }

    /// Lower-case extension of entry `i` (empty for folders and names without a dot).
    pub fn ext(&self, i: usize) -> &str {
        if self.is_dir(i) {
            return "";
        }
        let n = self.folded_name(i);
        match n.rfind('.') {
            Some(p) if p > 0 && p + 1 < n.len() => &n[p + 1..],
            _ => "",
        }
    }

    /// Bytes held by this segment (approximate), for the status bar.
    pub fn memory_bytes(&self) -> usize {
        self.names.len() + self.folded.len() + self.len() * (4 + 2 + 4 + 2 + 4 + 8 + 8 + 8 + 4 + 4)
    }
}

#[cfg(windows)]
pub const SEP: char = '\\';
#[cfg(not(windows))]
pub const SEP: char = '/';

/// Case folding used for both the index and queries.
pub fn fold(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.chars().flat_map(char::to_lowercase).collect()
    }
}

fn truncate_u16(s: &str) -> &str {
    if s.len() <= u16::MAX as usize {
        return s;
    }
    let mut end = u16::MAX as usize;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, attrs: u32) -> RawEntry {
        RawEntry { name: name.into(), size: 1, modified: 0, created: 0, attrs }
    }

    #[test]
    fn paths_and_children() {
        let mut s = Segment::new(r"\\nas\share\");
        let d = s.push(0, &f("Docs", ATTR_DIR));
        let x = s.push(d, &f("Report.PDF", 0));
        assert_eq!(s.name(0), r"\\nas\share");
        assert_eq!(s.full_path(x as usize), format!("{0}{1}Docs{1}Report.PDF", r"\\nas\share", SEP));
        assert_eq!(s.folder_path(x as usize), format!("{}{}Docs", r"\\nas\share", SEP));
        assert_eq!(s.child_count[0], 1);
        assert_eq!(s.child_count[d as usize], 1);
        assert_eq!(s.ext(x as usize), "pdf");
        assert_eq!(s.folded_name(x as usize), "report.pdf");
    }

    #[test]
    fn fold_unicode() {
        assert_eq!(fold("ÄBC日本"), "äbc日本");
    }
}
