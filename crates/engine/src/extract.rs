//! Text extraction for the content search: plain text in any common Japanese
//! encoding, Office Open XML (docx / xlsx / pptx) and PDF.

use std::io::Read;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    Word,
    Excel,
    PowerPoint,
    Pdf,
    /// Word 97-2003 (.doc).
    Doc,
    /// Excel 97-2003 (.xls) and binary workbooks (.xlsb).
    Xls,
    /// PowerPoint 97-2003 (.ppt).
    Ppt,
    /// Not searchable (images, archives, executables...).
    Skip,
}

/// Which extractor to use, by extension. Unknown extensions are treated as
/// text when their first bytes contain no NUL (see [`looks_binary`]).
pub fn kind_of(ext: &str) -> Kind {
    match ext {
        "docx" | "docm" | "dotx" | "dotm" => Kind::Word,
        "xlsx" | "xlsm" | "xltx" | "xltm" => Kind::Excel,
        "pptx" | "pptm" | "ppsx" | "potx" => Kind::PowerPoint,
        "pdf" => Kind::Pdf,
        "doc" | "dot" => Kind::Doc,
        "xls" | "xlt" | "xlsb" => Kind::Xls,
        "ppt" | "pps" | "pot" => Kind::Ppt,
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" | "heic" | "psd" | "mp3" | "mp4" | "m4a" | "wav"
        | "flac" | "avi" | "mkv" | "mov" | "wmv" | "zip" | "7z" | "rar" | "lzh" | "gz" | "cab" | "iso" | "exe" | "dll" | "msi"
        | "sys" | "bin" | "dat" | "db" | "sqlite" | "pst" | "ost" | "lnk" => Kind::Skip,
        _ => Kind::Text,
    }
}

pub fn looks_binary(head: &[u8]) -> bool {
    // UTF-16 text has NULs; its BOM says so.
    if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        return false;
    }
    head.iter().take(8192).any(|&b| b == 0)
}

/// Decode bytes of a text file: BOM first, then UTF-8, then a guess among
/// legacy encodings (Shift_JIS, EUC-JP, ...).
pub fn decode_text(b: &[u8]) -> String {
    if let Some((enc, bom_len)) = encoding_rs::Encoding::for_bom(b) {
        return enc.decode_without_bom_handling(&b[bom_len..]).0.into_owned();
    }
    if let Ok(s) = std::str::from_utf8(b) {
        return s.to_string();
    }
    let mut det = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Allow);
    det.feed(&b[..b.len().min(64 * 1024)], b.len() <= 64 * 1024);
    let enc = det.guess(Some(b"jp"), chardetng::Utf8Detection::Allow);
    enc.decode_without_bom_handling(b).0.into_owned()
}

/// Text of an OOXML package: every part whose name matches `wanted`, in name
/// order (so slide2 comes before slide10), text runs from `text_tags`, a line
/// break after each `line_tags` element.
fn ooxml(bytes: &[u8], wanted: &dyn Fn(&str) -> bool, text_tags: &[&str], line_tags: &[&str]) -> Result<String, String> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let mut names: Vec<String> = zip.file_names().filter_map(|n| n.ok()).map(|n| n.to_string()).filter(|n| wanted(n)).collect();
    names.sort_by_key(|n| natural_key(n));
    let mut out = String::new();
    for n in names {
        let mut xml = String::new();
        let mut f = zip.by_name(&n).map_err(|e| e.to_string())?;
        // Guard against zip bombs: parts are text, 64 MB is plenty.
        f.by_ref().take(64 << 20).read_to_string(&mut xml).map_err(|e| e.to_string())?;
        xml_text(&xml, text_tags, line_tags, &mut out);
        out.push('\n');
    }
    Ok(out)
}

fn natural_key(s: &str) -> (String, u64) {
    let digits: String = s.chars().rev().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect::<Vec<_>>().into_iter().rev().collect();
    (s.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c.is_ascii_alphabetic()).to_string(), digits.parse().unwrap_or(0))
}

/// Minimal XML text extraction: enough for OOXML, no dependency.
pub fn xml_text(xml: &str, text_tags: &[&str], line_tags: &[&str], out: &mut String) {
    let mut depth_in_text = 0usize;
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        if depth_in_text > 0 {
            unescape(&rest[..lt], out);
        }
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else { break };
        let tag = &after[..gt];
        rest = &after[gt + 1..];
        if tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }
        let closing = tag.starts_with('/');
        let self_closing = tag.ends_with('/');
        let name = tag.trim_start_matches('/').split([' ', '/', '\t', '\r', '\n']).next().unwrap_or("");
        if text_tags.contains(&name) && !self_closing {
            if closing {
                depth_in_text = depth_in_text.saturating_sub(1);
            } else {
                depth_in_text += 1;
            }
        }
        if (closing || self_closing) && line_tags.contains(&name) {
            out.push('\n');
        }
        // Tabs and explicit breaks inside paragraphs.
        if self_closing && (name == "w:tab" || name == "a:tab") {
            out.push('\t');
        }
        if self_closing && (name == "w:br" || name == "a:br") {
            out.push('\n');
        }
    }
}

