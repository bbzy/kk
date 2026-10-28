use std::collections::BTreeMap;

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb(pub [u8; 3]);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalColors {
    pub dark: bool,
    pub background: Option<Rgb>,
    pub palette: BTreeMap<u8, Rgb>,
}

impl Default for TerminalColors {
    fn default() -> Self {
        Self::new(true)
    }
}

impl TerminalColors {
    pub fn new(dark: bool) -> Self {
        Self {
            dark,
            background: None,
            palette: BTreeMap::new(),
        }
    }

    pub fn resolve(&self, color: Color) -> Option<Rgb> {
        match color {
            Color::Rgb(r, g, b) => Some(Rgb([r, g, b])),
            Color::Reset => None,
            color => self.palette.get(&index(color)?).copied(),
        }
    }

    pub fn resolve_fallback(&self, color: Color) -> Option<Rgb> {
        self.resolve(color).or_else(|| index(color).map(standard))
    }

    pub fn surface(&self, color: Option<Color>) -> Rgb {
        color
            .and_then(|color| self.resolve_fallback(color))
            .or(self.background)
            .unwrap_or(Rgb(if self.dark { [0; 3] } else { [255; 3] }))
    }
}

impl Rgb {
    pub fn is_dark(self) -> bool {
        u16::from(*self.0.iter().min().unwrap()) + u16::from(*self.0.iter().max().unwrap()) < 255
    }
    pub fn color(self) -> Color {
        Color::Rgb(self.0[0], self.0[1], self.0[2])
    }

    pub fn blend(self, target: Self, ratio: f64) -> Self {
        Self(std::array::from_fn(|i| {
            let a = f64::from(self.0[i]) / 255.0;
            let b = f64::from(target.0[i]) / 255.0;
            (((1.0 - ratio) * a.powi(2) + ratio * b.powi(2)).sqrt() * 255.0).round() as u8
        }))
    }

    fn mix(self, target: Self, amount: f64) -> Self {
        Self(std::array::from_fn(|i| {
            let a = f64::from(self.0[i]);
            (a + (f64::from(target.0[i]) - a) * amount).round() as u8
        }))
    }

    fn luminance(self) -> f64 {
        let linear = self.0.map(|value| {
            let value = f64::from(value) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
    }

    pub fn ratio(self, other: Self) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn toward(self, target: Self, against: Self, ratio: f64) -> Self {
        let (mut low, mut high) = (0.0, 1.0);
        for _ in 0..16 {
            let mid = (low + high) / 2.0;
            if self.mix(target, mid).ratio(against) >= ratio {
                high = mid;
            } else {
                low = mid;
            }
        }
        self.mix(target, high)
    }

    pub fn foreground(self, background: Self) -> Self {
        if self.ratio(background) >= 4.5 {
            return self;
        }
        let mut best = self;
        let mut distance = f64::INFINITY;
        for edge in [Self([0; 3]), Self([255; 3])] {
            if edge.ratio(background) < 4.5 {
                continue;
            }
            let candidate = self.toward(edge, background, 4.5);
            let delta: f64 = (0..3)
                .map(|i| (f64::from(candidate.0[i]) - f64::from(self.0[i])).powi(2))
                .sum();
            if delta < distance {
                best = candidate;
                distance = delta;
            }
        }
        best
    }

    pub fn highlight(self, surface: Self) -> Self {
        let black = Self([0; 3]);
        let white = Self([255; 3]);
        let edge = if black.ratio(surface) > white.ratio(surface) {
            black
        } else {
            white
        };
        if edge.ratio(self) >= 7.0 || edge.ratio(surface) < 7.0 {
            return self;
        }
        self.toward(surface, edge, 7.0)
    }
}

fn index(color: Color) -> Option<u8> {
    Some(match color {
        Color::Reset | Color::Rgb(..) => return None,
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::DarkGray => 8,
        Color::LightRed => 9,
        Color::LightGreen => 10,
        Color::LightYellow => 11,
        Color::LightBlue => 12,
        Color::LightMagenta => 13,
        Color::LightCyan => 14,
        Color::White => 15,
        Color::Indexed(index) => index,
    })
}

fn standard(index: u8) -> Rgb {
    const BASIC: [[u8; 3]; 16] = [
        [0, 0, 0],
        [128, 0, 0],
        [0, 128, 0],
        [128, 128, 0],
        [0, 0, 128],
        [128, 0, 128],
        [0, 128, 128],
        [192, 192, 192],
        [128, 128, 128],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [0, 0, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    if index < 16 {
        return Rgb(BASIC[usize::from(index)]);
    }
    if index >= 232 {
        return Rgb([8 + (index - 232) * 10; 3]);
    }
    let index = index - 16;
    let level = |value| if value == 0 { 0 } else { 55 + value * 40 };
    Rgb([level(index / 36), level(index / 6 % 6), level(index % 6)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme::Theme;

    #[test]
    fn blending_matches_reference_and_does_not_guess_unknown_terminal_colors() {
        let mut theme = Theme::parse(
            "'picker:selected'={bg='#363646'}\n'picker border'={bg='#202020'}",
            true,
        )
        .unwrap();
        theme.background_blend = 0.25;
        assert_eq!(
            theme.blended("picker", "", "", true).bg,
            Some(Color::Rgb(49, 49, 63))
        );
        assert_eq!(
            theme.style("picker", "", "", true).bg,
            Some(Color::Rgb(54, 54, 70))
        );
        theme.colors.insert(
            "picker:selected".into(),
            ratatui::style::Style::new().bg(Color::DarkGray),
        );
        assert_eq!(
            theme.blended("picker", "", "", true).bg,
            Some(Color::DarkGray)
        );
        theme.terminal.palette.insert(8, Rgb([128; 3]));
        assert_eq!(
            theme.blended("picker", "", "", true).bg,
            Some(Color::Rgb(112, 112, 112))
        );
        theme.colors.insert(
            "picker".into(),
            ratatui::style::Style::new().bg(Color::Reset),
        );
        assert_eq!(
            theme.blended("picker", "", "", true).bg,
            Some(Color::DarkGray)
        );
        theme.terminal.background = Some(Rgb([0; 3]));
        assert_eq!(
            theme.blended("picker", "", "", true).bg,
            Some(Color::Rgb(111, 111, 111))
        );
    }

    #[test]
    fn contrast_preserves_readable_colors_and_handles_both_surface_polarities() {
        for (surface, background, edge) in [
            (Rgb([40, 42, 53]), Rgb([79, 139, 87]), Rgb([255; 3])),
            (Rgb([250; 3]), Rgb([80, 130, 80]), Rgb([0; 3])),
        ] {
            let adjusted = background.highlight(surface);
            assert!(adjusted.ratio(edge) >= 7.0);
            let foreground = Rgb([182, 149, 243]).foreground(adjusted);
            assert!(foreground.ratio(adjusted) >= 4.5);
            assert_eq!(edge.foreground(adjusted), edge);
        }
        let terminal = TerminalColors::default();
        assert_eq!(terminal.resolve(Color::Green), None);
        assert_eq!(
            terminal.resolve_fallback(Color::Green),
            Some(Rgb([0, 128, 0]))
        );
        assert_eq!(terminal.resolve_fallback(Color::Reset), None);
    }
}
