<#
  FastFileSearch: remove an old MSI install whose original .msi is gone.

  Windows Installer asks for the original FastFileSearch.msi to uninstall or
  upgrade such an install, and the setup.exe (NSIS) installer always tries to
  uninstall it first. This script removes only that MSI install of
  FastFileSearch: its Windows Installer registration and its program folder.
  Settings and indexes (%LOCALAPPDATA%\com.emotivation69.fastfilesearch) and a
  setup.exe install (%LOCALAPPDATA%\FastFileSearch) are left alone.

  Every registry key it changes is exported to a backup folder on the desktop
  first. Nothing is changed until you answer Y (or pass -Yes).
#>
param([switch]$Yes, [switch]$Pause, [string]$BackupRoot)

$ErrorActionPreference = 'Stop'
$Name = 'FastFileSearch'

function Test-Admin {
  $p = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
  $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

if (-not (Test-Admin)) {
  Write-Host '管理者の許可を求めます（Windows の確認が出たら「はい」）...'
  $a = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"", '-Pause')
  if ($Yes) { $a += '-Yes' }
  try { Start-Process powershell.exe -Verb RunAs -ArgumentList $a } catch { Write-Host '管理者として実行できませんでした。'; Read-Host 'Enter で閉じます' }
  return
}
$PauseAtEnd = [bool]$Pause

# {AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE} -> Windows Installer's packed form
function Pack([string]$guid) {
  $g = $guid.Trim('{}').Replace('-', '').ToUpper()
  $rev = { param($s) -join ($s.ToCharArray()[($s.Length - 1)..0]) }
  $out = (& $rev $g.Substring(0, 8)) + (& $rev $g.Substring(8, 4)) + (& $rev $g.Substring(12, 4))
  for ($i = 16; $i -lt 32; $i += 2) { $out += $g[$i + 1] + $g[$i] }
  $out
}
function Unpack([string]$p) {
  $rev = { param($s) -join ($s.ToCharArray()[($s.Length - 1)..0]) }
  $g = (& $rev $p.Substring(0, 8)) + (& $rev $p.Substring(8, 4)) + (& $rev $p.Substring(12, 4))
  for ($i = 16; $i -lt 32; $i += 2) { $g += $p[$i + 1] + $p[$i] }
  '{' + $g.Substring(0, 8) + '-' + $g.Substring(8, 4) + '-' + $g.Substring(12, 4) + '-' + $g.Substring(16, 4) + '-' + $g.Substring(20) + '}'
}

$HKLM = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry64')
function SubKeys($path) { $k = $HKLM.OpenSubKey($path); if ($k) { $n = $k.GetSubKeyNames(); $k.Close(); $n } else { @() } }
function Val($path, $name) { $k = $HKLM.OpenSubKey($path); if ($k) { $v = $k.GetValue($name); $k.Close(); $v } }
function KeyExists($path) { $k = $HKLM.OpenSubKey($path); if ($k) { $k.Close(); $true } else { $false } }

# ---- find the MSI installs of FastFileSearch
$codes = @{}
foreach ($u in 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall', 'SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall') {
  foreach ($k in SubKeys $u) {
    if ($k -notmatch '^\{[0-9A-Fa-f-]{36}\}$') { continue }
    if ((Val "$u\$k" 'DisplayName') -ne $Name) { continue }
    $codes[$k.ToUpper()] = $true
  }
}
foreach ($p in SubKeys 'SOFTWARE\Classes\Installer\Products') {
  if ($p.Length -eq 32 -and (Val "SOFTWARE\Classes\Installer\Products\$p" 'ProductName') -eq $Name) { $codes[(Unpack $p).ToUpper()] = $true }
}

if ($codes.Count -eq 0) {
  Write-Host "MSI 版の $Name は見つかりませんでした。何も変更していません。"
  if ($PauseAtEnd) { Read-Host 'Enter で閉じます' }
  exit 0
}

$keys = New-Object System.Collections.Generic.List[string]     # whole keys to delete
$vals = New-Object System.Collections.Generic.List[object]     # (key, value name) to delete
$dirs = New-Object System.Collections.Generic.List[string]
$links = New-Object System.Collections.Generic.List[string]
$info = @()

$comps = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\S-1-5-18\Components'
$compNames = SubKeys $comps
$upgrades = 'SOFTWARE\Classes\Installer\UpgradeCodes'