pub fn unescape(s: &str, out: &mut String) {
    let mut rest = s;
    while let Some(a) = rest.find('&') {
        out.push_str(&rest[..a]);
        let after = &rest[a..];
        let Some(semi) = after.find(';').filter(|&p| p <= 10) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let ent = &after[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
}

/// Extract searchable text from a file's bytes. `None` = skip this file.
pub fn extract(kind: Kind, bytes: &[u8]) -> Result<Option<String>, String> {
    match kind {
        Kind::Skip => Ok(None),
        Kind::Text => {
            if looks_binary(&bytes[..bytes.len().min(8192)]) {
                Ok(None)
            } else {
                Ok(Some(decode_text(bytes)))
            }
        }
        Kind::Word => ooxml(
            bytes,
            &|n| n == "word/document.xml" || n.starts_with("word/header") || n.starts_with("word/footer") || n == "word/footnotes.xml",
            &["w:t"],
            &["w:p"],
        )
        .map(Some),
        Kind::Excel => ooxml(
            bytes,
            &|n| n == "xl/sharedStrings.xml" || (n.starts_with("xl/worksheets/sheet") && n.ends_with(".xml")),
            // Shared strings, inline strings and cell values (numbers, formulas' results).
            &["t", "v"],
            &["si", "c", "row"],
        )
        .map(Some),
        Kind::PowerPoint => ooxml(
            bytes,
            &|n| (n.starts_with("ppt/slides/slide") || n.starts_with("ppt/notesSlides/notesSlide")) && n.ends_with(".xml"),
            &["a:t"],
            &["a:p"],
        )
        .map(Some),
        // The binary parsers may panic on damaged files too: contained by the caller.
        Kind::Doc => crate::legacy::doc(bytes).map(Some),
        Kind::Xls => crate::legacy::spreadsheet(bytes).map(Some),
        Kind::Ppt => crate::legacy::ppt(bytes).map(Some),
        Kind::Pdf => {
            // The PDF parser may panic on damaged files: contain it.
            let b = bytes.to_vec();
            match std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem(&b)) {
                Ok(Ok(t)) => Ok(Some(t)),
                Ok(Err(e)) => Err(format!("pdf: {e}")),
                Err(_) => Err("pdf: unreadable file".into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn decodes_japanese_encodings() {
        let s = "見積書の金額は１２３円です。";
        assert_eq!(decode_text(s.as_bytes()), s);
        let (sj, _, _) = encoding_rs::SHIFT_JIS.encode(s);
        assert_eq!(decode_text(&sj), s);
        let mut u16 = vec![0xFF, 0xFE];
        for c in s.encode_utf16() {
            u16.extend_from_slice(&c.to_le_bytes());
        }
        assert!(!looks_binary(&u16));
        assert_eq!(decode_text(&u16), s);
        assert!(looks_binary(b"MZ\0\0\x90"));
    }

    #[test]
    fn xml_text_extraction() {
        let mut out = String::new();
        xml_text(r#"<w:p><w:r><w:t xml:space="preserve">見積 &amp; </w:t></w:r><w:r><w:t>請求</w:t></w:r></w:p><w:p><w:r><w:t>2行目&#x41;</w:t></w:r></w:p>"#, &["w:t"], &["w:p"], &mut out);
        assert_eq!(out, "見積 & 請求\n2行目A\n");
    }

    fn make_zip(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            for (n, c) in parts {
                w.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
                w.write_all(c.as_bytes()).unwrap();
            }
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn office_files() {
        let docx = make_zip(&[("word/document.xml", "<w:document><w:body><w:p><w:r><w:t>御見積書</w:t></w:r></w:p></w:body></w:document>")]);
        assert!(extract(Kind::Word, &docx).unwrap().unwrap().contains("御見積書"));
        let xlsx = make_zip(&[
            ("xl/sharedStrings.xml", "<sst><si><t>品名</t></si><si><r><t>単</t></r><r><t>価</t></r></si></sst>"),
            ("xl/worksheets/sheet1.xml", "<worksheet><sheetData><row><c><v>12345</v></c><c t=\"inlineStr\"><is><t>備考</t></is></c></row></sheetData></worksheet>"),
        ]);
        let t = extract(Kind::Excel, &xlsx).unwrap().unwrap();
        assert!(t.contains("品名") && t.contains("単価") && t.contains("12345") && t.contains("備考"), "{t}");
        let pptx = make_zip(&[
            ("ppt/slides/slide10.xml", "<p:sld><a:p><a:r><a:t>十枚目</a:t></a:r></a:p></p:sld>"),
            ("ppt/slides/slide2.xml", "<p:sld><a:p><a:r><a:t>二枚目</a:t></a:r></a:p></p:sld>"),
        ]);
        let t = extract(Kind::PowerPoint, &pptx).unwrap().unwrap();
        assert!(t.find("二枚目").unwrap() < t.find("十枚目").unwrap(), "{t}");
        assert!(extract(Kind::Word, b"not a zip").is_err());
        assert!(extract(Kind::Pdf, b"%PDF-1.4 garbage").is_err());
    }
}
