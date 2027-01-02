use std::path::Path;
use std::process::Command;

use crate::exec::{
    WRAP_APT_AUTOREMOVE, WRAP_APT_UPDATE, WRAP_APT_UPGRADE, WRAP_SNAP_REFRESH, is_termux,
    print_logs, privileged_args, run_cmd_captured, run_cmd_fwupd_captured, run_cmd_optional,
    user_home_dir, which_command,
};
use crate::snap::update_snaps_into;
use crate::termux::{update_termux_apps, update_termux_system};

pub(crate) fn update_references(dry_run: bool) {
    let mut logs = Vec::new();
    update_references_into(dry_run, &mut logs);
    print_logs(&logs);
}

/// Updates `$HOME/references` with a fast-forward pull.
///
/// Returns `false` only when the pull itself fails. An intentional skip
/// (tracked local changes, or an unreadable repository status) is not an
/// update failure: it returns `true` and explains the reason in `logs`.
pub(crate) fn update_references_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    // マシン固有の絶対パスを使わず、実行ユーザーのホームディレクトリから解決する。
    let home = match user_home_dir() {
        Some(home) => home,
        None => {
            logs.push(
                "[WARN] HOME/USERPROFILE is not set; skipping references update.".to_string(),
            );
            return true;
        }
    };
    let ref_buf = Path::new(&home).join("references");
    let ref_path_owned = ref_buf.to_string_lossy().into_owned();
    let ref_path = ref_path_owned.as_str();
    logs.push(format!("\n=== 📚 Updating References ({}) ===", ref_path));

    if !ref_buf.exists() {
        logs.push(format!(
            "[WARN] References path '{}' does not exist. Skipping.",
            ref_path
        ));
        return true;
    }

    if !ref_buf.join(".git").exists() {
        logs.push(format!(
            "[WARN] References path '{}' is not a git repository. Skipping git pull.",
            ref_path
        ));
        return true;
    }

    let status = Command::new("git")
        .args(["-C", ref_path, "status", "--porcelain"])
        .output();
    match status {
        Ok(output) if output.status.success() => {
            let porcelain = String::from_utf8_lossy(&output.stdout);
            if has_tracked_changes(&porcelain) {
                logs.push(
                    "[WARN] References repository has changes to tracked files; skipping git pull."
                        .to_string(),
                );
                return true;
            }
        }
        Ok(output) => {
            logs.push(format!(
                "[WARN] git status failed in references repository (exit code {:?}); skipping git pull.",
                output.status.code()
            ));
            return true;
        }
        Err(err) => {
            logs.push(format!(
                "[WARN] Could not run git status in references repository: {}; skipping git pull.",
                err
            ));
            return true;
        }
    }
    run_cmd_captured(
        "References Git Pull",
        "git",
        &["-C", ref_path, "pull", "--ff-only"],
        dry_run,
        logs,
    )
}

/// Returns whether `git status --porcelain` output contains changes that
/// block a fast-forward pull.
///
/// Untracked entries (`??`) are ignored on purpose: downloaded files alone
/// would otherwise disable reference updates forever.
pub(crate) fn has_tracked_changes(porcelain: &str) -> bool {
    porcelain.lines().any(|line| !line.starts_with("??"))
}

pub(crate) fn update_system(dry_run: bool) {
    let mut logs = Vec::new();
    if crate::windows::is_windows_mode() {
        crate::windows::update_windows_system(dry_run);
        return;
    }
    if is_termux() {
        update_termux_system(dry_run);
        return;
    }

    logs.push("\n=== 🖥️ Updating System Components ===".to_string());
    update_rustup_into(dry_run, &mut logs);
    update_apt_into(dry_run, &mut logs);
    update_snaps_into(dry_run, &mut logs);
    update_flatpak_into(dry_run, &mut logs);
    update_firmware_into(dry_run, &mut logs);
    update_npm_into(dry_run, &mut logs);
    print_logs(&logs);
}

pub(crate) fn update_rustup_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if which_command("rustup") {
        // Nightly is intentionally excluded: only the stable toolchain is
        // updated automatically. Update nightly manually with
        // `rustup update nightly` when needed.
        run_cmd_captured(
            "Rustup Update (stable only)",
            "rustup",
            &["update", "stable"],
            dry_run,
            logs,
        )
    } else {
        logs.push("[INFO] rustup not found, skipping.".to_string());
        true
    }
}

