use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) static HAD_FAILURE: AtomicBool = AtomicBool::new(false);

pub(crate) const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(1800);
pub(crate) const SHORT_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const CMD_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub(crate) enum CmdError {
    Spawn(std::io::Error),
    Wait(std::io::Error),
    TimedOut(Duration),
}

fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<ExitStatus, CmdError> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(CmdError::TimedOut(timeout));
                }
                let remaining = timeout.saturating_sub(elapsed);
                thread::sleep(CMD_POLL_INTERVAL.min(remaining));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CmdError::Wait(e));
            }
        }
    }
}

pub(crate) fn run_status_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<ExitStatus, CmdError> {
    let resolved = resolve_program_for_spawn(program);
    let mut child = Command::new(&resolved)
        .args(args)
        .spawn()
        .map_err(CmdError::Spawn)?;
    wait_with_timeout(&mut child, timeout)
}

pub(crate) fn run_output_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<Output, CmdError> {
    let resolved = resolve_program_for_spawn(program);
    let mut child = Command::new(&resolved)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(CmdError::Spawn)?;

    let stdout_handle = child.stdout.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let status = wait_with_timeout(&mut child, timeout)?;
    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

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
    run_cmd_with_timeout(name, program, args, dry_run, DEFAULT_CMD_TIMEOUT)
}

