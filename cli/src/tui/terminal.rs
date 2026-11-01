use std::io;
use std::io::IsTerminal as _;
use std::io::Read as _;
use std::io::Write as _;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crossterm::cursor::Show;
use crossterm::event::DisableBracketedPaste;
use crossterm::event::DisableMouseCapture;
use crossterm::event::EnableBracketedPaste;
use crossterm::event::EnableMouseCapture;
use crossterm::event::KeyboardEnhancementFlags;
use crossterm::event::PopKeyboardEnhancementFlags;
use crossterm::event::PushKeyboardEnhancementFlags;
use crossterm::execute;
use crossterm::terminal::EnterAlternateScreen;
use crossterm::terminal::LeaveAlternateScreen;
use crossterm::terminal::SetTitle;
use crossterm::terminal::disable_raw_mode;
use crossterm::terminal::enable_raw_mode;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use super::app::App;

pub mod input;
mod keys;

pub fn window_title(app: &App) -> Option<String> {
    let path = match app.config.get(&["ui", "set_window_title"]) {
        Some(toml::Value::Boolean(true)) => Some(app.revisions.workspace.as_path()),
        Some(toml::Value::String(mode)) if mode == "full" => {
            Some(app.revisions.workspace.as_path())
        }
        Some(toml::Value::String(mode)) if mode == "base" => app
            .revisions
            .workspace
            .file_name()
            .map(std::path::Path::new),
        _ => None,
    };
    path.map(|path| format!("kkui - {}", path.display()))
}

pub struct Screen {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    active: Arc<AtomicBool>,
    mouse: bool,
    title: Option<String>,
    pub resume_count: u64,
    _cleanup: crate::cleanup_guard::CleanupGuard,
}

impl Screen {
    pub fn enter(mouse: bool, title: Option<String>) -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(io::Error::other(
                "The TUI requires an interactive terminal. Specify a subcommand, for example: kk \
                 log",
            ));
        }
        let active = Arc::new(AtomicBool::new(false));
        let restore = {
            let active = active.clone();
            let title = title.is_some();
            move || {
                if active.swap(false, Ordering::SeqCst) {
                    restore_terminal(title);
                }
            }
        };
        let cleanup = crate::cleanup_guard::CleanupGuard::new(restore.clone());
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous_hook(info);
        }));
        let mut screen = Self {
            terminal: Terminal::new(CrosstermBackend::new(io::stdout()))?,
            active,
            mouse,
            title,
            resume_count: 0,
            _cleanup: cleanup,
        };
        screen.resume()?;
        Ok(screen)
    }

    fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        // Arm restoration before any escape sequence can fail partway through.
        self.active.store(true, Ordering::SeqCst);
        execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            )
        )?;
        if self.mouse {
            execute!(self.terminal.backend_mut(), EnableMouseCapture)?;
        }
        execute!(
            self.terminal.backend_mut(),
            crossterm::event::EnableFocusChange
        )?;
        self.terminal
            .backend_mut()
            .write_all(b"\x1b[?2031h\x1b[?2031$p")?;
        self.resume_count = self.resume_count.wrapping_add(1);
        if let Some(title) = &self.title {
            self.terminal.backend_mut().write_all(b"\x1b[22;0t")?;
            execute!(self.terminal.backend_mut(), SetTitle(title))?;
        }
        // Fullscreen resize also invalidates both frame buffers. Unlike clear(),
        // it does not open a second input reader to query the cursor position.
        let area = self.terminal.size()?.into();
        self.terminal.resize(area)?;
        Ok(())
    }

    fn suspend(&mut self) -> io::Result<()> {
        if !self.active.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let appearance_result = self.terminal.backend_mut().write_all(b"\x1b[?2031l");
        let raw_result = disable_raw_mode();
        let title_result = if self.title.is_some() {
            self.terminal.backend_mut().write_all(b"\x1b[23;0t")
        } else {
            Ok(())
        };
        let terminal_result = execute!(
            self.terminal.backend_mut(),
            PopKeyboardEnhancementFlags,
            DisableBracketedPaste,
            DisableMouseCapture,
            crossterm::event::DisableFocusChange,
            LeaveAlternateScreen,
            Show
        );
        appearance_result
            .and(raw_result)
            .and(title_result)
            .and(terminal_result)
    }

    pub fn query_appearance(&mut self, palette: bool) -> io::Result<()> {
        let output = self.terminal.backend_mut();
        output.write_all(b"\x1b]11;?\x07")?;
        if palette {
            for slot in 0..16 {
                write!(output, "\x1b]4;{slot};?\x07")?;
            }
        }
        output.flush()
    }

    pub fn draw(&mut self, app: &mut App) -> io::Result<()> {
        if self.title.is_some() {
            let title = window_title(app);
            if title != self.title {
                if let Some(title) = &title {
                    execute!(self.terminal.backend_mut(), SetTitle(title))?;
                }
                self.title = title;
            }
        }
        let mut result = Ok(());
        self.terminal.draw(|frame| {
            result = app.render(frame.buffer_mut());
            if let Some(cursor) = app.display.cursor {
                if frame.area().contains(cursor.into()) {
                    frame.set_cursor_position(cursor);
                }
            }
        })?;
        result.map_err(io::Error::other)
    }

    pub fn external(
        &mut self,
        command: &mut Command,
        input: Option<&[u8]>,
    ) -> io::Result<ExitStatus> {
        self.execute_external(command, input, false, false)
    }

    pub fn command(&mut self, command: &mut Command) -> io::Result<ExitStatus> {
        self.execute_external(command, None, true, false)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn build_command(&mut self, command: &mut Command) -> io::Result<ExitStatus> {
        self.execute_external(command, None, true, true)
    }

    fn execute_external(
        &mut self,
        command: &mut Command,
        input: Option<&[u8]>,
        confirm_output: bool,
        wait_any_key: bool,
    ) -> io::Result<ExitStatus> {
        self.suspend()?;
        let started = std::time::Instant::now();
        #[cfg(unix)]
        let terminal = confirm_output
            .then(|| nix::sys::termios::tcgetattr(io::stdin()).ok())
            .flatten();
        #[cfg(unix)]
        let mut changed = false;
        #[cfg(not(unix))]
        let changed = false;
        let result = (|| {
            command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
            command.stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
            #[cfg(unix)]
            let _foreground = if wait_any_key {
                Some(BuildForeground::prepare(command)?)
            } else {
                None
            };
            let mut child = command.spawn()?;
            if let Some(input) = input {
                let result = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("missing editor stdin"))?
                    .write_all(input);
                if let Err(error) = result {
                    drop(child.kill());
                    drop(child.wait());
                    return Err(error);
                }
            }
            if !confirm_output {
                return child.wait();
            }
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                #[cfg(unix)]
                if let Some(before) = &terminal {
                    if let Ok(current) = nix::sys::termios::tcgetattr(io::stdin()) {
                        changed |= &current != before;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })();
        let pause_result = if wait_any_key && io::stdin().is_terminal() {
            match &result {
                Ok(status) => eprintln!("\nkk rbuild: {status}"),
                Err(error) => eprintln!("\nkk rbuild: {error}"),
            }
            wait_for_build_key()
        } else {
            Ok(())
        };
        if confirm_output
            && !wait_any_key
            && io::stdin().is_terminal()
            && (result.as_ref().map_or(true, |status| !status.success())
                || (!changed && started.elapsed() < std::time::Duration::from_secs(5)))
        {
            drop(write!(io::stderr(), "\nkkui: press enter to continue... "));
            drop(io::stderr().flush());
            drop(io::stdin().read_exact(&mut [0]));
        }
        let resumed = self.resume();
        pause_result?;
        match result {
            Ok(status) => resumed.map(|()| status),
            Err(error) => {
                resumed?;
                Err(error)
            }
        }
    }

    pub fn suspend_process(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.suspend()?;
            let result = nix::sys::signal::raise(nix::sys::signal::Signal::SIGTSTP)
                .map_err(io::Error::other);
            self.resume()?;
            result
        }
        #[cfg(not(unix))]
        {
            Ok(())
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        drop(self.suspend());
    }
}

fn restore_terminal(title: bool) {
    drop(disable_raw_mode());
    drop(io::stdout().write_all(b"\x1b[?2031l"));
    if title {
        drop(io::stdout().write_all(b"\x1b[23;0t"));
    }
    drop(execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableMouseCapture,
        crossterm::event::DisableFocusChange,
        LeaveAlternateScreen,
        Show
    ));
}

