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

- `src/main.rs`: CLI 本体、並列更新レーン、`--install-service` 実装、単体テスト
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
