# FastFileSearch

Windows 11 (x64) 向けの高速ファイル検索アプリです。Everything のような軽快な操作感と、NAS（SMB 共有）を対象にしても「応答なし」にならない頑丈なエンジンを目指しています。

- エンジン: Rust（`crates/engine`、UI に依存しないライブラリ）
- UI: Tauri 2 + TypeScript（`app`）
- 設計書: https://claude.ai/artifact/7TtJro8um6YTjtUyxkJ1zM

## 入手方法

GitHub の **Actions → Windows build** の最新の実行結果から `FastFileSearch-windows-x64` をダウンロードしてください。インストーラー（`.msi` / `-setup.exe`）と、インストール不要の `fast-file-search.exe` が入っています。

## 現在できること

- 検索対象（ローカルドライブ・フォルダ・`\\サーバー\共有`）の並列スキャンと、ローカルへのインデックス保存（次回起動時に即検索可能）
- SMB 耐性: 事前の到達確認（TCP 445、既定 2 秒）、フォルダ単位のタイムアウト（既定 15 秒）とウォッチドッグによる切り離し、エラーはスキップしてログ記録
- 更新スケジュール: 毎日 3:00 / 1 時間ごと / 6 時間ごと / 手動のみ（対象ごと）。ネットワーク共有の常時監視はしない
- 除外: 隠し・システムファイル、定番フォルダ（Program Files、ProgramData、Windows、AppData）を初期設定。パスの貼り付けで一括追加
- タスクトレイ常駐、新規検索ウインドウのホットキー（既定 Ctrl+Shift+F、設定で変更）、複数ウインドウ
- 右クリック: 開く・フォルダを開く・名前をコピー・フルパスをコピー＋Windows 標準のメニュー（送る・圧縮・プロパティなど）
- 種別ドロップダウン（すべて・フォルダ・ファイル・ドキュメント・画像・動画・音声・圧縮・実行ファイル）と検索オプション（大文字小文字・単語単位・正規表現・パス）

### 検索の書き方（Everything 互換）

| 書き方 | 意味 |
| --- | --- |
| `a b` | AND（スペース区切り） |
| `a \| b` | OR（AND より優先。`report *.doc\|*.pdf` は report AND (doc OR pdf)） |
| `!a` / `-a` | NOT |
| `<a \| b> c` | グループ |
| `"a b"` | スペースを含むフレーズ |
| `*` `?` | ワイルドカード（名前全体に一致） |
| `folder:` / `file:` / `folder:名前` | 種別。値を付けるとその名前の種別だけ |
| `ext:pdf;docx` | 拡張子 |
| `size:0` `size:100kb` `size:>10mb` `size:>=100kb` `size:<1gb` `size:1mb..100mb` | サイズ（1kb = 1024 バイト。単位 b/kb/mb/gb/tb）。`size:empty/tiny/small/medium/large/huge/gigantic` も可 |
| `dm:` `date:`（更新）/ `dc:`（作成） | `2026-12`、`2026-12-16`、`>=2026-12-01`、`<2026-12-17`、`2026-12-01..2026-12-17`、`>=2026-12-08T00:00`、`today` `yesterday` `thisweek` `lastweek` `thismonth` `lastmonth` `thisyear` `lastyear` `last7days` `last30days` `last12hours` など |
| `path:語` / `\` を含む語 | フルパスで照合 |
| `parent:C:\Docs` | そのフォルダ直下 |
| `empty:` | 空のフォルダ |
| `case:` `nocase:` `regex:` `ww:` | 大文字小文字区別・解除、正規表現、単語単位 |
| `doc:` `pic:` `video:` `audio:` `zip:` `exe:` | 種別マクロ（`doc: 見積` のように併用可） |

書きかけの条件（`size:>` など）は無視して検索を続け、検索欄の枠をオレンジにします。

ログ: `%LOCALAPPDATA%\com.emotivation69.fastfilesearch\logs\scan.log`

## 開発

```
cargo test -p ffs-engine            # エンジンのテスト
cd app && npm ci && npx tauri dev   # UI を開発モードで起動（Windows）
```

## 中身検索タブ

「中身検索」タブでは、設定の「中身検索フォルダ」にあるファイルの中身を検索します（インデックス対象とは別に設定）。

- 対象ファイル: Everything と同じ書き方（`*.txt`、`ext:csv;log`、`見積*`）。`.xlsx .docx` のように拡張子を並べるだけでも可。空欄ならすべて。
- 探す文字列: スペース区切りは AND、`"語句"` でひとまとまり、`-語` で除外。`Aa` で大文字小文字を区別、`.*` で正規表現。
- 対応形式: テキスト（UTF-8 / UTF-16 / Shift_JIS / EUC-JP を自動判定）、Word / Excel / PowerPoint（docx / xlsx / pptx と旧形式 doc / xls / ppt、xlsb）、PDF。
- 結果は見つかった順にすぐ表示され、下の欄に一致した行（行番号つき）を表示します。Esc / 停止で中断。
- 応答しない共有のファイルは「ネットワーク応答待ち上限」で打ち切ってスキャンログに記録します。

## 表示

設定の「表示 → テーマ」で、Windows の設定に合わせる / ライト / ダーク を選べます。

## バックアップと復元

設定の「バックアップと復元」で、設定一式と作成済みインデックスを 1 つの `.ffsbak` ファイルに保存・復元できます。拠点やネットワーク機器ごとに分けて保存しておけば、復元で丸ごと切り替えられます。

## リアルタイム更新

対象ごとの「リアルタイム」をオンにすると、Windows のフォルダ変更通知（ReadDirectoryChangesW）を受けて、変わったフォルダだけを読み直してインデックスに反映します（数秒以内）。ローカルドライブにも SMB 共有にも使え、管理者権限は不要です。通知があふれたときだけ全体をスキャンし直します。定期更新は取りこぼし対策として残ります。
