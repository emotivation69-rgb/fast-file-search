//! Find and replace in old Office files (.doc / .xls / .ppt) through the
//! Word, Excel and PowerPoint installed on the PC (COM automation from a
//! hidden PowerShell). Their binary formats cannot be rewritten safely by
//! hand, so the Office programs themselves open, replace and save them.

use crate::extract::Kind;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct Job<'a> {
    find: &'a str,
    with: &'a str,
    case: bool,
    files: Vec<JobFile<'a>>,
}

#[derive(Serialize)]
struct JobFile<'a> {
    path: &'a str,
    kind: &'static str,
}

#[derive(Deserialize)]
struct Answer {
    path: String,
    ok: bool,
    #[serde(default)]
    error: String,
}

fn kind_name(k: Kind) -> Option<&'static str> {
    match k {
        Kind::Doc => Some("doc"),
        Kind::Xls => Some("xls"),
        Kind::Ppt => Some("ppt"),
        _ => None,
    }
}

/// Replace `find` with `with` (plain text, no regex) in `files`. Returns
/// each path with `Ok` or the reason it failed.
pub fn replace(files: &[(String, Kind)], find: &str, with: &str, case: bool) -> Vec<(String, Result<(), String>)> {
    let job = Job { find, with, case, files: files.iter().filter_map(|(p, k)| kind_name(*k).map(|kind| JobFile { path: p, kind })).collect() };
    if job.files.is_empty() {
        return Vec::new();
    }
    let answers = match run(&job, files.len()) {
        Ok(a) => a,
        Err(e) => return files.iter().map(|(p, _)| (p.clone(), Err(e.clone()))).collect(),
    };
    files
        .iter()
        .map(|(p, _)| {
            let r = match answers.iter().find(|a| &a.path == p) {
                Some(a) if a.ok => Ok(()),
                Some(a) => Err(friendly(&a.error)),
                None => Err("Office から結果が返りませんでした".into()),
            };
            (p.clone(), r)
        })
        .collect()
}

fn friendly(e: &str) -> String {
    if e.starts_with("NOAPP:") {
        let app = &e[6..];
        return format!("{app} がこの PC にないため、旧形式のファイルは置換できません");
    }
    if e.contains("TOOLONG") {
        return "Word の制限で、探す文字列・置換文字列は 255 文字までです".into();
    }
    if e.to_lowercase().contains("password") || e.contains("パスワード") {
        return "パスワード付きのファイルです".into();
    }
    format!("Office で置換できませんでした: {}", e.trim())
}

#[cfg(windows)]
fn run(job: &Job, n: usize) -> Result<Vec<Answer>, String> {
    use std::os::windows::process::CommandExt;
    use std::time::{Duration, Instant};
    let dir = std::env::temp_dir().join(format!("ffs-office-{}-{}", std::process::id(), crate::fsys::now_filetime()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let script = dir.join("replace.ps1");
    let input = dir.join("in.json");
    let output = dir.join("out.json");
    let cleanup = || {
        let _ = std::fs::remove_dir_all(&dir);
    };
    // A BOM makes Windows PowerShell 5.1 read the script as UTF-8.
    let write = || -> std::io::Result<()> {
        std::fs::write(&script, [&[0xEF, 0xBB, 0xBF][..], SCRIPT.as_bytes()].concat())?;
        std::fs::write(&input, serde_json::to_vec(job).expect("serializable"))
    };
    if let Err(e) = write() {
        cleanup();
        return Err(e.to_string());
    }
    let mut child = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .arg(&input)
        .arg(&output)
        .creation_flags(0x0800_0000) // no console window
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            cleanup();
            format!("PowerShell を起動できませんでした: {e}")
        })?;
    // Starting Office takes a while; then a minute per file at most.
    let limit = Duration::from_secs(60 + 60 * n as u64);
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > limit => {
                let _ = child.kill();
                cleanup();
                return Err("Office の応答がないため打ち切りました".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => {
                cleanup();
                return Err(e.to_string());
            }
        }
    }
    let out = std::fs::read(&output);
    cleanup();
    let out = out.map_err(|_| "Office での置換が途中で終了しました".to_string())?;
    let body = out.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&out);
    // One answer comes back as an object, several as an array.
    serde_json::from_slice::<Vec<Answer>>(body)
        .or_else(|_| serde_json::from_slice::<Answer>(body).map(|a| vec![a]))
        .map_err(|e| format!("Office の結果を読めませんでした: {e}"))
}

#[cfg(not(windows))]
fn run(_job: &Job, _n: usize) -> Result<Vec<Answer>, String> {
    Err("NOAPP:Office".into())
}

/// Runs in a hidden Windows PowerShell. Each program starts only if a file
/// needs it and quits at the end; macros are disabled and password prompts
/// are answered with a wrong password, so nothing can wait for a click.
#[cfg_attr(not(windows), allow(dead_code))]
const SCRIPT: &str = r#"
param([string]$In, [string]$Out)
$ErrorActionPreference = 'Stop'
$job = Get-Content -Raw -Encoding UTF8 -LiteralPath $In | ConvertFrom-Json
$results = New-Object System.Collections.ArrayList
$apps = @{}
$noPass = 'ffs-no-password'

