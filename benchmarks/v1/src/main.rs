use std::env;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};

mod changes;
mod compare;
mod fixture;
mod lfs;
mod rebase;
mod stats;
mod store;

fn output(command: &mut Command) -> Result<String> {
    let o = command
        .output()
        .with_context(|| format!("starting {command:?}"))?;
    ensure!(
        o.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    Ok(String::from_utf8(o.stdout)?.trim_end().to_owned())
}

fn git(dir: impl AsRef<Path>, args: &[&str]) -> Result<String> {
    output(
        Command::new("git")
            .current_dir(dir)
            .arg("--git-dir=.")
            .args(args),
    )
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("seed") => fixture::generate(),
        Some("populate") => store::audit(true),
        Some("audit") => store::audit(false),
        Some("inventory") => rebase::inventory(),
        Some("prepare") if args.len() == 3 => changes::prepare(&args[1], args[2].parse()?),
        Some("restore-files") if args.len() == 2 => changes::restore_files(&args[1]),
        Some("check") if args.len() == 4 => {
            let case = args[1].as_str();
            if case.starts_with('R') || case == "L10" {
                rebase::verify(case)
            } else {
                changes::verify(case, args[2].parse()?, &args[3])
            }
        }
        Some("restored") => {
            ensure!(
                store::bookmarks()? == store::expected_bookmarks()?,
                "bookmark drift"
            );
            store::unchanged()
        }
        Some("report") => stats::report(),
        Some("compare") if args.len() == 4 => compare::compare(&args[1], &args[2], &args[3]),
        _ => bail!("expected a benchmark driver action"),
    }
}
