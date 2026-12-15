//! Read-only plumbing for checking the synthetic repositories. Only
//! populate() writes to their freshly initialized local LFS caches.
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{ensure, Context, Result};

use crate::{git, lfs, output};

pub const GIT: &str = ".kk/repo/store/git";
pub type Map = BTreeMap<String, String>;

pub fn kk(args: &[&str]) -> Result<String> {
    output(Command::new("kk").arg("--ignore-working-copy").args(args))
}

pub fn rev(name: &str) -> Result<String> {
    let id = kk(&["log", "--no-graph", "-r", name, "-T", "commit_id"])?;
    ensure!(id.len() == 40, "expected one revision for {name}, got {id}");
    Ok(id)
}

fn mapping(data: &str) -> Result<Map> {
    let mut result = Map::new();
    for line in data.lines() {
        let (name, id) = line.split_once('\t').context("malformed mapping")?;
        ensure!(
            result.insert(name.into(), id.into()).is_none(),
            "duplicate {name}"
        );
    }
    Ok(result)
}

pub fn bookmarks() -> Result<Map> {
    // Diverged tracked bookmarks produce two rows. Verify both namespaces.
    let text = kk(&[
        "bookmark",
        "list",
        "--all-remotes",
        "-T",
        r#"if(remote,remote,"local") ++ "/" ++ name ++ "\t" ++ normal_target.commit_id() ++ "\n""#,
    ])?;
    let mut local = Map::new();
    let mut origin = Map::new();
    for (key, id) in mapping(&text)? {
        if let Some(name) = key.strip_prefix("origin/") {
            origin.insert(name.to_owned(), id);
        } else {
            let name = key.strip_prefix("local/").context("unknown remote")?;
            local.insert(name.to_owned(), id);
        }
    }
    ensure!(origin == expected_bookmarks()?, "origin bookmark drift");
    Ok(local)
}

pub fn expected_bookmarks() -> Result<Map> {
    mapping(&git(
        "../origins/parent",
        &[
            "for-each-ref",
            "--format=%(refname:short)%09%(objectname)",
            "refs/heads/",
        ],
    )?)
}

pub fn links(repo: impl AsRef<Path>, commit: &str) -> Result<Map> {
    let entries = git(repo, &["ls-tree", "-r", commit, "modules", "nested"])?;
    let mut result = Map::new();
    for line in entries.lines() {
        let (meta, path) = line.split_once('\t').context("bad tree entry")?;
        let id = meta
            .strip_prefix("160000 commit ")
            .context("expected gitlink")?;
        result.insert(path.into(), id.into());
    }
    Ok(result)
}

pub fn unchanged() -> Result<()> {
    let head = rev("@")?;
    let main = fs::read_to_string("../main-tree")?;
    ensure!(
        git(GIT, &["rev-parse", &format!("{head}^{{tree}}")])? == main,
        "tree drift at {head}"
    );
    Ok(())
}

pub fn cache(store: &Path, oid: &str) -> PathBuf {
    store
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid)
}

