// Copyright 2022-2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

//! One display per invocation. Producers never perform terminal I/O on their
//! hot paths. The display also ticks when the calling thread is blocked in
//! flock(), a subprocess, or a synchronous filesystem operation.

use std::fmt::Write as _;
use std::io;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use jj_lib::progress::Event;
use jj_lib::progress::Phase;
use jj_lib::progress::Progress;
use jj_lib::progress::Task;
use jj_lib::repo_path::RepoPath;
use unicode_width::UnicodeWidthStr as _;

use crate::cleanup_guard::CleanupGuard;
use crate::text_util;
use crate::ui::ProgressOutput;
use crate::ui::Ui;

pub const UPDATE_HZ: u32 = 10;
pub const INITIAL_DELAY: Duration = Duration::from_millis(250);
const LOG_INTERVAL: Duration = Duration::from_secs(10);
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const CLEAR: &str = "\r\x1b[2K";

#[derive(Clone, Default)]
pub(crate) struct Manager {
    pub(crate) reporter: Progress,
    display: Option<Arc<Display>>,
}

#[derive(Default)]
struct Display {
    state: Mutex<State>,
    visible: AtomicBool,
    stopped: AtomicBool,
}

#[derive(Default)]
struct State {
    active: Vec<Arc<Phase>>,
    last_phase: Option<Arc<Phase>>,
    last_print: Option<Instant>,
    last_line: String,
    suspended: usize,
}

impl State {
    fn update(&mut self, event: Event) {
        match event {
            Event::SuspendTerminal => self.suspended += 1,
            Event::ResumeTerminal => self.suspended -= 1,
            Event::Start(phase) => self.active.push(phase),
            Event::Finish(phase) => self.active.retain(|p| !Arc::ptr_eq(p, &phase)),
        }
        if self.active.is_empty() {
            self.last_phase = None;
            self.last_line.clear();
        }
    }

    fn render(&mut self, now: Instant, width: Option<usize>) -> Option<String> {
        if self.suspended > 0 {
            return None;
        }
        // Short nested operations (for example, annotating each file during
        // absorb) must neither flood CI logs nor starve the enclosing phase.
        let phase = self
            .active
            .iter()
            .rev()
            .find(|p| now.saturating_duration_since(p.started) >= INITIAL_DELAY)?;
        let elapsed = now.saturating_duration_since(phase.started);
        let same = self
            .last_phase
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(p, phase));
        if let Some(last) = self.last_print {
            let interval = if width.is_some() {
                FRAME_INTERVAL
            } else if same {
                LOG_INTERVAL
            } else {
                Duration::ZERO
            };
            if now.saturating_duration_since(last) < interval {
                return None;
            }
        }

        let line = format_progress(phase, elapsed, width);
        if same && self.last_line == line {
            return None;
        }
        self.last_line.clone_from(&line);
        self.last_phase = Some(phase.clone());
        self.last_print = Some(now);
        Some(line)
    }
}

struct Driver {
    display: Arc<Display>,
    terminal: bool,
    worker: OnceLock<Option<thread::JoinHandle<()>>>,
}

impl Driver {
    fn observe(&self, event: Event) {
        let terminal_event = matches!(event, Event::SuspendTerminal | Event::ResumeTerminal);
        if terminal_event && !self.terminal {
            return;
        }
        let clear = {
            let mut state = self.display.state.lock().unwrap();
            let clear = matches!(event, Event::SuspendTerminal)
                || matches!(&event, Event::Finish(p)
                if state.last_phase.as_ref().is_some_and(|last| Arc::ptr_eq(p, last)));
            state.update(event);
            clear
        };
        if clear {
            self.display.clear();
        }
        if terminal_event {
            return;
        }
        if let Some(worker) = self.worker.get_or_init(|| {
            let display = self.display.clone();
            let terminal = self.terminal;
            thread::Builder::new()
                .name("kk-progress".into())
                .spawn(move || display.run(terminal))
                .ok()
        }) {
            worker.thread().unpark();
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.display.stopped.store(true, Relaxed);
        if let Some(Some(worker)) = self.worker.take() {
            worker.thread().unpark();
            drop(worker.join());
        }
        self.display.clear();
    }
}

impl Display {
    fn stop(&self) {
        // No worker may start another frame after the pager or signal handler
        // has cleared this one. Never wait for stderr while holding state.
        let state = self.state.lock().unwrap();
        self.stopped.store(true, Relaxed);
        drop(state);
        self.clear();
    }

