use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{bail, ensure, Context, Result};

use crate::store::{self, Map, Stores, GIT};
use crate::{fixture, git, lfs};

const ATTRIBUTE_RULE: &str = "assets/**/*.bin filter=lfs diff=lfs merge=lfs -text\n";

fn small() -> impl Iterator<Item = usize> {
    (3000..100_000)
        .filter(|&id| lfs::present(id) && id % 1000 >= 300)
        .take(1000)
}

fn module_files() -> Vec<usize> {
    let mut ids = Vec::new();
    for start in [100_000, 180_000] {
        for i in 0..lfs::MODULES {
            let id = (start + i..start + 10_000)
                .step_by(lfs::MODULES)
                .find(|&id| lfs::present(id) && id % 1000 >= 300)
                .expect("fixed module distribution has a small materialized file");
            ids.push(id);
        }
    }
    ids
}

pub fn checkout_files() -> Vec<usize> {
    small().take(744).chain(module_files()).collect()
}

fn edits(case: &str) -> Vec<usize> {
    match case {
        "L03" => vec![1000],
        "L04" | "L05" => small().collect(),
        "L08" => module_files(),
        _ => vec![],
    }
}

pub fn work_path(id: usize) -> String {
    format!("{}{}", lfs::placement(id), lfs::path(id))
}

fn plain(case: &str) -> usize {
    match case {
        "S02" | "S04" => 1,
        "S03" => 1000,
        "S05" => lfs::MODULES,
        _ => 0,
    }
}

fn data(case: &str, seq: u64, i: usize) -> String {
    format!("{case}-{seq}-{i}\n")
}

fn path_for(case: &str, id: usize) -> String {
    if case == "L05" {
        format!("assets/added/{id:06}.bin")
    } else {
        lfs::path(id)
    }
}

fn module_edit(case: &str) -> bool {
    matches!(case, "S04" | "S05")
}

fn touch(id: usize) -> Result<()> {
    fs::File::options()
        .write(true)
        .open(work_path(id))?
        .set_modified(SystemTime::now())?;
    Ok(())
}

fn require_fixture() -> Result<()> {
    ensure!(
        Path::new("../fingerprint").is_file() && Path::new("../main-tree").is_file(),
        "not a fixture"
    );
    store::unchanged()
}

// Restoring the logical tree can recreate a deleted LFS file as a pointer.
// Only materialize a canonical pointer with a verified original cache entry.
pub fn restore_files(case: &str) -> Result<()> {
    require_fixture()?;
    let stores = Stores::discover()?;
    let mut count = 0;
    for id in edits(case) {
        let path = work_path(id);
        let original = lfs::bytes(id, 0);
        let disk = fs::read(&path)?;
        if case == "L05" {
            ensure!(
                !Path::new(&path_for(case, id)).try_exists()?,
                "extra file {id}"
            );
        }
        if disk == original {
            continue;
        }
        let oid = lfs::digest(&original);
        ensure!(
            disk == lfs::pointer(&oid, original.len()).as_bytes(),
            "unexpected restored file {path}"
        );
        let cached = fs::read(store::cache(stores.get(&lfs::owner(id))?, &oid))?;
        ensure!(cached == original, "wrong restored cache {path}");
        fs::write(&path, cached)?;
        ensure!(fs::read(&path)? == original, "failed to materialize {path}");
        count += 1;
    }
    println!("Restored {count} cached files from canonical pointers.");
    Ok(())
}