pub(crate) fn run_cmd_with_timeout(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    timeout: Duration,
) -> bool {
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

    match run_status_with_timeout(program, args, timeout) {
        Ok(s) if s.success() => {
            println!("[SUCCESS] ✅ {} completed successfully.", name);
            true
        }
        Ok(s) => {
            eprintln!("[ERROR] ❌ {} failed with exit code: {:?}", name, s.code());
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::TimedOut(limit)) => {
            eprintln!("[ERROR] ❌ {} timed out after {}s.", name, limit.as_secs());
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Spawn(e)) => {
            eprintln!("[ERROR] ❌ Failed to start command '{}': {}", program, e);
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Wait(e)) => {
            eprintln!("[ERROR] ❌ Failed while waiting for '{}': {}", program, e);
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
    run_cmd_captured_with_timeout(name, program, args, dry_run, logs, DEFAULT_CMD_TIMEOUT)
}

pub(crate) fn run_cmd_captured_with_timeout(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
    timeout: Duration,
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

    match run_output_with_timeout(program, args, timeout) {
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
        Err(CmdError::TimedOut(limit)) => {
            logs.push(format!(
                "[ERROR] ❌ {} timed out after {}s.",
                name,
                limit.as_secs()
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Spawn(e)) => {
            logs.push(format!(
                "[ERROR] ❌ Failed to start command '{}': {}",
                program, e
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Wait(e)) => {
            logs.push(format!(
                "[ERROR] ❌ Failed while waiting for '{}': {}",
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
    run_cmd_optional_with_timeout(name, program, args, dry_run, logs, DEFAULT_CMD_TIMEOUT)
}

pub(crate) fn run_cmd_optional_with_timeout(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
    timeout: Duration,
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

    match run_output_with_timeout(program, args, timeout) {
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
        Err(CmdError::TimedOut(limit)) => {
            logs.push(format!(
                "[WARN] ⚠️  {} timed out after {}s (continuing)",
                name,
                limit.as_secs()
            ));
            false
        }
        Err(CmdError::Spawn(e)) => {
            logs.push(format!(
                "[WARN] ⚠️  Failed to start command '{}': {} (continuing)",
                program, e
            ));
            false
        }
        Err(CmdError::Wait(e)) => {
            logs.push(format!(
                "[WARN] ⚠️  Failed while waiting for '{}': {} (continuing)",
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
    run_cmd_fwupd_captured_with_timeout(name, program, args, dry_run, logs, DEFAULT_CMD_TIMEOUT)
}

pub(crate) fn run_cmd_fwupd_captured_with_timeout(
    name: &str,
    program: &str,
    args: &[&str],
    dry_run: bool,
    logs: &mut Vec<String>,
    timeout: Duration,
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

    match run_output_with_timeout(program, args, timeout) {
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
        Err(CmdError::TimedOut(limit)) => {
            logs.push(format!(
                "[ERROR] ❌ {} timed out after {}s.",
                name,
                limit.as_secs()
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Spawn(e)) => {
            logs.push(format!(
                "[ERROR] ❌ Failed to start command '{}': {}",
                program, e
            ));
            HAD_FAILURE.store(true, Ordering::Relaxed);
            false
        }
        Err(CmdError::Wait(e)) => {
            logs.push(format!(
                "[ERROR] ❌ Failed while waiting for '{}': {}",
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

pub(crate) fn user_home_dir() -> Option<String> {
    #[cfg(unix)]
    {
        non_empty_env("HOME")
    }
    #[cfg(not(unix))]
    {
        non_empty_env("HOME").or_else(|| non_empty_env("USERPROFILE"))
    }
}

pub(crate) fn current_uid() -> Option<u32> {
    #[cfg(windows)]
    {
        None
    }
    #[cfg(not(windows))]
    {
        let output = run_output_with_timeout("id", &["-u"], SHORT_CMD_TIMEOUT).ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }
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

pub(crate) fn resolve_command_path(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() {
        return None;
    }
    let cmd_path = Path::new(cmd);
    if cmd_path.components().count() > 1 {
        return is_executable_file(cmd_path).then(|| cmd_path.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(cmd);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        #[cfg(windows)]
        {
            let pathext =
                env::var_os("PATHEXT").unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
            for ext in pathext
                .to_string_lossy()
                .split(';')
                .filter(|e| !e.is_empty())
            {
                let candidate = dir.join(format!("{}{}", cmd, ext));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn resolve_program_for_spawn(program: &str) -> OsString {
    #[cfg(windows)]
    {
        if let Some(resolved) = resolve_command_path(program) {
            return resolved.into_os_string();
        }
    }
    OsString::from(program)
}

pub(crate) fn which_command(cmd: &str) -> bool {
    resolve_command_path(cmd).is_some()
}

pub(crate) struct RunLock {
    path: PathBuf,
    pid: u32,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // A stale-lock recovery can replace the lock with another process's
        // file while we run, so only remove it while it still names us.
        let owned = read_to_string_bounded(&self.path, MAX_LOCK_FILE_BYTES, true)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            == Some(self.pid);
        if owned {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Builds a sibling path that no other process or thread can pick: the name
/// carries the pid, a process-wide counter and the purpose tag.
fn unique_lock_sibling(lock_path: &Path, tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = lock_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "system-all-update.lock".to_string());
    lock_path.with_file_name(format!(".{}.{}.{}.{}", name, tag, std::process::id(), seq))
}

enum LockPublish {
    Acquired,
    AlreadyLocked,
    Failed,
}

/// Writes the pid into a private temp file and hard-links it into place.
/// `hard_link` is atomic and fails with `AlreadyExists`, so the lock file is
/// never observable empty or half-written.
fn try_publish_lock(lock_path: &Path, pid_text: &str) -> LockPublish {
    for _ in 0..8 {
        let temp_path = unique_lock_sibling(lock_path, "tmp");
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = match opts.open(&temp_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return LockPublish::Failed,
        };
        let written = std::io::Write::write_all(&mut file, pid_text.as_bytes()).is_ok();
        drop(file);
        if !written {
            let _ = fs::remove_file(&temp_path);
            return LockPublish::Failed;
        }
        let linked = fs::hard_link(&temp_path, lock_path);
        let _ = fs::remove_file(&temp_path);
        return match linked {
            Ok(()) => LockPublish::Acquired,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => LockPublish::AlreadyLocked,
            Err(_) => LockPublish::Failed,
        };
    }
    LockPublish::Failed
}

enum LockRecovery {
    Retry,
    Locked,
    Failed,
}

/// Moves a stale lock aside before deleting it, so a lock that a racing
/// process refreshed in the meantime is never deleted by mistake.
fn recover_stale_lock(lock_path: &Path, stale_pid_text: &str) -> LockRecovery {
    let quarantine = unique_lock_sibling(lock_path, "stale");
    match fs::rename(lock_path, &quarantine) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LockRecovery::Retry,
        Err(e) => {
            eprintln!("[ERROR] ❌ Failed to recover stale run lock: {}", e);
            return LockRecovery::Failed;
        }
    }
    let moved_pid_text = read_to_string_bounded(&quarantine, MAX_LOCK_FILE_BYTES, true).ok();
    if moved_pid_text.as_deref().map(str::trim) == Some(stale_pid_text.trim()) {
        let _ = fs::remove_file(&quarantine);
        return LockRecovery::Retry;
    }
    // The lock was refreshed between our read and the rename: restore it.
    if fs::hard_link(&quarantine, lock_path).is_ok() {
        let _ = fs::remove_file(&quarantine);
        return LockRecovery::Locked;
    }
    let _ = fs::remove_file(&quarantine);
    eprintln!("[ERROR] ❌ Run lock changed while recovering a stale lock.");
    LockRecovery::Failed
}

pub(crate) fn acquire_run_lock_at(lock_path: PathBuf) -> Option<RunLock> {
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let pid = std::process::id();
    let pid_text = format!("{}\n", pid);
    for _ in 0..3 {
        match try_publish_lock(&lock_path, &pid_text) {
            LockPublish::Acquired => {
                return Some(RunLock {
                    path: lock_path,
                    pid,
                });
            }
            LockPublish::Failed => {
                eprintln!("[ERROR] ❌ Failed to acquire run lock.");
                return None;
            }
            LockPublish::AlreadyLocked => {}
        }
        let existing = match read_to_string_bounded(&lock_path, MAX_LOCK_FILE_BYTES, true) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("[ERROR] ❌ Refusing to touch unsafe lock file: {}", e);
                return None;
            }
        };
        let alive = existing
            .trim()
            .parse::<u32>()
            .map(|owner| {
                #[cfg(unix)]
                {
                    Path::new(&format!("/proc/{owner}")).exists()
                }
                #[cfg(windows)]
                {
                    crate::windows::is_pid_alive_windows(owner)
                }
                #[cfg(not(any(unix, windows)))]
                {
                    let _ = owner;
                    false
                }
            })
            .unwrap_or(false);
        if alive {
            eprintln!(
                "[ERROR] ❌ system-all-update is already running (pid {}).",
                existing.trim()
            );
            return None;
        }
        match recover_stale_lock(&lock_path, &existing) {
            LockRecovery::Retry => {}
            LockRecovery::Locked => {
                eprintln!("[ERROR] ❌ system-all-update is already running.");
                return None;
            }
            LockRecovery::Failed => return None,
        }
    }
    eprintln!("[ERROR] ❌ Failed to acquire run lock.");
    None
}

/// Resolves the single canonical run-lock path for this user.
///
/// `XDG_RUNTIME_DIR` is accepted but deliberately ignored: keying the lock on
/// it split systemd units (no runtime dir) from terminal runs
/// (`/run/user/<uid>`), so both could update concurrently. sudo/root runs are a
/// different user context (`HOME=/root`) and therefore not excluded from the
/// invoking user's lock; that is accepted because the updater is per-user and a
/// shared root-owned lock would add privilege policy without a proven need.
pub(crate) fn run_lock_path(
    home: Option<&Path>,
    runtime_dir: Option<&Path>,
    temp_dir: &Path,
    uid: Option<u32>,
) -> PathBuf {
    let _ = runtime_dir;
    if let Some(home) = home {
        return home.join(".cache/system-all-update.lock");
    }
    let lock_name = match uid {
        Some(uid) => format!("system-all-update-{}.lock", uid),
        None => "system-all-update.lock".to_string(),
    };
    temp_dir.join(lock_name)
}

pub(crate) fn acquire_run_lock() -> Option<RunLock> {
    let home = user_home_dir().map(PathBuf::from);
    let runtime_dir = non_empty_env("XDG_RUNTIME_DIR").map(PathBuf::from);
    let lock_path = run_lock_path(
        home.as_deref(),
        runtime_dir.as_deref(),
        &env::temp_dir(),
        current_uid(),
    );
    acquire_run_lock_at(lock_path)
}
