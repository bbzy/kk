//! Post-run checks and small text exports. No timed command calls this binary.
use std::fmt::Write;
use std::fs;
use std::process::Command;

use anyhow::{ensure, Context, Result};

const MODES: [&str; 2] = ["none", "watchman"];
const SYMBOLS: &[&str] = &[
    "snapshot_working_copy",
    "visit_directory",
    "snapshot_batch",
    "reuse_native_subtree",
    "query_changed_files",
    "metadata::",
    "sqlite",
    "read_commit",
    "write_commit",
    "common_ancestors",
    "merge_commit_trees",
    "statx",
    "cmd_lfs",
    "list_files_cancellable",
    "materialize_cached_lfs",
    "validate_checkout_paths",
    "lfs_checkout_destination",
    "lfs_state::flush",
    "publish_sorted",
    "walCheckpoint",
    "fsync",
];

fn count_stacks(trace: &str) -> Vec<usize> {
    let stacks: Vec<_> = trace
        .split("TID ")
        .skip(1)
        .filter(|stack| stack.contains("#0 "))
        .collect();
    let mut counts = vec![stacks.len()];
    for symbol in SYMBOLS {
        counts.push(stacks.iter().filter(|s| s.contains(symbol)).count());
    }
    counts
}

fn profiles() -> Result<String> {
    let mut rows = format!("case\tmode\tstacks\t{}\n", SYMBOLS.join("\t"));
    for case in ["S01", "L01", "L06", "R03", "L10"] {
        for mode in MODES {
            let name = format!("profiles/{case}-{mode}.stacks");
            let out = Command::new("c++filt")
                .stdin(fs::File::open(&name).with_context(|| name.clone())?)
                .output()?;
            ensure!(out.status.success(), "failed to demangle {name}");
            let counts = count_stacks(&String::from_utf8_lossy(&out.stdout));
            ensure!(counts[0] > 0, "no samples in {name}");
            write!(rows, "{case}\t{mode}")?;
            for value in counts {
                write!(rows, "\t{value}")?;
            }
            rows.push('\n');
        }
    }
    Ok(rows)
}

fn footprint() -> Result<String> {
    let mut rows = String::from("mode\ti\tstage\tfile\tbytes\tblocks\tblock_size\n");
    for mode in MODES {
        for i in 0..12 {
            for stage in ["before", "after"] {
                let data = fs::read_to_string(format!("results/L10-{mode}/{i}.{stage}"))?;
                let mut found = false;
                for line in data.lines() {
                    let fields: Vec<_> = line.split_whitespace().collect();
                    let [path, bytes, blocks, unit] = fields[..] else {
                        anyhow::bail!("malformed stat record {line}");
                    };
                    let name = path.rsplit('/').next().context("missing filename")?;
                    found |= name == "metadata.db";
                    writeln!(
                        rows,
                        "{mode}\t{i}\t{stage}\t{name}\t{bytes}\t{blocks}\t{unit}"
                    )?;
                }
                ensure!(found, "no database record");
            }
        }
    }
    Ok(rows)
}

fn main() -> Result<()> {
    let main = fs::read_to_string("results/main-history.tsv")?;
    let counts: Vec<_> = main
        .lines()
        .filter_map(|s| s.split_once('\t').map(|(_, n)| n))
        .collect();
    ensure!(counts == ["500000", "200000", "190000", "0"], "{main}");
    let comparison = fs::read_to_string("results/self-check.tsv")?;
    ensure!(comparison.lines().count() == 62, "incomplete comparison");
    for line in comparison.lines().skip(1) {
        ensure!(line.ends_with("\t0.00\t0.00\t1.0000"), "self-check: {line}");
    }
    let mut receipts = String::from("case\tmode\ti\tmessage\n");
    for case in ["L03", "L04", "L05", "L06", "L08"] {
        for mode in MODES {
            for i in 0..12 {
                let ext = if case == "L06" { "err" } else { "hydration" };
                let data = fs::read_to_string(format!("results/{case}-{mode}/{i}.{ext}"))?;
                let msg = data.trim();
                ensure!(
                    !msg.is_empty() && !msg.contains('\n'),
                    "bad {case}/{mode}/{i}"
                );
                writeln!(receipts, "{case}\t{mode}\t{i}\t{msg}")?;
            }
        }
    }
    fs::write("results/materialization.tsv", receipts)?;
    fs::write("results/l10-files.tsv", footprint()?)?;
    fs::write("results/stacks.tsv", profiles()?)?;
    println!("Main history, 61 comparisons, 120 LFS receipts and 10 profiles verified.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_threads_once_per_symbol() {
        let trace =
            "PID 9:\nTID 9:\n#0 read_commit\n#1 read_commit\nTID 10:\n#0 write_commit\nTID 11:\n";
        let counts = count_stacks(trace);
        assert_eq!(counts[0], 2);
        for name in ["read_commit", "write_commit"] {
            let index = SYMBOLS.iter().position(|s| *s == name).unwrap();
            assert_eq!(counts[1 + index], 1);
        }
    }
}
