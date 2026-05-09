use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use clap::Parser;
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(version, about = "Idempotently relocate Cargo target/ dirs via symlinks")]
struct Args {
    /// Root directory to scan for Cargo projects
    #[arg(short, long, default_value = ".")]
    root: PathBuf,

    /// Destination root where target/ contents are mirrored
    #[arg(short, long)]
    dest: PathBuf,

    /// Show what would be done without changing anything
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Re-link symlinks pointing to a different location.
    /// Does NOT migrate data from the old location — only the link is changed.
    #[arg(long)]
    fix_wrong_links: bool,

    /// Skip targets smaller than this size. Accepts e.g. "100M", "1G", "500K", or raw bytes.
    #[arg(long, value_parser = parse_size, default_value = "0")]
    min_size: u64,

    /// Sort report by size descending (biggest first)
    #[arg(short, long)]
    sort_by_size: bool,

    /// Verbose output (also lists already-correct entries)
    #[arg(short, long)]
    verbose: bool,

    /// Skip a project (and any project under it). Repeat for multiple paths.
    /// Use this for projects you're actively building — moving target/ mid-build
    /// will confuse cargo.
    #[arg(long, value_name = "PATH")]
    exclude: Vec<PathBuf>,

    /// Treat a Cargo build lock (target/**/.cargo-lock) as "in progress" if its
    /// mtime is within this many seconds. Stale locks (older than this) are
    /// ignored. Default 600s = 10min. Set 0 to disable the check.
    #[arg(long, value_name = "SECS", default_value_t = 600)]
    build_fresh_secs: u64,
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size".into());
    }
    let (num, mult) = match s.as_bytes().last().copied().unwrap_or(b'0') {
        b'K' | b'k' => (&s[..s.len() - 1], 1024_u64),
        b'M' | b'm' => (&s[..s.len() - 1], 1024_u64.pow(2)),
        b'G' | b'g' => (&s[..s.len() - 1], 1024_u64.pow(3)),
        b'T' | b't' => (&s[..s.len() - 1], 1024_u64.pow(4)),
        b'0'..=b'9' => (s, 1),
        _ => return Err(format!("unrecognized size suffix in {s:?}")),
    };
    let n: f64 = num.parse().map_err(|e| format!("{e}"))?;
    Ok((n * mult as f64) as u64)
}

fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "K", "M", "G", "T"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{}{}", bytes, UNITS[i])
    } else {
        format!("{:.1}{}", v, UNITS[i])
    }
}

/// Use system `du -sk` — vastly faster than walking + summing in Rust for large trees.
fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(output) = Command::new("du").arg("-sk").arg(path).output() else {
        return 0;
    };
    if !output.status.success() {
        return 0;
    }
    let Ok(s) = std::str::from_utf8(&output.stdout) else {
        return 0;
    };
    s.split_whitespace()
        .next()
        .and_then(|n| n.parse::<u64>().ok())
        .map(|kb| kb * 1024)
        .unwrap_or(0)
}

/// True if `path` is `excluded` or any descendant of it. All inputs must
/// already be canonicalized so prefix comparison is meaningful.
fn is_under_any(path: &Path, excluded: &[PathBuf]) -> bool {
    excluded.iter().any(|e| path == e || path.starts_with(e))
}

