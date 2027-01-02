mod cli;
mod exec;
mod service;
mod snap;
mod termux;
mod updaters;
mod windows;

#[cfg(test)]
mod tests;

use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;

use crate::cli::parse_args;
use crate::exec::{HAD_FAILURE, acquire_run_lock, is_termux, print_logs};
use crate::service::install_systemd_services;
use crate::snap::update_snaps_into;
use crate::updaters::{
    update_apps, update_apt_into, update_cargo_into, update_firmware_into, update_flatpak_into,
    update_npm_into, update_references, update_references_into, update_rustup_into, update_system,
    update_vscode_into,
};

struct LaneResult {
    name: &'static str,
    logs: Vec<String>,
    failed: bool,
}

/// Caches sudo credentials once so parallel lanes do not race on a prompt.
fn ensure_sudo(dry_run: bool) {
    if dry_run || is_termux() {
        return;
    }

    let cached = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if cached {
        return;
    }

    println!("[INFO] 🔐 sudo authentication is required once before parallel updates.");
    let _ = Command::new("sudo").arg("-v").status();
}

fn run_all_parallel(dry_run: bool) {
    ensure_sudo(dry_run);

    let (system_lane, user_lane, misc_lane) = thread::scope(|scope| {
        let system_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 🖥️ System Packages Lane ===".to_string());
            let apt_ok = update_apt_into(dry_run, &mut logs);
            let vscode_ok = update_vscode_into(dry_run, &mut logs, false);
            let snap_ok = update_snaps_into(dry_run, &mut logs);
            LaneResult {
                name: "System packages",
                logs,
                failed: !(apt_ok && vscode_ok && snap_ok),
            }
        });

        let user_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 👤 User Space Lane ===".to_string());
            let rustup_ok = update_rustup_into(dry_run, &mut logs);
            let npm_ok = update_npm_into(dry_run, &mut logs);
            let cargo_ok = update_cargo_into(dry_run, &mut logs);
            LaneResult {
                name: "User space",
                logs,
                failed: !(rustup_ok && npm_ok && cargo_ok),
            }
        });

        let misc_lane = scope.spawn(|| {
            let mut logs = Vec::new();
            logs.push("\n=== 📚 References & Flatpak Lane ===".to_string());
            let refs_ok = update_references_into(dry_run, &mut logs);
            let flatpak_ok = update_flatpak_into(dry_run, &mut logs);
            LaneResult {
                name: "References & flatpak",
                logs,
                failed: !(refs_ok && flatpak_ok),
            }
        });

        let join_lane = |name: &'static str, handle: thread::ScopedJoinHandle<'_, LaneResult>| {
            handle.join().unwrap_or_else(|_| {
                eprintln!("[ERROR] ❌ Lane '{}' panicked unexpectedly.", name);
                HAD_FAILURE.store(true, Ordering::Relaxed);
                LaneResult {
                    name,
                    logs: vec![format!("[ERROR] ❌ Lane '{}' panicked unexpectedly.", name)],
                    failed: true,
                }
            })
        };

        (
            join_lane("System packages", system_lane),
            join_lane("User space", user_lane),
            join_lane("References & flatpak", misc_lane),
        )
    });

    for lane in [system_lane, user_lane, misc_lane] {
        let marker = if lane.failed { "⚠️" } else { "✅" };
        println!("\n=== {} Lane: {} ===", marker, lane.name);
        print_logs(&lane.logs);
        if lane.failed {
            eprintln!("[ERROR] ❌ Lane '{}' reported failures.", lane.name);
        }
    }

    // Firmware updates run alone: they may require a reboot and must not
    // overlap with other package managers.
    let mut firmware_logs = Vec::new();
    firmware_logs.push("\n=== ⚙️ Firmware Updates (single lane) ===".to_string());
    update_firmware_into(dry_run, &mut firmware_logs);
    print_logs(&firmware_logs);
}

fn main() {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[ERROR] {}", e);
            std::process::exit(1);
        }
    };

    let Some(run_lock) = acquire_run_lock() else {
        std::process::exit(1);
    };

    println!("========================================");
    println!("   System, References & Apps Updater    ");
    println!("========================================");

    if opts.install_service {
        let ok = if windows::is_windows_mode() {
            windows::install_windows_service(opts.dry_run)
        } else {
            install_systemd_services(opts.dry_run)
        };
        drop(run_lock);
        if !ok {
            std::process::exit(1);
        }
        return;
    }

    let run_all = !opts.references_only && !opts.system_only && !opts.apps_only;

    if run_all && windows::is_windows_mode() {
        windows::run_all_windows_parallel(opts.dry_run);
    } else if run_all && !is_termux() {
        run_all_parallel(opts.dry_run);
    } else {
        if run_all || opts.references_only {
            update_references(opts.dry_run);
        }

        if run_all || opts.system_only {
            update_system(opts.dry_run);
        }

        if run_all || opts.apps_only {
            update_apps(opts.dry_run);
        }
    }

    println!("\n========================================");
    println!("       🎉 All Update Tasks Done!        ");
    println!("========================================");

    let had_failure = HAD_FAILURE.load(Ordering::Relaxed);
    drop(run_lock);
    if had_failure {
        eprintln!("[WARN] ⚠️  Some update tasks failed. See the log above.");
        std::process::exit(1);
    }
}
