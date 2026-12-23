use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::exec::{
    HAD_FAILURE, MAX_SHEBANG_SCRIPT_BYTES, non_empty_env, read_to_string_bounded, run_cmd,
};

/// Termux では sudo がなく、apt を pkg 経由で扱う。
pub(crate) fn update_termux_system(dry_run: bool) {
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
pub(crate) fn update_termux_apps(dry_run: bool) {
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

pub(crate) fn fix_shebang_in_file(
    target: &Path,
    node: &str,
    dry_run: bool,
) -> Result<bool, String> {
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

/// `termux-job.rs` 内の実行ファイルパスのプレースホルダ。
const TERMUX_JOB_EXE_PLACEHOLDER: &str = "__SYSTEM_ALL_UPDATE_EXE__";

/// ジョブが起動する `system-all-update` を決める（純関数）。
///
/// 実際に起動したバイナリを最優先し、取得できなければ `cargo install` の
/// 2 配置（`--root ~/.local` と既定の `~/.cargo/bin`）、最後に `PATH` を辿る。
/// `exists` を差し替えられるようにしてファイルシステムに触れずテストする。
pub(crate) fn resolve_termux_job_exe(
    current_exe: Option<&Path>,
    home: &str,
    path_dirs: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let home = Path::new(home);
    let mut candidates = Vec::new();
    if let Some(exe) = current_exe {
        candidates.push(exe.to_path_buf());
    }
    candidates.push(home.join(".local/bin/system-all-update"));
    candidates.push(home.join(".cargo/bin/system-all-update"));
    candidates.extend(
        path_dirs
            .iter()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("system-all-update")),
    );
    candidates.into_iter().find(|candidate| exists(candidate))
}

/// 解決済みの実行ファイルパスを埋め込んだジョブスクリプトを組み立てる。
pub(crate) fn termux_job_script(exe: &Path) -> String {
    include_str!("../termux-job.rs").replace(
        &format!("\"{TERMUX_JOB_EXE_PLACEHOLDER}\""),
        &format!("{:?}", exe.to_string_lossy()),
    )
}

/// Termux には systemd がないため、Android の JobScheduler を使う。
/// 実行間隔は約 24 時間で、正確な時刻指定はできない。
pub(crate) fn install_termux_job(dry_run: bool) -> bool {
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
    let path_dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|path| env::split_paths(&path).collect())
        .unwrap_or_default();
    let current_exe = env::current_exe().ok();
    let exe = match resolve_termux_job_exe(current_exe.as_deref(), &home, &path_dirs, Path::is_file)
    {
        Some(exe) => exe,
        None => {
            eprintln!("[ERROR] Could not locate the system-all-update executable.");
            return false;
        }
    };
    let script = termux_job_script(&exe);

    if dry_run {
        println!(
            "[DRY-RUN] Would write {} (executable: {}) and schedule a Termux job.",
            script_path,
            exe.display()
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
