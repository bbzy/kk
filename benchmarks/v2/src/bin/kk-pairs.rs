//! Check the balanced S02 runs and export only snapshot times. No KK or fixture required.
use std::fmt::Write;
use std::fs;

use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};

const CASES: [&str; 3] = ["restored", "continuous", "path"];
const VERSIONS: [&str; 2] = ["control", "candidate"];
const ORDER: [&str; 8] = ["AB", "BA", "BA", "AB", "BA", "AB", "AB", "BA"];
const REVISIONS: [&str; 2] = [
    "c2ed28dd86e2ace8a66bdeab95d0d16162996285",
    "a770de364f77078f7b825c992de1141ab262809b",
];

#[derive(Clone, Copy, Debug)]
struct Sample {
    ms: f64,
    cpu: f64,
    rss: f64,
    read: f64,
    written: f64,
}

fn median(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(f64::total_cmp);
    (xs[(xs.len() - 1) / 2] + xs[xs.len() / 2]) / 2.0
}

fn latency(samples: &[Sample]) -> f64 {
    median(samples.iter().map(|v| v.ms).collect())
}

fn summarize(case: &str, version: &str, samples: &[Sample], out: &mut String) -> Result<()> {
    let mut wall: Vec<_> = samples.iter().map(|s| s.ms).collect();
    wall.sort_by(f64::total_cmp);
    let n = wall.len();
    let p95 = wall[(95 * n).div_ceil(100) - 1];
    let mean = wall.iter().sum::<f64>() / n as f64;
    let cpu = median(samples.iter().map(|s| s.cpu).collect());
    let rss = median(samples.iter().map(|s| s.rss).collect());
    let read: f64 = samples.iter().map(|s| s.read).sum();
    let written: f64 = samples.iter().map(|s| s.written).sum();
    writeln!(
        out,
        "{case}\t{version}\t{n}\t{:.3}\t{p95:.3}\t{mean:.3}\t{:.3}\t{:.3}\t{cpu:.3}\t{rss}\t{read}\t{written}",
        latency(samples), wall[0], wall[n - 1]
    )?;
    Ok(())
}

fn parse(row: &str, case: &str, pair: usize, variant: usize, seq: usize) -> Result<Sample> {
    let f: Vec<_> = row.split('\t').collect();
    ensure!(
        f.len() == 16
            && f[0] == case
            && f[1].parse::<usize>()? == pair
            && f[2] == VERSIONS[variant]
            && f[3] == REVISIONS[variant]
            && f[4] == "S02"
            && f[5] == "watchman"
            && f[6].parse::<usize>()? == seq,
        "unexpected group, program, mode or sample index: {row}"
    );
    let v: Vec<f64> = f[7..].iter().map(|s| s.parse()).collect::<Result<_, _>>()?;
    ensure!(
        v[0] > 0.0 && v.iter().all(|n| n.is_finite() && *n >= 0.0),
        "invalid sample"
    );
    Ok(Sample {
        ms: v[0] / 1000.0,
        cpu: v[2] + v[3],
        rss: v[4],
        read: v[5],
        written: v[6],
    })
}

