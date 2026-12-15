//! Deterministic Git transport fixtures for a single KK working copy.
//! Uses only local file:// URLs. Branch parents, timestamps and messages
//! are independent of the build machine and of the fixture directory.
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::process::{ChildStdin, Command, Stdio};

use anyhow::{ensure, Context, Result};

use crate::{git, lfs};

type Stream = BufWriter<ChildStdin>;

fn seed(name: &str, fill: impl FnOnce(&mut Stream) -> Result<()>) -> Result<String> {
    let dir = format!("origins/{name}");
    fs::create_dir(&dir)?;
    git(
        &dir,
        &["init", "--bare", "-b", "main", "--object-format=sha1"],
    )?;
    let mut importer = Command::new("git")
        .current_dir(&dir)
        .args(["fast-import", "--quiet", "--date-format=raw"])
        .stdin(Stdio::piped())
        .spawn()?;
    let mut w = BufWriter::new(importer.stdin.take().context("fast-import stdin")?);
    let result = fill(&mut w).and_then(|_| {
        writeln!(w, "done")?;
        w.flush()?;
        Ok(())
    });
    drop(w);
    let status = importer.wait()?;
    result?;
    ensure!(status.success(), "{name}: git fast-import failed");
    git(dir, &["rev-parse", "--verify", "HEAD"])
}

fn file(w: &mut Stream, path: &str, text: &str) -> Result<()> {
    writeln!(w, "M 100644 inline {path}\ndata {}\n{text}", text.len())?;
    Ok(())
}

fn begin(w: &mut Stream, name: &str, mark: usize, parent: usize, side: usize) -> Result<()> {
    let subject = format!("{name}-{mark}");
    writeln!(w, "commit refs/heads/{name}\nmark :{mark}")?;
    writeln!(
        w,
        "committer Benchmark <kk@example.invalid> {} +0000",
        1_600_000_000 + mark
    )?;
    writeln!(w, "data {}\n{subject}", subject.len())?;
    if parent != 0 {
        writeln!(w, "from :{parent}")?;
    }
    if side != 0 {
        writeln!(w, "merge :{side}")?;
    }
    Ok(())
}

pub fn ordinary(i: usize) -> String {
    format!("src/d{:04}/f{i:06}", i % 1000)
}

fn initial(
    w: &mut Stream,
    name: &str,
    count: usize,
    hashes: &[String],
    ids: impl Iterator<Item = usize>,
) -> Result<()> {
    begin(w, name, 1, 0, 0)?;
    file(w, ".gitattributes", lfs::ATTR)?;
    for i in 0..count {
        file(
            w,
            &ordinary(i),
            &format!("seed-1214-{i}\n{}", "base\n".repeat(20)),
        )?;
    }
    for id in ids {
        file(w, &lfs::path(id), &lfs::pointer(&hashes[id], lfs::size(id)))?;
    }
    Ok(())
}

fn link(w: &mut Stream, config: &mut String, path: &str, source: &str, id: &str) -> Result<()> {
    config.push_str(&format!(
        "[submodule \"{source}\"]\n\tpath = {path}\n\turl = ../{source}\n"
    ));
    writeln!(w, "M 160000 {id} {path}")?;
    Ok(())
}

struct History {
    count: usize,
    merges: usize,
    empty_percent: usize,
    lag: usize,
}

impl History {
    fn write(&self, w: &mut Stream, name: &str, seq: &mut usize, base: usize) -> Result<usize> {
        let mut history = Vec::new();
        let mut tip = base;
        let mut merged = 0;
        let steps = self.count - self.merges;
        for i in 0..steps {
            let mut side = 0;
            // The slot rotation is longer than the widest fork so replaying
            // this side edit on top of the first parent is conflict-free.
            let slot = format!("lanes/{name}/{}", merged % 256);
            if (i + 1) * self.merges / steps > merged {
                let fork = history[history.len().saturating_sub(self.lag)];
                *seq += 1;
                side = *seq;
                begin(w, name, side, fork, 0)?;
                file(w, &slot, &side.to_string())?;
                writeln!(w)?;
                merged += 1;
            }
            *seq += 1;
            begin(w, name, *seq, tip, side)?;
            if side == 0 {
                file(w, &format!("edits/{name}"), &seq.to_string())?;
                if name == "L10" {
                    let id = 300 + i % 100;
                    let bytes = lfs::bytes(id, *seq as u64);
                    file(
                        w,
                        &lfs::path(id),
                        &lfs::pointer(&lfs::digest(&bytes), bytes.len()),
                    )?;
                }
            } else {
                file(w, &slot, &side.to_string())?;
                if (merged * 37 + 14) % 100 >= self.empty_percent {
                    file(w, &format!("extra/{name}"), &seq.to_string())?;
                }
            }
            writeln!(w)?;
            tip = *seq;
            history.push(tip);
        }
        ensure!(merged == self.merges, "merge count mismatch");
        Ok(tip)
    }
}

