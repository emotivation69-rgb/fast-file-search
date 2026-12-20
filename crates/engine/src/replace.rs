//! Find and replace inside files, for the content search tab.
//!
//! Plain text keeps its encoding, BOM and line endings; Word, Excel and
//! PowerPoint files (docx / xlsx / pptx) are rewritten part by part, replacing
//! inside each text run. Every file is written to a temporary file next to it
//! and then moved over the original, so a failure never leaves half a file.

use crate::extract::{self, Kind};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::borrow::Cow;
use std::io::{Read, Write};

pub struct Replacer {
    re: Regex,
    /// The plain text to find and its replacement (for Office), `None` for a regex.
    pub plain: Option<(String, String)>,
    pub case: bool,
    /// Replacement for `Regex::replace_all` (`$1` works in regex mode).
    with: String,
}

impl Replacer {
    /// `find` is one string to replace (with line breaks when it spans lines),
    /// or a regular expression when `regex` is set.
    pub fn new(find: &str, with: &str, case: bool, regex: bool) -> Result<Replacer, String> {
        let mut find = find.replace("\r\n", "\n");
        // "語句" as typed for the search: the quotes are not part of it.
        if !regex && find.len() >= 2 && find.starts_with('"') && find.ends_with('"') && !find[1..find.len() - 1].contains('"') {
            find = find[1..find.len() - 1].to_string();
        }
        if find.is_empty() {
            return Err("探す文字列を入力してください".into());
        }
        let find_plain = find.clone();
        let pattern = if regex {
            find
        } else {
            // A line break matches either line ending.
            find.split('\n').map(regex::escape).collect::<Vec<_>>().join(r"\r?\n")
        };
        let re = RegexBuilder::new(&pattern).case_insensitive(!case).size_limit(50 << 20).build().map_err(|e| format!("正規表現の誤り: {e}"))?;
        let with = with.replace("\r\n", "\n");
        let plain = (!regex).then(|| (find_plain, with.clone()));
        let with = if regex { with } else { with.replace('$', "$$") };
        Ok(Replacer { re, with, plain, case })
    }

    /// Replace every match in `s`; `crlf` writes line breaks of the
    /// replacement as CRLF. Returns the new text and how many were replaced.
    fn apply<'a>(&self, s: &'a str, crlf: bool) -> (Cow<'a, str>, usize) {
        let n = self.re.find_iter(s).filter(|m| !m.is_empty()).count();
        if n == 0 {
            return (Cow::Borrowed(s), 0);
        }
        let with: Cow<str> = if crlf { Cow::Owned(self.with.replace('\n', "\r\n")) } else { Cow::Borrowed(&self.with) };
        (self.re.replace_all(s, with.as_ref()), n)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Replaced this many times and saved.
    Changed(usize),
    Unchanged,
    /// The text is in a file that cannot be edited (PDF).
    Unsupported,
    /// An old Office file (doc / xls / ppt) with this many matches: Word,
    /// Excel or PowerPoint has to do it (see [`crate::office`]).
    NeedsOffice(Kind, usize),
    Failed(String),
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub files_changed: usize,
    pub replacements: usize,
    pub unchanged: usize,
    pub unsupported: Vec<String>,
    /// (path, reason)
    pub failed: Vec<(String, String)>,
}

impl Report {
    pub fn add(&mut self, path: &str, o: Outcome) {
        match o {
            Outcome::Changed(n) => {
                self.files_changed += 1;
                self.replacements += n;
            }
            Outcome::Unchanged => self.unchanged += 1,
            Outcome::Unsupported => self.unsupported.push(path.to_string()),
            Outcome::NeedsOffice(..) => self.failed.push((path.to_string(), "Office での置換が行われませんでした".into())),
            Outcome::Failed(e) => self.failed.push((path.to_string(), e)),
        }
    }
}