pub(crate) fn update_apt_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if !which_command("apt") {
        logs.push(
            "[INFO] apt package manager not found, skipping system package upgrade.".to_string(),
        );
        return true;
    }

    logs.push("[INFO] Running apt update & upgrade...".to_string());
    let update_args = privileged_args(
        WRAP_APT_UPDATE,
        &["apt", "-o", "DPkg::Lock::Timeout=600", "update"],
    );
    let apt_success = run_cmd_captured("Apt Update", "sudo", &update_args, dry_run, logs);
    if !apt_success {
        return false;
    }

    let upgrade_args = privileged_args(
        WRAP_APT_UPGRADE,
        &["apt", "-o", "DPkg::Lock::Timeout=600", "upgrade", "-y"],
    );
    let upgrade_ok = run_cmd_captured("Apt Upgrade", "sudo", &upgrade_args, dry_run, logs);
    let autoremove_args = privileged_args(
        WRAP_APT_AUTOREMOVE,
        &["apt", "-o", "DPkg::Lock::Timeout=600", "autoremove", "-y"],
    );
    let autoremove_ok =
        upgrade_ok && run_cmd_captured("Apt Autoremove", "sudo", &autoremove_args, dry_run, logs);
    upgrade_ok && autoremove_ok
}

pub(crate) fn update_flatpak_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if which_command("flatpak") {
        run_cmd_captured(
            "Flatpak Update",
            "flatpak",
            &["update", "-y"],
            dry_run,
            logs,
        )
    } else {
        logs.push("[INFO] flatpak not found, skipping flatpak update.".to_string());
        true
    }
}

pub(crate) fn update_firmware_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if !which_command("fwupdmgr") {
        logs.push("[INFO] fwupdmgr not found, skipping firmware updates.".to_string());
        return true;
    }

    logs.push("[INFO] Running firmware updates via fwupdmgr...".to_string());
    // Use --force to avoid interactive prompt when remotes not enabled
    let _ = run_cmd_optional(
        "Fwupd Refresh",
        "fwupdmgr",
        &["refresh", "--force"],
        dry_run,
        logs,
    );
    // fwupdmgr update returns exit code 2 when no updates available (not an error)
    run_cmd_fwupd_captured("Fwupd Update", "fwupdmgr", &["update", "-y"], dry_run, logs)
}

pub(crate) fn update_npm_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if which_command("npm") {
        let ok = run_cmd_captured("NPM Global Update", "npm", &["update", "-g"], dry_run, logs);
        // npm の既定タグ（latest）は安定リリース。pre-release を自動導入しないよう
        // npm update -g の後に安定タグを明示して再インストールする。
        let dsh_ok = if ok {
            run_cmd_captured(
                "DSH Reinstall (stable tag)",
                "npm",
                &["install", "-g", "@deepseek-ai/dsh@latest"],
                dry_run,
                logs,
            )
        } else {
            false
        };
        ok && dsh_ok
    } else {
        logs.push("[INFO] npm not found, skipping global npm updates.".to_string());
        true
    }
}

pub(crate) fn update_apps(dry_run: bool) {
    let mut logs = Vec::new();
    if crate::windows::is_windows_mode() {
        crate::windows::update_windows_apps(dry_run);
        return;
    }
    if is_termux() {
        update_termux_apps(dry_run);
        return;
    }

    logs.push("\n=== 📱 Updating Applications / Tools ===".to_string());
    update_vscode_into(dry_run, &mut logs, true);
    update_cargo_into(dry_run, &mut logs);
    print_logs(&logs);
}