pub fn prepare(case: &str, seq: u64) -> Result<()> {
    require_fixture()?;
    match case {
        "S02" | "S03" | "S04" | "S05" => {
            for i in 0..plain(case) {
                let path = if module_edit(case) {
                    format!("{}/{}", lfs::module_path(i), fixture::ordinary(0))
                } else {
                    fixture::ordinary(i)
                };
                ensure!(Path::new(&path).is_file(), "missing {path}");
                fs::write(path, data(case, seq, i))?;
            }
        }
        "L02" => {
            for id in small() {
                touch(id)?;
            }
        }
        "L03" | "L04" | "L05" | "L08" => {
            if case == "L05" {
                fs::create_dir_all("assets/added")?;
            }
            for id in edits(case) {
                ensure!(
                    fs::read(work_path(id))? == lfs::bytes(id, 0),
                    "unexpected original content for {id}"
                );
                if case == "L05" {
                    fs::remove_file(lfs::path(id))?;
                }
                let path = format!("{}{}", lfs::placement(id), path_for(case, id));
                fs::write(path, lfs::bytes(id, seq))?;
            }
        }
        "L06" => {
            let mut files = Vec::new();
            for id in checkout_files() {
                let path = work_path(id);
                let bytes = fs::read(&path)?;
                ensure!(bytes == lfs::bytes(id, 0), "unexpected file {path}");
                files.push((path, lfs::pointer(&lfs::digest(&bytes), bytes.len())));
            }
            ensure!(files.len() == 1000, "checkout requires exactly 1000 paths");
            for (path, pointer) in files {
                fs::write(&path, pointer)?;
                println!("{path}");
            }
        }
        "L07" => {
            for id in (0..lfs::COUNT).filter(|&id| !lfs::present(id)) {
                touch(id)?;
            }
        }
        "L09" => fs::write(".gitattributes", format!("{}{ATTRIBUTE_RULE}", lfs::ATTR))?,
        _ => bail!("unknown edit {case}"),
    }
    Ok(())
}

fn changed_paths(repo: &Path, before: &str, after: &str) -> Result<BTreeSet<String>> {
    let diff = git(
        repo,
        &["diff", "--no-renames", "--name-only", before, after],
    )?;
    Ok(diff.lines().map(str::to_owned).collect())
}

fn check_edits(case: &str, seq: u64, head: &str) -> Result<()> {
    let main = store::rev("main")?;
    let mut expected = BTreeMap::<String, Map>::new();
    let root = Path::new(GIT);
    let mut paths = BTreeSet::new();
    for i in 0..plain(case) {
        let (name, path) = if module_edit(case) {
            (format!("child{i:03}"), fixture::ordinary(0))
        } else {
            ("parent".to_owned(), fixture::ordinary(i))
        };
        expected
            .entry(name)
            .or_default()
            .insert(path, data(case, seq, i));
    }
    if case == "L09" {
        expected.entry("parent".into()).or_default().insert(
            ".gitattributes".into(),
            format!("{}{ATTRIBUTE_RULE}", lfs::ATTR),
        );
    }
    let stores = Stores::discover()?;
    for id in edits(case) {
        let name = lfs::owner(id);
        let path = path_for(case, id);
        let bytes = lfs::bytes(id, seq);
        let oid = lfs::digest(&bytes);
        ensure!(
            fs::read(store::cache(stores.get(&name)?, &oid))? == bytes,
            "wrong cache {id}"
        );
        ensure!(
            fs::read(format!("{}{path}", lfs::placement(id)))? == bytes,
            "wrong content {id}"
        );
        expected
            .entry(name)
            .or_default()
            .insert(path, lfs::pointer(&oid, bytes.len()));
        if case == "L05" {
            ensure!(
                !Path::new(&lfs::path(id)).try_exists()?,
                "delete not applied"
            );
            paths.insert(lfs::path(id));
        }
    }

    if let Some(map) = expected.remove("parent") {
        paths.extend(map.keys().cloned());
        store::blobs(root, head, &map)?;
    }

    if !expected.is_empty() {
        let pins = store::links(root, head)?;
        let old = store::links(root, &main)?;
        for (i, path) in (0..lfs::MODULES).map(lfs::module_path).enumerate() {
            let child = format!("child{i:03}");
            let leaf = format!("leaf{i:03}");
            let child_files = expected.remove(&child);
            let leaf_files = expected.remove(&leaf);
            if child_files.is_none() && leaf_files.is_none() {
                continue;
            }
            paths.insert(path.clone());
            let repo = stores.get(&child)?;
            let mut changes = BTreeSet::new();
            if let Some(map) = child_files {
                changes.extend(map.keys().cloned());
                store::blobs(repo, &pins[&path], &map)?;
            }
            if let Some(map) = leaf_files {
                changes.insert("nested".to_owned());
                let leaf_pin = &store::links(repo, &pins[&path])?["nested"];
                let old_leaf = &store::links(repo, &old[&path])?["nested"];
                ensure!(
                    changed_paths(stores.get(&leaf)?, old_leaf, leaf_pin)?
                        == map.keys().cloned().collect(),
                    "{leaf} paths"
                );
                store::blobs(stores.get(&leaf)?, leaf_pin, &map)?;
            }
            ensure!(
                changed_paths(repo, &old[&path], &pins[&path])? == changes,
                "{path} paths"
            );
        }
    }
    ensure!(expected.is_empty(), "unverified paths");
    ensure!(
        changed_paths(root, &main, head)? == paths,
        "{case} changed wrong paths at {head}"
    );
    Ok(())
}

