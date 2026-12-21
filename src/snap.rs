use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::exec::{
    HAD_FAILURE, MAX_AUTO_CLOSE_BYTES, WRAP_SNAP_REFRESH, current_uid, non_empty_env,
    privileged_args, read_to_string_bounded, snap_refresh_label, which_command,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapRefreshOutcome {
    Refreshed,
    Deferred,
    Failed,
}

/// Validates a snap package name per snapd naming rules so it cannot be
/// interpreted as a CLI option or systemd unit glob.
pub(crate) fn is_valid_snap_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 40 {
        return false;
    }
    if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
        return false;
    }
    let mut has_letter = false;
    for b in name.bytes() {
        if b.is_ascii_lowercase() {
            has_letter = true;
        } else if !b.is_ascii_digit() && b != b'-' {
            return false;
        }
    }
    has_letter
}

/// Refreshes each pending snap individually so that one running application
/// cannot mask the result of the other packages.
///
/// Snapd reports snaps with running apps as errors (e.g.
/// `snap "bitwarden" has running apps`). Such snaps are deferred and reported
/// at the end instead of being treated as hard failures.
pub(crate) fn update_snaps_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    logs.push("\n=== 📦 Updating Snap Packages ===".to_string());

    if !which_command("snap") {
        logs.push("[INFO] snap not found, skipping snap updates.".to_string());
        return true;
    }

    let pending = match pending_snap_refreshes() {
        Some(names) => names,
        None => {
            logs.push(
                "[ERROR] Could not query pending snap refreshes; failing closed instead of a global refresh."
                    .to_string(),
            );
            HAD_FAILURE.store(true, Ordering::Relaxed);
            return false;
        }
    };

    if pending.is_empty() {
        logs.push("[INFO] ℹ️  No snap updates available.".to_string());
        return true;
    }

    logs.push(format!(
        "[INFO] Pending snap refreshes: {}",
        pending.join(", ")
    ));

    if dry_run {
        for name in &pending {
            logs.push(format!(
                "[DRY-RUN] Would execute: sudo {} {}",
                snap_refresh_label(),
                name
            ));
        }
        return true;
    }

    let mut refreshed: Vec<String> = Vec::new();
    let mut deferred: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let auto_close = auto_close_snaps();

    for name in &pending {
        logs.push(format!(
            "[INFO] 🚀 Executing: Snap Refresh ({}) (sudo {} {})",
            name,
            snap_refresh_label(),
            name
        ));
        let mut outcome = refresh_single_snap_into(name, logs);

        if matches!(outcome, SnapRefreshOutcome::Deferred)
            && auto_close.iter().any(|allowed| allowed == name)
        {
            match close_snap_apps(name) {
                Ok(stopped) if !stopped.is_empty() => {
                    logs.push(format!(
                        "[INFO] 🔄 Closed {} ({}) and retrying refresh.",
                        name,
                        stopped.join(", ")
                    ));
                    thread::sleep(Duration::from_secs(1));
                    outcome = refresh_single_snap_into(name, logs);

                    // snapd may already be applying its own auto-refresh in
                    // the background, in which case the explicit retry can
                    // fail with a "change in progress" style error.
                    if matches!(outcome, SnapRefreshOutcome::Failed)
                        && wait_until_snap_refreshed(name, Duration::from_secs(60))
                    {
                        logs.push(format!("[INFO] ℹ️  {} was refreshed by snapd.", name));
                        outcome = SnapRefreshOutcome::Refreshed;
                    }
                }
                Ok(_) => {
                    logs.push(format!(
                        "[WARN] ⚠️  No active user scope found for {}; leaving it deferred.",
                        name
                    ));
                }
                Err(e) => {
                    logs.push(format!("[WARN] ⚠️  Could not close {}: {}", name, e));
                }
            }
        }

        match outcome {
            SnapRefreshOutcome::Refreshed => {
                logs.push(format!("[SUCCESS] ✅ {} refreshed successfully.", name));
                refreshed.push(name.clone());
            }
            SnapRefreshOutcome::Deferred => {
                logs.push(format!(
                    "[WARN] ⚠️  {} was not refreshed because the app is running. Deferred.",
                    name
                ));
                deferred.push(name.clone());
            }
            SnapRefreshOutcome::Failed => {
                logs.push(format!("[ERROR] ❌ {} could not be refreshed.", name));
                failed.push(name.clone());
            }
        }
    }

    if !deferred.is_empty() {
        logs.push("[INFO] ℹ️  Close the following apps, then refresh manually:".to_string());
        for name in &deferred {
            logs.push(format!("  - {}", name));
        }
        logs.push(format!("[HINT] sudo snap refresh {}", deferred.join(" ")));
    }
    if !failed.is_empty() {
        logs.push(format!("[INFO] ℹ️  Failed snaps: {}", failed.join(", ")));
    }
    logs.push(format!(
        "[INFO] Snap refresh summary: {} refreshed, {} deferred, {} failed.",
        refreshed.len(),
        deferred.len(),
        failed.len()
    ));

    if !failed.is_empty() {
        HAD_FAILURE.store(true, Ordering::Relaxed);
    }
    failed.is_empty()
}