function Get-App($name) {
  if ($apps.ContainsKey($name)) { return $apps[$name] }
  try { $a = New-Object -ComObject "$name.Application" } catch { $apps[$name] = $null; return $null }
  try { $a.AutomationSecurity = 3 } catch {}
  if ($name -eq 'Word') { $a.Visible = $false; $a.DisplayAlerts = 0 }
  if ($name -eq 'Excel') { $a.Visible = $false; $a.DisplayAlerts = $false; $a.ScreenUpdating = $false }
  if ($name -eq 'PowerPoint') { try { $a.DisplayAlerts = 1 } catch {} }
  $apps[$name] = $a
  return $a
}

function Word-Text($s) { return $s.Replace('^', '^^').Replace("`r`n", '^p').Replace("`n", '^p') }
function Excel-Text($s) { return $s.Replace('~', '~~').Replace('*', '~*').Replace('?', '~?').Replace("`r`n", "`n") }
function Ppt-Text($s) { return $s.Replace("`r`n", "`r").Replace("`n", "`r") }

function Replace-Ppt-Range($tr) {
  $find = Ppt-Text $job.find; $with = Ppt-Text $job.with
  $after = 0; $guard = 0
  while ($guard -lt 10000) {
    $r = $tr.Replace($find, $with, $after, [int]$job.case, 0)
    if ($r -eq $null) { break }
    $after = $r.Start - 1 + $r.Length
    $guard++
  }
}

function Replace-Ppt-Shape($sh) {
  try { if ($sh.Type -eq 6) { foreach ($g in $sh.GroupItems) { Replace-Ppt-Shape $g }; return } } catch {}
  try {
    if ($sh.HasTable) {
      $t = $sh.Table
      for ($r = 1; $r -le $t.Rows.Count; $r++) { for ($c = 1; $c -le $t.Columns.Count; $c++) { Replace-Ppt-Range $t.Cell($r, $c).Shape.TextFrame.TextRange } }
      return
    }
  } catch {}
  try { if ($sh.HasTextFrame) { Replace-Ppt-Range $sh.TextFrame.TextRange } } catch {}
}

foreach ($f in $job.files) {
  $res = [ordered]@{ path = $f.path; ok = $false; error = '' }
  try {
    if ($f.kind -eq 'doc') {
      $w = Get-App 'Word'; if ($w -eq $null) { throw 'NOAPP:Word' }
      if ($job.find.Length -gt 255 -or $job.with.Length -gt 255) { throw 'TOOLONG' }
      $d = $w.Documents.Open($f.path, $false, $false, $false, $noPass)
      try {
        foreach ($story in $d.StoryRanges) {
          $s = $story
          while ($s -ne $null) {
            $fi = $s.Find
            $fi.ClearFormatting(); $fi.Replacement.ClearFormatting()
            [void]$fi.Execute((Word-Text $job.find), [bool]$job.case, $false, $false, $false, $false, $true, 0, $false, (Word-Text $job.with), 2)
            $s = $s.NextStoryRange
          }
        }
        $d.Save()
      } finally { $d.Close(0) }
    } elseif ($f.kind -eq 'xls') {
      $x = Get-App 'Excel'; if ($x -eq $null) { throw 'NOAPP:Excel' }
      $wb = $x.Workbooks.Open($f.path, 0, $false, [Type]::Missing, $noPass)
      try {
        foreach ($ws in $wb.Worksheets) { [void]$ws.Cells.Replace((Excel-Text $job.find), $job.with.Replace("`r`n", "`n"), 2, 1, [bool]$job.case) }
        $wb.Save()
      } finally { $wb.Close($false) }
    } elseif ($f.kind -eq 'ppt') {
      $p = Get-App 'PowerPoint'; if ($p -eq $null) { throw 'NOAPP:PowerPoint' }
      $pres = $p.Presentations.Open($f.path, 0, 0, 0)
      try {
        foreach ($sl in $pres.Slides) { foreach ($sh in $sl.Shapes) { Replace-Ppt-Shape $sh } }
        $pres.Save()
      } finally { $pres.Close() }
    }
    $res.ok = $true
  } catch {
    $res.error = $_.Exception.Message
  }
  [void]$results.Add([pscustomobject]$res)
}

foreach ($a in $apps.Values) { if ($a -ne $null) { try { $a.Quit() } catch {}; [void][Runtime.InteropServices.Marshal]::ReleaseComObject($a) } }
ConvertTo-Json -InputObject @($results) -Depth 3 | Set-Content -Encoding UTF8 -LiteralPath $Out
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_parse_and_errors_read_well() {
        let one = br#"{"path":"a.doc","ok":true,"error":""}"#;
        assert!(serde_json::from_slice::<Vec<Answer>>(one).is_err());
        assert!(serde_json::from_slice::<Answer>(one).unwrap().ok);
        assert!(friendly("NOAPP:Word").contains("Word がこの PC にない"));
        assert!(friendly("TOOLONG").contains("255"));
        // Without Windows there is no Office: every file reports it.
        #[cfg(not(windows))]
        {
            let r = replace(&[("a.doc".into(), Kind::Doc)], "x", "y", false);
            assert!(r[0].1.as_ref().unwrap_err().contains("Office"));
        }
    }

    /// The script runs and answers (on a PC without Word: "no Word"; with
    /// Word: the file does not exist). Either way it is not a script error.
    #[cfg(windows)]
    #[test]
    fn script_runs_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("無い.doc").to_string_lossy().into_owned();
        let r = replace(&[(missing.clone(), Kind::Doc)], "見積", "請求", false);
        assert_eq!(r.len(), 1);
        let e = r[0].1.as_ref().unwrap_err();
        assert!(e.contains("Word がこの PC にない") || e.starts_with("Office で置換できませんでした"), "{e}");
    }
}