foreach ($code in $codes.Keys) {
  $packed = Pack $code
  $ver = $null; $loc = $null
  foreach ($u in 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall', 'SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall') {
    if (KeyExists "$u\$code") {
      $keys.Add("$u\$code")
      if (-not $ver) { $ver = Val "$u\$code" 'DisplayVersion' }
      if (-not $loc) { $loc = Val "$u\$code" 'InstallLocation' }
    }
  }
  foreach ($k in "SOFTWARE\Classes\Installer\Products\$packed", "SOFTWARE\Classes\Installer\Features\$packed", "SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\S-1-5-18\Products\$packed") {
    if (KeyExists $k) { $keys.Add($k) }
  }
  $props = "SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\S-1-5-18\Products\$packed\InstallProperties"
  if (-not $ver) { $ver = Val $props 'DisplayVersion' }
  if (-not $loc) { $loc = Val $props 'InstallLocation' }
  foreach ($c in $compNames) {
    $k = $HKLM.OpenSubKey("$comps\$c")
    if ($k) { if ($k.GetValueNames() -contains $packed) { $vals.Add(@("$comps\$c", $packed)) }; $k.Close() }
  }
  foreach ($c in SubKeys $upgrades) {
    $k = $HKLM.OpenSubKey("$upgrades\$c")
    if ($k) { if ($k.GetValueNames() -contains $packed) { $vals.Add(@("$upgrades\$c", $packed)) }; $k.Close() }
  }
  $info += "  製品コード $code  版 $ver"
  if ($loc) { $dirs.Add($loc.TrimEnd('\')) }
}

$pf = Join-Path $env:ProgramFiles $Name
if ((Test-Path $pf) -and -not ($dirs -contains $pf)) { $dirs.Add($pf) }
$dirs = @($dirs | Select-Object -Unique | Where-Object { (Test-Path $_) -and ($_ -like "*\$Name") -and ($_ -notlike "$env:LOCALAPPDATA*") })
foreach ($m in "SOFTWARE\emotivation69\$Name", "SOFTWARE\WOW6432Node\emotivation69\$Name") { if (KeyExists $m) { $keys.Add($m) } }

# Shortcuts that point into the removed folders
$sh = New-Object -ComObject WScript.Shell
$places = @("$env:ProgramData\Microsoft\Windows\Start Menu\Programs", [Environment]::GetFolderPath('CommonDesktopDirectory'), [Environment]::GetFolderPath('Desktop'), "$env:APPDATA\Microsoft\Windows\Start Menu\Programs")
foreach ($pl in $places) {
  if (-not (Test-Path $pl)) { continue }
  Get-ChildItem -LiteralPath $pl -Filter '*.lnk' -Recurse -ErrorAction SilentlyContinue | ForEach-Object {
    $t = $sh.CreateShortcut($_.FullName).TargetPath
    $args0 = $sh.CreateShortcut($_.FullName).Arguments
    $hit = $false
    foreach ($d in $dirs) { if ($t -like "$d\*") { $hit = $true } }
    foreach ($code in $codes.Keys) { if ($args0 -like "*$code*") { $hit = $true } }
    if ($hit) { $links.Add($_.FullName) }
  }
}
$menuDir = "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\$Name"

# ---- show and confirm
Write-Host ''
Write-Host "元の msi がない $Name（MSI 版）を外します。見つかったもの:"
$info | ForEach-Object { Write-Host $_ }
Write-Host ''
Write-Host '削除するレジストリ（先にバックアップします）:'
$keys | ForEach-Object { Write-Host "  HKLM\$_" }
$vals | ForEach-Object { Write-Host "  HKLM\$($_[0])  の値 $($_[1])" }
Write-Host ''
Write-Host '削除するフォルダ（プログラムのみ）:'
if ($dirs.Count) { $dirs | ForEach-Object { Write-Host "  $_" } } else { Write-Host '  なし' }
Write-Host '削除するショートカット:'
if ($links.Count) { $links | ForEach-Object { Write-Host "  $_" } } else { Write-Host '  なし' }
Write-Host ''
Write-Host "残すもの: 設定とインデックス（$env:LOCALAPPDATA\com.emotivation69.fastfilesearch）、setup.exe で入れた版（$env:LOCALAPPDATA\$Name）"
Write-Host ''
if (-not $Yes) {
  $ans = Read-Host '削除してよろしいですか？ (Y/N)'
  if ($ans -notmatch '^[Yy]') { Write-Host '中止しました。何も変更していません。'; if ($PauseAtEnd) { Read-Host 'Enter で閉じます' }; exit 1 }
}

# ---- back up
if (-not $BackupRoot) { $BackupRoot = [Environment]::GetFolderPath('Desktop') }
$bk = Join-Path $BackupRoot ("FastFileSearch旧版バックアップ_" + (Get-Date -Format 'yyyyMMdd_HHmmss'))
New-Item -ItemType Directory -Path $bk -Force | Out-Null
$n = 0
$exportKeys = @($keys) + @($vals | ForEach-Object { $_[0] } | Select-Object -Unique)
foreach ($k in $exportKeys) {
  $n++
  $file = Join-Path $bk ('{0:D3}.reg' -f $n)
  & reg.exe export "HKLM\$k" $file /y /reg:64 | Out-Null
  if ($LASTEXITCODE -ne 0) { throw "バックアップに失敗しました: HKLM\$k（何も削除していません）" }
}
"このフォルダの .reg をダブルクリックすると、削除したレジストリを元に戻せます。" | Out-File -FilePath (Join-Path $bk '戻し方.txt') -Encoding utf8

# ---- remove
Get-Process -Name 'fast-file-search' -ErrorAction SilentlyContinue | Where-Object {
  $p = $_.Path; $p -and ($dirs | Where-Object { $p -like "$_\*" })
} | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 500

foreach ($v in $vals) {
  $k = $HKLM.OpenSubKey($v[0], $true)
  if ($k) {
    $k.DeleteValue($v[1], $false)
    $empty = ($k.ValueCount -eq 0 -and $k.SubKeyCount -eq 0)
    $k.Close()
    if ($empty) { $HKLM.DeleteSubKeyTree($v[0], $false) }
  }
}
foreach ($k in $keys) { $HKLM.DeleteSubKeyTree($k, $false) }
foreach ($l in $links) { Remove-Item -LiteralPath $l -Force -ErrorAction SilentlyContinue }
if ((Test-Path $menuDir) -and -not (Get-ChildItem -LiteralPath $menuDir -Force)) { Remove-Item -LiteralPath $menuDir -Force }
$left = @()
foreach ($d in $dirs) {
  Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction SilentlyContinue
  if (Test-Path $d) { $left += $d }
}

Write-Host ''
Write-Host "完了しました。バックアップ: $bk"
if ($left.Count) { Write-Host "消せなかったフォルダ（使用中のファイルあり。再起動後に手で削除してください）: $($left -join ', ')" }
Write-Host 'このあと FastFileSearch-setup.exe を実行してください。'
if ($PauseAtEnd) { Read-Host 'Enter で閉じます' }
exit 0
