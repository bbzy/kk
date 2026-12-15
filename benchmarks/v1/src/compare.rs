//! Compare archived, validated runs only. Input rows keep their v1 order.
use std::fs;
use std::path::Path;

use anyhow::{ensure, Context, Result};

use crate::{lfs, stats};

fn checked(dir: &Path) -> Result<String> {
    let raw = fs::read_to_string(dir.join("samples.tsv"))?;
    let seal = fs::read_to_string(dir.join("validated"))?;
    ensure!(
        seal.split_whitespace().next() == Some(lfs::digest(raw.as_bytes()).as_str()),
        "sample digest mismatch: {}",
        dir.display()
    );
    let (table, _) = stats::export(&raw, true)?;
    ensure!(
        fs::read_to_string(dir.join("timings.tsv"))? == table,
        "invalid summary"
    );
    Ok(table)
}

fn saving(before: f64, after: f64) -> f64 {
    100.0 * (before - after) / before
}

fn read_row(row: &str) -> Result<(&str, &str, &str, f64)> {
    let mut fields = row.split('\t');
    let name = fields.next().context("case")?;
    let mode = fields.next().context("backend")?;
    let n = fields.next().context("sample count")?;
    let ms = fields.nth(1).context("median")?.parse()?;
    ensure!(ms > 0.0, "{name}: invalid timing");
    Ok((name, mode, n, ms))
}

pub fn compare(baseline: &str, parent: &str, candidate: &str) -> Result<()> {
    let dirs = [Path::new(baseline), Path::new(parent), Path::new(candidate)];
    for name in ["fingerprint", "main-tree", "history.tsv", "machine.txt"] {
        let reference = fs::read(dirs[0].join(name))?;
        for dir in &dirs[1..] {
            ensure!(
                fs::read(dir.join(name))? == reference,
                "{name} differs: use a separate report"
            );
        }
    }
    let v1 = checked(dirs[0])?;
    let before = checked(dirs[1])?;
    let after = checked(dirs[2])?;
    println!(
        "case\tmode\tn\tv1_ms\tparent_ms\tcandidate_ms\tsaved_pct\tcumulative_saved_pct\tspeedup"
    );
    for ((base, old), new) in v1.lines().zip(before.lines()).zip(after.lines()).skip(1) {
        let (case, mode, n, fixed) = read_row(base)?;
        let (_, _, _, prev) = read_row(old)?;
        let (_, _, _, next) = read_row(new)?;
        println!(
            "{case}\t{mode}\t{n}\t{fixed:.2}\t{prev:.2}\t{next:.2}\t{:.2}\t{:.2}\t{:.4}",
            saving(prev, next),
            saving(fixed, next),
            prev / next
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_wall_time() -> Result<()> {
        let (_, _, _, value) = read_row("R01\twatchman\t10\t100\t80.0\t75.0")?;
        assert_eq!(saving(100.0, value), 20.0);
        assert_eq!(saving(value, 100.0), -25.0);
        Ok(())
    }
}