/// Returns the freshest mtime (seconds-since-epoch) of any `.cargo-lock`
/// found under `target/` if it's within `fresh_secs` of now. If nothing
/// fresh is found (or `fresh_secs == 0`), returns None.
///
/// Stale locks (mtime older than the window) are ignored — they're left
/// over from crashed builds and shouldn't permanently block relocation.
fn fresh_build_lock(target: &Path, fresh_secs: u64) -> Option<(PathBuf, u64)> {
    if fresh_secs == 0 {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs();

    let mut freshest: Option<(PathBuf, u64)> = None;
    // Bounded depth — .cargo-lock lives at target/<profile>/.cargo-lock,
    // no need to scan the whole build tree.
    for entry in WalkDir::new(target)
        .max_depth(2)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_name() != ".cargo-lock" {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        let Ok(mtime_secs) = mtime
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
        else {
            continue;
        };
        if now.saturating_sub(mtime_secs) > fresh_secs {
            continue;
        }
        let age = now.saturating_sub(mtime_secs);
        match &freshest {
            Some((_, prev_age)) if *prev_age <= age => {}
            _ => freshest = Some((entry.path().to_path_buf(), age)),
        }
    }
    freshest
}

#[derive(Debug)]
enum Plan {
    AlreadyLinked,
    CreateLinkOnly,
    MoveAndLink,
    FixBrokenLink,
    FixWrongLink { current: PathBuf },
    Conflict { reason: String },
    Skip { reason: String },
}

fn classify(target: &Path, dest: &Path) -> io::Result<Plan> {
    let target_meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Plan::CreateLinkOnly),
        Err(e) => return Err(e),
    };
    let ft = target_meta.file_type();

    if ft.is_symlink() {
        let raw_link = fs::read_link(target)?;
        let resolved = fs::canonicalize(target).ok();
        let dest_canon = fs::canonicalize(dest).ok();

        match (resolved, dest_canon) {
            // Dest is unreachable (volume unmounted, path missing). Refuse to
            // touch the existing symlink — it may be pointing at exactly that
            // volume and is fine once it's mounted again.
            (_, None) => Ok(Plan::Skip {
                reason: format!(
                    "dest {} unavailable; leaving {} alone",
                    dest.display(),
                    target.display()
                ),
            }),
            (Some(r), Some(d)) if r == d => Ok(Plan::AlreadyLinked),
            (None, Some(_)) => Ok(Plan::FixBrokenLink),
            (Some(_), Some(_)) => Ok(Plan::FixWrongLink { current: raw_link }),
        }
    } else if ft.is_dir() {
        if dest.exists() {
            Ok(Plan::Conflict {
                reason: format!(
                    "real dir at {} but dest already populated at {}",
                    target.display(),
                    dest.display()
                ),
            })
        } else {
            Ok(Plan::MoveAndLink)
        }
    } else {
        Ok(Plan::Skip {
            reason: format!("{} is neither dir nor symlink", target.display()),
        })
    }
}

/// `fs::rename` returns EXDEV across filesystems. Fall back to `mv`,
/// which is well-tested for cross-device copy+delete on macOS/APFS.
fn move_across_devices(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let status = Command::new("mv").arg(src).arg(dst).status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "mv {} {} failed",
            src.display(),
            dst.display()
        )));
    }
    Ok(())
}

fn execute(plan: &Plan, target: &Path, dest: &Path, args: &Args) -> io::Result<()> {
    let act = !args.dry_run;
    match plan {
        Plan::AlreadyLinked => {
            if args.verbose {
                println!("ok          {}", target.display());
            }
        }
        Plan::CreateLinkOnly => {
            println!("link        {} -> {}", target.display(), dest.display());
            if act {
                fs::create_dir_all(dest)?;
                symlink(dest, target)?;
            }
        }
        Plan::MoveAndLink => {
            println!("move+link   {} -> {}", target.display(), dest.display());
            if act {
                if let Some(p) = dest.parent() {
                    fs::create_dir_all(p)?;
                }
                move_across_devices(target, dest)?;
                symlink(dest, target)?;
            }
        }
        Plan::FixBrokenLink => {
            println!("fix-broken  {}", target.display());
            if act {
                fs::remove_file(target)?;
                fs::create_dir_all(dest)?;
                symlink(dest, target)?;
            }
        }
        Plan::FixWrongLink { current } => {
            if args.fix_wrong_links {
                println!(
                    "re-link     {}: {} -> {}",
                    target.display(),
                    current.display(),
                    dest.display()
                );
                if act {
                    fs::remove_file(target)?;
                    fs::create_dir_all(dest)?;
                    symlink(dest, target)?;
                }
            } else {
                println!(
                    "warn        {} -> {} (expected {}); --fix-wrong-links to retarget",
                    target.display(),
                    current.display(),
                    dest.display()
                );
            }
        }
        Plan::Conflict { reason } => {
            eprintln!("CONFLICT    {reason}");
        }
        Plan::Skip { reason } => {
            if args.verbose {
                println!("skip        {reason}");
            }
        }
    }
    Ok(())
}

/// Directory names whose contents we never want to descend into.
fn is_pruned_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | ".idea"
            | ".vscode"
            | ".venv"
            | "venv"
            | "DerivedData"           // Xcode
            | "XCBuildData"           // Xcode
            | "Intermediates.noindex" // Xcode
            | "PIFCache"              // Xcode
    )
}

