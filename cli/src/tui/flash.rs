use std::collections::BTreeMap;
use std::time::Duration;
use std::time::Instant;

mod view;

#[derive(Clone, Debug)]
struct Entry {
    id: u64,
    command: String,
    text: String,
    error: Option<String>,
    expires: Option<Instant>,
}

#[derive(Debug)]
struct History {
    entries: Vec<Entry>,
    selected: usize,
}

struct DeferredFeedback {
    command: String,
    result: Result<String, String>,
    show: bool,
}

pub struct Flash {
    live: Vec<Entry>,
    completed: Vec<Entry>,
    pending: BTreeMap<u64, String>,
    deferred: Vec<DeferredFeedback>,
    history: Option<History>,
    next_id: u64,
    duration: Duration,
    spinner: usize,
    next_tick: Option<Instant>,
}

impl Flash {
    pub fn new(duration: Duration) -> Self {
        Self {
            live: Vec::new(),
            completed: Vec::new(),
            pending: BTreeMap::new(),
            deferred: Vec::new(),
            history: None,
            next_id: 0,
            duration,
            spinner: 0,
            next_tick: None,
        }
    }

    pub fn error(&mut self, error: impl Into<String>) {
        self.add(
            String::new(),
            String::new(),
            Some(error.into()),
            true,
            Instant::now(),
            true,
        );
    }

    pub fn message(&mut self, text: impl Into<String>, sticky: bool) {
        self.add(
            text.into(),
            String::new(),
            None,
            sticky,
            Instant::now(),
            true,
        );
    }

    fn add(
        &mut self,
        text: String,
        command: String,
        error: Option<String>,
        sticky: bool,
        now: Instant,
        show: bool,
    ) {
        let text = text.trim().to_owned();
        if text.is_empty() && command.is_empty() && error.is_none() {
            return;
        }
        self.next_id = self.next_id.wrapping_add(1);
        let expires =
            (!sticky && error.is_none() && !self.duration.is_zero()).then(|| now + self.duration);
        let entry = Entry {
            id: self.next_id,
            command,
            text,
            error,
            expires,
        };
        if !entry.command.is_empty() {
            self.completed.push(entry.clone());
            if self.completed.len() > 50 {
                self.completed.remove(0);
            }
        }
        if show {
            self.live.push(entry);
        }
    }

    pub fn running(&mut self, id: u64, command: String) {
        self.pending.insert(id, command);
    }

    pub fn finished(&mut self, id: u64, result: Result<String, String>) {
        if let Some(command) = self.pending.remove(&id) {
            self.publish(command, result, Instant::now(), true);
        }
    }

    pub fn defer_finished(&mut self, id: u64, result: Result<String, String>) {
        if let Some(command) = self.pending.remove(&id) {
            self.deferred.push(DeferredFeedback {
                command,
                result,
                show: true,
            });
        }
    }

    pub fn defer_error(&mut self, error: String) {
        self.deferred.push(DeferredFeedback {
            command: String::new(),
            result: Err(error),
            show: true,
        });
    }

    pub fn publish_deferred(&mut self) {
        let now = Instant::now();
        for feedback in std::mem::take(&mut self.deferred) {
            self.publish(feedback.command, feedback.result, now, feedback.show);
        }
    }

    fn publish(
        &mut self,
        command: String,
        result: Result<String, String>,
        now: Instant,
        show: bool,
    ) {
        let (text, error) = match result {
            Ok(text) => (text, None),
            Err(error) => (String::new(), Some(error)),
        };
        self.add(text, command, error, false, now, show);
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let previous = self.live.len();
        self.live
            .retain(|entry| entry.expires.is_none_or(|expires| expires > now));
        let mut changed = self.live.len() != previous;
        if self.pending.is_empty() {
            self.next_tick = None;
        } else if self.next_tick.is_none_or(|next| now >= next) {
            self.spinner = (self.spinner + 1) % 8;
            self.next_tick = Some(now + Duration::from_millis(100));
            changed = true;
        }
        changed
    }

    pub fn dismiss_error(&mut self, error: &str) {
        if let Some(command) = self.deferred.iter_mut().rev().find(|command| {
            command.show
                && command
                    .result
                    .as_ref()
                    .err()
                    .is_some_and(|text| text == error)
        }) {
            command.show = false;
            return;
        }

        if let Some(index) = self
            .live
            .iter()
            .rposition(|entry| entry.error.as_deref() == Some(error))
        {
            self.live.remove(index);
        }
    }

    pub fn dismiss_oldest(&mut self) {
        if !self.live.is_empty() {
            self.live.remove(0);
        }
    }

    pub fn history_open(&self) -> bool {
        self.history.is_some()
    }

    pub fn open_history(&mut self) {
        self.history = Some(History {
            entries: self.completed.clone(),
            selected: self.completed.len().saturating_sub(1),
        });
    }

