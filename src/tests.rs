use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use crate::cli::{Options, ParsedArgs, parse_args_from};
#[cfg(unix)]
use crate::exec::{
    CmdError, run_cmd_captured_with_timeout, run_cmd_fwupd_captured_with_timeout,
    run_cmd_optional_with_timeout, run_cmd_with_timeout, run_output_with_timeout,
    run_status_with_timeout,
};
use crate::exec::{acquire_run_lock_at, read_to_string_bounded, run_lock_path, which_command};
use crate::service::{
    SYSTEMD_TIMEOUT_START_SEC, resolve_service_user, resolve_service_user_from_passwd,
    systemd_service_units,
};
#[cfg(unix)]
use crate::snap::needs_authentication;
use crate::snap::{
    SnapRefreshOutcome, classify_snap_failure, is_valid_snap_name, parse_auto_close_list,
    parse_snap_refresh_list,
};
use crate::termux::{fix_shebang_in_file, resolve_termux_job_exe, termux_job_script};
use crate::updaters::{has_tracked_changes, parse_flatpak_app_installed};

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
fn systemd_service_units_set_finite_start_timeout() {
    let (boot, resume) =
        systemd_service_units("tester", "/home/tester", "/usr/local/bin/system-all-update")
            .unwrap();
    let expected_timeout = format!("TimeoutStartSec={SYSTEMD_TIMEOUT_START_SEC}");
    for unit in [&boot, &resume] {
        assert!(unit.contains("Type=oneshot"), "missing oneshot:\n{unit}");
        assert!(
            unit.contains(&expected_timeout),
            "missing {expected_timeout}:\n{unit}"
        );
        assert!(
            !unit.contains("TimeoutStartSec=infinity"),
            "must not use infinite start timeout:\n{unit}"
        );
        assert!(unit.contains("User=tester"), "missing user:\n{unit}");
    }
}

#[cfg(unix)]
#[test]
fn run_status_and_output_with_timeout_kill_slow_process() {
    let limit = Duration::from_millis(100);

    let start = Instant::now();
    let status_err = run_status_with_timeout("sh", &["-c", "exec sleep 5"], limit).unwrap_err();
    assert!(matches!(status_err, CmdError::TimedOut(d) if d == limit));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "timed-out status command must return promptly"
    );

    let start = Instant::now();
    let output_err = run_output_with_timeout("sh", &["-c", "exec sleep 5"], limit).unwrap_err();
    assert!(matches!(output_err, CmdError::TimedOut(d) if d == limit));
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "timed-out output command must return promptly"
    );
}

#[cfg(unix)]
#[test]
fn run_cmd_helpers_return_false_and_log_on_timeout() {
    let limit = Duration::from_millis(100);

    assert!(!run_cmd_with_timeout(
        "Slow Status",
        "sh",
        &["-c", "exec sleep 5"],
        false,
        limit,
    ));

    let mut logs = Vec::new();
    assert!(!run_cmd_captured_with_timeout(
        "Slow Captured",
        "sh",
        &["-c", "exec sleep 5"],
        false,
        &mut logs,
        limit,
    ));
    assert!(logs.iter().any(|l| l.contains("timed out")));

    let mut opt_logs = Vec::new();
    assert!(!run_cmd_optional_with_timeout(
        "Slow Optional",
        "sh",
        &["-c", "exec sleep 5"],
        false,
        &mut opt_logs,
        limit,
    ));
    assert!(opt_logs.iter().any(|l| l.contains("timed out")));

    let mut fwupd_logs = Vec::new();
    assert!(!run_cmd_fwupd_captured_with_timeout(
        "Slow Fwupd",
        "sh",
        &["-c", "exec sleep 5"],
        false,
        &mut fwupd_logs,
        limit,
    ));
    assert!(fwupd_logs.iter().any(|l| l.contains("timed out")));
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
    let passwd = concat!(
        "root:x:0:0",
        ":root:/root:/bin/bash\n",
        "spark:x:1000:1000",
        ":Spark:/home/spark:/bin/bash\n",
    );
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
    #[cfg(unix)]
    assert!(which_command("sh"));
    #[cfg(windows)]
    assert!(which_command("cmd"));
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
fn run_lock_concurrent_acquisitions_yield_single_winner() {
    let lock_path = env::temp_dir().join(format!(
        "system-all-update-lock-race-test-{}.lock",
        std::process::id()
    ));
    let _ = fs::remove_file(&lock_path);
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let path = lock_path.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            acquire_run_lock_at(path)
        }));
    }
    let locks: Vec<_> = handles
        .into_iter()
        .filter_map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(locks.len(), 1, "exactly one acquisition may win");
    drop(locks);
    assert!(
        !lock_path.exists(),
        "the winner must clean up its lock on drop"
    );
}

#[test]
fn run_lock_drop_does_not_remove_another_owners_lock() {
    let lock_path = env::temp_dir().join(format!(
        "system-all-update-lock-drop-test-{}.lock",
        std::process::id()
    ));
    let _ = fs::remove_file(&lock_path);
    let lock = acquire_run_lock_at(lock_path.clone()).expect("initial acquisition");
    // Another process replaced our lock after a stale-lock recovery.
    fs::write(&lock_path, "1\n").unwrap();
    drop(lock);
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap(),
        "1\n",
        "drop must not delete a lock owned by another pid"
    );
    let _ = fs::remove_file(&lock_path);
}

