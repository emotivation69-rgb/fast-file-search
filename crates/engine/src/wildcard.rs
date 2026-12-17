//! `*` / `?` matching on already case-folded strings.

/// True when `text` matches `pat` completely. `*` matches any run of
/// characters (also empty), `?` exactly one character.
pub fn matches(pat: &str, text: &str) -> bool {
    if !pat.contains('?') {
        // Without `?`, matching UTF-8 bytes is exact and allocation free.
        return star_only(pat.as_bytes(), text.as_bytes());
    }
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            pi += 1;
            mark = ti;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn star_only(p: &[u8], t: &[u8]) -> bool {
    let mut parts = p.split(|&b| b == b'*');
    let first = parts.next().unwrap_or(&[]);
    if !t.starts_with(first) {
        return false;
    }
    let segs: Vec<&[u8]> = parts.collect();
    let Some((last, mid)) = segs.split_last() else { return t.len() == first.len() };
    let mut rest = &t[first.len()..];
    for m in mid {
        match memchr::memmem::find(rest, m) {
            Some(i) => rest = &rest[i + m.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

pub fn has_wildcard(s: &str) -> bool {
    s.contains(['*', '?'])
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn basics() {
        assert!(matches("*.pdf", "a.pdf"));
        assert!(matches("*.pdf", ".pdf"));
        assert!(!matches("*.pdf", "a.pdfx"));
        assert!(matches("a?c", "abc"));
        assert!(!matches("a?c", "ac"));
        assert!(matches("*", ""));
        assert!(matches("報告*2026*", "報告書_2026_12.xlsx"));
        assert!(matches("node_modules", "node_modules"));
        assert!(!matches("node_modules", "node_modules2"));
        assert!(matches("a*b*c", "axxbyyc"));
        assert!(!matches("a*b*c", "axxbyy"));
        assert!(!matches("ab*ba", "aba"));
        assert!(matches("*見積*", "御見積書"));
    }
}
