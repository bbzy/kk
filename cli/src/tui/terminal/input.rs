use std::collections::VecDeque;
use std::io;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::Event;
use crossterm::event::KeyboardEnhancementFlags;

use crate::tui::theme::colors::Rgb;

pub(super) enum InternalEvent {
    Event(Event),
    CursorPosition(u16, u16),
    KeyboardEnhancementFlags(KeyboardEnhancementFlags),
    PrimaryDeviceAttributes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Appearance {
    Background(Rgb),
    Foreground(Rgb),
    Palette(u8, Rgb),
    Dark(bool),
    Mode(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Event(Event),
    Appearance(Appearance),
}

#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
    discard_pending_event: bool,
    pub events: VecDeque<Input>,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.discard_pending_event && byte == b'\x1b' && self.escape_pending() {
                self.clear_pending();
            }

            self.pending.push(byte);
            if self.pending.starts_with(b"\x1b]") || self.pending.starts_with(b"\x9d") {
                let terminated = matches!(byte, 7 | 0x9c) || self.pending.ends_with(b"\x1b\\");
                if terminated {
                    let end = self.pending.len() - if matches!(byte, 7 | 0x9c) { 1 } else { 2 };
                    let start = if self.pending[0] == 0x9d { 1 } else { 2 };
                    if let Ok(content) = std::str::from_utf8(&self.pending[start..end]) {
                        self.events
                            .extend(osc(content).into_iter().map(Input::Appearance));
                    }
                    self.clear_pending();
                } else if self.pending.len() > 4096 {
                    self.clear_pending();
                }
                continue;
            }
            if self.pending.starts_with(b"\x1b[?") {
                if byte.is_ascii_alphabetic() {
                    let content = String::from_utf8_lossy(&self.pending);
                    if let Some(mode) = content
                        .strip_prefix("\x1b[?2031;")
                        .and_then(|value| value.strip_suffix("$y"))
                    {
                        if let Ok(value) = mode.parse::<u8>() {
                            self.events
                                .push_back(Input::Appearance(Appearance::Mode(value != 0)));
                        }
                    } else if let Some(mode) = content
                        .strip_prefix("\x1b[?997;")
                        .and_then(|value| value.strip_suffix('n'))
                    {
                        if matches!(mode, "1" | "2") {
                            self.events
                                .push_back(Input::Appearance(Appearance::Dark(mode == "1")));
                        }
                    }
                    self.clear_pending();
                } else if self.pending.len() > 4096 {
                    self.clear_pending();
                }
                continue;
            }
            match super::keys::parse_event(&self.pending, true) {
                Ok(Some(InternalEvent::Event(event))) => {
                    self.push_event(event);
                    self.clear_pending();
                }
                Ok(Some(InternalEvent::CursorPosition(x, y))) => {
                    let _ = (x, y);
                    self.clear_pending();
                }
                Ok(Some(InternalEvent::KeyboardEnhancementFlags(flags))) => {
                    let _ = flags;
                    self.clear_pending();
                }
                Ok(Some(InternalEvent::PrimaryDeviceAttributes)) | Err(_) => self.clear_pending(),
                Ok(None) => {}
            }
        }
    }

    fn push_event(&mut self, event: Event) {
        if !self.discard_pending_event {
            self.events.push_back(Input::Event(event));
        }
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.discard_pending_event = false;
    }

    fn discard_partial_event(&mut self) {
        // Consume the rest of the sequence before accepting another input event.
        self.discard_pending_event |= !self.pending.is_empty();
    }

    pub fn escape_pending(&self) -> bool {
        self.pending == b"\x1b"
    }

    pub fn flush_escape(&mut self) {
        if self.escape_pending() {
            if let Ok(Some(InternalEvent::Event(event))) =
                super::keys::parse_event(&self.pending, false)
            {
                self.push_event(event);
            }
            self.clear_pending();
        }
    }
}

