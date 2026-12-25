use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::exec::{MAX_PASSWD_BYTES, is_termux, non_empty_env, read_to_string_bounded, run_cmd};
use crate::termux::install_termux_job;

pub(crate) const SYSTEMD_TIMEOUT_START_SEC: u64 = 3600;

pub(crate) fn resolve_service_user(user_env: Option<&str>, home_dir: &str) -> String {
    if let Some(user) = user_env.map(str::trim).filter(|u| !u.is_empty()) {
        return user.to_string();
    }
    Path::new(home_dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "user".to_string())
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

pub(crate) fn resolve_service_user_from_passwd(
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

pub(crate) fn systemd_service_units(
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
TimeoutStartSec={timeout_sec}
User={user}
Environment={home_env}
Environment={path_env}
ExecStart={exe}

[Install]
WantedBy=multi-user.target
"#,
        timeout_sec = SYSTEMD_TIMEOUT_START_SEC,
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
TimeoutStartSec={timeout_sec}
User={user}
Environment={home_env}
Environment={path_env}
ExecStart={exe}

[Install]
WantedBy=suspend.target hibernate.target hybrid-sleep.target suspend-then-hibernate.target
"#,
        timeout_sec = SYSTEMD_TIMEOUT_START_SEC,
        user = current_user,
        home_env = quoted_home_env,
        path_env = quoted_path_env,
        exe = quoted_exe
    );

    Ok((boot_service, resume_service))
}

pub(crate) fn install_systemd_services(dry_run: bool) -> bool {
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
