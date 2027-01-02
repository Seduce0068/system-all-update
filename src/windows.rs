#![cfg_attr(not(windows), allow(dead_code))]

//! Windows モード（winget / scoop + 共通の rustup / npm / cargo / references 更新）。
//!
//! Linux/Termux の既存処理へ OS 分岐を散らさず、Windows 固有のパッケージ更新・
//! プロセス生存確認・並列レーン構成をこのモジュールへ隔離する。

use std::sync::atomic::Ordering;
use std::thread;

use crate::exec::{
    DEFAULT_CMD_TIMEOUT, HAD_FAILURE, SHORT_CMD_TIMEOUT, print_logs, run_cmd_captured,
    run_output_with_timeout, which_command,
};
use crate::updaters::{
    update_cargo_into, update_npm_into, update_references_into, update_rustup_into,
};

/// `winget upgrade --all` が「適用可能な更新なし」を返す際の終了コード
/// (`APPINSTALLER_CLI_ERROR_UPDATE_NOT_APPLICABLE`, `0x8A15002B`)。
pub(crate) const WINGET_NO_UPDATE_CODE: i32 = -1978335189;

struct WindowsLaneResult {
    name: &'static str,
    logs: Vec<String>,
    failed: bool,
}

pub(crate) fn is_windows_mode() -> bool {
    cfg!(target_os = "windows")
}

pub(crate) fn is_winget_success_code(code: Option<i32>) -> bool {
    matches!(code, Some(0) | Some(WINGET_NO_UPDATE_CODE))
}

/// `tasklist /FI "PID eq <pid>" /FO CSV /NH` の出力から対象 PID の生存を判定する。
pub(crate) fn parse_tasklist_pid_alive(stdout: &str, pid: u32) -> bool {
    let expected = pid.to_string();
    stdout.lines().any(|line| {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            return false;
        }
        let mut fields = trimmed.split("\",\"");
        let _image = fields.next();
        fields
            .next()
            .map(|field| field.trim_matches('"') == expected)
            .unwrap_or(false)
    })
}

pub(crate) fn is_pid_alive_windows(pid: u32) -> bool {
    let filter = format!("PID eq {}", pid);
    run_output_with_timeout(
        "tasklist",
        &["/FI", &filter, "/FO", "CSV", "/NH"],
        SHORT_CMD_TIMEOUT,
    )
    .map(|o| {
        o.status.success() && parse_tasklist_pid_alive(&String::from_utf8_lossy(&o.stdout), pid)
    })
    .unwrap_or(false)
}

pub(crate) fn update_winget_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if !which_command("winget") {
        logs.push("[INFO] winget not found, skipping Windows package upgrades.".to_string());
        return true;
    }

    let args = [
        "upgrade",
        "--all",
        "--accept-source-agreements",
        "--accept-package-agreements",
        "--disable-interactivity",
    ];
    if dry_run {
        logs.push(format!("[DRY-RUN] Would run: winget {}", args.join(" ")));
        return true;
    }

    logs.push("[INFO] Running Windows package upgrades via winget...".to_string());
    match run_output_with_timeout("winget", &args, DEFAULT_CMD_TIMEOUT) {
        Ok(output) => {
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
            if is_winget_success_code(output.status.code()) {
                logs.push("[INFO] ✅ Winget Upgrade succeeded.".to_string());
                true
            } else {
                logs.push(format!(
                    "[ERROR] ❌ Winget Upgrade failed (exit code {:?}).",
                    output.status.code()
                ));
                HAD_FAILURE.store(true, Ordering::Relaxed);
                false
            }
        }
        Err(err) => {
            logs.push(format!("[ERROR] ❌ Winget Upgrade error: {:?}", err));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
    }
}

pub(crate) fn update_scoop_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    if which_command("scoop") {
        run_cmd_captured("Scoop Update", "scoop", &["update", "*"], dry_run, logs)
    } else {
        logs.push("[INFO] scoop not found, skipping scoop updates.".to_string());
        true
    }
}

pub(crate) fn update_windows_system(dry_run: bool) {
    let mut logs = Vec::new();
    logs.push("\n=== 🪟 Updating Windows System Components ===".to_string());
    update_winget_into(dry_run, &mut logs);
    update_rustup_into(dry_run, &mut logs);
    update_npm_into(dry_run, &mut logs);
    print_logs(&logs);
}

pub(crate) fn update_windows_apps(dry_run: bool) {
    let mut logs = Vec::new();
    logs.push("\n=== 📱 Updating Windows Applications / Tools ===".to_string());
    update_scoop_into(dry_run, &mut logs);
    update_cargo_into(dry_run, &mut logs);
    logs.push(
        "[INFO] VS Code on Windows is updated via winget or its built-in updater.".to_string(),
    );
    print_logs(&logs);
}

pub(crate) fn run_all_windows_parallel(dry_run: bool) {
    let (pkg_lane, user_lane, refs_lane) = thread::scope(|scope| {
        let pkg_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 🪟 Windows Packages Lane ===".to_string());
            let winget_ok = update_winget_into(dry_run, &mut logs);
            let scoop_ok = update_scoop_into(dry_run, &mut logs);
            WindowsLaneResult {
                name: "Windows packages",
                logs,
                failed: !(winget_ok && scoop_ok),
            }
        });

        let user_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 👤 User Space Lane ===".to_string());
            let rustup_ok = update_rustup_into(dry_run, &mut logs);
            let npm_ok = update_npm_into(dry_run, &mut logs);
            let cargo_ok = update_cargo_into(dry_run, &mut logs);
            WindowsLaneResult {
                name: "User space",
                logs,
                failed: !(rustup_ok && npm_ok && cargo_ok),
            }
        });

        let refs_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 📚 References Lane ===".to_string());
            let refs_ok = update_references_into(dry_run, &mut logs);
            WindowsLaneResult {
                name: "References",
                logs,
                failed: !refs_ok,
            }
        });

        let join_lane =
            |name: &'static str, handle: thread::ScopedJoinHandle<'_, WindowsLaneResult>| {
                handle.join().unwrap_or_else(|_| {
                    eprintln!("[ERROR] ❌ Lane '{}' panicked unexpectedly.", name);
                    HAD_FAILURE.store(true, Ordering::Relaxed);
                    WindowsLaneResult {
                        name,
                        logs: vec![format!("[ERROR] ❌ Lane '{}' panicked unexpectedly.", name)],
                        failed: true,
                    }
                })
            };

        (
            join_lane("Windows packages", pkg_lane),
            join_lane("User space", user_lane),
            join_lane("References", refs_lane),
        )
    });

    for lane in [pkg_lane, user_lane, refs_lane] {
        let marker = if lane.failed { "⚠️" } else { "✅" };
        println!("\n=== {} Lane: {} ===", marker, lane.name);
        print_logs(&lane.logs);
        if lane.failed {
            eprintln!("[ERROR] ❌ Lane '{}' reported failures.", lane.name);
        }
    }
}

pub(crate) fn install_windows_service(dry_run: bool) -> bool {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "system-all-update.exe".to_string());
    if dry_run {
        println!("[DRY-RUN] Windows uses Task Scheduler instead of systemd.");
    } else {
        println!(
            "[INFO] Automatic systemd service installation is Linux-only. On Windows, register a Task Scheduler job:"
        );
    }
    println!(
        "  schtasks /Create /SC ONLOGON /TN \"SystemAllUpdate\" /TR \"\\\"{}\\\"\" /F",
        exe
    );
    true
}
