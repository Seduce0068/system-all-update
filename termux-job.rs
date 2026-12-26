#!/data/data/com.termux/files/usr/bin/rust-script
//! ```cargo
//! [dependencies]
//! chrono = "0.4"
//! fs2 = "0.4"
//! libc = "0.2"
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Local;
use fs2::FileExt;

/// Maximum log file size (2 MiB) before rotating to `job.log.prev`.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const TRUNCATED_PREFIX: &str = "[truncated]\n";

/// `install_termux_job` replaces this literal with the path of the running
/// binary before writing the script, so the job always launches what the user
/// installed.
const SYSTEM_ALL_UPDATE_EXE: &str = "__SYSTEM_ALL_UPDATE_EXE__";

fn main() {
    let home_env = std::env::var("HOME").ok();
    let home = match resolve_home_dir(home_env.as_deref()) {
        Ok(path) => path,
        Err(reason) => {
            eprintln!("invalid HOME environment variable: {reason}");
            std::process::exit(1);
        }
    };

    let base = home.join(".local/share/system-all-update");
    let log_path = base.join("job.log");
    let lock_path = base.join("job.lock");

    if let Err(error) = create_private_dir(&base) {
        eprintln!("failed to create {}: {}", base.display(), error);
        std::process::exit(1);
    }

    let lock = match open_private_regular_file(&lock_path, false) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("failed to open {}: {}", lock_path.display(), error);
            std::process::exit(1);
        }
    };

    if lock.try_lock_exclusive().is_err() {
        append_log(
            &log_path,
            &format!(
                "=== {} skipped: another run is active ===\n",
                Local::now().to_rfc3339()
            ),
        );
        return;
    }

    let exe = Path::new(SYSTEM_ALL_UPDATE_EXE);
    let output = match Command::new(exe).output() {
        Ok(output) => output,
        Err(error) => {
            append_log(
                &log_path,
                &format!(
                    "=== {} failed to start {}: {} ===\n",
                    Local::now().to_rfc3339(),
                    exe.display(),
                    error
                ),
            );
            std::process::exit(1);
        }
    };

    let mut entry = String::new();
    entry.push_str(&format!("=== {} ===\n", Local::now().to_rfc3339()));
    entry.push_str(&String::from_utf8_lossy(&output.stdout));
    entry.push_str(&String::from_utf8_lossy(&output.stderr));
    entry.push_str(&format!("exit={}\n", output.status.code().unwrap_or(-1)));
    append_log(&log_path, &entry);

    // 次回以降は 24 時間周期で再登録する。
    match Command::new(exe).arg("--install-service").status() {
        Ok(s) if s.success() => {}
        Ok(s) => append_log(
            &log_path,
            &format!(
                "=== {} warn: --install-service exited with {:?} ===\n",
                Local::now().to_rfc3339(),
                s.code()
            ),
        ),
        Err(error) => append_log(
            &log_path,
            &format!(
                "=== {} warn: failed to re-register service: {} ===\n",
                Local::now().to_rfc3339(),
                error
            ),
        ),
    }

    if !output.status.success() {
        std::process::exit(output.status.code().unwrap_or(1));
    }
}

/// Validates that `HOME` is present, non-empty, and absolute (never falling back to `.`).
fn resolve_home_dir(raw: Option<&str>) -> Result<PathBuf, &'static str> {
    let trimmed = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or("missing or empty")?;
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err("must be an absolute path");
    }
    Ok(path)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Fails closed if `path` exists as a symlink, FIFO, socket, device, or directory.