/// Returns the names of snaps with a pending refresh, or `None` when the
/// query itself failed (offline, snapd unavailable, etc.).
fn pending_snap_refreshes() -> Option<Vec<String>> {
    let output = Command::new("snap")
        .args(["refresh", "--list"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Some(parse_snap_refresh_list(&text))
}

/// Parses `snap refresh --list` output into snap names. Header and
/// "nothing to do" lines are ignored; the first column is the snap name.
pub(crate) fn parse_snap_refresh_list(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("Name")
            || line.starts_with("All snaps up to date")
            || line.starts_with("No snaps")
        {
            continue;
        }
        if let Some(name) = line.split_whitespace().next()
            && is_valid_snap_name(name)
        {
            names.push(name.to_string());
        }
    }
    names
}

/// Runs `sudo -n snap refresh <name>` and captures snapd's output.
fn capture_sudo_snap_refresh(name: &str) -> std::io::Result<std::process::Output> {
    if !is_valid_snap_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid snap name: {}", name),
        ));
    }
    Command::new("sudo")
        .env("LC_ALL", "C")
        .args(["-n"])
        .args(privileged_args(WRAP_SNAP_REFRESH, &["snap", "refresh"]))
        .arg(name)
        .output()
}

/// True when sudo refused to run because credentials were not cached.
/// Only then is an interactive `sudo -v` retry worthwhile.
pub(crate) fn needs_authentication(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    stderr.contains("a password is required")
        || stderr.contains("no tty present")
        || stderr.contains("a terminal is required")
        || stderr.contains("interactive authentication is required")
}