fn wait_for_build_key() -> io::Result<()> {
    enable_raw_mode()?;
    let result = (|| {
        #[cfg(unix)]
        nix::sys::termios::tcflush(io::stdin(), nix::sys::termios::FlushArg::TCIFLUSH)
            .map_err(io::Error::other)?;
        write!(io::stderr(), "Press any key to return to TUI... ")?;
        io::stderr().flush()?;
        let mut reader = input::Reader::default();
        loop {
            for event in reader.read(std::time::Duration::from_millis(100))? {
                if matches!(event, input::Input::Event(crossterm::event::Event::Key(key))
                    if key.kind == crossterm::event::KeyEventKind::Press)
                {
                    return Ok(());
                }
            }
        }
    })();
    let restored = disable_raw_mode();
    result.and(restored)
}

#[cfg(unix)]
struct BuildForeground(libc::pid_t);

#[cfg(unix)]
impl BuildForeground {
    fn prepare(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt as _;
        // Give terminal signals to the build, leaving the TUI alive to show its result.
        let original = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
        if original < 0 {
            return Err(io::Error::last_os_error());
        }

        command.process_group(0);
        unsafe {
            command.pre_exec(|| set_foreground(libc::getpid()));
        }
        Ok(Self(original))
    }
}

#[cfg(unix)]
impl Drop for BuildForeground {
    fn drop(&mut self) {
        drop(set_foreground(self.0));
    }
}

#[cfg(unix)]
fn set_foreground(group: libc::pid_t) -> io::Result<()> {
    // Only this thread's mask is changed; no process-wide signal handler is replaced.
    unsafe {
        let mut blocked: libc::sigset_t = std::mem::zeroed();
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut blocked);
        libc::sigaddset(&raw mut blocked, libc::SIGTTOU);
        let result = libc::pthread_sigmask(libc::SIG_BLOCK, &raw const blocked, &raw mut previous);
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }

        let result = libc::tcsetpgrp(libc::STDIN_FILENO, group);
        let error = io::Error::last_os_error();
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut());
        if result < 0 {
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;