    fn clear(&self) {
        if self.visible.load(Relaxed) {
            let mut out = io::stderr().lock();
            if self.visible.swap(false, Relaxed) {
                drop(out.write_all(CLEAR.as_bytes()));
                drop(out.flush());
            }
        }
    }

    fn run(self: Arc<Self>, terminal: bool) {
        let guard = self.clone();
        let _cleanup = terminal.then(|| CleanupGuard::new(move || guard.stop()));
        let output = ProgressOutput::for_stderr();
        while !self.stopped.load(Relaxed) {
            let delay = {
                let state = self.state.lock().unwrap();
                if state.active.is_empty() {
                    None
                } else {
                    Some(FRAME_INTERVAL)
                }
            };
            if let Some(delay) = delay {
                // Acquire stderr before the state lock. Callers can have an
                // existing locked formatter while starting or ending a phase.
                let mut writer = io::stderr().lock();
                let width = terminal.then(|| usize::from(output.term_width().unwrap_or(80)));
                let line = {
                    let mut state = self.state.lock().unwrap();
                    if self.stopped.load(Relaxed) {
                        break;
                    }
                    let line = state.render(Instant::now(), width);
                    if terminal && line.is_some() {
                        self.visible.store(true, Relaxed);
                    }
                    line
                };
                if let Some(line) = line {
                    let result = if terminal {
                        write!(writer, "{CLEAR}{line}\r")
                    } else {
                        writeln!(writer, "{line}")
                    };
                    if result.and_then(|()| writer.flush()).is_err() {
                        break;
                    }
                }
                drop(writer);
                thread::park_timeout(delay);
            } else {
                thread::park();
            }
        }
    }
}

impl Manager {
    pub(crate) fn start(terminal: bool) -> Self {
        let display = Arc::new(Display::default());
        let driver = Driver {
            display: display.clone(),
            terminal,
            worker: OnceLock::new(),
        };
        Self {
            reporter: Progress::new(move |event| driver.observe(event)),
            display: Some(display),
        }
    }

    pub(crate) fn clear(&self) {
        if let Some(display) = &self.display {
            display.clear();
        }
    }

    pub(crate) fn suspend(&self) -> Suspension {
        if let Some(display) = &self.display {
            display.state.lock().unwrap().suspended += 1;
            display.clear();
        }
        Suspension(self.display.clone())
    }

    pub(crate) fn stop(&self) {
        if let Some(display) = &self.display {
            display.stop();
        }
    }
}

pub(crate) struct Suspension(Option<Arc<Display>>);

impl Drop for Suspension {
    fn drop(&mut self) {
        if let Some(display) = &self.0 {
            display.state.lock().unwrap().suspended -= 1;
        }
    }
}

fn bytes(value: u64) -> String {
    let mut size = value as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if size < 1024.0 || unit == "TiB" {
            return format!("{size:.1} {unit}");
        }
        size /= 1024.0;
    }
    unreachable!()
}

