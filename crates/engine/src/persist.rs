//! Segment files: a versioned header, raw little-endian columns and a CRC32.
//! Written to a temporary file and renamed, so a crash mid-save never damages
//! the previous index.

use crate::segment::Segment;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FFSIDX01";
const VERSION: u32 = 1;

pub fn file_name_for(root: &str) -> String {
    // Stable, filesystem-safe name derived from the root path.
    let h = crc32fast::hash(root.to_lowercase().as_bytes());
    let tag: String = root.chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
    format!("seg_{tag}_{h:08x}.ffi")
}

pub fn path_for(dir: &Path, root: &str) -> PathBuf {
    dir.join(file_name_for(root))
}

struct W {
    buf: Vec<u8>,
}

impl W {
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }
    fn col<T: Copy, const N: usize>(&mut self, v: &[T], f: impl Fn(T) -> [u8; N]) {
        self.u32(v.len() as u32);
        self.buf.reserve(v.len() * N);
        for &x in v {
            self.buf.extend_from_slice(&f(x));
        }
    }
}

struct R<'a> {
    b: &'a [u8],
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "corrupt index file")
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(bad());
        }
        let (a, rest) = self.b.split_at(n);
        self.b = rest;
        Ok(a)
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn string(&mut self) -> io::Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| bad())
    }
    fn col<T, const N: usize>(&mut self, f: impl Fn([u8; N]) -> T) -> io::Result<Vec<T>> {
        let n = self.u32()? as usize;
        let raw = self.take(n.checked_mul(N).ok_or_else(bad)?)?;
        Ok(raw.chunks_exact(N).map(|c| f(c.try_into().unwrap())).collect())
    }
}

pub fn encode(s: &Segment) -> Vec<u8> {
    let mut w = W { buf: Vec::with_capacity(s.memory_bytes() + 64) };
    w.buf.extend_from_slice(MAGIC);
    w.u32(VERSION);
    w.bytes(s.root.as_bytes());
    w.i64(s.scanned_at);
    w.bytes(s.names.as_bytes());
    w.col(&s.name_off, u32::to_le_bytes);
    w.col(&s.name_len, u16::to_le_bytes);
    w.bytes(s.folded.as_bytes());
    w.col(&s.folded_off, u32::to_le_bytes);
    w.col(&s.folded_len, u16::to_le_bytes);
    w.col(&s.parent, u32::to_le_bytes);
    w.col(&s.size, u64::to_le_bytes);
    w.col(&s.modified, i64::to_le_bytes);
    w.col(&s.created, i64::to_le_bytes);
    w.col(&s.attrs, u32::to_le_bytes);
    w.col(&s.child_count, u32::to_le_bytes);
    let crc = crc32fast::hash(&w.buf);
    w.u32(crc);
    w.buf
}

pub fn decode(b: &[u8]) -> io::Result<Segment> {
    if b.len() < MAGIC.len() + 8 || &b[..8] != MAGIC {
        return Err(bad());
    }
    let (body, crc) = b.split_at(b.len() - 4);
    if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().unwrap()) {
        return Err(bad());
    }
    let mut r = R { b: &body[8..] };
    if r.u32()? != VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "index from another version"));
    }
    let s = Segment {
        root: r.string()?,
        scanned_at: r.i64()?,
        names: r.string()?,
        name_off: r.col(u32::from_le_bytes)?,
        name_len: r.col(u16::from_le_bytes)?,
        folded: r.string()?,
        folded_off: r.col(u32::from_le_bytes)?,
        folded_len: r.col(u16::from_le_bytes)?,
        parent: r.col(u32::from_le_bytes)?,
        size: r.col(u64::from_le_bytes)?,
        modified: r.col(i64::from_le_bytes)?,
        created: r.col(i64::from_le_bytes)?,
        attrs: r.col(u32::from_le_bytes)?,
        child_count: r.col(u32::from_le_bytes)?,
    };
    validate(&s)?;
    Ok(s)
}

/// Make sure no offset can index out of bounds later.
fn validate(s: &Segment) -> io::Result<()> {
    let n = s.parent.len();
    let cols = [s.name_off.len(), s.name_len.len(), s.folded_off.len(), s.folded_len.len(), s.size.len(), s.modified.len(), s.created.len(), s.attrs.len(), s.child_count.len()];
    if cols.iter().any(|&c| c != n) {
        return Err(bad());
    }
    for i in 0..n {
        let (o, l) = (s.name_off[i] as usize, s.name_len[i] as usize);
        let (fo, fl) = (s.folded_off[i] as usize, s.folded_len[i] as usize);
        if s.names.get(o..o + l).is_none() || s.folded.get(fo..fo + fl).is_none() {
            return Err(bad());
        }
        let p = s.parent[i];
        if p != crate::segment::NO_PARENT && p as usize >= i {
            return Err(bad());
        }
    }
    Ok(())
}

pub fn save(dir: &Path, s: &Segment) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = path_for(dir, &s.root);
    let tmp = path.with_extension("ffi.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&encode(s))?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn load(dir: &Path, root: &str) -> io::Result<Segment> {
    let mut f = std::fs::File::open(path_for(dir, root))?;
    let mut b = Vec::new();
    f.read_to_end(&mut b)?;
    let s = decode(&b)?;
    if !s.root.eq_ignore_ascii_case(root) {
        return Err(bad());
    }
    Ok(s)
}

pub fn remove(dir: &Path, root: &str) {
    let _ = std::fs::remove_file(path_for(dir, root));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::{RawEntry, ATTR_DIR};

    #[test]
    fn roundtrip_and_corruption() {
        let mut s = Segment::new(r"\\nas\共有");
        let d = s.push(0, &RawEntry { name: "フォルダ".into(), size: 0, modified: 5, created: 6, attrs: ATTR_DIR });
        s.push(d, &RawEntry { name: "a.txt".into(), size: 42, modified: 7, created: 8, attrs: 0x20 });
        s.scanned_at = 99;
        let t = tempfile::tempdir().unwrap();
        save(t.path(), &s).unwrap();
        assert_eq!(load(t.path(), &s.root).unwrap(), s);

        let p = path_for(t.path(), &s.root);
        let mut b = std::fs::read(&p).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0xff;
        std::fs::write(&p, b).unwrap();
        assert!(load(t.path(), &s.root).is_err());
    }
}
