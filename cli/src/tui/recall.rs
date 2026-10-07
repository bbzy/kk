use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Write as _;
use std::path::PathBuf;

#[derive(Debug)]
struct History {
    entries: Vec<String>,
    pending: Vec<String>,
    seen: HashSet<String>,
    unique: bool,
}

#[derive(Debug)]
pub struct Histories {
    directory: PathBuf,
    histories: BTreeMap<String, History>,
}

impl Histories {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            histories: BTreeMap::new(),
        }
    }

    fn get(&mut self, key: &str, unique: bool) -> &mut History {
        let name = if key == "exec kk" { "exec jj" } else { key }.replace(' ', "_");
        self.histories.entry(name.clone()).or_insert_with(|| {
            let content = fs::read_to_string(self.directory.join(&name)).ok();
            let mut seen = HashSet::new();
            let entries = content
                .iter()
                .flat_map(|content| content.split('\n'))
                .filter(|line| !unique || seen.insert((*line).to_owned()))
                .map(str::to_owned)
                .collect();
            History {
                entries,
                pending: Vec::new(),
                seen,
                unique,
            }
        })
    }

    pub fn entries(&mut self, key: &str, unique: bool) -> Vec<String> {
        let history = self.get(key, unique);
        history
            .entries
            .iter()
            .chain(&history.pending)
            .cloned()
            .collect()
    }

    pub fn append(&mut self, key: &str, unique: bool, entry: String) {
        let history = self.get(key, unique);
        if !history.unique || history.seen.insert(entry.clone()) {
            history.pending.push(entry);
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        for (name, history) in &mut self.histories {
            let entries: Vec<_> = history
                .pending
                .iter()
                .filter(|entry| !entry.trim().is_empty())
                .collect();
            if entries.is_empty() {
                continue;
            }
            fs::create_dir_all(&self.directory)?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.directory.join(name))?;
            let mut content = String::new();
            for entry in entries {
                content.push_str(entry);
                content.push('\n');
            }
            file.write_all(content.as_bytes())?;
            history.entries.append(&mut history.pending);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kk_command_history_reuses_legacy_file_and_appends_without_overwriting_another_session() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("exec_jj");
        fs::write(&path, "log\nlog\n").unwrap();
        let mut first = Histories::new(directory.path().to_owned());
        let mut second = Histories::new(directory.path().to_owned());
        assert_eq!(first.entries("exec kk", true), ["log", ""]);
        second.append("exec kk", true, "diff".into());
        first.append("exec kk", true, "log".into());
        first.append("exec kk", true, "show".into());
        second.flush().unwrap();
        first.flush().unwrap();
        first.flush().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "log\nlog\ndiff\nshow\n");
        assert!(!directory.path().join("exec_kk").exists());
    }

    #[test]
    fn blank_entries_do_not_create_files_and_nonunique_history_retains_repeats() {
        let directory = tempfile::tempdir().unwrap();
        let mut histories = Histories::new(directory.path().join("nested"));
        histories.append("search", false, " ".into());
        histories.flush().unwrap();
        assert!(!directory.path().join("nested").exists());
        histories.append("search", false, "term".into());
        histories.append("search", false, "term".into());
        histories.flush().unwrap();
        assert_eq!(
            fs::read_to_string(directory.path().join("nested/search")).unwrap(),
            "term\nterm\n"
        );
    }
}