fn format_progress(phase: &Phase, elapsed: Duration, width: Option<usize>) -> String {
    let done = phase.position();
    let mut line = phase.name.to_string();
    let (unit, total) = phase.counter();
    let total = total.filter(|&n| n > 0);
    if let Some(n) = total {
        let percent = u128::from(done.min(n)) * 100 / u128::from(n);
        write!(line, " {percent:3}%").unwrap();
        if width.is_some_and(|w| w >= 85) {
            let ratio = (done as f64 / n as f64).min(1.0);
            line.push_str(" [");
            draw_progress(ratio as f32, &mut line, 14);
            line.push(']');
        }
    }
    if unit == "bytes" {
        write!(line, " {}", bytes(done)).unwrap();
        if let Some(n) = total {
            write!(line, "/{}", bytes(n)).unwrap();
        }
        let rate = (done as f64 / elapsed.as_secs_f64().max(0.001)) as u64;
        write!(line, " | {}/s", bytes(rate)).unwrap();
    } else if !unit.is_empty() {
        write!(line, " {done}").unwrap();
        if let Some(n) = total {
            write!(line, "/{n}").unwrap();
        }
        write!(line, " {unit}").unwrap();
    }
    let detail = phase.detail();
    if !detail.is_empty() {
        write!(line, " {detail}").unwrap();
    }
    line.retain(|c| !c.is_control());
    let time = format!(" {}s", elapsed.as_secs());
    if let Some(w) = width {
        let available = w.saturating_sub(time.len() + 1);
        let mut budget = available;
        let short = loop {
            let (text, _) = text_util::elide_end(&line, "...", budget);
            // Variation selectors in filenames can make an emoji wider
            // than the sum of the individual character widths.
            let excess = text.width().saturating_sub(available);
            if excess == 0 || budget == 0 {
                break text;
            }
            budget = budget.saturating_sub(excess);
        };
        let line = format!("{short}{time}");
        return text_util::elide_end(&line, "", w.saturating_sub(1))
            .0
            .into_owned();
    }
    format!("[progress] {line}, elapsed{time}")
}

pub struct ProgressWriter(Task);

impl ProgressWriter {
    pub fn new(ui: &Ui, prefix: &'static str) -> Option<Self> {
        ui.progress()
            .is_enabled()
            .then(|| Self(ui.progress().stage(prefix)))
    }

    pub fn display(&mut self, text: &str) -> io::Result<()> {
        self.0.detail(text);
        Ok(())
    }
}

pub fn snapshot_progress(ui: &Ui) -> Option<impl Fn(&RepoPath) + use<>> {
    let task = ui
        .progress()
        .is_enabled()
        .then(|| ui.progress().start("Snapshotting", "files", None))?;
    Some(move |path: &RepoPath| task.advance_with_detail(path.as_internal_file_string()))
}

