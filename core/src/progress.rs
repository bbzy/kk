// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Optional, command-scoped observation of long-running work.
//!
//! A task has one owner. Workers can borrow it to count work in parallel.
//! Observers only run at phase boundaries, never for each file or object.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

/// Disabled by default. Clones report to the same observer.
#[derive(Clone, Default)]
pub struct Progress(Option<Arc<dyn Fn(Event) + Send + Sync>>);

impl fmt::Debug for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Progress")
            .field("enabled", &self.is_enabled())
            .finish()
    }
}

/// Start and finish carry the same allocation, including for overlapping tasks.
pub enum Event {
    /// The caller has entered a potentially slow operation.
    Start(Arc<Phase>),
    /// The caller left the operation, including on error or cancellation.
    Finish(Arc<Phase>),
    /// A foreground process may be prompting on the controlling terminal.
    SuspendTerminal,
    /// The corresponding foreground process has released the terminal.
    ResumeTerminal,
}

/// Keeps dynamic output off the terminal without suppressing progress logs.
#[must_use]
pub struct TerminalSuspension {
    observer: Progress,
}

impl Drop for TerminalSuspension {
    fn drop(&mut self) {
        if let Some(observe) = &self.observer.0 {
            observe(Event::ResumeTerminal);
        }
    }
}

/// Live counters sampled by a progress observer.
pub struct Phase {
    /// Description of the work in progress.
    pub name: Cow<'static, str>,
    /// Initial unit, or an empty string for an indeterminate phase.
    pub unit: &'static str,
    /// Total when known at the start of the phase.
    pub total: Option<u64>,
    /// Start of this phase.
    pub started: Instant,
    discovered_unit: OnceLock<&'static str>,
    discovered_total: OnceLock<u64>,
    position: AtomicU64,
    detail: Mutex<String>,
}

impl Phase {
    /// Effective unit and total, including a counter added after discovery.
    pub fn counter(&self) -> (&'static str, Option<u64>) {
        let total = self.total.or_else(|| self.discovered_total.get().copied());
        (
            self.discovered_unit.get().copied().unwrap_or(self.unit),
            total,
        )
    }

    /// Number of items processed.
    pub fn position(&self) -> u64 {
        self.position.load(Relaxed)
    }

    /// Additional information such as a transfer rate.
    pub fn detail(&self) -> String {
        self.detail.lock().unwrap().clone()
    }
}

impl Progress {
    /// Observes the lifetime of tasks created through this handle.
    pub fn new(observer: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(observer)))
    }

    /// Whether reporting is enabled for this invocation.
    pub fn is_enabled(&self) -> bool {
        self.0.is_some()
    }

    /// Pause terminal rendering while a subprocess owns the current line.
    pub fn suspend_terminal(&self) -> TerminalSuspension {
        if let Some(observe) = &self.0 {
            observe(Event::SuspendTerminal);
        }
        TerminalSuspension {
            observer: self.clone(),
        }
    }

    /// Starts a phase without a known amount of work.
    pub fn stage(&self, name: impl Into<Cow<'static, str>>) -> Task {
        self.start(name, "", None)
    }

    /// Starts a counted phase. Dropping the returned task ends it.
    pub fn start(
        &self,
        name: impl Into<Cow<'static, str>>,
        unit: &'static str,
        total: Option<u64>,
    ) -> Task {
        let phase = self.0.as_ref().map(|observe| {
            let phase = Arc::new(Phase {
                name: name.into(),
                unit,
                total,
                started: Instant::now(),
                discovered_unit: OnceLock::new(),
                discovered_total: OnceLock::new(),
                position: AtomicU64::new(0),
                detail: Mutex::default(),
            });
            observe(Event::Start(phase.clone()));
            phase
        });
        Task {
            observer: self.clone(),
            phase,
        }
    }
}

/// A phase guard. Keeping the guard alive also keeps the phase visible.
#[must_use = "keep the task alive for the duration of the operation"]
#[derive(Default)]
pub struct Task {
    observer: Progress,
    phase: Option<Arc<Phase>>,
}

impl Task {
    /// Adds completed work, including from parallel workers.
    pub fn advance(&self, amount: u64) {
        if let Some(phase) = &self.phase {
            phase.position.fetch_add(amount, Relaxed);
        }
    }

    /// Counts one item and occasionally samples a label, even when workers
    /// share this counter. Avoid taking a lock or allocating for every path.
    pub fn advance_with_detail(&self, label: &str) {
        if let Some(phase) = &self.phase
            && phase.position.fetch_add(1, Relaxed).is_multiple_of(256)
        {
            self.detail(label);
        }
    }

    /// Attach a counter without restarting the timer. The unit and the
    /// total can become known at different times during a traversal.
    pub fn set_counter(&self, unit: &'static str, total: Option<u64>) {
        if let Some(phase) = &self.phase {
            let current = if phase.unit.is_empty() {
                *phase.discovered_unit.get_or_init(|| unit)
            } else {
                phase.unit
            };
            if current == unit
                && phase.total.is_none()
                && let Some(total) = total
            {
                phase.discovered_total.get_or_init(|| total);
            }
        }
    }

    /// Replaces the current count with a cumulative value.
    pub fn set(&self, position: u64) {
        if let Some(phase) = &self.phase {
            phase.position.store(position, Relaxed);
        }
    }

    /// Updates optional free-form information at a low frequency.
    pub fn detail(&self, text: &str) {
        if let Some(phase) = &self.phase {
            text.clone_into(&mut phase.detail.lock().unwrap());
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if let (Some(observe), Some(phase)) = (&self.observer.0, self.phase.take()) {
            observe(Event::Finish(phase));
        }
    }
}