fn report(raw: &str) -> Result<(String, String)> {
    let mut rows = raw.lines();
    let mut groups = vec![vec![[Vec::new(), Vec::new()]; 8]; 3];
    for pass in 0..2 {
        for (i, order) in ORDER.iter().enumerate() {
            let cases: &[usize] = match (pass, i % 2) {
                (0, 0) => &[0, 1],
                (0, _) => &[1, 0],
                _ => &[2],
            };
            for &case in cases {
                for version in order.bytes() {
                    let variant = usize::from(version == b'B');
                    for seq in 0..12 {
                        let line = rows.next().context("incomplete pair")?;
                        let s = parse(line, CASES[case], i + 1, variant, seq)?;
                        groups[case][i][variant].push(s);
                    }
                }
            }
        }
    }
    ensure!(rows.next().is_none(), "unexpected extra samples");
    let mut summary = String::from("scenario\tversion\tn\tmedian_ms\tp95_ms\tmean_ms\tmin_ms\tmax_ms\tcpu_median_s\tmaxrss_median_kib\tread_blocks_sum\twritten_blocks_sum\n");
    let mut pairs = String::from("scenario\tpair\torder\t2026-12-17_c2ed28dd_ms\t2026-12-17_a770de36_ms\t2026-12-17_B_minus_A_ms\t2026-12-17_saved_pct\n");
    for (case, runs) in CASES.into_iter().zip(groups) {
        for (i, [control, candidate]) in runs.iter().enumerate() {
            let a = latency(&control[2..]);
            let b = latency(&candidate[2..]);
            writeln!(
                pairs,
                "{case}\t{}\t{}\t{a:.3}\t{b:.3}\t{:.3}\t{:.3}",
                i + 1,
                ORDER[i],
                b - a,
                100.0 * (a - b) / a
            )?;
        }
        for (v, version) in VERSIONS.into_iter().enumerate() {
            let first: Vec<_> = runs.iter().map(|p| p[v][0]).collect();
            let samples: Vec<_> = runs.iter().flat_map(|p| &p[v][2..]).copied().collect();
            summarize(&format!("{case}-first"), version, &first, &mut summary)?;
            summarize(case, version, &samples, &mut summary)?;
        }
    }
    Ok((pairs, summary))
}

fn main() -> Result<()> {
    let raw = fs::read_to_string("paired/samples.tsv")?;
    let expected = fs::read_to_string("paired/validated")?;
    let digest = format!("{:x}", Sha256::digest(raw.as_bytes()));
    ensure!(
        expected.split_whitespace().next() == Some(&digest),
        "invalid paired sample digest"
    );
    let (pairs, summary) = report(&raw)?;
    fs::write("paired/pairs.tsv", pairs)?;
    fs::write("paired/summary.tsv", summary)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<String> {
        let mut raw = String::new();
        for cases in [&["restored", "continuous"][..], &["path"]] {
            for pair in 1..=8 {
                let mut order = cases.to_vec();
                if pair % 2 == 0 {
                    order.reverse();
                }
                for case in order {
                    let versions = if [1, 4, 6, 7].contains(&pair) {
                        [0, 1]
                    } else {
                        [1, 0]
                    };
                    for v in versions {
                        for i in 0..12 {
                            let us = if i < 2 { 999_000 } else { (i - 1 + v) * 1000 };
                            writeln!(
                                raw, "{case}\t{pair}\t{}\t{}\tS02\twatchman\t{i}\t{us}\t0\t1\t2\t3\t4\t5\t6\t7",
                                VERSIONS[v], REVISIONS[v]
                            )?;
                        }
                    }
                }
            }
        }
        Ok(raw)
    }

    #[test]
    fn excludes_warmups_and_keeps_regressions() -> Result<()> {
        let (pairs, summary) = report(&fixture()?)?;
        assert_eq!(pairs.lines().count(), 25);
        assert!(pairs.contains("path\t2\tBA\t5.500\t6.500\t1.000\t-18.182"));
        assert!(summary.contains("continuous\tcontrol\t80\t5.500\t10.000"));
        assert!(summary.contains("restored-first\tcandidate\t8\t999.000"));
        Ok(())
    }

    #[test]
    fn rejects_incomplete_reordered_or_damaged_input() -> Result<()> {
        let raw = fixture()?;
        assert!(report(raw.trim_end().rsplit_once('\n').unwrap().0).is_err());
        assert!(report(&format!("{raw}{raw}")).is_err());
        assert!(report(&raw.replacen("control", "candidate", 1)).is_err());
        assert!(report(&raw.replacen("999000", "NaN", 1)).is_err());
        assert!(report(&raw.replacen("watchman\t1\t", "watchman\t0\t", 1)).is_err());
        Ok(())
    }
}