pub(crate) fn draw_progress(progress: f32, buffer: &mut String, width: usize) {
    const CHARS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    const RESOLUTION: usize = CHARS.len() - 1;
    let ticks = (width as f32 * progress.clamp(0.0, 1.0) * RESOLUTION as f32).round() as usize;
    let whole = ticks / RESOLUTION;
    for _ in 0..whole {
        buffer.push(CHARS[CHARS.len() - 1]);
    }
    if whole < width {
        let fraction = ticks % RESOLUTION;
        buffer.push(CHARS[fraction]);
    }
    for _ in (whole + 1)..width {
        buffer.push(CHARS[0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_phases_and_blocked_log_deadline() {
        let state = Arc::new(Mutex::new(State::default()));
        let observer = state.clone();
        let progress = Progress::new(move |event| observer.lock().unwrap().update(event));
        let outer = progress.start("Scanning", "files", None);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| outer.advance(5));
            }
        });
        let then = state.lock().unwrap().active[0].started;
        let render = |elapsed| state.lock().unwrap().render(then + elapsed, None);
        assert!(render(INITIAL_DELAY - Duration::from_millis(1)).is_none());
        assert_eq!(
            render(INITIAL_DELAY).unwrap(),
            "[progress] Scanning 20 files, elapsed 0s"
        );
        assert!(render(LOG_INTERVAL).is_none());
        assert_eq!(
            render(INITIAL_DELAY + LOG_INTERVAL).unwrap(),
            "[progress] Scanning 20 files, elapsed 10s"
        );
        let inner = progress.start("Downloading", "objects", Some(20));
        inner.set(10);
        inner.detail("1 MiB | 2 MiB/s\r\n");
        let line = render(LOG_INTERVAL + Duration::from_secs(1)).unwrap();
        assert!(line.contains("50% 10/20 objects 1 MiB | 2 MiB/s"));
        assert!(!line.chars().any(char::is_control));
        drop(inner);
        assert!(
            render(LOG_INTERVAL + Duration::from_secs(2))
                .unwrap()
                .contains("Scanning")
        );
        drop(outer);
        assert!(state.lock().unwrap().active.is_empty());
    }

    #[test]
    fn progress_counter_discovery_preserves_log_deadline() {
        let state = Arc::new(Mutex::new(State::default()));
        let observer = state.clone();
        let progress = Progress::new(move |event| observer.lock().unwrap().update(event));
        let task = progress.stage("Reading Git references");
        let mut state = state.lock().unwrap();
        let then = state.active[0].started + INITIAL_DELAY;
        assert!(state.render(then, None).is_some());
        task.set_counter("items", None);
        task.set(1);
        assert_eq!(state.active[0].counter(), ("items", None));
        task.set_counter("items", Some(2));
        assert!(state.render(then + Duration::from_secs(2), None).is_none());
        let line = state.render(then + LOG_INTERVAL, None).unwrap();
        assert_eq!(
            line,
            "[progress] Reading Git references  50% 1/2 items, elapsed 10s"
        );
    }

    #[test]
    fn progress_terminal_suspension_is_nested_and_leaves_logs_enabled() {
        for terminal in [false, true] {
            let manager = Manager::start(terminal);
            let display = manager.display.as_ref().unwrap();
            let first = manager.reporter.suspend_terminal();
            let second = manager.reporter.suspend_terminal();
            let suspended = || display.state.lock().unwrap().suspended;
            assert_eq!(suspended(), if terminal { 2 } else { 0 });
            drop(first);
            assert_eq!(suspended(), usize::from(terminal));
            drop(second);
            assert_eq!(suspended(), 0);
        }
    }

    #[test]
    fn progress_terminal_width_throttle_and_totals() {
        let mut state = State::default();
        let phase = Arc::new(Mutex::new(None));
        let saved = phase.clone();
        let observer = Progress::new(move |event| {
            if let Event::Start(phase) = event {
                *saved.lock().unwrap() = Some(phase);
            }
        });
        let small = observer.start("Downloading", "objects", Some(100));
        small.set(29);
        let frame = phase.lock().unwrap().take().unwrap();
        assert!(format_progress(&frame, Duration::ZERO, None).contains("29% 29/100 objects"));
        drop(small);
        let files = observer.start("Snapshotting", "files", None);
        files.advance_with_detail(&"#\u{fe0f}".repeat(7));
        let frame = phase.lock().unwrap().take().unwrap();
        let narrow = format_progress(&frame, Duration::ZERO, Some(32));
        assert!(narrow.width() < 32 && narrow.ends_with(" 0s"), "{narrow}");
        drop(files);
        let task = observer.start("Sending bundle", "bytes", Some(4096));
        task.advance(2048);
        let phase = phase.lock().unwrap().take().unwrap();
        let now = phase.started + Duration::from_secs(1);
        state.update(Event::Start(phase));
        let line = state.render(now, Some(100)).unwrap();
        assert!(line.contains("50% ["));
        assert!(line.contains("2.0 KiB/4.0 KiB | 2.0 KiB/s"));
        task.advance(512);
        assert!(state.render(now + FRAME_INTERVAL / 2, Some(100)).is_none());
        let line = state.render(now + FRAME_INTERVAL, Some(12)).unwrap();
        assert!(line.width() < 12);
    }
}
