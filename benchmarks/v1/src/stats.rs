//! Tabular export. Rows in samples.tsv are published only after the
//! corresponding assertions and any required restoration have succeeded.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use anyhow::{ensure, Context, Result};

const CASES: &[&str] = &[
    "S01",
    "S02",
    "S03",
    "S04",
    "S05",
    "S06",
    "pin-switch",
    "S07",
    "R01",
    "R02",
    "R03",
    "R04",
    "R05",
    "R06",
    "R07",
    "R08",
    "R09",
    "R10",
    "L01",
    "L02",
    "L03",
    "L04",
    "L05",
    "L06",
    "L07",
    "L08",
    "L09",
    "L10",
    "after-writes",
    "after-rebase",
    "after-monitor",
];

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    (values[values.len() / 2] + values[(values.len() - 1) / 2]) / 2.0
}

pub(super) fn export(raw: &str, complete: bool) -> Result<(String, String)> {
    let mut groups = BTreeMap::<(&str, &str), Vec<Vec<f64>>>::new();
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        let case = fields.next().context("missing case")?;
        let mode = fields.next().context("missing backend")?;
        ensure!(
            CASES.contains(&case) && ["none", "watchman"].contains(&mode),
            "bad key {case}/{mode}"
        );
        ensure!(
            case != "S07" || mode == "watchman",
            "monitor rebuild needs watchman"
        );
        let index: usize = fields.next().context("sample index")?.parse()?;
        let group = groups.entry((case, mode)).or_default();
        ensure!(group.len() == index, "duplicate or skipped {line}");
        let mut values: Vec<f64> = fields.map(str::parse).collect::<Result<_, _>>()?;
        ensure!(
            values.len() == 9 && values.iter().all(|v| v.is_finite() && *v >= 0.0),
            "bad sample {line}"
        );
        values[0] /= 1000.0;
        group.push(values);
    }

    let mut table = String::from("case\tmode\tn\tfirst_ms\tmedian_ms\tmin_ms\tmax_ms\tuser_s\tsys_s\trss_kib\tread_blocks\twritten_blocks\tvoluntary\tinvoluntary\n");
    let mut md = String::from("| Case | Watchman off (ms) | Watchman on (ms) |\n|---|---:|---:|\n");
    for &case in CASES {
        write!(md, "| {case} |")?;
        let (skip, n) = if case == "R03" { (1, 3) } else { (2, 10) };
        for mode in ["none", "watchman"] {
            if case == "S07" && mode == "none" {
                md += " — |";
                continue;
            }
            let all = groups
                .get(&(case, mode))
                .map(Vec::as_slice)
                .unwrap_or_default();
            if all.len() != skip + n {
                ensure!(
                    !complete && all.len() < skip + n,
                    "{case}/{mode} has {} rows",
                    all.len()
                );
                md += " … |";
                continue;
            }
            let column = |i: usize| all[skip..].iter().map(|v| v[i]).collect::<Vec<_>>();
            let mut times = column(0);
            times.sort_by(f64::total_cmp);
            let mid = median(column(0));
            write!(md, " {mid:.2} |")?;
            write!(
                table,
                "{case}\t{mode}\t{n}\t{:.2}\t{mid:.2}\t{:.2}\t{:.2}",
                all[0][0],
                times[0],
                times[n - 1]
            )?;
            for i in 2..9 {
                write!(table, "\t{:.3}", median(column(i)))?;
            }
            table.push('\n');
        }
        md.push('\n');
    }
    Ok((table, md))
}

pub fn report() -> Result<()> {
    let raw = fs::read_to_string("results/samples.tsv")?;
    let complete = Path::new("results/validated").is_file();
    let (table, md) = export(&raw, complete)?;
    fs::write("results/timings.tsv", table)?;
    fs::write("results/table.md", &md)?;
    print!("{md}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_shortcuts() {
        assert!(export("", true).is_err());
        let row = "S01 none 0 11000 0 0 0 1 2 3 4 5\n";
        assert!(export(&row.repeat(2), false).is_err());
        assert_eq!(median(vec![9., 4., 1., 7.]), 5.5);
    }

    #[test]
    fn unprofiled_samples_exclude_warmup() -> Result<()> {
        let mut data = String::new();
        for i in 0..4 {
            writeln!(
                data,
                "R03 none {i} {} 0 0 0 1 2 3 4 5",
                [8000, 1000, 5000, 3000][i]
            )?;
        }
        assert!(export(&data, false)?
            .0
            .contains("R03\tnone\t3\t8.00\t3.00\t1.00\t5.00"));
        Ok(())
    }
}
