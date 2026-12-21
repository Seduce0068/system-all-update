use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) static HAD_FAILURE: AtomicBool = AtomicBool::new(false);

/// Fixed root wrappers installed by this deployment. When present, the updater
/// calls them instead of `sudo apt` / `sudo snap`, so a sudoers grant can pin a
/// bare program path: sudo-rs rejects argument patterns, and `apt -o …` in a
/// grant would also allow `-o APT::Update::Pre-Invoke::=…` (root-equivalent).
pub(crate) const WRAP_APT_UPDATE: &str = "/usr/local/sbin/dsh-apt-update";
pub(crate) const WRAP_APT_UPGRADE: &str = "/usr/local/sbin/dsh-apt-upgrade";
pub(crate) const WRAP_APT_AUTOREMOVE: &str = "/usr/local/sbin/dsh-apt-autoremove";
pub(crate) const WRAP_SNAP_REFRESH: &str = "/usr/local/sbin/dsh-snap-refresh";

pub(crate) const MAX_AUTO_CLOSE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_LOCK_FILE_BYTES: u64 = 64;
pub(crate) const MAX_PASSWD_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_SHEBANG_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn run_cmd(name: &str, program: &str, args: &[&str], dry_run: bool) -> bool {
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

/// True when a wrapper from [`WRAP_APT_UPDATE`] and friends is installed and executable.
pub(crate) fn has_root_wrapper(path: &str) -> bool {
    is_executable_file(Path::new(path))
}

/// Arguments for a privileged command: the wrapper when installed, otherwise
/// the direct command line.
pub(crate) fn privileged_args(wrapper: &'static str, direct: &[&'static str]) -> Vec<&'static str> {
    if has_root_wrapper(wrapper) {
        vec![wrapper]
    } else {
        direct.to_vec()
    }
}

/// How the snap refresh command is spelled in logs.
pub(crate) fn snap_refresh_label() -> &'static str {
    if has_root_wrapper(WRAP_SNAP_REFRESH) {
        WRAP_SNAP_REFRESH
    } else {
        "snap refresh"
    }
}

/// Runs a command and captures its output for a parallel lane.
pub(crate) fn run_cmd_captured(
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
pub(crate) fn run_cmd_optional(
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

pub(crate) fn run_cmd_fwupd_captured(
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

pub(crate) fn print_logs(logs: &[String]) {
    for line in logs {
        println!("{}", line);
    }
}

pub(crate) fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Reads a UTF-8 text file up to `max_bytes`, failing if the file exceeds the
/// cap or (when `reject_symlink` is true) if the path is a symlink or non-regular file.
pub(crate) fn read_to_string_bounded(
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

pub(crate) fn current_uid() -> Option<u32> {
    let output = Command::new("id").arg("-u").output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

pub(crate) fn is_termux() -> bool {
    cfg!(target_os = "android")
        || env::var("PREFIX")
            .map(|prefix| prefix == "/data/data/com.termux/files/usr")
            .unwrap_or(false)
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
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

pub(crate) fn which_command(cmd: &str) -> bool {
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

pub(crate) struct RunLock {
    _file: fs::File,
    path: PathBuf,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn acquire_run_lock_at(lock_path: PathBuf) -> Option<RunLock> {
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

pub(crate) fn acquire_run_lock() -> Option<RunLock> {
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