fn osc(content: &str) -> Vec<Appearance> {
    let Some((command, value)) = content.split_once(';') else {
        return Vec::new();
    };
    match command {
        "10" => color(value)
            .map(Appearance::Foreground)
            .into_iter()
            .collect(),
        "11" => color(value)
            .map(Appearance::Background)
            .into_iter()
            .collect(),
        "4" => {
            let mut parts = value.split(';');
            let mut colors = Vec::new();
            while let (Some(slot), Some(value)) = (parts.next(), parts.next()) {
                if let (Ok(slot), Some(rgb)) = (slot.parse::<u8>(), color(value)) {
                    if slot < 16 {
                        colors.push(Appearance::Palette(slot, rgb));
                    }
                }
            }
            colors
        }
        _ => Vec::new(),
    }
}

fn color(value: &str) -> Option<Rgb> {
    let components = if let Some(value) = value.strip_prefix("rgb:") {
        value.split('/').collect::<Vec<_>>()
    } else if let Some(value) = value.strip_prefix('#') {
        if !matches!(value.len(), 3 | 6 | 9 | 12) || !value.is_ascii() {
            return None;
        }
        let size = value.len() / 3;
        (0..3)
            .map(|index| &value[index * size..(index + 1) * size])
            .collect()
    } else {
        return None;
    };
    if components.len() != 3 {
        return None;
    }
    let mut rgb = [0; 3];
    for (output, value) in rgb.iter_mut().zip(components) {
        if !(1..=4).contains(&value.len()) {
            return None;
        }
        let number = u32::from_str_radix(value, 16).ok()?;
        *output = ((number * 65535 / ((1 << (value.len() * 4)) - 1)) >> 8) as u8;
    }
    Some(Rgb(rgb))
}

#[derive(Default)]
pub struct Reader {
    decoder: Decoder,
    escape_since: Option<Instant>,
    size: Option<(u16, u16)>,
    pub mode_supported: bool,
}

impl Reader {
    pub fn discard_partial_event(&mut self) {
        self.decoder.discard_partial_event();
    }

    pub fn read(&mut self, timeout: Duration) -> io::Result<Vec<Input>> {
        if self.decoder.events.is_empty() {
            self.poll(timeout)?;
        }
        let size = crossterm::terminal::size().ok();
        if self.size != size {
            self.size = size;
            if let Some((width, height)) = size {
                self.decoder
                    .events
                    .push_back(Input::Event(Event::Resize(width, height)));
            }
        }
        Ok(self.decoder.events.drain(..).collect())
    }

