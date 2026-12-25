---
type: Playbook
title: "AGENTS.md for system-all-update"
description: "system-all-update 固有の制約とグローバル規約との差分。"
tags:
  - agents
  - system-all-update
  - rust
generated:
  by: gemini
  at: "2026-12-18T00:30:00+09:00"
---

## プロジェクト概要

Kubuntu と Termux 向けのシステム一括更新ツール（`system-all-update`）。references、システムコンポーネント、アプリケーションを更新する。Cargo パッケージ自体は外部クレートに依存せず Rust 1.85 以降（edition 2024）を要求する（Termux 用 `termux-job.rs` のみ `rust-script` として `chrono`/`fs2` を使用）。

## 主要エントリポイント

- `src/main.rs`: エントリポイント、実行ロック取得、並列更新レーン制御、終了コード集約
- `src/cli.rs`: CLI 引数パース（`Options` / `ParsedArgs`）とヘルプ表示
- `src/exec.rs`: タイムアウト付きコマンド実行ヘルパー、特権ラッパー判定、サイズ上限付きファイル読込、実行ロック管理
- `src/service.rs`: systemd ユニット生成（`TimeoutStartSec=3600`）・`--install-service` 実装・`SUDO_USER` 解決
- `src/snap.rs`: Snap 個別更新、実行中アプリの自動終了・延期分類、スナップ名バリデーション
- `src/termux.rs`: Termux 環境向け更新（`pkg` / `npm` / `cargo-update`）、Node CLI shebang 修正、Termux ジョブ登録
- `src/updaters.rs`: references（`git pull`）・apt・VS Code・rustup・npm・cargo・flatpak・fwupd の各更新処理
- `src/tests.rs`: 全モジュール対象の単体テストスイート
- `termux-job.rs`: Termux `termux-job-scheduler` から呼び出されるジョブ実行スクリプト
- `Cargo.toml`: クレート定義（MSRV / edition 2024 / 依存ゼロ方針の正本）

## グローバル設定との関係

- 共通規約はグローバル `~/.agents/AGENTS.md` を継承する。
- 本ファイルは本プロジェクト固有の差分だけを記述する。グローバルと重複する規約は追加せず、差分がある場合にのみ上書きする。
- 本ファイルとグローバルが矛盾する場合は、本ファイルの記述を優先する。

## プロジェクト固有の制約

- システムを変更する処理を検証する場合は `--dry-run` を使い、実更新を無断で実行しない。
- `--install-service` は systemd ユニットまたは `termux-job-scheduler` に書き込むため、実行前に影響を確認する。
- 秘密情報やホスト固有の設定をリポジトリに含めない。
- プライベート版（`system_all_update`）とセキュリティ修正・信頼性修正のドリフトを残さない。

## 検証・インストール

CI（`Seduce0068/workflows` の `rust-gates.yml` / `secret-gates.yml`）と揃えるため、`--locked` を付けて検証・配置する。

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --all-targets --locked
cargo install --path . --root "$HOME/.local" --locked --force
```

## 運用ログ・診断

- **Kubuntu (systemd)**:
  - 状態確認: `systemctl status system-all-update-boot.service system-all-update-resume.service`
  - ログ確認: `journalctl -u system-all-update-boot.service -u system-all-update-resume.service -n 100 --no-pager`
- **Termux**:
  - 登録ジョブ確認: `termux-job-scheduler --pending`
  - ジョブログ確認: `tail -n 100 ~/.local/share/system-all-update/job.log`
