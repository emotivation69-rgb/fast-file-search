//! Saved text of searched files ("content index"), so a content search only
//! reads and parses a file again when its size or modified time changed.
//!
//! Two files in the cache folder:
//! - `text.dat`: LZ4-compressed texts, appended one after another.
//! - `text.idx`: path → (size, modified, where in text.dat), rewritten
//!   atomically on save. Bytes in text.dat that no entry points to (old
//!   versions, a crash before the index was saved) are dropped when the
//!   cache is opened and more than half of the file is such waste.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FFSTXT01";
/// Save the index after this many new texts even while a search runs.
const SAVE_EVERY: usize = 5000;

#[derive(Clone, Copy)]
struct Entry {
    size: u64,
    modified: i64,
    off: u64,
    /// Compressed length; 0 means the file has no text (binary, empty).
    len: u32,
}

struct Inner {
    map: HashMap<String, Entry>,
    writer: Option<File>,
    data_len: u64,
    unsaved: usize,
}

pub struct TextCache {
    dir: PathBuf,
    inner: Mutex<Inner>,
    reader: Mutex<Option<File>>,
}

/// Number of files and bytes on disk, for the settings screen.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct CacheInfo {
    pub files: u64,
    pub bytes: u64,
}

fn key(path: &str) -> String {
    path.to_lowercase()
}

impl TextCache {
    /// Open (or create) the cache in `dir`. Never fails: a damaged cache is
    /// started afresh.
    pub fn open(dir: &Path) -> TextCache {
        let _ = std::fs::create_dir_all(dir);
        let (map, data_len) = match Self::load(dir) {
            Ok(v) => v,
            Err(e) => {
                if dir.join("text.idx").exists() {
                    tracing::warn!("content index unreadable, starting afresh: {e}");
                }
                let _ = std::fs::remove_file(dir.join("text.dat"));
                let _ = std::fs::remove_file(dir.join("text.idx"));
                (HashMap::new(), 0)
            }
        };
        let c = TextCache { dir: dir.to_path_buf(), inner: Mutex::new(Inner { map, writer: None, data_len, unsaved: 0 }), reader: Mutex::new(None) };
        c.compact_if_wasteful();
        c
    }