fn payloads() -> Result<Vec<String>> {
    fs::create_dir("pool")?;
    let mut manifest = BufWriter::new(File::create("lfs.tsv")?);
    let mut hashes = Vec::with_capacity(lfs::COUNT);
    for id in 0..lfs::COUNT {
        let bytes = lfs::bytes(id, 0);
        let hash = lfs::digest(&bytes);
        let state = if lfs::present(id) {
            let dir = format!("pool/{}", &hash[..2]);
            fs::create_dir_all(&dir)?;
            // One staging entry per path, not per unique object.
            fs::write(format!("{dir}/{id}"), &bytes)?;
            "present"
        } else {
            "missing"
        };
        writeln!(
            manifest,
            "{id}\t{}\t{hash}\t{state}\t{}{}",
            bytes.len(),
            lfs::placement(id),
            lfs::path(id)
        )?;
        hashes.push(hash);
    }
    manifest.flush()?;
    Ok(hashes)
}

pub fn generate() -> Result<()> {
    fs::create_dir("origins")?;
    let hashes = payloads()?;
    let mut pins = Vec::new();
    let mut refs = BufWriter::new(File::create("origins.tsv")?);
    for index in 0..lfs::MODULES {
        let leaf = format!("leaf{index:03}");
        let leaf_id = seed(&leaf, |w| {
            initial(
                w,
                "main",
                20,
                &hashes,
                (180_000 + index..lfs::COUNT).step_by(lfs::MODULES),
            )?;
            writeln!(w)?;
            Ok(())
        })?;
        writeln!(refs, "{leaf}\t{leaf_id}")?;
        let child = format!("child{index:03}");
        let pin = seed(&child, |w| {
            initial(
                w,
                "main",
                5000,
                &hashes,
                (100_000 + index..180_000).step_by(lfs::MODULES),
            )?;
            let mut config = String::new();
            link(w, &mut config, "nested", &leaf, &leaf_id)?;
            file(w, ".gitmodules", &config)?;
            writeln!(w)?;
            begin(w, "main", 2, 1, 0)?;
            file(w, "version", "2")?;
            writeln!(w)?;
            begin(w, "main", 3, 2, 0)?;
            writeln!(w)?;
            Ok(())
        })?;
        writeln!(refs, "{child}\t{pin}")?;
        pins.push(pin);
    }
    let old = git("origins/child000", &["rev-parse", "HEAD~~"])?;
    let main = seed("parent", |w| {
        initial(w, "main", 500_000, &hashes, 0..100_000)?;
        let mut config = String::new();
        for (index, pin) in pins.iter().enumerate() {
            link(
                w,
                &mut config,
                &lfs::module_path(index),
                &format!("child{index:03}"),
                pin,
            )?;
        }
        file(w, ".gitmodules", &config)?;
        file(w, ".watchmanconfig", "{}")?;
        writeln!(w)?;

        let mut seq = 1;
        let base = History {
            count: 499_999,
            merges: 200_000,
            empty_percent: 95,
            lag: 16,
        }
        .write(w, "main", &mut seq, 1)?;
        for branch in ["dest", "same", "pins"] {
            seq += 1;
            begin(w, branch, seq, base, 0)?;
            if branch == "dest" {
                file(w, "destination", "changed")?;
            }
            if branch == "pins" {
                writeln!(w, "M 160000 {old} modules/child000")?;
            }
            writeln!(w)?;
        }
        for (name, count, merges, empty_percent, lag) in [
            ("R01", 100, 40, 95, 16),
            ("R02", 1000, 400, 95, 16),
            ("R03", 10000, 4000, 95, 16),
            ("R04", 1000, 0, 0, 16),
            ("R05", 1000, 400, 100, 16),
            ("R06", 1000, 400, 0, 16),
            ("R09", 1000, 400, 100, 1),
            ("R10", 1000, 400, 100, 200),
            ("L10", 1000, 400, 95, 16),
        ] {
            let start = seq + 1;
            History {
                count,
                merges,
                empty_percent,
                lag,
            }
            .write(w, name, &mut seq, base)?;
            writeln!(w, "reset refs/heads/start{name}\nfrom :{start}\n")?;
        }
        Ok(())
    })?;
    writeln!(refs, "parent\t{main}")?;
    refs.flush()?;
    ensure!(
        git("origins/parent", &["rev-list", "--count", "main"])? == "500000",
        "main count"
    );
    ensure!(
        git(
            "origins/parent",
            &["rev-list", "--count", "--merges", "main"]
        )? == "200000",
        "merge count"
    );
    println!("main {main}");
    Ok(())
}
