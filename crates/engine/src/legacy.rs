//! Text from the pre-2007 binary Office formats (.doc, .xls, .ppt), which are
//! OLE2 compound files rather than zip packages.

use std::io::{Cursor, Read};

fn open(bytes: &[u8]) -> Result<cfb::CompoundFile<Cursor<&[u8]>>, String> {
    cfb::CompoundFile::open(Cursor::new(bytes)).map_err(|e| format!("not an OLE2 file: {e}"))
}

fn stream(cf: &mut cfb::CompoundFile<Cursor<&[u8]>>, name: &str) -> Result<Vec<u8>, String> {
    let mut s = cf.open_stream(name).map_err(|e| format!("{name}: {e}"))?;
    let mut v = Vec::new();
    s.by_ref().take(256 << 20).read_to_end(&mut v).map_err(|e| e.to_string())?;
    Ok(v)
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|x| u16::from_le_bytes([x[0], x[1]]))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
}

fn utf16(b: &[u8]) -> String {
    let units: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// Word's special characters to plain text.
fn clean_word(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut field_depth = 0usize; // inside a field code (between 0x13 and 0x14)
    for c in s.chars() {
        match c {
            '\u{13}' => field_depth += 1,
            '\u{14}' => field_depth = field_depth.saturating_sub(1),
            '\u{15}' => field_depth = field_depth.saturating_sub(1),
            _ if field_depth > 0 => {}
            '\r' | '\u{0B}' | '\u{0C}' => out.push('\n'),
            '\u{07}' => out.push('\t'), // table cell end
            '\t' => out.push('\t'),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

/// Word 97-2003: the piece table (in the Clx of the table stream) says where
/// each run of text sits in the WordDocument stream, and whether it is
/// 8-bit (cp1252) or UTF-16.
pub fn doc(bytes: &[u8]) -> Result<String, String> {
    let mut cf = open(bytes)?;
    let wd = stream(&mut cf, "WordDocument")?;
    if u16_at(&wd, 0) != Some(0xA5EC) {
        return Err("doc: not a Word document".into());
    }
    let flags = u16_at(&wd, 0x0A).unwrap_or(0);
    if flags & 0x0100 != 0 {
        return Err("doc: password protected".into());
    }
    let table = stream(&mut cf, if flags & 0x0200 != 0 { "1Table" } else { "0Table" })?;
    let bad = || "doc: damaged header".to_string();
    let csw = u16_at(&wd, 32).ok_or_else(bad)? as usize;
    let lw_at = 34 + csw * 2;
    let cslw = u16_at(&wd, lw_at).ok_or_else(bad)? as usize;
    let fc_at = lw_at + 2 + cslw * 4 + 2;
    let fc_clx = u32_at(&wd, fc_at + 66 * 4).ok_or_else(bad)? as usize;
    let lcb_clx = u32_at(&wd, fc_at + 67 * 4).ok_or_else(bad)? as usize;
    let clx = table.get(fc_clx..fc_clx + lcb_clx).ok_or_else(bad)?;

    // Skip Prc entries, find the Pcdt.
    let mut p = 0;
    let plc = loop {
        match clx.get(p) {
            Some(1) => p += 3 + u16_at(clx, p + 1).ok_or_else(bad)? as i16 as usize,
            Some(2) => {
                let lcb = u32_at(clx, p + 1).ok_or_else(bad)? as usize;
                break clx.get(p + 5..p + 5 + lcb).ok_or_else(bad)?;
            }
            _ => return Err(bad()),
        }
    };
    let n = (plc.len().saturating_sub(4)) / 12;
    let mut text = String::new();
    for i in 0..n {
        let cp0 = u32_at(plc, i * 4).ok_or_else(bad)? as usize;
        let cp1 = u32_at(plc, (i + 1) * 4).ok_or_else(bad)? as usize;
        let pcd = (n + 1) * 4 + i * 8;
        let fc = u32_at(plc, pcd + 2).ok_or_else(bad)?;
        let chars = cp1.saturating_sub(cp0);
        if fc & 0x4000_0000 != 0 {
            let off = ((fc & 0x3FFF_FFFF) / 2) as usize;
            if let Some(b) = wd.get(off..off + chars) {
                text.push_str(&encoding_rs::WINDOWS_1252.decode_without_bom_handling(b).0);
            }
        } else {
            let off = fc as usize;
            if let Some(b) = wd.get(off..off + chars * 2) {
                text.push_str(&utf16(b));
            }
        }
    }
    Ok(clean_word(&text))
}

/// PowerPoint 97-2003: walk the record tree of the "PowerPoint Document"
/// stream and keep the text atoms.
pub fn ppt(bytes: &[u8]) -> Result<String, String> {
    let mut cf = open(bytes)?;
    let s = stream(&mut cf, "PowerPoint Document")?;
    let mut out = String::new();
    let mut p = 0;
    while p + 8 <= s.len() {
        let ver = u16_at(&s, p).unwrap_or(0) & 0x0F;
        let typ = u16_at(&s, p + 2).unwrap_or(0);
        let len = u32_at(&s, p + 4).unwrap_or(0) as usize;
        p += 8;
        if ver == 0x0F {
            if typ == 0x03F8 {
                p += len; // MainMaster: placeholder text ("Click to edit Master title style")
            }
            continue; // other containers: their children follow
        }
        let body = &s[p..(p + len).min(s.len())];
        match typ {
            0x0FA0 => out.push_str(&utf16(body)),                                                      // TextCharsAtom
            0x0FA8 if body == b"*" => continue_marker(),
            0x0FA8 => out.push_str(&encoding_rs::WINDOWS_1252.decode_without_bom_handling(body).0), // TextBytesAtom
            _ => {}
        }
        if matches!(typ, 0x0FA0 | 0x0FA8) && !(typ == 0x0FA8 && body == b"*") {
            out.push('\n');
        }
        p += len;
    }
    Ok(out.replace(['\r', '\u{0B}'], "\n"))
}

/// Slide-number placeholder ("*"): nothing to keep.
fn continue_marker() {}

/// Excel 97-2003 (.xls) and binary 2007+ (.xlsb): every sheet, one row per
/// line, cells separated by tabs.
pub fn spreadsheet(bytes: &[u8]) -> Result<String, String> {
    use calamine::Reader;
    let mut wb = calamine::open_workbook_auto_from_rs(Cursor::new(bytes)).map_err(|e| format!("xls: {e}"))?;
    let mut out = String::new();
    for name in wb.sheet_names() {
        let Ok(range) = wb.worksheet_range(&name) else { continue };
        for row in range.rows() {
            let cells: Vec<String> = row.iter().map(|c| c.to_string()).collect();
            let line = cells.join("\t");
            if !line.trim().is_empty() {
                out.push_str(line.trim_end());
                out.push('\n');
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn u16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    fn cfb_with(streams: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut cf = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        for (n, data) in streams {
            cf.create_stream(n).unwrap().write_all(data).unwrap();
        }
        cf.flush().unwrap();
        cf.into_inner().into_inner()
    }

    #[test]
    fn word_97_piece_table() {
        // Minimal FIB: csw = 14, cslw = 22, then the fc/lcb pairs.
        let text_a = "御見積書\r";
        let text_b = "Total 100\r";
        let mut wd = vec![0u8; 1024];
        wd[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes());
        wd[0x0A..0x0C].copy_from_slice(&0x0200u16.to_le_bytes()); // 1Table
        wd[32..34].copy_from_slice(&14u16.to_le_bytes());
        let lw_at = 34 + 28;
        wd[lw_at..lw_at + 2].copy_from_slice(&22u16.to_le_bytes());
        let fc_at = lw_at + 2 + 88 + 2;
        // Piece 1: UTF-16 at 800; piece 2: compressed at 900.
        let a = u16le(text_a);
        wd[800..800 + a.len()].copy_from_slice(&a);
        wd[900..900 + text_b.len()].copy_from_slice(text_b.as_bytes());
        let na = text_a.encode_utf16().count() as u32;
        let nb = text_b.len() as u32;
        let mut plc = Vec::new();
        for cp in [0, na, na + nb] {
            plc.extend_from_slice(&cp.to_le_bytes());
        }
        for fc in [800u32, (900 * 2) | 0x4000_0000] {
            plc.extend_from_slice(&[0, 0]);
            plc.extend_from_slice(&fc.to_le_bytes());
            plc.extend_from_slice(&[0, 0]);
        }
        let mut clx = vec![2u8];
        clx.extend_from_slice(&(plc.len() as u32).to_le_bytes());
        clx.extend_from_slice(&plc);
        let mut table = vec![0u8; 16];
        let fc_clx = table.len() as u32;
        table.extend_from_slice(&clx);
        wd[fc_at + 66 * 4..fc_at + 67 * 4].copy_from_slice(&fc_clx.to_le_bytes());
        wd[fc_at + 67 * 4..fc_at + 68 * 4].copy_from_slice(&(clx.len() as u32).to_le_bytes());
        let file = cfb_with(&[("WordDocument", wd), ("1Table", table)]);
        assert_eq!(doc(&file).unwrap(), "御見積書\nTotal 100\n");
    }

    #[test]
    fn powerpoint_97_atoms() {
        let mut s = Vec::new();
        let rec = |s: &mut Vec<u8>, ver_inst: u16, typ: u16, body: &[u8]| {
            s.extend_from_slice(&ver_inst.to_le_bytes());
            s.extend_from_slice(&typ.to_le_bytes());
            s.extend_from_slice(&(body.len() as u32).to_le_bytes());
            s.extend_from_slice(body);
        };
        let mut inner = Vec::new();
        rec(&mut inner, 0, 0x0FA0, &u16le("会議資料"));
        rec(&mut inner, 0, 0x0FA8, b"Agenda");
        rec(&mut inner, 0, 0x0FBA, &u16le("Arial")); // font name: not slide text
        rec(&mut s, 0x000F, 0x03E8, &inner); // container
        let file = cfb_with(&[("PowerPoint Document", s)]);
        let t = ppt(&file).unwrap();
        assert!(t.contains("会議資料") && t.contains("Agenda") && !t.contains("Arial"), "{t}");
    }

    #[test]
    fn rejects_garbage() {
        assert!(doc(b"not ole").is_err());
        assert!(ppt(b"not ole").is_err());
        assert!(spreadsheet(b"not ole").is_err());
    }
}

/// `FFS_SAMPLES=/dir cargo test -- --ignored real_samples` checks real files
/// (t.doc, t.xls, t.ppt) made by Office or LibreOffice.
#[cfg(test)]
#[test]
#[ignore]
fn real_samples() {
    let dir = std::path::PathBuf::from(std::env::var("FFS_SAMPLES").expect("FFS_SAMPLES"));
    for (f, kind) in [("t.doc", crate::extract::Kind::Doc), ("t.xls", crate::extract::Kind::Xls), ("t.ppt", crate::extract::Kind::Ppt)] {
        let b = std::fs::read(dir.join(f)).unwrap();
        println!("== {f}\n{}", crate::extract::extract(kind, &b).unwrap().unwrap());
    }
}