pub(crate) fn update_vscode_into(
    dry_run: bool,
    logs: &mut Vec<String>,
    handle_flatpak: bool,
) -> bool {
    if !which_command("code") {
        logs.push("[INFO] VS Code CLI ('code') not found in PATH.".to_string());
        return true;
    }

    logs.push("[INFO] VS Code (code CLI) is available.".to_string());
    if let Ok(output) = Command::new("code").arg("--version").output() {
        if !output.stdout.is_empty() {
            logs.push(
                String::from_utf8_lossy(&output.stdout)
                    .trim_end()
                    .to_string(),
            );
        }
        if !output.stderr.is_empty() {
            logs.push(
                String::from_utf8_lossy(&output.stderr)
                    .trim_end()
                    .to_string(),
            );
        }
    }

    if is_installed_via_apt("code") {
        logs.push("[INFO] VS Code detected as apt package. Updating via apt...".to_string());
        let update_args = privileged_args(
            WRAP_APT_UPDATE,
            &["apt", "-o", "DPkg::Lock::Timeout=600", "update"],
        );
        let update_ok = run_cmd_optional(
            "Apt Update (for VS Code)",
            "sudo",
            &update_args,
            dry_run,
            logs,
        );
        if !update_ok {
            logs.push(
                "[WARN] apt update failed (an unrelated repository may be unavailable); continuing with the existing package lists."
                    .to_string(),
            );
        }
        let mut upgrade_args = privileged_args(
            WRAP_APT_UPGRADE,
            &["apt", "-o", "DPkg::Lock::Timeout=600", "upgrade", "-y"],
        );
        upgrade_args.push("code");
        return run_cmd_captured("VS Code Upgrade", "sudo", &upgrade_args, dry_run, logs);
    }

    if which_command("snap") && is_installed_via_snap("code") {
        logs.push("[INFO] VS Code detected as snap package. Updating via snap...".to_string());
        let mut snap_args = privileged_args(WRAP_SNAP_REFRESH, &["snap", "refresh"]);
        snap_args.push("code");
        return run_cmd_captured("VS Code Snap Refresh", "sudo", &snap_args, dry_run, logs);
    }

    if which_command("flatpak") && is_installed_via_flatpak("com.visualstudio.code") {
        if !handle_flatpak {
            logs.push(
                "[INFO] VS Code is flatpak-managed; the flatpak lane will update it.".to_string(),
            );
            return true;
        }
        logs.push("[INFO] VS Code detected as flatpak. Updating via flatpak...".to_string());
        return run_cmd_captured(
            "VS Code Flatpak Update",
            "flatpak",
            &["update", "-y", "com.visualstudio.code"],
            dry_run,
            logs,
        );
    }

    logs.push(
        "[INFO] VS Code installation method not detected (standalone/.deb manual). Skipping auto-update."
            .to_string(),
    );
    logs.push("[HINT] Update manually from https://code.visualstudio.com/".to_string());
    true
}

pub(crate) fn update_cargo_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if !which_command("cargo") {
        return true;
    }

    let output = Command::new("cargo")
        .args(["install-update", "--version"])
        .output();

    let Ok(o) = output else {
        return true;
    };
    if !o.status.success() {
        logs.push(
            "[INFO] cargo-update (cargo install-update) not installed. To install: cargo install cargo-update"
                .to_string(),
        );
        return true;
    }

    let updated = run_cmd_optional(
        "Cargo Installed Binaries Update",
        "cargo",
        &["install-update", "-a"],
        dry_run,
        logs,
    );
    // A crates.io connection reset is often transient; retry exactly once
    // without poisoning HAD_FAILURE when the retry recovers cleanly.
    if !updated && !dry_run {
        logs.push(
            "[INFO] 🔁 Retrying cargo install-update once (possible transient network error)..."
                .to_string(),
        );
        return run_cmd_captured(
            "Cargo Installed Binaries Update (retry)",
            "cargo",
            &["install-update", "-a"],
            false,
            logs,
        );
    }
    updated
}

fn is_installed_via_apt(package: &str) -> bool {
    Command::new("dpkg-query")
        .args(["-W", "-f=${Status}", package])
        .output()
        .map(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout).trim() == "install ok installed"
        })
        .unwrap_or(false)
}

fn is_installed_via_snap(package: &str) -> bool {
    Command::new("snap")
        .args(["list", package])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub(crate) fn parse_flatpak_app_installed(stdout: &str, app_id: &str) -> bool {
    stdout.lines().any(|line| line.trim() == app_id)
}

fn is_installed_via_flatpak(app_id: &str) -> bool {
    Command::new("flatpak")
        .args(["list", "--app", "--columns=application"])
        .output()
        .map(|o| {
            o.status.success()
                && parse_flatpak_app_installed(&String::from_utf8_lossy(&o.stdout), app_id)
        })
        .unwrap_or(false)
}
