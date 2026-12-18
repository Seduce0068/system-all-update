use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static HAD_FAILURE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    dry_run: bool,
    references_only: bool,
    system_only: bool,
    apps_only: bool,
    install_service: bool,
}

/// Outcome of parsing the command line. `--help` is reported instead of
/// exiting so the parser itself stays a pure function.
#[derive(Debug, PartialEq, Eq)]
enum ParsedArgs {
    Run(Options),
    Help,
}

fn print_help() {
    println!("System All Update Rust Script");
    println!("Usage: system-all-update [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --dry-run          Show commands without executing them");
    println!("  --references-only  Update only the references (~/references)");
    println!("  --system-only      Update only system packages (pkg/apt, npm, etc.)");
    println!(
        "  --apps-only        Update only the applications/tools (VS Code, cargo-update, etc.)"
    );
    println!("  --install-service  Install automatic update service (systemd or Termux job)");
    println!("  --help             Show this help message");
    println!();
    println!("Auto-close:");
    println!("  Snaps listed in ~/.config/system-all-update/auto-close-snaps are");
    println!("  closed and refreshed when an update is blocked by running apps.");
}

fn parse_args() -> Result<Options, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_args_from(&args)? {
        ParsedArgs::Run(options) => Ok(options),
        ParsedArgs::Help => {
            print_help();
            std::process::exit(0);
        }
    }
}

fn parse_args_from(args: &[String]) -> Result<ParsedArgs, String> {
    let mut options = Options::default();

    for arg in args {
        match arg.as_str() {
            "--dry-run" => options.dry_run = true,
            "--references-only" => options.references_only = true,
            "--system-only" => options.system_only = true,
            "--apps-only" => options.apps_only = true,
            "--install-service" => options.install_service = true,
            "--help" | "-h" => return Ok(ParsedArgs::Help),
            other => {
                return Err(format!(
                    "Unknown argument: {}. Use --help for usage.",
                    other
                ));
            }
        }
    }

    Ok(ParsedArgs::Run(options))
}

fn run_cmd(name: &str, program: &str, args: &[&str], dry_run: bool) -> bool {
    println!(
        "[INFO] 🚀 Executing: {} ({} {})",
        name,
        program,
        args.join(" ")
    );
    if dry_run {
        println!("[DRY-RUN] Skipped execution.");
        return true;
    }

    let status = Command::new(program).args(args).status();

    match status {
        Ok(s) if s.success() => {
            println!("[SUCCESS] ✅ {} completed successfully.", name);
            true
        }
        Ok(s) => {
            eprintln!("[ERROR] ❌ {} failed with exit code: {:?}", name, s.code());
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(e) => {
            eprintln!("[ERROR] ❌ Failed to start command '{}': {}", program, e);
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
    }
}

/// Fixed root wrappers installed by this deployment. When present, the updater
/// calls them instead of `sudo apt` / `sudo snap`, so a sudoers grant can pin a
/// bare program path: sudo-rs rejects argument patterns, and `apt -o …` in a
/// grant would also allow `-o APT::Update::Pre-Invoke::=…` (root-equivalent).
const WRAP_APT_UPDATE: &str = "/usr/local/sbin/dsh-apt-update";
const WRAP_APT_UPGRADE: &str = "/usr/local/sbin/dsh-apt-upgrade";
const WRAP_APT_AUTOREMOVE: &str = "/usr/local/sbin/dsh-apt-autoremove";
const WRAP_SNAP_REFRESH: &str = "/usr/local/sbin/dsh-snap-refresh";

/// True when a wrapper from [`WRAP_APT_UPDATE`] and friends is installed and executable.
fn has_root_wrapper(path: &str) -> bool {
    is_executable_file(Path::new(path))
}

/// Arguments for a privileged command: the wrapper when installed, otherwise
/// the direct command line.
fn privileged_args(wrapper: &'static str, direct: &[&'static str]) -> Vec<&'static str> {
    if has_root_wrapper(wrapper) {
        vec![wrapper]
    } else {
        direct.to_vec()
    }
}

/// How the snap refresh command is spelled in logs.
fn snap_refresh_label() -> &'static str {
    if has_root_wrapper(WRAP_SNAP_REFRESH) {
        WRAP_SNAP_REFRESH
    } else {
        "snap refresh"
    }
}