/// Replace inside one file.
pub fn replace_file(path: &str, r: &Replacer, max_bytes: u64) -> Outcome {
    let ext = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let kind = extract::kind_of(&ext);
    let lp = crate::content::long_path(path);
    if kind == Kind::Skip {
        return Outcome::Unchanged;
    }
    if !matches!(kind, Kind::Text | Kind::Word | Kind::Excel | Kind::PowerPoint) {
        // PDF cannot be edited and old Office files go to Office: only
        // when the text is in them.
        let found = std::fs::read(&lp).ok().and_then(|b| extract::extract(kind, &b).ok().flatten()).map(|t| r.re.find_iter(&t).filter(|m| !m.is_empty()).count()).unwrap_or(0);
        return match (found, kind) {
            (0, _) => Outcome::Unchanged,
            (n, Kind::Doc | Kind::Xls | Kind::Ppt) => Outcome::NeedsOffice(kind, n),
            _ => Outcome::Unsupported,
        };
    }
    let bytes = match std::fs::metadata(&lp) {
        Ok(m) if m.len() > max_bytes => return Outcome::Failed(format!("{} MB を超えるファイルは置換しません", max_bytes >> 20)),
        Ok(m) if m.permissions().readonly() => return Outcome::Failed("読み取り専用のファイルです".into()),
        Ok(_) => match std::fs::read(&lp) {
            Ok(b) => b,
            Err(e) => return Outcome::Failed(e.to_string()),
        },
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    let result = match kind {
        Kind::Text => replace_text(&bytes, r),
        Kind::Word => replace_ooxml(&bytes, r, &|n| n == "word/document.xml" || n.starts_with("word/header") || n.starts_with("word/footer") || n == "word/footnotes.xml" || n == "word/endnotes.xml", "w:t"),
        Kind::Excel => replace_ooxml(&bytes, r, &|n| n == "xl/sharedStrings.xml" || (n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml")), "t"),
        _ => replace_ooxml(&bytes, r, &|n| (n.starts_with("ppt/slides/slide") || n.starts_with("ppt/notesSlides/notesSlide")) && n.ends_with(".xml"), "a:t"),
    };
    match result {
        Ok(None) => Outcome::Unchanged,
        Ok(Some((out, n))) => match write_atomic(&lp, &out) {
            Ok(()) => Outcome::Changed(n),
            Err(e) => Outcome::Failed(format!("保存できませんでした: {e}")),
        },
        Err(o) => o,
    }
}

fn write_atomic(path: &str, data: &[u8]) -> std::io::Result<()> {
    let tmp = format!("{path}.ffs-tmp");
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

type Replaced = Result<Option<(Vec<u8>, usize)>, Outcome>;

/// Plain text: same encoding, BOM and line endings as before.
fn replace_text(b: &[u8], r: &Replacer) -> Replaced {
    if extract::looks_binary(&b[..b.len().min(8192)]) {
        return Ok(None); // not text after all (an unknown binary format)
    }
    let (enc, bom) = match encoding_rs::Encoding::for_bom(b) {
        Some((e, n)) => (e, n),
        None if std::str::from_utf8(b).is_ok() => (encoding_rs::UTF_8, 0),
        None => {
            let mut det = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
            det.feed(&b[..b.len().min(64 * 1024)], b.len() <= 64 * 1024);
            (det.guess(Some(b"jp"), chardetng::Utf8Detection::Allow), 0)
        }
    };
    let (text, had_errors) = enc.decode_without_bom_handling(&b[bom..]);
    if had_errors {
        return Err(Outcome::Failed(format!("文字コード（{}）を正しく読めないため置換しません", enc.name())));
    }
    let crlf = text.contains("\r\n");
    let (new, n) = r.apply(&text, crlf);
    if n == 0 {
        return Ok(None);
    }
    let mut out = b[..bom].to_vec();
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        for u in new.encode_utf16() {
            out.extend_from_slice(&if enc == encoding_rs::UTF_16LE { u.to_le_bytes() } else { u.to_be_bytes() });
        }
    } else {
        let (bytes, _, unmappable) = enc.encode(&new);
        if unmappable {
            return Err(Outcome::Failed(format!("置換後の文字が文字コード（{}）で表せません", enc.name())));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(Some((out, n)))
}

/// OOXML package: replace inside each `tag` text run of the parts `wanted`
/// picks; every other part is copied as it is.
fn replace_ooxml(b: &[u8], r: &Replacer, wanted: &dyn Fn(&str) -> bool, tag: &str) -> Replaced {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(b)).map_err(|e| Outcome::Failed(format!("ファイルを開けません: {e}")))?;
    let mut changed: Vec<(usize, String)> = Vec::new();
    let mut total = 0;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| Outcome::Failed(e.to_string()))?;
        let name = f.name().map_err(|e| Outcome::Failed(e.to_string()))?.into_owned();
        if !wanted(&name) {
            continue;
        }
        let mut xml = String::new();
        f.by_ref().take(256 << 20).read_to_string(&mut xml).map_err(|e| Outcome::Failed(e.to_string()))?;
        let (new, n) = replace_in_runs(&xml, tag, r);
        if n > 0 {
            total += n;
            changed.push((i, new));
        }
    }
    if total == 0 {
        return Ok(None);
    }
    let mut out = std::io::Cursor::new(Vec::with_capacity(b.len() + 1024));
    {
        let mut w = zip::ZipWriter::new(&mut out);
        for i in 0..zip.len() {
            if let Some((_, xml)) = changed.iter().find(|(k, _)| *k == i) {
                let name = zip.by_index_raw(i).map_err(|e| Outcome::Failed(e.to_string()))?.name().map_err(|e| Outcome::Failed(e.to_string()))?.into_owned();
                let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
                w.start_file(name, opts).map_err(|e| Outcome::Failed(e.to_string()))?;
                w.write_all(xml.as_bytes()).map_err(|e| Outcome::Failed(e.to_string()))?;
            } else {
                let f = zip.by_index_raw(i).map_err(|e| Outcome::Failed(e.to_string()))?;
                w.raw_copy_file(f).map_err(|e| Outcome::Failed(e.to_string()))?;
            }
        }
        w.finish().map_err(|e| Outcome::Failed(e.to_string()))?;
    }
    Ok(Some((out.into_inner(), total)))
}

/// Replace inside the text of every `<tag>…</tag>` element of `xml`. Text
/// split over several runs (different formatting) is not matched across them.
pub fn replace_in_runs(xml: &str, tag: &str, r: &Replacer) -> (String, usize) {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut total = 0;
    while let Some(p) = rest.find(&open) {
        let after = &rest[p + open.len()..];
        // `<w:t>` or `<w:t xml:space=…>`, not `<w:tab/>` or `<w:tbl>`.
        if !after.starts_with(['>', ' ', '\t', '\r', '\n']) {
            out.push_str(&rest[..p + open.len()]);
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let start_tag = &rest[p..p + open.len() + gt + 1];
        if start_tag.ends_with("/>") {
            out.push_str(&rest[..p + start_tag.len()]);
            rest = &rest[p + start_tag.len()..];
            continue;
        }
        let body_from = p + start_tag.len();
        let Some(end) = rest[body_from..].find(&close) else { break };
        let body = &rest[body_from..body_from + end];
        let mut text = String::new();
        unescape(body, &mut text);
        let (new, n) = r.apply(&text, false);
        out.push_str(&rest[..p]);
        if n > 0 {
            total += n;
            // Word drops leading/trailing spaces unless told to keep them.
            let keep = (new.starts_with(' ') || new.ends_with(' ')) && !start_tag.contains("xml:space");
            if keep {
                out.push_str(&start_tag[..start_tag.len() - 1]);
                out.push_str(r#" xml:space="preserve">"#);
            } else {
                out.push_str(start_tag);
            }
            escape(&new, &mut out);
        } else {
            out.push_str(start_tag);
            out.push_str(body);
        }
        out.push_str(&close);
        rest = &rest[body_from + end + close.len()..];
    }
    out.push_str(rest);
    (out, total)
}

fn unescape(s: &str, out: &mut String) {
    extract::unescape(s, out)
}

fn escape(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_and_regex() {
        let r = Replacer::new("見積", "御見積", false, false).unwrap();
        let (t, n) = r.apply("見積書と見積", false);
        assert_eq!((t.as_ref(), n), ("御見積書と御見積", 2));
        let r = Replacer::new("a$b", "$1x", true, false).unwrap();
        assert_eq!(r.apply("a$b A$B", false).0, "$1x A$B");
        let r = Replacer::new(r"(\d+)円", "${1} 円", false, true).unwrap();
        assert_eq!(r.apply("100円", false).0, "100 円");
        // A line break in the find text matches CRLF too; the replacement uses the file's endings.
        let r = Replacer::new("一行目\n二行目", "1\n2", false, false).unwrap();
        assert_eq!(r.apply("x\r\n一行目\r\n二行目\r\n", true).0, "x\r\n1\r\n2\r\n");
        assert!(Replacer::new("", "x", false, false).is_err());
    }

    #[test]
    fn text_files_keep_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let r = Replacer::new("見積", "請求", false, false).unwrap();
        let sj = dir.path().join("a.txt");
        let (b, _, _) = encoding_rs::SHIFT_JIS.encode("見積書\r\n合計\r\n");
        std::fs::write(&sj, &b).unwrap();
        assert_eq!(replace_file(&sj.to_string_lossy(), &r, 1 << 20), Outcome::Changed(1));
        let (want, _, _) = encoding_rs::SHIFT_JIS.encode("請求書\r\n合計\r\n");
        assert_eq!(std::fs::read(&sj).unwrap(), want.to_vec());

        let u8bom = dir.path().join("b.csv");
        std::fs::write(&u8bom, [&[0xEF, 0xBB, 0xBF][..], "見積,見積".as_bytes()].concat()).unwrap();
        assert_eq!(replace_file(&u8bom.to_string_lossy(), &r, 1 << 20), Outcome::Changed(2));
        assert_eq!(std::fs::read(&u8bom).unwrap(), [&[0xEF, 0xBB, 0xBF][..], "請求,請求".as_bytes()].concat());

        let none = dir.path().join("c.txt");
        std::fs::write(&none, "nothing").unwrap();
        assert_eq!(replace_file(&none.to_string_lossy(), &r, 1 << 20), Outcome::Unchanged);
        let pdf = dir.path().join("d.pdf");
        std::fs::write(&pdf, "not a pdf").unwrap();
        assert_eq!(replace_file(&pdf.to_string_lossy(), &r, 1 << 20), Outcome::Unchanged);
        let png = dir.path().join("e.png");
        std::fs::write(&png, "見積").unwrap();
        assert_eq!(replace_file(&png.to_string_lossy(), &r, 1 << 20), Outcome::Unchanged);

        // Shift_JIS cannot hold this character: the file is left as it was.
        let r2 = Replacer::new("合計", "😀", false, false).unwrap();
        assert!(matches!(replace_file(&sj.to_string_lossy(), &r2, 1 << 20), Outcome::Failed(_)));
        assert_eq!(std::fs::read(&sj).unwrap(), want.to_vec());
    }

    #[test]
    fn runs_in_xml() {
        let r = Replacer::new("A&B", " x<y ", true, false).unwrap();
        let (x, n) = replace_in_runs(r#"<w:p><w:r><w:t>A&amp;B</w:t></w:r><w:tab/><w:tbl/><w:t xml:space="preserve">zA&amp;B</w:t><w:t/></w:p>"#, "w:t", &r);
        assert_eq!(n, 2);
        assert_eq!(x, r#"<w:p><w:r><w:t xml:space="preserve"> x&lt;y </w:t></w:r><w:tab/><w:tbl/><w:t xml:space="preserve">z x&lt;y </w:t><w:t/></w:p>"#);
    }

    #[test]
    fn office_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.docx");
        {
            let f = std::fs::File::create(&p).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let o = zip::write::SimpleFileOptions::default();
            w.start_file("[Content_Types].xml", o).unwrap();
            w.write_all(b"<Types/>").unwrap();
            w.start_file("word/document.xml", o).unwrap();
            w.write_all("<w:document><w:p><w:r><w:t>御見積書</w:t></w:r></w:p></w:document>".as_bytes()).unwrap();
            w.finish().unwrap();
        }
        let r = Replacer::new("見積", "請求", false, false).unwrap();
        assert_eq!(replace_file(&p.to_string_lossy(), &r, 1 << 20), Outcome::Changed(1));
        let b = std::fs::read(&p).unwrap();
        let t = extract::extract(Kind::Word, &b).unwrap().unwrap();
        assert!(t.contains("御請求書"), "{t}");
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(b)).unwrap();
        assert_eq!(z.by_index(0).unwrap().name().unwrap(), "[Content_Types].xml");
    }
}