    fn load(dir: &Path) -> io::Result<(HashMap<String, Entry>, u64)> {
        let data_len = std::fs::metadata(dir.join("text.dat"))?.len();
        let mut r = BufReader::new(File::open(dir.join("text.idx"))?);
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }
        let n = read_u64(&mut r)? as usize;
        let mut map = HashMap::with_capacity(n.min(10_000_000));
        let mut buf = Vec::new();
        for _ in 0..n {
            let plen = read_u32(&mut r)? as usize;
            if plen > 64 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad path length"));
            }
            buf.resize(plen, 0);
            r.read_exact(&mut buf)?;
            let path = String::from_utf8(buf.clone()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad path"))?;
            let e = Entry { size: read_u64(&mut r)?, modified: read_u64(&mut r)? as i64, off: read_u64(&mut r)?, len: read_u32(&mut r)? };
            if e.off + e.len as u64 <= data_len {
                map.insert(path, e);
            }
        }
        Ok((map, data_len))
    }

    /// Rewrite text.dat without the waste when more than half of it is waste.
    fn compact_if_wasteful(&self) {
        let mut g = self.inner.lock();
        let live: u64 = g.map.values().map(|e| e.len as u64).sum();
        if g.data_len < 16 << 20 || live * 2 > g.data_len {
            return;
        }
        let res = (|| -> io::Result<u64> {
            let mut src = File::open(self.dir.join("text.dat"))?;
            let tmp = self.dir.join("text.dat.tmp");
            let mut out = BufWriter::new(File::create(&tmp)?);
            let mut entries: Vec<(&String, &mut Entry)> = g.map.iter_mut().collect();
            entries.sort_by_key(|(_, e)| e.off);
            let mut pos = 0u64;
            let mut buf = Vec::new();
            for (_, e) in entries {
                if e.len == 0 {
                    continue;
                }
                src.seek(SeekFrom::Start(e.off))?;
                buf.resize(e.len as usize, 0);
                src.read_exact(&mut buf)?;
                out.write_all(&buf)?;
                e.off = pos;
                pos += e.len as u64;
            }
            out.flush()?;
            drop(out);
            drop(src);
            std::fs::rename(&tmp, self.dir.join("text.dat"))?;
            Ok(pos)
        })();
        match res {
            Ok(len) => {
                tracing::info!("content index compacted: {} -> {} bytes", g.data_len, len);
                g.data_len = len;
                if let Err(e) = Self::write_index(&self.dir, &g.map) {
                    tracing::warn!("content index save failed: {e}");
                }
            }
            Err(e) => {
                tracing::warn!("content index compaction failed, starting afresh: {e}");
                g.map.clear();
                g.data_len = 0;
                let _ = std::fs::remove_file(self.dir.join("text.dat"));
                let _ = std::fs::remove_file(self.dir.join("text.idx"));
            }
        }
    }

    /// The saved text of `path` if the file is unchanged: `Some(None)` when it
    /// is known to have no text, `None` when it must be read.
    pub fn get(&self, path: &str, size: u64, modified: i64) -> Option<Option<String>> {
        let e = *self.inner.lock().map.get(&key(path))?;
        if e.size != size || e.modified != modified || modified == 0 {
            return None;
        }
        if e.len == 0 {
            return Some(None);
        }
        let mut buf = vec![0u8; e.len as usize];
        {
            let mut r = self.reader.lock();
            if r.is_none() {
                *r = File::open(self.dir.join("text.dat")).ok();
            }
            let f = r.as_mut()?;
            if f.seek(SeekFrom::Start(e.off)).and_then(|_| f.read_exact(&mut buf)).is_err() {
                return None;
            }
        }
        let raw = lz4_flex::decompress_size_prepended(&buf).ok()?;
        String::from_utf8(raw).ok().map(Some)
    }

    /// Remember the text of `path` (None: it has no text).
    pub fn put(&self, path: &str, size: u64, modified: i64, text: Option<&str>) {
        if modified == 0 {
            return; // no way to tell later whether it changed
        }
        let packed = text.filter(|t| !t.is_empty()).map(|t| lz4_flex::compress_prepend_size(t.as_bytes()));
        if packed.as_ref().is_some_and(|p| p.len() > u32::MAX as usize) {
            return;
        }
        let save = {
            let mut g = self.inner.lock();
            let mut e = Entry { size, modified, off: g.data_len, len: 0 };
            if let Some(p) = &packed {
                if g.writer.is_none() {
                    g.writer = OpenOptions::new().create(true).append(true).open(self.dir.join("text.dat")).ok();
                }
                let Some(w) = g.writer.as_mut() else { return };
                if w.write_all(p).is_err() {
                    g.writer = None;
                    return;
                }
                e.len = p.len() as u32;
                g.data_len += p.len() as u64;
            }
            g.map.insert(key(path), e);
            g.unsaved += 1;
            g.unsaved >= SAVE_EVERY
        };
        if save {
            self.save();
        }
    }

    /// Write the index if anything was added since the last save.
    pub fn save(&self) {
        let mut g = self.inner.lock();
        if g.unsaved == 0 {
            return;
        }
        if let Some(w) = g.writer.as_mut() {
            let _ = w.flush();
        }
        match Self::write_index(&self.dir, &g.map) {
            Ok(()) => g.unsaved = 0,
            Err(e) => tracing::warn!("content index save failed: {e}"),
        }
    }

    fn write_index(dir: &Path, map: &HashMap<String, Entry>) -> io::Result<()> {
        let tmp = dir.join("text.idx.tmp");
        {
            let mut w = BufWriter::new(File::create(&tmp)?);
            w.write_all(MAGIC)?;
            w.write_all(&(map.len() as u64).to_le_bytes())?;
            for (p, e) in map {
                w.write_all(&(p.len() as u32).to_le_bytes())?;
                w.write_all(p.as_bytes())?;
                w.write_all(&e.size.to_le_bytes())?;
                w.write_all(&(e.modified as u64).to_le_bytes())?;
                w.write_all(&e.off.to_le_bytes())?;
                w.write_all(&e.len.to_le_bytes())?;
            }
            w.flush()?;
        }
        std::fs::rename(&tmp, dir.join("text.idx"))
    }

    pub fn info(&self) -> CacheInfo {
        let g = self.inner.lock();
        let idx = std::fs::metadata(self.dir.join("text.idx")).map(|m| m.len()).unwrap_or(0);
        CacheInfo { files: g.map.len() as u64, bytes: g.data_len + idx }
    }

    /// Forget everything and delete the files.
    pub fn clear(&self) {
        let mut g = self.inner.lock();
        *self.reader.lock() = None;
        g.writer = None;
        g.map.clear();
        g.data_len = 0;
        g.unsaved = 0;
        let _ = std::fs::remove_file(self.dir.join("text.dat"));
        let _ = std::fs::remove_file(self.dir.join("text.idx"));
    }
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_text_across_reopen() {
        let d = tempfile::tempdir().unwrap();
        let c = TextCache::open(d.path());
        c.put(r"C:\A\b.docx", 10, 5, Some("見積書 第一版"));
        c.put(r"C:\A\c.bin", 3, 5, None);
        assert_eq!(c.get(r"c:\a\B.docx", 10, 5), Some(Some("見積書 第一版".into())));
        assert_eq!(c.get(r"C:\A\b.docx", 11, 5), None, "size changed");
        assert_eq!(c.get(r"C:\A\b.docx", 10, 6), None, "time changed");
        c.save();
        drop(c);
        let c = TextCache::open(d.path());
        assert_eq!(c.get(r"C:\A\b.docx", 10, 5), Some(Some("見積書 第一版".into())));
        assert_eq!(c.get(r"C:\A\c.bin", 3, 5), Some(None));
        c.put(r"C:\A\b.docx", 12, 7, Some("第二版"));
        assert_eq!(c.get(r"C:\A\b.docx", 12, 7), Some(Some("第二版".into())));
        assert_eq!(c.info().files, 2);
        c.clear();
        assert_eq!(c.get(r"C:\A\b.docx", 12, 7), None);
    }

    #[test]
    fn unsaved_texts_are_dropped_on_reopen() {
        let d = tempfile::tempdir().unwrap();
        let c = TextCache::open(d.path());
        c.put("x", 1, 1, Some("one"));
        c.save();
        c.put("y", 1, 1, Some("two")); // never saved: a crash
        drop(c);
        let c = TextCache::open(d.path());
        assert_eq!(c.get("x", 1, 1), Some(Some("one".into())));
        assert_eq!(c.get("y", 1, 1), None);
    }

    #[test]
    fn damaged_index_starts_afresh() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("text.idx"), b"garbage").unwrap();
        std::fs::write(d.path().join("text.dat"), b"x").unwrap();
        let c = TextCache::open(d.path());
        assert_eq!(c.info().files, 0);
        c.put("x", 1, 1, Some("one"));
        assert_eq!(c.get("x", 1, 1), Some(Some("one".into())));
    }
}

impl std::fmt::Debug for TextCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextCache").field("dir", &self.dir).finish()
    }
}
