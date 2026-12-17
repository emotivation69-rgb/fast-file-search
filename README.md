# FastFileSearch

Windows 11 (x64) 向けの高速ファイル検索アプリです。Everything のような軽快な操作感と、NAS（SMB 共有）を対象にしても「応答なし」にならない頑丈なエンジンを目指しています。

- エンジン: Rust（`crates/engine`、UI に依存しないライブラリ）
- UI: Tauri 2 + TypeScript（`app`）
- 設計書: https://claude.ai/artifact/7TtJro8um6YTjtUyxkJ1zM

## 入手方法

GitHub の **Actions → Windows build** の最新の実行結果から `FastFileSearch-windows-x64` をダウンロードしてください。インストーラー（`.msi` / `-setup.exe`）と、インストール不要の `fast-file-search.exe` が入っています。

## 現在できること（Phase 1）

- 検索対象（ローカルドライブ・フォルダ・`\\サーバー\共有`）の並列スキャンと、ローカルへのインデックス保存（次回起動時に即検索可能）
- SMB 耐性: 事前の到達確認（TCP 445、既定 2 秒）、フォルダ単位のタイムアウト（既定 15 秒）とウォッチドッグによる切り離し、エラーはスキップしてログ記録
- 更新スケジュール: 毎日 3:00 / 1 時間ごと / 6 時間ごと / 手動のみ（対象ごと）、ネットワーク共有の常時監視はしない
- 除外: 隠し・システムファイル、定番フォルダ（Program Files、ProgramData、Windows、AppData）を初期設定。パスの貼り付けで一括追加
- 検索: スペース区切り AND、`!語` / `-語` で除外、`"フレーズ"`、`*` `?` ワイルドカード、`\` を含む語はフルパスで照合
- 仮想リスト（数百万件対応）、列クリックで並べ替え、列幅変更、ダブルクリック / Enter で開く、Ctrl+Enter でエクスプローラー表示
- ステータスバー: インデックス件数、ヒット件数、選択サイズ合計、更新状況とキャンセル

ログ: `%LOCALAPPDATA%\com.emotivation69.fastfilesearch\logs\scan.log`

## 開発

```
cargo test -p ffs-engine            # エンジンのテスト
cd app && npm ci && npx tauri dev   # UI を開発モードで起動（Windows）
```