// Verify every small file or LFS pointer in one batch per backing store.
pub fn blobs(store: &Path, pin: &str, contents: &Map) -> Result<()> {
    let mut child = Command::new("git")
        .current_dir(store)
        .args(["--git-dir=.", "cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("cat-file stdin")?;
    let out = std::thread::scope(|scope| -> Result<_> {
        let writer = scope.spawn(move || -> Result<()> {
            for path in contents.keys() {
                writeln!(stdin, "{pin}:{path}")?;
            }
            drop(stdin);
            Ok(())
        });
        let result = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("cat-file writer failed"))??;
        Ok(result)
    })?;
    ensure!(out.status.success(), "cat-file failed");
    let mut data = &out.stdout[..];
    for (path, expected) in contents {
        let offset = data
            .iter()
            .position(|b| *b == b'\n')
            .context("truncated cat-file result")?;
        let header = std::str::from_utf8(&data[..offset])?;
        ensure!(
            header.ends_with(&format!(" blob {}", expected.len())),
            "{store:?} {path}: {header}"
        );
        data = data[offset + 1..]
            .strip_prefix(expected.as_bytes())
            .with_context(|| format!("wrong recorded bytes {store:?} {pin}:{path}"))?
            .strip_prefix(b"\n")
            .context("missing separator")?;
    }
    ensure!(data.is_empty(), "unexpected extra blobs");
    Ok(())
}

pub struct Stores(BTreeMap<String, PathBuf>);

impl Stores {
    pub fn discover() -> Result<Self> {
        let mut paths = BTreeMap::from([("parent".to_owned(), PathBuf::from(GIT))]);
        for entry in fs::read_dir(".kk/repo/submodules/objects")? {
            let store = entry?.path().join("store/git");
            let config = fs::read_to_string(store.join("config"))?;
            let url = config
                .lines()
                .find_map(|line| line.trim().strip_prefix("url = "))
                .with_context(|| format!("missing module URL {store:?}"))?;
            let name = url.rsplit('/').next().context("empty url")?;
            ensure!(
                name.starts_with("child") || name.starts_with("leaf"),
                "{url}"
            );
            ensure!(
                paths.insert(name.to_owned(), store).is_none(),
                "duplicate module {name}"
            );
        }
        ensure!(paths.len() == 257, "{} stores loaded", paths.len());
        Ok(Self(paths))
    }

    pub fn get(&self, name: &str) -> Result<&Path> {
        self.0
            .get(name)
            .map(PathBuf::as_path)
            .with_context(|| format!("unknown store {name}"))
    }

    pub fn visit(&self, populate: bool) -> Result<()> {
        let pins = mapping(&fs::read_to_string("../origins.tsv")?)?;
        let parent = rev("@")?;
        let direct = links(GIT, &parent)?;
        ensure!(
            direct.len() == lfs::MODULES && pins.len() == 257,
            "missing module"
        );
        for i in 0..lfs::MODULES {
            let name = format!("child{i:03}");
            let child = &pins[&name];
            ensure!(
                direct.get(&lfs::module_path(i)) == Some(child),
                "pin {name}"
            );
            let leaf = links(self.get(&name)?, child)?;
            ensure!(
                leaf.get("nested") == Some(&pins[&format!("leaf{i:03}")]),
                "nested pin {name}"
            );
        }

        let mut files = BTreeMap::<String, Map>::new();
        let manifest = fs::read_to_string("../lfs.tsv")?;
        let mut total = 0;
        let mut real = 0;
        for (id, row) in manifest.lines().enumerate() {
            let fields: Vec<_> = row.split('\t').collect();
            let [num, size, hash, state, path] = fields[..] else {
                anyhow::bail!("bad manifest")
            };
            let len = lfs::size(id);
            ensure!(
                num == id.to_string() && size == len.to_string() && hash.len() == 64,
                "id {id}"
            );
            ensure!(
                path == format!("{}{}", lfs::placement(id), lfs::path(id)),
                "path {id}"
            );
            let owner = lfs::owner(id);
            let object = cache(self.get(&owner)?, hash);
            let pointer = lfs::pointer(hash, len);
            if lfs::present(id) {
                ensure!(state == "present", "unexpected state {path}");
                let staged = PathBuf::from(format!("../pool/{}/{id}", &hash[..2]));
                if populate && staged.try_exists()? {
                    fs::create_dir_all(object.parent().context("invalid cache path")?)?;
                    if object.try_exists()? {
                        ensure!(
                            lfs::digest(&fs::read(&object)?) == hash,
                            "bad existing payload"
                        );
                        fs::remove_file(&staged)?;
                    } else {
                        fs::rename(&staged, &object)?;
                    }
                }
                let payload = fs::read(&object).with_context(|| format!("cache {object:?}"))?;
                ensure!(
                    payload.len() == len && lfs::digest(&payload) == hash,
                    "cache {path}"
                );
                let disk = fs::read(path).with_context(|| format!("working file {path}"))?;
                if populate && disk == pointer.as_bytes() {
                    fs::write(path, &payload)?;
                } else {
                    ensure!(disk == payload, "wrong materialized file {path}");
                }
                real += 1;
            } else {
                ensure!(
                    state == "missing" && !object.try_exists()?,
                    "expected cache miss {path}"
                );
                ensure!(fs::read(path)? == pointer.as_bytes(), "lost pointer {path}");
            }
            files
                .entry(owner)
                .or_default()
                .insert(lfs::path(id), pointer);
            total += len;
        }
        ensure!(
            files.values().map(Map::len).sum::<usize>() == 200_000
                && real == 160_000
                && total == 32usize << 30,
            "LFS inventory mismatch"
        );
        for (name, map) in files {
            let pin = if name == "parent" {
                &parent
            } else {
                &pins[&name]
            };
            blobs(self.get(&name)?, pin, &map)?;
        }
        println!(
            "200000 pointers, {real} payloads, 40000 missing, {total} logical bytes, 256 gitlinks"
        );
        Ok(())
    }
}

pub fn audit(populate: bool) -> Result<()> {
    let expected = expected_bookmarks()?;
    ensure!(
        expected.len() == 22 && bookmarks()? == expected,
        "bookmark mismatch"
    );
    let tree = git(
        GIT,
        &["rev-parse", &format!("{}^{{tree}}", expected["main"])],
    )?;
    if populate {
        fs::write("../main-tree", &tree)?;
    }
    unchanged()?;
    Stores::discover()?.visit(populate)?;
    let status = kk(&["submodule", "list", "--recursive"])?;
    ensure!(status.lines().count() == 256, "missing module statuses");
    for row in status.lines() {
        let fields = row.split_whitespace().collect::<Vec<_>>();
        ensure!(fields.len() == 6 && fields[2..4] == fields[4..6], "{row}");
    }
    println!("tree {tree}, 22 bookmarks restored");
    Ok(())
}
