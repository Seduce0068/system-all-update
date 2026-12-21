use std::env;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub(crate) dry_run: bool,
    pub(crate) references_only: bool,
    pub(crate) system_only: bool,
    pub(crate) apps_only: bool,
    pub(crate) install_service: bool,
}

/// Outcome of parsing the command line. `--help` is reported instead of
/// exiting so the parser itself stays a pure function.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParsedArgs {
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

pub(crate) fn parse_args() -> Result<Options, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_args_from(&args)? {
        ParsedArgs::Run(options) => Ok(options),
        ParsedArgs::Help => {
            print_help();
            std::process::exit(0);
        }
    }
}

pub(crate) fn parse_args_from(args: &[String]) -> Result<ParsedArgs, String> {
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