/// Walk `root`, yielding every `target` (dir or symlink) with a sibling `Cargo.toml`.
/// Prunes Xcode caches, node_modules, and VCS, and never descends INTO a Cargo
/// `target/` (those can be hundreds of GB and contain nothing of interest).
fn discover_targets(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut it = WalkDir::new(root).follow_links(false).into_iter();

    loop {
        let entry = match it.next() {
            None => break,
            Some(Err(_)) => continue,
            Some(Ok(e)) => e,
        };

        let name = entry.file_name().to_string_lossy().to_string();
        let ft = entry.file_type();

        if ft.is_dir() && is_pruned_dir(&name) {
            it.skip_current_dir();
            continue;
        }

        if name == "target" && (ft.is_dir() || ft.is_symlink()) {
            let parent = match entry.path().parent() {
                Some(p) => p,
                None => continue,
            };
            if parent.join("Cargo.toml").is_file() {
                out.push(entry.path().to_path_buf());
                if ft.is_dir() {
                    // Don't walk into a real cargo target/ — pure waste.
                    it.skip_current_dir();
                }
            }
        }
    }
    out
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    let root = args.root.canonicalize()?;
    fs::create_dir_all(&args.dest)?;
    let dest_root = args.dest.canonicalize()?;

    // Canonicalize excludes once. Drop any that don't resolve (warn but
    // continue — a typo'd --exclude shouldn't be silently ignored).
    let mut excludes: Vec<PathBuf> = Vec::new();
    for ex in &args.exclude {
        match ex.canonicalize() {
            Ok(p) => excludes.push(p),
            Err(e) => eprintln!("warn: --exclude {}: {}", ex.display(), e),
        }
    }

    println!("scan: {}", root.display());
    println!("dest: {}", dest_root.display());
    if args.dry_run {
        println!("DRY RUN — no changes will be made");
    }
    if args.min_size > 0 {
        println!("min-size: {}", human_size(args.min_size));
    }
    if !excludes.is_empty() {
        println!("excluded:");
        for e in &excludes {
            println!("  - {}", e.display());
        }
    }
    println!();

    let targets = discover_targets(&root);
    println!("found {} cargo target(s), measuring sizes...\n", targets.len());

    // Compute (target, dest, size) tuples up front so we can sort/filter.
    let mut entries: Vec<(PathBuf, PathBuf, u64)> = Vec::new();
    for target in targets {
        let Some(project) = target.parent().and_then(|p| p.canonicalize().ok()) else {
            continue;
        };
        let rel = match project.strip_prefix(&root) {
            Ok(r) => r,
            Err(_) => {
                eprintln!("skip: {} not under {}", project.display(), root.display());
                continue;
            }
        };
        let dest = dest_root.join(rel).join("target");

        if is_under_any(&project, &excludes) {
            if args.verbose {
                println!("excluded    {}", target.display());
            }
            continue;
        }

        // If a build looks active (fresh .cargo-lock), don't touch this target/.
        // Only meaningful when target/ is a real dir — symlinks have no lockfiles
        // to scan anyway, and a build through the symlink locks the dest side.
        if target.is_dir() && !target.is_symlink() {
            if let Some((lock, age)) = fresh_build_lock(&target, args.build_fresh_secs) {
                println!(
                    "build-busy  {} (lock {} touched {}s ago; --build-fresh-secs=0 to override)",
                    target.display(),
                    lock.display(),
                    age
                );
                continue;
            }
        }

        let size = if target.is_dir() && !target.is_symlink() {
            dir_size_bytes(&target)
        } else {
            0
        };

        if size < args.min_size {
            if args.verbose {
                println!(
                    "below min   {} ({})",
                    target.display(),
                    human_size(size)
                );
            }
            continue;
        }

        entries.push((target, dest, size));
    }

    if args.sort_by_size {
        entries.sort_by(|a, b| b.2.cmp(&a.2));
    }

    let mut errors = 0u32;
    let mut total_to_move: u64 = 0;
    for (target, dest, size) in &entries {
        match classify(target, dest) {
            Ok(plan) => {
                let silent = matches!(plan, Plan::AlreadyLinked | Plan::Skip { .. })
                    && !args.verbose;
                if !silent {
                    let size_str = if *size > 0 {
                        format!("[{:>7}]  ", human_size(*size))
                    } else {
                        "[      -]  ".to_string()
                    };
                    print!("{size_str}");
                }
                if let Plan::MoveAndLink = plan {
                    total_to_move += size;
                }
                if let Err(e) = execute(&plan, target, dest, &args) {
                    eprintln!("error: {e}");
                    errors += 1;
                }
            }
            Err(e) => {
                eprintln!("classify error for {}: {e}", target.display());
                errors += 1;
            }
        }
    }

    if total_to_move > 0 {
        println!(
            "\ntotal to move: {} ({})",
            human_size(total_to_move),
            if args.dry_run { "dry run — no data moved" } else { "moved" }
        );
    }

    if errors > 0 {
        std::process::exit(1);
    }
    Ok(())
}
