use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use zenless_updater::{Cancellation, Change, Mode, Options, Outcome, Progress, Report};

// musl's allocator slows down badly when the parallel checks and downloads allocate from many threads at once.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(
    version,
    about = "Install, update or repair the Global version of Zenless Zone Zero using official Sophon chunks.",
    after_help = "No command means check. Check never changes game files; exit 2 means an update or repair is needed.\n`install` needs a new or empty folder, and continues an interrupted download when run again.\nBoth `update` and `repair` target the latest release. Repair also restores missing resource groups and damaged launcher metadata.\nDefault game directory: $HOME/Games/Zenless"
)]
struct Args {
    #[arg(short = 'd', long, global = true, value_name = "DIR")]
    game_dir: Option<PathBuf>,
    /// Threads for checking files (1-32). Twice as many chunks download at once, up to 32
    #[arg(short = 'j', long, global = true, default_value_t = 4, value_parser = clap::value_parser!(u8).range(1..=32))]
    jobs: u8,
    /// Include every optional resource category, not just base + installed categories
    #[arg(long, global = true)]
    full: bool,
    /// Voice packs to maintain (comma-separated). Default: detect installed packs, or en-us for a new install
    #[arg(long, global = true, value_delimiter = ',', value_parser = ["en-us", "ja-jp", "ko-kr", "zh-cn"])]
    voice: Vec<String>,
    /// Print a machine-readable check report (check only)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Read-only integrity scan and download estimate (also the default)
    Check,
    /// Download, verify and atomically replace files; asks for confirmation
    Update {
        /// Accept the displayed plan without prompting
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Download the whole game into a new or empty folder; asks for confirmation
    #[command(visible_alias = "download")]
    Install {
        /// Accept the displayed plan without prompting
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Restore damaged or missing files and rebuild launcher metadata
    Repair {
        /// Accept the displayed repair plan without prompting
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

fn print_report(report: &Report, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    eprintln!(
        "{} files checked; {} missing, {} changed.",
        report.files_checked, report.missing_files, report.changed_files
    );
    eprintln!(
        "Download: {}  Conservative staging space: {} (+64 MiB)",
        human_size(report.download_bytes),
        human_size(report.staging_bytes)
    );
    if !report.metadata_problems.is_empty() {
        eprintln!("Local metadata to rebuild:");
        for problem in &report.metadata_problems {
            eprintln!("  {problem}");
        }
    }
    if !report.restored_groups.is_empty() {
        eprintln!("Installed resource groups missing from disk:");
        for group in &report.restored_groups {
            eprintln!(
                "  {} ({} files, {})",
                group.name,
                group.files,
                human_size(group.bytes)
            );
        }
    }
    let changes: Vec<_> = report.changes.iter().collect();
    print_changes(&changes[..changes.len().min(12)]);
    if changes.len() > 12 {
        eprintln!(
            "  … {} more (use check --json for every path)",
            changes.len() - 12
        );
    }
    Ok(())
}

fn print_changes(changes: &[&Change]) {
    for change in changes {
        eprintln!(
            "  {} {} ({})",
            if change.missing { "missing" } else { "changed" },
            change.path,
            human_size(change.download_bytes)
        );
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<u8> {
    let args = Args::parse();
    let (mode, yes) = match args.command {
        Some(Command::Update { yes }) => (Mode::Update, yes),
        Some(Command::Repair { yes }) => (Mode::Repair, yes),
        Some(Command::Install { yes }) => (Mode::Install, yes),
        Some(Command::Check) | None => (Mode::Check, false),
    };
    ensure!(
        !args.json || mode == Mode::Check,
        "--json is only supported with check"
    );
    let options = Options {
        mode,
        game_dir: args.game_dir,
        jobs: args.jobs,
        full: args.full,
        voice: args.voice,
        terminal_progress: !args.json,
    };
    let cancel = Cancellation::default();
    let signal = cancel.clone();
    ctrlc::set_handler(move || signal.cancel())?;
    let outcome = zenless_updater::run(
        options,
        cancel,
        |progress| {
            if !args.json {
                print_progress(progress, mode);
            }
        },
        |report| {
            if mode == Mode::Install {
                print_install(report);
            } else {
                print_report(report, false)?;
            }
            confirm(yes, mode)
        },
    )?;
    print_outcome(outcome, mode, args.json)
}

/// Every file is missing before an install, so listing them would say nothing.
fn print_install(report: &Report) {
    eprintln!("Folder: {}", report.game_dir.display());
    eprintln!(
        "Download: {}  Game size: {}  Free space needed: {} (+64 MiB)",
        human_size(report.download_bytes),
        human_size(report.selected_install_bytes),
        human_size(report.staging_bytes)
    );
    if report.changed_files > 0 {
        eprintln!(
            "{} files already in this folder differ from this version and will be replaced:",
            report.changed_files
        );
        // All of them, because no other command lists them before the install is complete.
        let changes: Vec<_> = report.changes.iter().filter(|c| !c.missing).collect();
        print_changes(&changes);
    }
}

fn print_progress(progress: Progress, mode: Mode) {
    match progress {
        Progress::Fetching => eprintln!("Fetching official Global release metadata…"),
        Progress::Checking {
            installed_version,
            latest_version,
            selected_manifests,
            voice_packs,
        } => {
            if mode == Mode::Install {
                eprintln!("Version: {latest_version}  Selected manifests: {selected_manifests}");
            } else {
                eprintln!(
                    "Installed: {}  Latest: {latest_version}  Selected manifests: {selected_manifests}",
                    installed_version.as_deref().unwrap_or("unknown")
                );
            }
            eprintln!(
                "Voice packs: {}",
                if voice_packs.is_empty() {
                    "none detected (use --voice to add one)".to_owned()
                } else {
                    voice_packs.join(", ")
                }
            );
            if mode != Mode::Install {
                eprintln!("Verifying local files and reusable chunks…");
            }
        }
        Progress::Applying => {}
    }
}

fn print_outcome(outcome: Outcome, mode: Mode, json: bool) -> Result<u8> {
    match outcome {
        Outcome::Checked(report) => {
            print_report(&report, json)?;
            if !json {
                eprintln!(
                    "{} No game files changed.",
                    if report.needs_update {
                        "Update/repair needed."
                    } else {
                        "Up to date."
                    }
                );
            }
            Ok(if report.needs_update { 2 } else { 0 })
        }
        Outcome::Unchanged(report) => {
            print_report(&report, false)?;
            if mode == Mode::Repair {
                eprintln!(
                    "Nothing to repair; the installation already matches {}.",
                    report.latest_version
                );
            } else {
                eprintln!("Up to date; no changes needed.");
            }
            Ok(0)
        }
        Outcome::Declined(_) => {
            eprintln!("Cancelled.");
            Ok(0)
        }
        Outcome::Applied(report) => {
            if mode == Mode::Install {
                eprintln!(
                    "Downloaded and verified {}. To play, run ZenlessZoneZero.exe with Wine or Proton from {}",
                    report.latest_version,
                    report.game_dir.display()
                );
            } else if mode == Mode::Repair {
                eprintln!(
                    "Repaired and verified {} files for {}. Launch the game with your existing Wine/Proton setup.",
                    report.files_checked, report.latest_version
                );
            } else {
                eprintln!(
                    "Updated and verified {}. Launch the game with your existing Wine/Proton setup.",
                    report.latest_version
                );
            }
            Ok(0)
        }
    }
}

fn confirm(yes: bool, mode: Mode) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    match mode {
        Mode::Install => eprint!("Download the game into this folder? [y/N] "),
        _ => eprint!(
            "{} these official game files? Listed modded files will be overwritten; unrelated files are kept. [y/N] ",
            if mode == Mode::Repair {
                "Repair"
            } else {
                "Replace"
            }
        ),
    }
    io::stderr().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    Ok(["y", "yes"].contains(&response.trim().to_ascii_lowercase().as_str()))
}

fn human_size(bytes: u64) -> String {
    for (unit, size) in [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if bytes >= size {
            // Round exact integer hundredths, including ties to even, without losing
            // precision for byte counts larger than an f64's exact integer range.
            let divisor = u128::from(size);
            let scaled = u128::from(bytes) * 100;
            let hundredths = scaled / divisor;
            let doubled_remainder = (scaled % divisor) * 2;
            let round_up = doubled_remainder > divisor
                || (doubled_remainder == divisor && !hundredths.is_multiple_of(2));
            let rounded = hundredths + u128::from(round_up);
            return format!("{}.{:02} {unit}", rounded / 100, rounded % 100);
        }
    }
    format!("{bytes} B")
}