fn ensure_regular_or_absent(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to open symlink or non-regular file",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Opens a regular file with owner-only permissions (0600 on Unix), refusing symlinks/FIFOs.
fn open_private_regular_file(path: &Path, append: bool) -> io::Result<File> {
    ensure_regular_or_absent(path)?;
    let mut opts = OpenOptions::new();
    opts.create(true);
    if append {
        opts.append(true);
    } else {
        opts.write(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened target is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn truncate_tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= TRUNCATED_PREFIX.len() {
        return TRUNCATED_PREFIX[..max_bytes].to_string();
    }
    let tail_budget = max_bytes - TRUNCATED_PREFIX.len();
    let mut start = text.len() - tail_budget;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("{TRUNCATED_PREFIX}{}", &text[start..])
}

fn append_log(path: &Path, text: &str) {
    if let Err(error) = append_log_with_limit(path, text, MAX_LOG_BYTES) {
        eprintln!("failed to append log {}: {}", path.display(), error);
    }
}

fn append_log_with_limit(path: &Path, text: &str, max_bytes: u64) -> io::Result<()> {
    ensure_regular_or_absent(path)?;

    let mut payload = if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    };
    let max_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if payload.len() > max_usize {
        payload = truncate_tail_utf8(&payload, max_usize);
    }

    let should_rotate = match fs::symlink_metadata(path) {
        Ok(meta) => meta.len().saturating_add(payload.len() as u64) > max_bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if should_rotate {
        let mut prev_name = path.as_os_str().to_os_string();
        prev_name.push(".prev");
        let prev_path = PathBuf::from(prev_name);
        ensure_regular_or_absent(&prev_path)?;
        match fs::remove_file(&prev_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        fs::rename(path, &prev_path)?;
    }

    let mut file = open_private_regular_file(path, true)?;
    file.write_all(payload.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "termux-job-test-{label}-{}-{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn resolve_home_dir_rejects_missing_empty_and_relative_paths() {
        assert!(resolve_home_dir(None).is_err());
        assert!(resolve_home_dir(Some("")).is_err());
        assert!(resolve_home_dir(Some("   ")).is_err());
        assert!(resolve_home_dir(Some(".")).is_err());
        assert!(resolve_home_dir(Some("relative/home")).is_err());
        assert_eq!(
            resolve_home_dir(Some("/data/data/com.termux/files/home")).expect("absolute home"),
            PathBuf::from("/data/data/com.termux/files/home")
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_private_regular_file_rejects_symlink_directory_and_fifo() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("special-files");
        let target = dir.join("target.txt");
        fs::write(&target, b"secret").expect("write target");

        let link = dir.join("job.lock");
        symlink(&target, &link).expect("create symlink");
        assert!(open_private_regular_file(&link, false).is_err());

        let subdir = dir.join("subdir");
        fs::create_dir(&subdir).expect("create subdir");
        assert!(open_private_regular_file(&subdir, true).is_err());

        let fifo = dir.join("job.fifo");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed");
        assert!(open_private_regular_file(&fifo, true).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn open_private_regular_file_tightens_existing_permissions_to_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("existing-perms");
        let path = dir.join("job.lock");
        fs::write(&path, b"").expect("write existing lock");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("set 0644");

        let file = open_private_regular_file(&path, false).expect("open existing lock");
        let mode = fs::metadata(&path).expect("stat lock").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected existing file tightened to 0600");

        drop(file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn append_log_with_limit_reports_rotation_failure() {
        let dir = temp_dir("log-rotate-failure");
        let log_path = dir.join("job.log");
        let prev_path = dir.join("job.log.prev");
        fs::write(&log_path, "existing\n").expect("write existing log");
        fs::create_dir(&prev_path).expect("create blocking prev path");

        let error = append_log_with_limit(&log_path, "new-entry", 8)
            .expect_err("rotation failure must be reported");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read_to_string(&log_path).expect("read original log"),
            "existing\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_log_rotates_when_limit_exceeded_and_truncates_oversized_entry() {
        let dir = temp_dir("log-rotate");
        let log_path = dir.join("job.log");
        let prev_path = dir.join("job.log.prev");

        append_log_with_limit(&log_path, "first-entry", 32).expect("first write");
        append_log_with_limit(&log_path, "second-entry-triggers-rotate", 32)
            .expect("rotated write");

        assert!(prev_path.exists(), "expected rotated job.log.prev");
        assert_eq!(
            fs::read_to_string(&prev_path).expect("read prev"),
            "first-entry\n"
        );
        assert_eq!(
            fs::read_to_string(&log_path).expect("read current"),
            "second-entry-triggers-rotate\n"
        );

        let oversized = "あ".repeat(30);
        append_log_with_limit(&log_path, &oversized, 32).expect("oversized write");
        let content = fs::read_to_string(&log_path).expect("read truncated");
        assert!(
            content.len() <= 32,
            "expected <= 32 bytes, got {}",
            content.len()
        );
        assert!(content.starts_with(TRUNCATED_PREFIX), "got: {content:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