    pub fn select(&mut self, index: usize) {
        if let Some(history) = &mut self.history {
            if index < history.entries.len() {
                history.selected = index;
            }
        }
    }

    pub fn action(&mut self, name: &str) -> bool {
        let Some(history) = &mut self.history else {
            return false;
        };
        match name {
            "command_history.close" | "ui.cancel" => self.history = None,
            "command_history.move_up" => {
                history.selected =
                    (history.selected + 1).min(history.entries.len().saturating_sub(1));
            }
            "command_history.move_down" => history.selected = history.selected.saturating_sub(1),
            "command_history.delete_selected" => {
                if !history.entries.is_empty() {
                    let removed = history.entries.remove(history.selected);
                    self.completed.retain(|entry| entry.id != removed.id);
                    self.live.retain(|entry| entry.id != removed.id);
                    history.selected = history
                        .selected
                        .min(history.entries.len().saturating_sub(1));
                }
            }
            _ => return false,
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    #[cfg(test)]
    pub fn last_text(&self) -> Option<&str> {
        self.live
            .last()
            .map(|entry| entry.error.as_deref().unwrap_or(&entry.text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiration_keeps_errors_sticky_messages_and_command_history() {
        let mut flash = Flash::new(Duration::from_secs(4));
        flash.running(1, "kk new".into());
        flash.finished(1, Ok("created".into()));
        flash.error("failed");
        flash.message("sticky", true);
        flash.message("temporary", false);
        assert!(flash.tick(Instant::now() + Duration::from_secs(5)));
        assert_eq!(flash.live.len(), 2);
        assert_eq!(flash.completed.len(), 1);
        flash.dismiss_oldest();
        assert_eq!(flash.last_text(), Some("sticky"));
        let mut persistent = Flash::new(Duration::ZERO);
        persistent.message("stays", false);
        persistent.tick(Instant::now() + Duration::from_secs(100));
        assert_eq!(persistent.live.len(), 1);
    }

    #[test]
    fn history_snapshots_bounded_completions_and_deletes_by_identity() {
        let mut flash = Flash::new(Duration::ZERO);
        for id in 0..53 {
            flash.running(id, format!("kk command-{id}"));
            flash.finished(id, Ok(format!("result-{id}")));
        }
        flash.message("not a command", false);
        flash.open_history();
        flash.running(100, "kk new-command".into());
        flash.finished(100, Err("error".into()));
        let history = flash.history.as_ref().unwrap();
        assert_eq!(history.entries.len(), 50);
        assert_eq!(history.entries[0].command, "kk command-3");
        assert_eq!(history.selected, 49);
        flash.action("command_history.move_down");
        flash.action("command_history.delete_selected");
        assert!(
            !flash
                .completed
                .iter()
                .any(|entry| entry.command == "kk command-51")
        );
        assert!(
            !flash
                .live
                .iter()
                .any(|entry| entry.command == "kk command-51")
        );
        assert_eq!(flash.completed.last().unwrap().command, "kk new-command");
        flash.action("command_history.close");
        flash.open_history();
        assert_eq!(
            flash
                .history
                .as_ref()
                .unwrap()
                .entries
                .last()
                .unwrap()
                .error
                .as_deref(),
            Some("error")
        );
    }
}

#[cfg(test)]
mod failure_feedback_tests {
    use super::*;

    #[test]
    fn deferred_results_stop_running_and_publish_in_completion_order() {
        let mut flash = Flash::new(Duration::from_secs(3));
        flash.running(1, "kk rebase".into());
        flash.running(2, "kk push".into());
        flash.defer_finished(2, Err("push failed".into()));
        flash.dismiss_error("push failed");
        flash.defer_error("foreground command failed".into());
        flash.defer_finished(1, Ok("rebased".into()));

        assert!(flash.pending.is_empty());
        assert!(flash.is_empty());
        assert!(flash.completed.is_empty());

        flash.publish_deferred();
        assert_eq!(flash.completed[0].command, "kk push");
        assert_eq!(flash.completed[0].error.as_deref(), Some("push failed"));
        assert_eq!(flash.completed[1].command, "kk rebase");
        assert_eq!(flash.live.len(), 2);
        assert_eq!(
            flash.live[0].error.as_deref(),
            Some("foreground command failed")
        );
        assert_eq!(flash.last_text(), Some("rebased"));
    }

    #[test]
    fn dialog_suppresses_only_matching_live_feedback_and_keeps_history() {
        let mut flash = Flash::new(Duration::from_secs(3));
        flash.error("independent error");
        flash.running(42, "kk push".into());
        flash.finished(42, Err("push failed".into()));
        flash.dismiss_error("push failed");
        assert_eq!(flash.live.len(), 1);
        assert_eq!(flash.live[0].error.as_deref(), Some("independent error"));
        assert_eq!(flash.completed.len(), 1);
        assert_eq!(flash.completed[0].error.as_deref(), Some("push failed"));
    }
}
