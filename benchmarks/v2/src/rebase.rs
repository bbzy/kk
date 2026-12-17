use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};

use crate::git;
use crate::store::{self, GIT};

#[derive(Debug, Eq, PartialEq)]
struct Graph {
    // Synthetic subjects are unique and survive a change of object ID.
    parents: BTreeMap<String, Vec<String>>,
    first: String,
}

fn graph(repo: &str, base: &str, head: &str) -> Result<Graph> {
    let text = git(
        repo,
        &["log", "--format=%H %s %P", &format!("{base}..{head}")],
    )?;
    let mut subjects = BTreeMap::from([(base, "BASE")]);
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let id = words.next().context("missing object")?;
        let name = words.next().context("missing subject")?;
        ensure!(subjects.insert(id, name).is_none(), "duplicate object");
    }
    let mut parents = BTreeMap::new();
    let mut first = None;
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let id = words.next().context("missing ID")?;
        let name = words.next().context("missing name")?;
        let mut edges = Vec::new();
        for parent in words {
            let label = subjects.get(parent).context("external parent edge")?;
            if *label == "BASE" {
                ensure!(first.replace(name.to_owned()).is_none(), "multiple roots");
            }
            edges.push((*label).to_owned());
        }
        ensure!(
            parents.insert(name.to_owned(), edges).is_none(),
            "duplicate subject {id}"
        );
    }
    Ok(Graph {
        parents,
        first: first.context("no edge to destination")?,
    })
}

pub fn branch(case: &str) -> (&str, &str) {
    match case {
        "R07" => ("R02", "same"),
        "R08" => ("R02", "pins"),
        _ => (case, "dest"),
    }
}

pub fn verify(case: &str) -> Result<()> {
    let (name, target) = branch(case);
    let mut initial = store::expected_bookmarks()?;
    let current = store::bookmarks()?;
    let start = format!("start{name}");
    let tip = current.get(name).context("lost tip bookmark")?;
    let first = current.get(&start).context("lost source bookmark")?;
    let before = &initial[name];
    let dst = &initial[target];
    let original = graph("../origins/parent", &initial["main"], before)?;
    let actual = graph(GIT, dst, tip)?;
    let n = match name {
        "R01" => 100,
        "R03" => 10_000,
        _ => 1000,
    };
    ensure!(
        actual == original && actual.parents.len() == n,
        "{case}: topology"
    );
    ensure!(
        git(GIT, &["show", "-s", "--format=%s", first])? == original.first,
        "{case}: first"
    );
    ensure!(
        git(GIT, &["show", "-s", "--format=%P", first])? == *dst,
        "{case}: destination"
    );
    ensure!(
        store::kk(&[
            "log",
            "--no-graph",
            "-T",
            "commit_id",
            "-r",
            &format!("({target}..{name}) & conflicts()")
        ])?
        .is_empty(),
        "{case}: conflict"
    );
    let change = git(GIT, &["diff", "--no-renames", "--name-only", before, tip])?;
    let expected = match target {
        "dest" => "destination",
        "pins" => "modules/child000",
        _ => "",
    };
    ensure!(change == expected, "{case}: changed paths {change}");
    if !expected.is_empty() {
        let entry = |commit: &str| git(GIT, &["ls-tree", commit, expected]);
        ensure!(entry(tip)? == entry(dst)?, "{case}: destination entry");
    }
    if name == "L10" {
        let changed = git(GIT, &["diff", "--name-only", dst, tip, "--", "assets"])?;
        ensure!(
            changed.lines().count() == 100,
            "expected 100 final pointer changes"
        );
        let mut pointers = store::Map::new();
        for path in changed.lines() {
            let raw = git("../origins/parent", &["show", &format!("{before}:{path}")])?;
            ensure!(
                raw.starts_with("version https://git-lfs.github.com/spec/v1\noid sha256:"),
                "L10 pointer"
            );
            pointers.insert(path.to_owned(), raw + "\n");
        }
        store::blobs(GIT.as_ref(), tip, &pointers)?;
    }

    initial.insert(start, first.clone());
    initial.insert(name.to_owned(), tip.clone());
    ensure!(initial == current, "other bookmarks moved");
    store::unchanged()
}

pub fn inventory() -> Result<()> {
    for name in [
        "R01", "R02", "R03", "R04", "R05", "R06", "R09", "R10", "L10",
    ] {
        let count = |expr: &str| -> Result<usize> {
            Ok(store::kk(&["log", "--no-graph", "-T", "\"x\"", "-r", expr])?.len())
        };
        let range = format!("(start{name}::{name})");
        let n = count(&range)?;
        let merges = count(&format!("{range} & merges()"))?;
        let empty = count(&format!("{range} & merges() & empty()"))?;
        let conflicts = count(&format!("{range} & conflicts()"))?;
        let expected = match name {
            "R01" => (100, 40, 37),
            "R03" => (10_000, 4000, 3800),
            "R04" => (1000, 0, 0),
            "R05" | "R09" | "R10" => (1000, 400, 400),
            "R06" => (1000, 400, 0),
            _ => (1000, 400, 380),
        };
        println!("{name}\t{n}\t{merges}\t{empty}\t{conflicts}");
        ensure!(
            (n, merges, empty) == expected && conflicts == 0,
            "bad {name} inventory"
        );
    }
    Ok(())
}