/// Runs a command and captures its output for a parallel lane.
fn run_cmd_captured(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
) -> bool {
    logs.push(format!(
        "[INFO] 🚀 Executing: {} ({} {})",
        name,
        program,
        args.join(" ")
    ));
    if dry_run {
        logs.push("[DRY-RUN] Skipped execution.".to_string());
        return true;
    }

    match Command::new(program).args(args).output() {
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
            if output.status.success() {
                logs.push(format!("[SUCCESS] ✅ {} completed successfully.", name));
                true
            } else {
                logs.push(format!(
                    "[ERROR] ❌ {} failed with exit code: {:?}",
                    name,
                    output.status.code()
                ));
                HAD_FAILURE.store(true, Ordering::Relaxed);
                false
            }
        }
        Err(e) => {
            logs.push(format!(
                "[ERROR] ❌ Failed to start command '{}': {}",
                program, e
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
    }
}

/// Runs a command and captures its output without marking the overall run as
/// failed. Used for best-effort steps such as refreshing package lists, where
/// an unrelated third-party repository can return an error.
fn run_cmd_optional(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
) -> bool {
    logs.push(format!(
        "[INFO] 🚀 Executing: {} ({} {})",
        name,
        program,
        args.join(" ")
    ));
    if dry_run {
        logs.push("[DRY-RUN] Skipped execution.".to_string());
        return true;
    }

    match Command::new(program).args(args).output() {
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
            if output.status.success() {
                logs.push(format!("[SUCCESS] ✅ {} completed successfully.", name));
                true
            } else {
                logs.push(format!(
                    "[WARN] ⚠️  {} failed with exit code: {:?} (continuing)",
                    name,
                    output.status.code()
                ));
                false
            }
        }
        Err(e) => {
            logs.push(format!(
                "[WARN] ⚠️  Failed to start command '{}': {} (continuing)",
                program, e
            ));
            false
        }
    }
}

fn run_cmd_fwupd_captured(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
) -> bool {
    logs.push(format!(
        "[INFO] 🚀 Executing: {} ({} {})",
        name,
        program,
        args.join(" ")
    ));
    if dry_run {
        logs.push("[DRY-RUN] Skipped execution.".to_string());
        return true;
    }

    match Command::new(program).args(args).output() {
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
            let code = output.status.code().unwrap_or(-1);
            if output.status.success() || code == 2 {
                if code == 2 {
                    logs.push(format!(
                        "[INFO] ℹ️  {} completed: no firmware updates available.",
                        name
                    ));
                } else {
                    logs.push(format!("[SUCCESS] ✅ {} completed successfully.", name));
                }
                true
            } else {
                logs.push(format!(
                    "[ERROR] ❌ {} failed with exit code: {}",
                    name, code
                ));
                HAD_FAILURE.store(true, Ordering::Relaxed);
                false
            }
        }
        Err(e) => {
            logs.push(format!(
                "[ERROR] ❌ Failed to start command '{}': {}",
                program, e
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
    }
}

fn print_logs(logs: &[String]) {
    for line in logs {
        println!("{}", line);
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

const MAX_AUTO_CLOSE_BYTES: u64 = 64 * 1024;
const MAX_LOCK_FILE_BYTES: u64 = 64;
const MAX_PASSWD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SHEBANG_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;

/// Reads a UTF-8 text file up to `max_bytes`, failing if the file exceeds the
/// cap or (when `reject_symlink` is true) if the path is a symlink or non-regular file.
fn read_to_string_bounded(
    path: &Path,
    max_bytes: u64,
    reject_symlink: bool,
) -> Result<String, String> {
    if reject_symlink {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("failed to stat {}: {}", path.display(), e))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "refusing to read non-regular or symlink path: {}",
                path.display()
            ));
        }
    }
    let file =
        fs::File::open(path).map_err(|e| format!("failed to open {}: {}", path.display(), e))?;
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!(
            "file {} exceeds maximum allowed size ({} bytes)",
            path.display(),
            max_bytes
        ));
    }
    String::from_utf8(buf).map_err(|e| format!("file {} is not valid UTF-8: {}", path.display(), e))
}

/// Validates a snap package name per snapd naming rules so it cannot be
/// interpreted as a CLI option or systemd unit glob.
fn is_valid_snap_name(name: &str) -> bool {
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

fn resolve_service_user(user_env: Option<&str>, home_dir: &str) -> String {
    if let Some(user) = user_env.map(str::trim).filter(|u| !u.is_empty()) {
        return user.to_string();
    }
    Path::new(home_dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "user".to_string())
}

fn update_references(dry_run: bool) {
    let mut logs = Vec::new();
    update_references_into(dry_run, &mut logs);
    print_logs(&logs);
}

fn update_references_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
    // マシン固有の絶対パスを使わず、実行ユーザーの HOME から解決する。
    let home = match non_empty_env("HOME") {
        Some(home) => home,
        None => {
            logs.push("[WARN] HOME is not set; skipping references update.".to_string());
            return true;
        }
    };
    let ref_path = format!("{}/references", home);
    let ref_path = ref_path.as_str();
    logs.push(format!("\n=== 📚 Updating References ({}) ===", ref_path));

    if !Path::new(ref_path).exists() {
        logs.push(format!(
            "[WARN] References path '{}' does not exist. Skipping.",
            ref_path
        ));
        return true;
    }

    let git_dir = format!("{}/.git", ref_path);
    if !Path::new(&git_dir).exists() {
        logs.push(format!(
            "[WARN] References path '{}' is not a git repository. Skipping git pull.",
            ref_path
        ));
        return true;
    }

    let dirty = Command::new("git")
        .args(["-C", ref_path, "status", "--porcelain"])
        .output()
        .map(|o| !o.status.success() || !o.stdout.is_empty())
        .unwrap_or(true);
    if dirty {
        logs.push("[WARN] References repository has local changes; skipping git pull.".to_string());
        return true;
    }
    run_cmd_captured(
        "References Git Pull",
        "git",
        &["-C", ref_path, "pull", "--ff-only"],
        dry_run,
        logs,
    )
}