fn refresh_single_snap_into(name: &str, logs: &mut Vec<String>) -> SnapRefreshOutcome {
    let mut output = match capture_sudo_snap_refresh(name) {
        Ok(output) => output,
        Err(e) => {
            logs.push(format!(
                "[ERROR] ❌ Failed to execute 'sudo snap refresh {}': {}",
                name, e
            ));
            return SnapRefreshOutcome::Failed;
        }
    };

    // Sudo may be configured with NOPASSWD for `snap` only (common on
    // systems that run this script from systemd). Try the cached/non-
    // interactive path first, and ask for a password only when sudo
    // explicitly reports that authentication is needed.
    if !output.status.success() && needs_authentication(&output) {
        logs.push("[INFO] 🔐 sudo authentication required for snap refresh.".to_string());
        let authenticated = Command::new("sudo")
            .arg("-v")
            .env("LC_ALL", "C")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !authenticated {
            logs.push(format!(
                "[ERROR] ❌ sudo authentication failed; cannot refresh {}.",
                name
            ));
            return SnapRefreshOutcome::Failed;
        }
        output = match capture_sudo_snap_refresh(name) {
            Ok(output) => output,
            Err(e) => {
                logs.push(format!(
                    "[ERROR] ❌ Failed to execute 'sudo snap refresh {}': {}",
                    name, e
                ));
                return SnapRefreshOutcome::Failed;
            }
        };
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !stdout.is_empty() {
        logs.push(stdout.trim_end().to_string());
    }
    if !stderr.is_empty() {
        logs.push(stderr.trim_end().to_string());
    }

    if output.status.success() {
        return SnapRefreshOutcome::Refreshed;
    }

    classify_snap_failure(&stdout, &stderr)
}

/// Distinguishes a snap blocked by a running application (retryable after the
/// app is closed) from a real failure.
pub(crate) fn classify_snap_failure(stdout: &str, stderr: &str) -> SnapRefreshOutcome {
    let combined = format!("{}{}", stdout, stderr).to_lowercase();
    if combined.contains("has running apps") || combined.contains("is in use") {
        SnapRefreshOutcome::Deferred
    } else {
        SnapRefreshOutcome::Failed
    }
}

/// Snaps the user allowed the updater to close when a refresh is blocked.
/// The allowlist lives outside the repository so a fresh checkout never
/// terminates applications without an explicit opt-in.
fn auto_close_snaps() -> Vec<String> {
    let Some(home) = non_empty_env("HOME") else {
        return Vec::new();
    };
    let path = Path::new(&home).join(".config/system-all-update/auto-close-snaps");
    match read_to_string_bounded(&path, MAX_AUTO_CLOSE_BYTES, false) {
        Ok(contents) => parse_auto_close_list(&contents),
        Err(_) => Vec::new(),
    }
}

/// Parses the auto-close allowlist: one valid snap name per line, blank lines
/// and `#` comments ignored.
pub(crate) fn parse_auto_close_list(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && is_valid_snap_name(line))
        .map(str::to_string)
        .collect()
}

fn apply_user_manager_env(command: &mut Command, uid: u32) {
    let runtime_dir = format!("/run/user/{}", uid);
    command.env("XDG_RUNTIME_DIR", &runtime_dir).env(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}/bus", runtime_dir),
    );
}

/// Stops the systemd user scopes belonging to `name` so snapd can refresh it.
/// Returns the stopped unit names; an empty list means no scope was running.
fn close_snap_apps(name: &str) -> Result<Vec<String>, String> {
    if !is_valid_snap_name(name) {
        return Err(format!("invalid snap name: {}", name));
    }
    let uid = current_uid().ok_or_else(|| "could not determine the current uid".to_string())?;
    let bus = format!("/run/user/{}/bus", uid);
    if !Path::new(&bus).exists() {
        return Err(format!("user session bus {} is not available", bus));
    }

    let pattern = format!("snap.{}.*.scope", name);
    let mut list = Command::new("systemctl");
    list.args([
        "--user",
        "list-units",
        "--type=scope",
        "--all",
        "--no-legend",
        "--plain",
        "--no-pager",
        "--",
        &pattern,
    ]);
    apply_user_manager_env(&mut list, uid);
    let output = list
        .output()
        .map_err(|e| format!("failed to run systemctl: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl list-units failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let mut units = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let unit = fields.next().unwrap_or("");
        let load = fields.next().unwrap_or("");
        let active = fields.next().unwrap_or("");
        if unit.ends_with(".scope") && load == "loaded" && active == "active" {
            units.push(unit.to_string());
        }
    }

    for unit in &units {
        println!("[INFO] 🛑 Stopping {} to release {}.", unit, name);
        let mut stop = Command::new("systemctl");
        stop.args(["--user", "stop", "--", unit]);
        apply_user_manager_env(&mut stop, uid);
        let status = stop
            .status()
            .map_err(|e| format!("failed to stop {}: {}", unit, e))?;
        if !status.success() {
            return Err(format!("systemctl stop {} failed", unit));
        }
    }

    Ok(units)
}

fn snap_is_pending(name: &str) -> bool {
    match pending_snap_refreshes() {
        Some(pending) => pending.iter().any(|pending_name| pending_name == name),
        None => true,
    }
}

fn wait_until_snap_refreshed(name: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !snap_is_pending(name) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_secs(2));
    }
}
