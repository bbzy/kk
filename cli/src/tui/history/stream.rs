use std::collections::VecDeque;

use ansi_to_tui::IntoText as _;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use tokio::sync::mpsc;

use super::Revision;
use crate::tui::command::Prepared;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub struct Batch {
    pub rows: Vec<Revision>,
    pub has_more: bool,
}

pub async fn run(
    prepared: Prepared,
    control: mpsc::Receiver<()>,
    batch_size: usize,
    mut deliver: impl FnMut(Batch),
    mut warn: impl FnMut(String),
) -> Result<String, String> {
    let (send, receive) = mpsc::channel(2);
    let (warning, initial_warning) = tokio::sync::oneshot::channel();
    let (output, final_batch, started) = tokio::join!(
        prepared.stream(send, warning),
        parse(receive, control, batch_size, &mut deliver),
        async {
            let Ok(bytes) = initial_warning.await else {
                return false;
            };
            if !bytes.is_empty() {
                warn(String::from_utf8_lossy(&bytes).into_owned());
            }
            true
        }
    );
    let output = output.map_err(|error| error.to_string())?;
    let warning = String::from_utf8_lossy(&output.stderr).into_owned();
    output.success()?;
    if let Some(batch) = final_batch {
        deliver(batch);
    }
    Ok(if started { String::new() } else { warning })
}

async fn parse(
    mut bytes: mpsc::Receiver<Vec<u8>>,
    mut control: mpsc::Receiver<()>,
    batch_size: usize,
    deliver: &mut impl FnMut(Batch),
) -> Option<Batch> {
    let mut parser = vte::Parser::new();
    let mut decoder = Decoder::default();
    let mut rows = Vec::new();
    while let Some(chunk) = bytes.recv().await {
        parser.advance(&mut decoder, &chunk);
        while let Some(line) = decoder.lines.pop_front() {
            super::push_line(&mut rows, line);
            // The Go parser keeps two rows of lookahead and emits size + 1.
            if rows.len() > batch_size.saturating_add(2) {
                control.recv().await?;
                let pending = rows.split_off(rows.len() - 2);
                deliver(Batch {
                    rows: std::mem::replace(&mut rows, pending),
                    has_more: true,
                });
            }
        }
    }
    decoder.flush();
    if !decoder.spans.is_empty() {
        super::push_line(&mut rows, Line::from(decoder.spans));
    }
    control.recv().await?;
    Some(Batch {
        rows,
        has_more: false,
    })
}

pub(super) fn node_lines(bytes: &[u8]) -> Vec<Line<'static>> {
    let mut decoder = Decoder::default();
    vte::Parser::new().advance(&mut decoder, bytes);
    decoder.flush();
    if !decoder.spans.is_empty() {
        decoder.lines.push_back(Line::from(decoder.spans));
    }
    decoder.lines.into()
}

#[derive(Default)]
struct Decoder {
    style: Style,
    text: String,
    spans: Vec<Span<'static>>,
    lines: VecDeque<Line<'static>>,
    carriage_return: bool,
}

impl Decoder {
    fn flush(&mut self) {
        if !self.text.is_empty() {
            self.spans
                .push(Span::styled(std::mem::take(&mut self.text), self.style));
        }
    }
}

impl vte::Perform for Decoder {
    fn print(&mut self, character: char) {
        self.carriage_return = false;
        self.text.push(character);
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\r' || (byte == b'\n' && !self.carriage_return) {
            self.flush();
            self.lines
                .push_back(Line::from(std::mem::take(&mut self.spans)));
        } else if byte == b'\t' {
            self.text.push('\t');
        }
        self.carriage_return = byte == b'\r';
    }

    fn csi_dispatch(
        &mut self,
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        action: char,
    ) {
        if ignore || !intermediates.is_empty() || action != 'm' {
            return;
        }
        self.flush();
        let codes = params
            .iter()
            .map(|parts| {
                parts
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(":")
            })
            .collect::<Vec<_>>()
            .join(";");
        if let Ok(text) = format!("\x1b[{codes}mX").into_text() {
            if let Some(span) = text.lines.first().and_then(|line| line.spans.first()) {
                self.style = self.style.patch(span.style);
            }
        }
    }
}