fn update_system(dry_run: bool) {
    let mut logs = Vec::new();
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

fn update_rustup_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

fn update_apt_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

fn update_flatpak_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

fn update_firmware_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

fn update_npm_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

/// Refreshes each pending snap individually so that one running application
/// cannot mask the result of the other packages.
///
/// Snapd reports snaps with running apps as errors (e.g.
/// `snap "bitwarden" has running apps`). Such snaps are deferred and reported
/// at the end instead of being treated as hard failures.
fn update_snaps_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

#[derive(Debug, PartialEq, Eq)]
enum SnapRefreshOutcome {
    Refreshed,
    Deferred,
    Failed,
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
fn parse_snap_refresh_list(text: &str) -> Vec<String> {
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
fn needs_authentication(output: &std::process::Output) -> bool {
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
fn classify_snap_failure(stdout: &str, stderr: &str) -> SnapRefreshOutcome {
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
fn parse_auto_close_list(contents: &str) -> Vec<String> {
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && is_valid_snap_name(line))
        .map(str::to_string)
        .collect()
}

fn current_uid() -> Option<u32> {
    let output = Command::new("id").arg("-u").output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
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

fn update_apps(dry_run: bool) {
    let mut logs = Vec::new();
    if is_termux() {
        update_termux_apps(dry_run);
        return;
    }

    logs.push("\n=== 📱 Updating Applications / Tools ===".to_string());
    update_vscode_into(dry_run, &mut logs, true);
    update_cargo_into(dry_run, &mut logs);
    print_logs(&logs);
}

fn update_vscode_into(dry_run: bool, logs: &mut Vec<String>, handle_flatpak: bool) -> bool {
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

fn update_cargo_into(dry_run: bool, logs: &mut Vec<String>) -> bool {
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

fn validate_unit_field(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(format!(
            "invalid systemd unit field '{}' (empty or contains control character)",
            label
        ));
    }
    if label == "User"
        && value
            .chars()
            .any(|c| c.is_whitespace() || c == '%' || c == '"')
    {
        return Err(format!(
            "invalid systemd unit field '{}' (contains disallowed character)",
            label
        ));
    }
    Ok(())
}

/// Escapes a value for use inside a double-quoted systemd directive (`ExecStart`, `Environment`),
/// preventing word-splitting, quote breakout, and `%` specifier expansion.
fn systemd_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn resolve_service_user_from_passwd(
    sudo_user: Option<&str>,
    passwd_content: &str,
    fallback_user: String,
    fallback_home: String,
) -> Result<(String, String), String> {
    match sudo_user {
        Some(su) if !su.is_empty() && su != "root" => {
            let passwd_home = passwd_content.lines().find_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                if fields.len() >= 6 && fields[0] == su && !fields[5].is_empty() {
                    Some(fields[5].to_string())
                } else {
                    None
                }
            });
            match passwd_home {
                Some(h) => Ok((su.to_string(), h)),
                None => Err(format!(
                    "SUDO_USER '{}' not found in /etc/passwd; refusing to fall back to root",
                    su
                )),
            }
        }
        _ => Ok((fallback_user, fallback_home)),
    }
}

fn systemd_service_units(
    current_user: &str,
    home_dir: &str,
    exe_path: &str,
) -> Result<(String, String), String> {
    validate_unit_field("User", current_user)?;
    validate_unit_field("HOME", home_dir)?;
    validate_unit_field("ExecStart", exe_path)?;

    // systemd starts the service with a minimal PATH, so rustup/cargo in the
    // user's home would otherwise be invisible.
    let service_path = format!(
        "{home}/.cargo/bin:{home}/.local/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        home = home_dir
    );
    let quoted_home_env = systemd_quote(&format!("HOME={}", home_dir));
    let quoted_path_env = systemd_quote(&format!("PATH={}", service_path));
    let quoted_exe = systemd_quote(exe_path);

    let boot_service = format!(
        r#"[Unit]
Description=Run system-all-update on system boot
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
TimeoutStartSec=infinity
User={user}
Environment={home_env}
Environment={path_env}
ExecStart={exe}

[Install]
WantedBy=multi-user.target
"#,
        user = current_user,
        home_env = quoted_home_env,
        path_env = quoted_path_env,
        exe = quoted_exe
    );

    let resume_service = format!(
        r#"[Unit]
Description=Run system-all-update on resume from suspend
After=suspend.target hibernate.target hybrid-sleep.target suspend-then-hibernate.target

[Service]
Type=oneshot
TimeoutStartSec=infinity
User={user}
Environment={home_env}
Environment={path_env}
ExecStart={exe}

[Install]
WantedBy=suspend.target hibernate.target hybrid-sleep.target suspend-then-hibernate.target
"#,
        user = current_user,
        home_env = quoted_home_env,
        path_env = quoted_path_env,
        exe = quoted_exe
    );

    Ok((boot_service, resume_service))
}

fn install_systemd_services(dry_run: bool) -> bool {
    println!("\n=== ⚙️ Installing Automatic Update Service ===");

    if is_termux() {
        return install_termux_job(dry_run);
    }

    let exe_path = match env::current_exe() {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(e) => {
            eprintln!("[ERROR] Failed to get current executable path: {}", e);
            return false;
        }
    };

    let home_dir = match non_empty_env("HOME") {
        Some(home) => home,
        None => {
            eprintln!("[ERROR] HOME is not set; cannot install service units.");
            return false;
        }
    };
    // USER が無い、または空の環境では HOME の最終コンポーネントをユーザー名に使う。
    let user_env = env::var("USER").ok();
    let current_user = resolve_service_user(user_env.as_deref(), &home_dir);
    // Under sudo, HOME/USER may describe root while the service must run as
    // the invoking user. Resolve that user from SUDO_USER + /etc/passwd so
    // the unit never runs a user-writable binary as root.
    let sudo_user = env::var("SUDO_USER").ok();
    let passwd_content = if sudo_user
        .as_deref()
        .is_some_and(|su| !su.is_empty() && su != "root")
    {
        match read_to_string_bounded(Path::new("/etc/passwd"), MAX_PASSWD_BYTES, false) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "[ERROR] Failed to read /etc/passwd to resolve SUDO_USER: {}",
                    e
                );
                return false;
            }
        }
    } else {
        String::new()
    };
    let (current_user, home_dir) = match resolve_service_user_from_passwd(
        sudo_user.as_deref(),
        &passwd_content,
        current_user,
        home_dir,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("[ERROR] {}", e);
            return false;
        }
    };
    let (boot_service, resume_service) =
        match systemd_service_units(&current_user, &home_dir, &exe_path) {
            Ok(units) => units,
            Err(e) => {
                eprintln!("[ERROR] {}", e);
                return false;
            }
        };

    // 固定 /tmp パスを避け、mkdtemp で衝突しない一時ディレクトリを作る。
    let template = env::temp_dir().join("system-all-update-service.XXXXXX");
    let temp_dir = match Command::new("mktemp").arg("-d").arg(&template).output() {
        Ok(output) if output.status.success() => {
            PathBuf::from(String::from_utf8_lossy(&output.stdout).trim())
        }
        Ok(output) => {
            eprintln!(
                "[ERROR] mktemp -d failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return false;
        }
        Err(e) => {
            eprintln!("[ERROR] Failed to run mktemp -d: {}", e);
            return false;
        }
    };
    let boot_path = temp_dir.join("system-all-update-boot.service");
    let resume_path = temp_dir.join("system-all-update-resume.service");

    if let Err(e) = fs::write(&boot_path, boot_service) {
        eprintln!("[ERROR] Failed to write temporary boot service file: {}", e);
        let _ = fs::remove_dir_all(&temp_dir);
        return false;
    }
    if let Err(e) = fs::write(&resume_path, resume_service) {
        eprintln!(
            "[ERROR] Failed to write temporary resume service file: {}",
            e
        );
        let _ = fs::remove_dir_all(&temp_dir);
        return false;
    }

    if dry_run {
        println!(
            "[DRY-RUN] Would install service files into /etc/systemd/system/ and enable them."
        );
        let _ = fs::remove_dir_all(&temp_dir);
        return true;
    }

    // install でモードを明示して配置する（mv は既存ファイルの属性を残す）。
    let boot_src = boot_path.to_string_lossy().into_owned();
    let resume_src = resume_path.to_string_lossy().into_owned();
    let installed = run_cmd(
        "Install Boot Service",
        "sudo",
        &[
            "install",
            "-m",
            "0644",
            boot_src.as_str(),
            "/etc/systemd/system/system-all-update-boot.service",
        ],
        false,
    ) && run_cmd(
        "Install Resume Service",
        "sudo",
        &[
            "install",
            "-m",
            "0644",
            resume_src.as_str(),
            "/etc/systemd/system/system-all-update-resume.service",
        ],
        false,
    );
    let _ = fs::remove_dir_all(&temp_dir);
    if !installed {
        return false;
    }

    // Reload daemon and enable services
    let reload_ok = run_cmd(
        "Systemd Daemon Reload",
        "sudo",
        &["systemctl", "daemon-reload"],
        false,
    ) && run_cmd(
        "Enable Boot Service",
        "sudo",
        &["systemctl", "enable", "system-all-update-boot.service"],
        false,
    ) && run_cmd(
        "Enable Resume Service",
        "sudo",
        &["systemctl", "enable", "system-all-update-resume.service"],
        false,
    );
    if reload_ok {
        println!("[SUCCESS] 🎉 systemd services successfully installed and enabled!");
    } else {
        eprintln!("[ERROR] Failed to reload daemon or enable systemd services.");
    }
    reload_ok
}

fn is_termux() -> bool {
    cfg!(target_os = "android")
        || env::var("PREFIX")
            .map(|prefix| prefix == "/data/data/com.termux/files/usr")
            .unwrap_or(false)
}

/// Termux では sudo がなく、apt を pkg 経由で扱う。
fn update_termux_system(dry_run: bool) {
    println!("[INFO] Termux environment detected; using pkg.");

    let prefix =
        non_empty_env("PREFIX").unwrap_or_else(|| "/data/data/com.termux/files/usr".to_string());
    let pkg = format!("{}/bin/pkg", prefix);
    let npm = format!("{}/bin/npm", prefix);

    let updated = run_cmd(
        "Termux pkg update",
        &pkg,
        &["update", "-y", "-o", "DPkg::Lock::Timeout=600"],
        dry_run,
    );
    if updated {
        run_cmd(
            "Termux pkg upgrade",
            &pkg,
            &[
                "upgrade",
                "-y",
                "-o",
                "DPkg::Lock::Timeout=600",
                "-o",
                "Dpkg::Options::=--force-confdef",
                "-o",
                "Dpkg::Options::=--force-confold",
            ],
            dry_run,
        );
    }
    run_cmd(
        "Termux pkg autoclean",
        &pkg,
        &["autoclean", "-o", "DPkg::Lock::Timeout=600"],
        dry_run,
    );

    if Path::new(&npm).exists() {
        run_cmd("NPM Global Update", &npm, &["update", "-g"], dry_run);
        // pre-release（next）を自動導入しないよう、安定タグを明示する。
        run_cmd(
            "DSH Reinstall (stable tag)",
            &npm,
            &["install", "-g", "@deepseek-ai/dsh@latest"],
            dry_run,
        );
        fix_node_cli_shebangs(dry_run);
    } else {
        println!("[INFO] npm not found, skipping global npm updates.");
    }
}

/// Termux には VS Code / snap / flatpak がないため、cargo 管理分のみ扱う。
fn update_termux_apps(dry_run: bool) {
    let Some(home) = non_empty_env("HOME") else {
        println!("[WARN] HOME is not set; skipping cargo-update.");
        return;
    };
    let cargo_update = format!("{}/.cargo/bin/cargo-install-update", home);

    if Path::new(&cargo_update).exists() {
        let updated = run_cmd(
            "Cargo Installed Binaries Update",
            &cargo_update,
            &["install-update", "-a"],
            dry_run,
        );
        if !updated && !dry_run {
            println!("[INFO] 🔁 Retrying cargo install-update once...");
            run_cmd(
                "Cargo Installed Binaries Update (retry)",
                &cargo_update,
                &["install-update", "-a"],
                false,
            );
        }
    } else {
        println!("[INFO] cargo-update not installed. To install: cargo install cargo-update");
    }
}

/// npm 12 が生成する `#!/usr/bin/env node` は Termux の `/usr/bin/env`
/// 不在で起動できない。既知のグローバル CLI の shebang を絶対パスへ直す。
fn fix_node_cli_shebangs(dry_run: bool) {
    let Some(prefix) = non_empty_env("PREFIX") else {
        return;
    };
    let node = format!("{}/bin/node", prefix);
    let names = [
        "eslint",
        "markdownlint",
        "gemini",
        "cline",
        "lsp-mcp-server",
        "mcp-server-memory",
        "zcode",
    ];

    for name in names {
        let link = format!("{}/bin/{}", prefix, name);
        let target = match fs::canonicalize(&link) {
            Ok(target) => target,
            Err(_) => continue,
        };
        match fix_shebang_in_file(&target, &node, dry_run) {
            Ok(true) if dry_run => println!("[DRY-RUN] Would fix shebang: {}", target.display()),
            Ok(true) => println!("[SUCCESS] ✅ Fixed shebang: {}", target.display()),
            Ok(false) => {}
            Err(e) => {
                eprintln!("[ERROR] ❌ Failed to fix {}: {}", target.display(), e);
                HAD_FAILURE.store(true, Ordering::Relaxed);
            }
        }
    }
}

fn fix_shebang_in_file(target: &Path, node: &str, dry_run: bool) -> Result<bool, String> {
    let content = match read_to_string_bounded(target, MAX_SHEBANG_SCRIPT_BYTES, true) {
        Ok(content) => content,
        Err(_) => return Ok(false),
    };
    if !content.starts_with("#!/usr/bin/env node") {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    let new_content = content.replacen("#!/usr/bin/env node", &format!("#!{}", node), 1);
    let file_name = target
        .file_name()
        .ok_or_else(|| "target path has no file name".to_string())?
        .to_string_lossy();
    let tmp = target.with_file_name(format!("{}.shebang-tmp.{}", file_name, std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        std::io::Write::write_all(&mut file, new_content.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(target)?.permissions().mode();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        }
        fs::rename(&tmp, target)
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(true)
}

/// Termux には systemd がないため、Android の JobScheduler を使う。
/// 実行間隔は約 24 時間で、正確な時刻指定はできない。
fn install_termux_job(dry_run: bool) -> bool {
    let home = match non_empty_env("HOME") {
        Some(home) => home,
        None => {
            eprintln!("[ERROR] HOME is not set.");
            return false;
        }
    };
    let config_dir = format!("{}/.config/system-all-update", home);
    let script_path = format!("{}/termux-job.rs", config_dir);
    let log_dir = format!("{}/.local/share/system-all-update", home);
    let prefix =
        non_empty_env("PREFIX").unwrap_or_else(|| "/data/data/com.termux/files/usr".to_string());
    let scheduler = format!("{}/bin/termux-job-scheduler", prefix);
    let script = include_str!("../termux-job.rs");

    if dry_run {
        println!(
            "[DRY-RUN] Would write {} and schedule a Termux job.",
            script_path
        );
        return true;
    }

    if let Err(e) = fs::create_dir_all(&config_dir) {
        eprintln!("[ERROR] Failed to create {}: {}", config_dir, e);
        return false;
    }
    if let Err(e) = fs::write(&script_path, script) {
        eprintln!("[ERROR] Failed to write {}: {}", script_path, e);
        return false;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755));
    }

    let scheduled = run_cmd(
        "Termux Job Scheduler",
        &scheduler,
        &[
            "--script",
            script_path.as_str(),
            "--job-id",
            "1",
            "--period-ms",
            "86400000",
            "--network",
            "any",
            "--battery-not-low",
            "false",
            "--persisted",
            "true",
        ],
        false,
    );

    if scheduled {
        println!("[INFO] Daily job scheduled at approximately 24h intervals.");
        println!("[INFO] Log: {}/job.log", log_dir);
    } else {
        eprintln!("[ERROR] Failed to schedule Termux job.");
    }
    scheduled
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn which_command(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let cmd_path = Path::new(cmd);
    if cmd_path.components().count() > 1 {
        return is_executable_file(cmd_path);
    }
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var)
        .any(|dir| !dir.as_os_str().is_empty() && is_executable_file(&dir.join(cmd)))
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

fn parse_flatpak_app_installed(stdout: &str, app_id: &str) -> bool {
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

struct RunLock {
    _file: fs::File,
    path: PathBuf,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_run_lock_at(lock_path: PathBuf) -> Option<RunLock> {
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let create = |path: &Path| -> Option<fs::File> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(path) {
            Ok(mut f) => {
                let _ =
                    std::io::Write::write_all(&mut f, std::process::id().to_string().as_bytes());
                Some(f)
            }
            Err(_) => None,
        }
    };
    if let Some(f) = create(&lock_path) {
        return Some(RunLock {
            _file: f,
            path: lock_path,
        });
    }
    let pid_text = match read_to_string_bounded(&lock_path, MAX_LOCK_FILE_BYTES, true) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("[ERROR] ❌ Refusing to touch unsafe lock file: {}", e);
            return None;
        }
    };
    let alive = pid_text
        .trim()
        .parse::<u32>()
        .map(|pid| Path::new(&format!("/proc/{pid}")).exists())
        .unwrap_or(false);
    if alive {
        eprintln!(
            "[ERROR] ❌ system-all-update is already running (pid {}).",
            pid_text.trim()
        );
        return None;
    }
    let _ = fs::remove_file(&lock_path);
    match create(&lock_path) {
        Some(f) => Some(RunLock {
            _file: f,
            path: lock_path,
        }),
        None => {
            eprintln!("[ERROR] ❌ Failed to acquire run lock.");
            None
        }
    }
}

fn acquire_run_lock() -> Option<RunLock> {
    if let Some(dir) = non_empty_env("XDG_RUNTIME_DIR").map(PathBuf::from) {
        return acquire_run_lock_at(dir.join("system-all-update.lock"));
    }
    if let Some(home) = non_empty_env("HOME") {
        return acquire_run_lock_at(PathBuf::from(home).join(".cache/system-all-update.lock"));
    }
    let lock_name = match current_uid() {
        Some(uid) => format!("system-all-update-{}.lock", uid),
        None => "system-all-update.lock".to_string(),
    };
    acquire_run_lock_at(env::temp_dir().join(lock_name))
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
        let ok = install_systemd_services(opts.dry_run);
        drop(run_lock);
        if !ok {
            std::process::exit(1);
        }
        return;
    }

    let run_all = !opts.references_only && !opts.system_only && !opts.apps_only;

    if run_all && !is_termux() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn run_options(list: &[&str]) -> Options {
        match parse_args_from(&args(list)) {
            Ok(ParsedArgs::Run(options)) => options,
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn systemd_service_units_disable_start_timeout() {
        let (boot, resume) =
            systemd_service_units("tester", "/home/tester", "/usr/local/bin/system-all-update")
                .unwrap();
        for unit in [&boot, &resume] {
            assert!(unit.contains("Type=oneshot"), "missing oneshot:\n{unit}");
            assert!(
                unit.contains("TimeoutStartSec=infinity"),
                "missing TimeoutStartSec=infinity:\n{unit}"
            );
            assert!(unit.contains("User=tester"), "missing user:\n{unit}");
        }
    }

    #[test]
    fn parse_args_without_flags_uses_defaults() {
        assert_eq!(run_options(&[]), Options::default());
    }

    #[test]
    fn parse_args_sets_each_flag() {
        assert!(run_options(&["--dry-run"]).dry_run);
        assert!(run_options(&["--references-only"]).references_only);
        assert!(run_options(&["--system-only"]).system_only);
        assert!(run_options(&["--apps-only"]).apps_only);
        assert!(run_options(&["--install-service"]).install_service);
    }

    #[test]
    fn parse_args_combines_flags() {
        let options = run_options(&["--dry-run", "--system-only", "--install-service"]);
        assert!(options.dry_run);
        assert!(options.system_only);
        assert!(options.install_service);
        assert!(!options.references_only);
        assert!(!options.apps_only);
    }

    #[test]
    fn parse_args_rejects_unknown_argument() {
        let error = parse_args_from(&args(&["--bogus"])).unwrap_err();
        assert!(error.contains("--bogus"), "error should name the argument");
        assert!(error.contains("--help"), "error should point at --help");
    }

    #[test]
    fn parse_args_stops_at_unknown_argument_before_help() {
        assert!(parse_args_from(&args(&["--bogus", "--help"])).is_err());
    }

    #[test]
    fn parse_args_recognizes_help() {
        assert_eq!(parse_args_from(&args(&["--help"])), Ok(ParsedArgs::Help));
        assert_eq!(parse_args_from(&args(&["-h"])), Ok(ParsedArgs::Help));
        assert_eq!(
            parse_args_from(&args(&["--dry-run", "--help", "--bogus"])),
            Ok(ParsedArgs::Help)
        );
    }

    #[test]
    fn parse_snap_refresh_list_reads_first_column() {
        let output = "Name  Version  Rev  Tracking  Publisher  Notes\n\
                      bitwarden  1.0  10  latest/stable  publisher✓  -\n\
                      firefox  128.0  4000  latest/stable  mozilla✓  -\n";
        assert_eq!(
            parse_snap_refresh_list(output),
            vec!["bitwarden".to_string(), "firefox".to_string()]
        );
    }

    #[test]
    fn parse_snap_refresh_list_skips_empty_and_status_lines() {
        assert!(parse_snap_refresh_list("").is_empty());
        assert!(parse_snap_refresh_list("All snaps up to date.\n").is_empty());
        assert!(parse_snap_refresh_list("No snaps are available.\n").is_empty());
        assert!(parse_snap_refresh_list("  \n\t\n").is_empty());
    }

    #[test]
    fn parse_auto_close_list_ignores_comments_and_blank_lines() {
        let contents = "# comment\n  bitwarden  \n\nfirefox\n  # indented comment\ncode\n";
        assert_eq!(
            parse_auto_close_list(contents),
            vec![
                "bitwarden".to_string(),
                "firefox".to_string(),
                "code".to_string()
            ]
        );
    }

    #[test]
    fn parse_auto_close_list_empty_input_is_empty() {
        assert!(parse_auto_close_list("").is_empty());
        assert!(parse_auto_close_list("\n# only comments\n").is_empty());
    }

    #[test]
    fn classify_snap_failure_detects_running_apps() {
        assert_eq!(
            classify_snap_failure(
                "",
                "error: snap \"bitwarden\" has running apps (bitwarden)\n"
            ),
            SnapRefreshOutcome::Deferred
        );
        assert_eq!(
            classify_snap_failure("snap \"code\" is in use by another process", ""),
            SnapRefreshOutcome::Deferred
        );
        assert_eq!(
            classify_snap_failure("", "error: cannot refresh: network is unreachable"),
            SnapRefreshOutcome::Failed
        );
    }

    #[cfg(unix)]
    fn output_with_stderr(stderr: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn needs_authentication_detects_sudo_prompts() {
        for message in [
            "sudo: a password is required\n",
            "sudo: no tty present and no askpass program specified\n",
            "sudo: a terminal is required to read the password\n",
            "Interactive authentication is required\n",
        ] {
            assert!(
                needs_authentication(&output_with_stderr(message)),
                "should detect: {}",
                message.trim()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn needs_authentication_ignores_unrelated_errors() {
        assert!(!needs_authentication(&output_with_stderr(
            "error: cannot refresh \"code\": snap is not installed\n"
        )));
        assert!(!needs_authentication(&output_with_stderr("")));
    }

    #[test]
    fn resolve_service_user_ignores_empty_or_whitespace_user() {
        assert_eq!(resolve_service_user(Some("alice"), "/home/bob"), "alice");
        assert_eq!(resolve_service_user(Some(""), "/home/bob"), "bob");
        assert_eq!(resolve_service_user(Some("   "), "/home/bob"), "bob");
        assert_eq!(resolve_service_user(None, "/home/bob"), "bob");
        assert_eq!(resolve_service_user(None, "/"), "user");
    }

    #[test]
    fn systemd_service_units_rejects_newline_injection() {
        assert!(
            systemd_service_units(
                "tester\nExecStart=/bin/sh",
                "/home/tester",
                "/usr/local/bin/system-all-update"
            )
            .is_err()
        );
        assert!(
            systemd_service_units(
                "tester",
                "/home/tester\r\nUser=root",
                "/usr/local/bin/system-all-update"
            )
            .is_err()
        );
        assert!(
            systemd_service_units(
                "tester",
                "/home/tester",
                "/usr/local/bin/system-all-update\nUser=root"
            )
            .is_err()
        );
    }

    #[test]
    fn resolve_service_user_fails_closed_when_sudo_user_missing() {
        let passwd =
            "root:x:0:0:root:/root:/bin/bash\nspark:x:1000:1000:Spark:/home/spark:/bin/bash\n";
        let (user, home) = resolve_service_user_from_passwd(
            Some("spark"),
            passwd,
            "root".to_string(),
            "/root".to_string(),
        )
        .unwrap();
        assert_eq!(user, "spark");
        assert_eq!(home, "/home/spark");

        assert!(
            resolve_service_user_from_passwd(
                Some("ghost"),
                passwd,
                "root".to_string(),
                "/root".to_string(),
            )
            .is_err()
        );
    }

    #[test]
    fn which_command_finds_sh_and_rejects_missing() {
        assert!(which_command("sh"));
        assert!(!which_command("definitely_nonexistent_cmd_20261218"));
        assert!(!which_command(""));
    }

    #[test]
    fn run_lock_removes_lock_file_on_drop() {
        let lock_path = env::temp_dir().join(format!(
            "system-all-update-lock-test-{}.lock",
            std::process::id()
        ));
        let _ = fs::remove_file(&lock_path);
        {
            let lock = acquire_run_lock_at(lock_path.clone());
            assert!(lock.is_some());
            assert!(lock_path.exists());
            // Second acquisition while current PID holds lock must fail.
            assert!(acquire_run_lock_at(lock_path.clone()).is_none());
        }
        assert!(!lock_path.exists(), "lock file must be removed on drop");
    }

    #[test]
    fn snap_name_validation_rejects_flags_and_globs() {
        assert!(is_valid_snap_name("bitwarden"));
        assert!(is_valid_snap_name("firefox-esr"));
        assert!(is_valid_snap_name("core22"));
        assert!(!is_valid_snap_name(""));
        assert!(!is_valid_snap_name("--devmode"));
        assert!(!is_valid_snap_name("-leading"));
        assert!(!is_valid_snap_name("trailing-"));
        assert!(!is_valid_snap_name("double--dash"));
        assert!(!is_valid_snap_name("wild*card"));
        assert!(!is_valid_snap_name("Upper"));
        assert!(!is_valid_snap_name("12345"));

        let parsed = parse_snap_refresh_list("Name Version\n--channel=edge 1.0\nbitwarden 2.0\n");
        assert_eq!(parsed, vec!["bitwarden".to_string()]);

        let auto = parse_auto_close_list("# comment\n--flag\n*\nfirefox\n");
        assert_eq!(auto, vec!["firefox".to_string()]);
    }

    #[test]
    fn systemd_service_units_quotes_paths_and_escapes_specifiers() {
        let (boot, _resume) =
            systemd_service_units("tester", "/home/test user/%h", "/opt/my apps/bin/%n").unwrap();
        assert!(boot.contains(r#"Environment="HOME=/home/test user/%%h""#));
        assert!(boot.contains(r#"ExecStart="/opt/my apps/bin/%%n""#));
        assert!(
            systemd_service_units("bad user", "/home/tester", "/usr/bin/app").is_err(),
            "whitespace in User must be rejected"
        );
        assert!(
            systemd_service_units("tester", "/home/tester\0evil", "/usr/bin/app").is_err(),
            "NUL byte in HOME must be rejected"
        );
    }

    #[test]
    fn parse_flatpak_app_installed_requires_exact_line_match() {
        let out = "com.visualstudio.code-insiders\norg.mozilla.firefox\n";
        assert!(!parse_flatpak_app_installed(out, "com.visualstudio.code"));
        assert!(parse_flatpak_app_installed(
            out,
            "com.visualstudio.code-insiders"
        ));
    }

    #[test]
    fn read_to_string_bounded_enforces_size_limit() {
        let path = env::temp_dir().join(format!(
            "system-all-update-bounded-test-{}.txt",
            std::process::id()
        ));
        fs::write(&path, "0123456789").unwrap();
        assert_eq!(
            read_to_string_bounded(&path, 10, true).unwrap(),
            "0123456789"
        );
        assert!(read_to_string_bounded(&path, 9, true).is_err());
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn run_lock_refuses_symlink_lock_file() {
        let base = env::temp_dir().join(format!(
            "system-all-update-symlink-lock-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let target = base.join("victim.txt");
        let link = base.join("app.lock");
        fs::write(&target, "important").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(acquire_run_lock_at(link.clone()).is_none());
        assert_eq!(fs::read_to_string(&target).unwrap(), "important");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fix_shebang_in_file_rewrites_atomically() {
        let base = env::temp_dir().join(format!(
            "system-all-update-shebang-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let script = base.join("cli.js");
        fs::write(&script, "#!/usr/bin/env node\nconsole.log(1);\n").unwrap();

        assert!(fix_shebang_in_file(&script, "/data/usr/bin/node", true).unwrap());
        assert!(
            fs::read_to_string(&script)
                .unwrap()
                .starts_with("#!/usr/bin/env node")
        );

        assert!(fix_shebang_in_file(&script, "/data/usr/bin/node", false).unwrap());
        assert_eq!(
            fs::read_to_string(&script).unwrap(),
            "#!/data/usr/bin/node\nconsole.log(1);\n"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