    #[cfg(unix)]
    fn poll(&mut self, timeout: Duration) -> io::Result<()> {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;

        let timeout = if let Some(since) = self.escape_since {
            timeout.min(Duration::from_millis(25).saturating_sub(since.elapsed()))
        } else {
            timeout
        };
        let mut descriptor = libc::pollfd {
            fd: io::stdin().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // poll borrows one initialized pollfd for this call and never owns stdin.
        let ready = unsafe {
            libc::poll(
                &raw mut descriptor,
                1,
                timeout.as_millis().min(i32::MAX as u128) as i32,
            )
        };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        } else if ready > 0 {
            let mut bytes = [0; 8192];
            let count = io::stdin().read(&mut bytes)?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.decoder.feed(&bytes[..count]);
            // If a lone Esc remains, it started in this read.
            self.escape_since = None;
        }
        if self.decoder.escape_pending() {
            let since = self.escape_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(25) {
                self.decoder.flush_escape();
                self.escape_since = None;
            }
        } else {
            self.escape_since = None;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn poll(&mut self, timeout: Duration) -> io::Result<()> {
        if crossterm::event::poll(timeout)? {
            self.decoder
                .events
                .push_back(Input::Event(crossterm::event::read()?));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;

    use super::*;

    #[test]
    fn fragmented_appearance_replies_are_not_user_keys_or_pastes() {
        let bytes = concat!(
            "a\x1b]11;rgb:ffff/ffff/ffff\x07",
            "\x1b]4;0;rgb:12/34/56;1;#abcdef\x1b\\",
            "\x1b[?2031;1$y\x1b[?997;2n",
            "\x1b[200~\x1b]11;rgb:00/00/00\x07\x1b[201~",
            "b"
        );
        for size in [1, 2, 8, 4096] {
            let mut decoder = Decoder::default();
            for chunk in bytes.as_bytes().chunks(size) {
                decoder.feed(chunk);
            }
            assert_eq!(
                decoder.events.into_iter().collect::<Vec<_>>(),
                vec![
                    Input::Event(Event::Key(KeyEvent::new(
                        KeyCode::Char('a'),
                        KeyModifiers::empty()
                    ))),
                    Input::Appearance(Appearance::Background(Rgb([255; 3]))),
                    Input::Appearance(Appearance::Palette(0, Rgb([0x12, 0x34, 0x56]))),
                    Input::Appearance(Appearance::Palette(1, Rgb([0xab, 0xcd, 0xef]))),
                    Input::Appearance(Appearance::Mode(true)),
                    Input::Appearance(Appearance::Dark(false)),
                    Input::Event(Event::Paste("\x1b]11;rgb:00/00/00\x07".into())),
                    Input::Event(Event::Key(KeyEvent::new(
                        KeyCode::Char('b'),
                        KeyModifiers::empty()
                    ))),
                ]
            );
        }
    }

    #[test]
    fn escape_alt_unicode_kitty_and_arrows_keep_the_existing_key_protocol() {
        let mut decoder = Decoder::default();
        decoder.feed("\x1b[A\x1bx界\x1b[97;5u\x1b".as_bytes());
        assert!(decoder.escape_pending());
        decoder.flush_escape();
        let keys = [
            (KeyCode::Up, KeyModifiers::empty()),
            (KeyCode::Char('x'), KeyModifiers::ALT),
            (KeyCode::Char('界'), KeyModifiers::empty()),
            (KeyCode::Char('a'), KeyModifiers::CONTROL),
            (KeyCode::Esc, KeyModifiers::empty()),
        ];
        assert_eq!(
            decoder.events.into_iter().collect::<Vec<_>>(),
            keys.into_iter()
                .map(|(code, modifiers)| Input::Event(Event::Key(KeyEvent::new(code, modifiers))))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn partial_events_received_during_a_write_are_dropped_after_unlock() {
        let mut decoder = Decoder::default();
        decoder.feed(b"\x1b");
        decoder.discard_partial_event();
        decoder.flush_escape();
        assert!(decoder.events.is_empty());

        decoder.feed(b"\x1b[");
        decoder.discard_partial_event();
        decoder.feed(b"Af");
        assert_eq!(
            decoder.events.pop_front(),
            Some(Input::Event(Event::Key(KeyCode::Char('f').into())))
        );
        assert!(decoder.events.is_empty());

        decoder.feed(b"\x1b]11;");
        decoder.discard_partial_event();
        decoder.feed(b"rgb:00/00/00\x07\x1b");
        decoder.flush_escape();
        assert_eq!(
            decoder.events.into_iter().collect::<Vec<_>>(),
            [
                Input::Appearance(Appearance::Background(Rgb([0; 3]))),
                Input::Event(Event::Key(KeyCode::Esc.into())),
            ]
        );
    }

    #[test]
    fn discarded_escape_preserves_the_next_escape_prefixed_key() {
        for (bytes, expected) in [
            (b"\x1b[A".as_slice(), KeyCode::Up),
            (b"\x1b".as_slice(), KeyCode::Esc),
        ] {
            let mut decoder = Decoder::default();
            decoder.feed(b"\x1b");
            decoder.discard_partial_event();

            for byte in bytes {
                decoder.feed(std::slice::from_ref(byte));
            }
            decoder.flush_escape();

            assert_eq!(
                decoder.events.into_iter().collect::<Vec<_>>(),
                [Input::Event(Event::Key(expected.into()))]
            );
        }
    }

    #[test]
    fn c1_palette_and_sixteen_bit_color_components_match_kkui() {
        let mut decoder = Decoder::default();
        decoder.feed(b"\x9d4;3;rgb:1212/3434/5656\x9c\x1b]11;rgb:8000/8000/8000\x07");
        assert_eq!(
            decoder.events.into_iter().collect::<Vec<_>>(),
            [
                Input::Appearance(Appearance::Palette(3, Rgb([0x12, 0x34, 0x56]))),
                Input::Appearance(Appearance::Background(Rgb([128; 3])))
            ]
        );
        assert!(!Rgb([128; 3]).is_dark());
        assert!(Rgb([127; 3]).is_dark());
    }
}