#[test]
fn run_lock_path_ignores_xdg_runtime_dir() {
    let home = Path::new("/home/tester");
    let temp = Path::new("/tmp");
    let runtime = Path::new("/run/user/1000");
    let expected = PathBuf::from("/home/tester/.cache/system-all-update.lock");
    assert_eq!(
        run_lock_path(Some(home), Some(runtime), temp, Some(1000)),
        expected
    );
    assert_eq!(run_lock_path(Some(home), None, temp, Some(1000)), expected);
}

#[test]
fn run_lock_path_falls_back_to_temp_with_uid() {
    let temp = Path::new("/tmp");
    assert_eq!(
        run_lock_path(None, None, temp, Some(1000)),
        PathBuf::from("/tmp/system-all-update-1000.lock")
    );
    assert_eq!(
        run_lock_path(None, None, temp, None),
        PathBuf::from("/tmp/system-all-update.lock")
    );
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
fn has_tracked_changes_ignores_untracked_files() {
    assert!(!has_tracked_changes(""));
    assert!(!has_tracked_changes("?? downloaded.tar.gz\n?? notes/\n"));

    for porcelain in [
        " M src/lib.rs\n?? downloaded.tar.gz\n",
        "A  new.txt\n",
        "UU conflict.txt\n",
    ] {
        assert!(
            has_tracked_changes(porcelain),
            "tracked change must block the pull: {porcelain:?}"
        );
    }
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

#[test]
fn termux_job_exe_prefers_the_running_binary() {
    let current = Path::new("/data/data/com.termux/files/home/.cargo/bin/system-all-update");
    let path_dirs = [PathBuf::from("/usr/bin")];
    let exists = |candidate: &Path| {
        candidate == current || candidate.ends_with(".local/bin/system-all-update")
    };

    assert_eq!(
        resolve_termux_job_exe(Some(current), "/home/u", &path_dirs, exists),
        Some(current.to_path_buf())
    );
}

#[test]
fn termux_job_exe_falls_back_to_home_layouts_then_path() {
    let local = PathBuf::from("/home/u/.local/bin/system-all-update");
    let cargo = PathBuf::from("/home/u/.cargo/bin/system-all-update");
    let on_path = PathBuf::from("/opt/bin/system-all-update");
    let path_dirs = [PathBuf::from("/opt/bin")];

    assert_eq!(
        resolve_termux_job_exe(None, "/home/u", &path_dirs, |candidate| {
            candidate == local.as_path() || candidate == cargo.as_path()
        }),
        Some(local)
    );
    assert_eq!(
        resolve_termux_job_exe(None, "/home/u", &path_dirs, |candidate| {
            candidate == cargo.as_path()
        }),
        Some(cargo)
    );
    assert_eq!(
        resolve_termux_job_exe(None, "/home/u", &path_dirs, |candidate| {
            candidate == on_path.as_path()
        }),
        Some(on_path)
    );
}

#[test]
fn termux_job_exe_is_none_when_no_candidate_exists() {
    assert_eq!(
        resolve_termux_job_exe(None, "/home/u", &[PathBuf::from("/opt/bin")], |_| false),
        None
    );
}

#[test]
fn termux_job_script_embeds_resolved_exe() {
    let exe = Path::new("/data/data/com.termux/files/home/.cargo/bin/system-all-update");
    let script = termux_job_script(exe);

    assert!(script.contains(&format!("{:?}", exe.to_string_lossy())));
    assert!(!script.contains("__SYSTEM_ALL_UPDATE_EXE__"));
    assert!(!script.contains(".local/bin/system-all-update"));
}

#[test]
fn termux_job_script_escapes_special_characters() {
    let exe = Path::new("/tmp/a\"b/system-all-update");
    assert!(termux_job_script(exe).contains(r#""/tmp/a\"b/system-all-update""#));
}

#[test]
fn windows_winget_success_code_accepts_zero_and_no_update() {
    use crate::windows::{WINGET_NO_UPDATE_CODE, is_winget_success_code};

    assert!(is_winget_success_code(Some(0)));
    assert!(is_winget_success_code(Some(WINGET_NO_UPDATE_CODE)));
    assert!(!is_winget_success_code(Some(1)));
    assert!(!is_winget_success_code(None));
}

#[test]
fn windows_parse_tasklist_pid_alive_matches_exact_pid() {
    use crate::windows::parse_tasklist_pid_alive;

    let sample = "\"system-all-update.exe\",\"12345\",\"Console\",\"1\",\"8,120 K\"\r\n";
    assert!(parse_tasklist_pid_alive(sample, 12345));
    assert!(!parse_tasklist_pid_alive(sample, 1234));
    assert!(!parse_tasklist_pid_alive(
        "INFO: No tasks are running which match the specified criteria.\r\n",
        12345
    ));
}

#[test]
fn windows_install_service_dry_run_succeeds() {
    use crate::windows::install_windows_service;

    assert!(install_windows_service(true));
}
