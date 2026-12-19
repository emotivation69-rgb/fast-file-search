//! User settings: what to index, what to exclude, how often to refresh.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// Refresh every day at the given local time.
    Daily { hour: u8, minute: u8 },
    /// Refresh every `hours` hours.
    Interval { hours: u32 },
    /// Only refresh when the user asks.
    Never,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Target {
    /// `C:\`, `D:\Work` or `\\192.168.0.10\Share`.
    pub path: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "yes")]
    pub include_subfolders: bool,
    pub schedule: Schedule,
    /// Follow changes as they happen (the OS reports changed folders); the
    /// schedule then only acts as a safety net.
    #[serde(default = "yes")]
    pub watch: bool,
}

impl Target {
    pub fn is_network(&self) -> bool {
        is_unc(&self.path)
    }
}

pub fn is_unc(p: &str) -> bool {
    p.starts_with(r"\\") || p.starts_with("//")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Exclusions {
    pub exclude_hidden: bool,
    pub exclude_system: bool,
    /// Folders skipped with everything under them. `%USERPROFILE%` and other
    /// environment variables are expanded when the scan starts.
    pub folders: Vec<String>,
    /// Name patterns (`*` and `?`), matched against file and folder names.
    pub patterns: Vec<String>,
}

impl Default for Exclusions {
    /// Same defaults most Everything users set up by hand.
    fn default() -> Self {
        Exclusions {
            exclude_hidden: true,
            exclude_system: true,
            folders: vec![
                r"C:\Program Files".into(),
                r"C:\Program Files (x86)".into(),
                r"C:\ProgramData".into(),
                r"C:\Windows".into(),
                r"%USERPROFILE%\AppData".into(),
            ],
            patterns: vec![],
        }
    }
}

impl Exclusions {
    /// Add folders pasted as text: one path per line, quotes and blanks ignored,
    /// duplicates (case-insensitive) skipped. Returns how many were added.
    pub fn add_pasted_folders(&mut self, text: &str) -> usize {
        let mut added = 0;
        for line in text.lines() {
            let p = line.trim().trim_matches('"').trim();
            if p.is_empty() {
                continue;
            }
            let p = p.trim_end_matches(['\\', '/']).to_string();
            let p = if p.ends_with(':') { format!("{p}\\") } else { p };
            if !self.folders.iter().any(|f| f.eq_ignore_ascii_case(&p)) {
                self.folders.push(p);
                added += 1;
            }
        }
        added
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Performance {
    /// Parallel directory listings across all local targets.
    pub local_threads: usize,
    /// Parallel directory listings across all network targets.
    pub network_threads: usize,
    /// Parallel directory listings against one network share.
    pub per_share_threads: usize,
    /// A network directory listing that takes longer is abandoned and logged.
    pub network_timeout_secs: u64,
    /// Time allowed for the TCP 445 reachability probe before a share is skipped.
    pub probe_timeout_ms: u64,
}

impl Default for Performance {
    fn default() -> Self {
        Performance { local_threads: 8, network_threads: 16, per_share_threads: 4, network_timeout_secs: 15, probe_timeout_ms: 2000 }
    }
}

/// One entry of the type drop-down, also usable as `<macro_name>:` in queries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TypeFilter {
    pub label: String,
    pub macro_name: String,
    pub extensions: Vec<String>,
}

fn tf(label: &str, macro_name: &str, exts: &str) -> TypeFilter {
    TypeFilter { label: label.into(), macro_name: macro_name.into(), extensions: exts.split_whitespace().map(String::from).collect() }
}

/// Same groups as Everything's built-in filters.
pub fn default_filters() -> Vec<TypeFilter> {
    vec![
        tf("ドキュメント", "doc", "pdf doc docx docm dot dotx rtf odt txt md csv tsv xls xlsx xlsm xlsb xlt xltx ods ppt pptx pptm pps ppsx odp htm html mht mhtml xml json ini log chm epub vsd vsdx"),
        tf("画像", "pic", "jpg jpeg jpe png gif webp bmp svg ico tif tiff heic heif avif psd raw cr2 nef arw dng tga pcx wmf emf"),
        tf("動画", "video", "mp4 m4v mkv avi mov wmv flv f4v webm mpg mpeg mpe m2v m2ts mts ts vob 3gp 3g2 ogv asf rm rmvb divx"),
        tf("音声", "audio", "mp3 wav wma aac m4a flac ogg opus ape aif aiff alac mid midi amr ac3 dts mka ra"),
        tf("圧縮ファイル", "zip", "zip 7z rar lzh lha cab tar gz tgz bz2 xz zst z arj iso jar"),
        tf("実行ファイル", "exe", "exe msi msp bat cmd com scr ps1 vbs"),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hotkeys {
    /// Global shortcut that opens a new search window, e.g. `Ctrl+Shift+F`. Empty = none.
    pub new_window: String,
    /// Which default `new_window` was last migrated to (0: the old Ctrl+Alt+F).
    #[serde(default)]
    pub defaults_rev: u32,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Hotkeys { new_window: "Ctrl+Shift+F".into(), defaults_rev: 1 }
    }
}

impl Hotkeys {
    /// Settings saved before the default changed still hold the old default:
    /// move them to the new one, once (a later deliberate choice is kept).
    fn migrate(&mut self) {
        if self.defaults_rev < 1 {
            if self.new_window.eq_ignore_ascii_case("Ctrl+Alt+F") {
                self.new_window = "Ctrl+Shift+F".into();
            }
            self.defaults_rev = 1;
        }
    }
}

/// Content search ("grep") tab: its own folders, separate from the index targets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ContentSettings {
    /// Folders searched by the content tab (local or UNC, `%VAR%` allowed).
    pub folders: Vec<String>,
    /// Larger files are skipped (text files: only the first part is read).
    pub max_file_mb: u64,
    /// Files read and searched in parallel.
    pub threads: usize,
}

impl Default for ContentSettings {
    fn default() -> Self {
        ContentSettings { folders: vec![r"%USERPROFILE%\Documents".into()], max_file_mb: 100, threads: 8 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Appearance {
    /// `system`, `light` or `dark`.
    pub theme: String,
}

impl Default for Appearance {
    fn default() -> Self {
        Appearance { theme: "system".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    pub targets: Vec<Target>,
    #[serde(default)]
    pub exclusions: Exclusions,
    #[serde(default)]
    pub performance: Performance,
    #[serde(default = "default_filters")]
    pub filters: Vec<TypeFilter>,
    #[serde(default)]
    pub hotkeys: Hotkeys,
    #[serde(default)]
    pub content: ContentSettings,
    #[serde(default)]
    pub appearance: Appearance,
}

fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            targets: vec![Target {
                path: r"C:\".into(),
                enabled: true,
                include_subfolders: true,
                schedule: Schedule::Interval { hours: 1 },
                watch: true,
            }],
            exclusions: Exclusions::default(),
            performance: Performance::default(),
            filters: default_filters(),
            hotkeys: Hotkeys::default(),
            content: ContentSettings::default(),
            appearance: Appearance::default(),
        }
    }
}

impl Settings {
    pub fn load(path: &Path) -> Settings {
        match std::fs::read_to_string(path) {
            Ok(t) => {
                let mut s: Settings = serde_json::from_str(&t).unwrap_or_else(|e| {
                    tracing::warn!("settings unreadable ({e}), using defaults");
                    Settings::default()
                });
                s.hotkeys.migrate();
                s
            }
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).expect("serializable"))?;
        std::fs::rename(tmp, path)
    }
}

/// Expand `%NAME%` environment variables (Windows style).
pub fn expand_env(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%') {
            Some(b) => {
                let name = &after[..b];
                match std::env::var(name) {
                    Ok(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[b + 1..];
            }
            None => {
                out.push_str(&rest[a..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_adds_unique_lines() {
        let mut e = Exclusions { folders: vec![r"C:\Windows".into()], ..Default::default() };
        let n = e.add_pasted_folders("\"C:\\Users\\Owner\\BeckyData\"\r\n\r\nc:\\windows\\\nD:\n");
        assert_eq!(n, 2);
        assert_eq!(e.folders, vec![r"C:\Windows", r"C:\Users\Owner\BeckyData", r"D:\"]);
    }

    #[test]
    fn env_expansion() {
        std::env::set_var("FFS_TEST_HOME", r"C:\Users\x");
        assert_eq!(expand_env(r"%FFS_TEST_HOME%\AppData"), r"C:\Users\x\AppData");
        assert_eq!(expand_env("%NOPE_FFS%\\a"), "%NOPE_FFS%\\a");
        assert_eq!(expand_env("50%"), "50%");
    }

    #[test]
    fn settings_roundtrip() {
        let s = Settings::default();
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
    }
}

#[cfg(test)]
mod hotkey_tests {
    use super::*;

    #[test]
    fn old_default_hotkey_moves_to_new_default_once() {
        let mut h = Hotkeys { new_window: "Ctrl+Alt+F".into(), defaults_rev: 0 };
        h.migrate();
        assert_eq!(h.new_window, "Ctrl+Shift+F");
        let mut custom = Hotkeys { new_window: "Ctrl+Alt+G".into(), defaults_rev: 0 };
        custom.migrate();
        assert_eq!(custom.new_window, "Ctrl+Alt+G");
        let mut chosen = Hotkeys { new_window: "Ctrl+Alt+F".into(), defaults_rev: 1 };
        chosen.migrate();
        assert_eq!(chosen.new_window, "Ctrl+Alt+F");
    }
}