fn check_list(log: &str) -> Result<()> {
    // KK lists the current parent tree. audit() separately verifies the
    // other 100k pointers inside 256 child commits.
    let text = fs::read_to_string(log)?;
    let mut expected = Map::new();
    for line in fs::read_to_string("../lfs.tsv")?.lines().take(100_000) {
        let v: Vec<_> = line.split('\t').collect();
        expected.insert(v[4].into(), format!("{} {} {}", v[2], v[1], v[3]));
    }
    ensure!(expected.len() == 100_000, "expected 100k parent pointers");
    for line in text.lines() {
        let (fields, path) = line.rsplit_once(' ').context("list fields")?;
        ensure!(
            expected.remove(path).as_deref() == Some(fields),
            "bad list entry {line}"
        );
    }
    ensure!(expected.is_empty(), "missing LFS list entries");
    Ok(())
}

pub fn verify(case: &str, seq: u64, log: &str) -> Result<()> {
    match case {
        "L01" => check_list(log)?,
        "L06" => {
            let status = fs::read_to_string(Path::new(log).with_extension("err"))?;
            ensure!(
                status.trim() == "Materialized 1000 LFS files.",
                "unexpected LFS checkout summary or warning in {log}"
            );
            for id in checkout_files() {
                ensure!(
                    fs::read(work_path(id))? == lfs::bytes(id, 0),
                    "checkout failed {id}"
                );
            }
        }
        "L07" => {
            for row in fs::read_to_string("../lfs.tsv")?.lines() {
                let v: Vec<_> = row.split('\t').collect();
                if v[3] == "missing" {
                    ensure!(
                        fs::read(v[4])? == lfs::pointer(v[2], v[1].parse()?).as_bytes(),
                        "missing pointer {}",
                        v[4]
                    );
                }
            }
        }
        "S06" => {
            let desired = git("../origins/child000", &["rev-parse", "--verify", "HEAD~"])?;
            ensure!(
                git("../origins/child000", &["rev-parse", "HEAD^{tree}"])?
                    == git("../origins/child000", &["rev-parse", "HEAD~^{tree}"])?,
                "S06 must not change the child tree"
            );
            let head = store::rev("@")?;
            let path = lfs::module_path(0);
            ensure!(
                store::links(GIT, &head)?[&path] == desired,
                "wrong identical-tree pin"
            );
            ensure!(
                changed_paths(Path::new(GIT), &store::rev("main")?, &head)?
                    == BTreeSet::from([path]),
                "extra changes"
            );
            return Ok(());
        }
        "S02" | "S03" | "S04" | "S05" | "L03" | "L04" | "L05" | "L08" | "L09" => {
            return check_edits(case, seq, &store::rev("@")?);
        }
        "S07" => {
            let response = fs::read_to_string(Path::new(log).with_extension("watch"))?;
            let ok = response
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>();
            ensure!(
                ok.contains("\"watch-del\":true"),
                "watch was not reset: {response}"
            );
        }
        "L02" | "S01" | "after-writes" | "after-rebase" | "after-monitor" => {}
        _ => bail!("unknown sample {case}"),
    }
    store::unchanged()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_exercises_all_modules() {
        let ids = checkout_files();
        assert_eq!(ids.len(), 1000);
        assert_eq!(
            ids.iter()
                .map(|&i| lfs::owner(i))
                .collect::<BTreeSet<_>>()
                .len(),
            257
        );
        assert!(ids.iter().all(|&id| lfs::present(id)));
    }
}
