use std::collections::BTreeMap;
use std::fs;

use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;

use super::config::Configuration;

pub mod colors;

const DEFAULT_THEME: &str = include_str!("assets/default.toml");
const COLOR_FIELDS: &[&str] = &[
    "fg",
    "bg",
    "bold",
    "italic",
    "underline",
    "strikethrough",
    "reverse",
];

#[derive(Clone, Debug, Default)]
pub struct Theme {
    pub colors: BTreeMap<String, Style>,
    pub background_blend: f64,
    pub terminal: colors::TerminalColors,
}

fn normalize_selector(value: &str) -> (String, bool) {
    let mut fields: Vec<_> = value.split_whitespace().collect();
    let Some(last) = fields.last().copied() else {
        return (String::new(), false);
    };
    let suffix = last.ends_with(":selected");
    let selected = if suffix {
        fields.pop();
        if let Some(base) = last
            .strip_suffix(":selected")
            .filter(|base| !base.is_empty())
        {
            fields.push(base);
        }
        true
    } else if let Some(index) = fields.iter().position(|value| *value == "selected") {
        fields.remove(index);
        true
    } else {
        false
    };
    let mut key = fields.join(" ");
    if selected {
        key.push_str(":selected");
    }
    (key, suffix)
}

pub fn parse_color(value: &str) -> Color {
    const COLORS: &[(&str, Color)] = &[
        ("black", Color::Black),
        ("red", Color::Red),
        ("green", Color::Green),
        ("yellow", Color::Yellow),
        ("blue", Color::Blue),
        ("magenta", Color::Magenta),
        ("cyan", Color::Cyan),
        ("white", Color::Gray),
        ("bright black", Color::DarkGray),
        ("bright red", Color::LightRed),
        ("bright green", Color::LightGreen),
        ("bright yellow", Color::LightYellow),
        ("bright blue", Color::LightBlue),
        ("bright magenta", Color::LightMagenta),
        ("bright cyan", Color::LightCyan),
        ("bright white", Color::White),
    ];
    if let Some((_, color)) = COLORS.iter().find(|(name, _)| *name == value) {
        return *color;
    }
    if let Some(hex) = value.strip_prefix('#').filter(|hex| hex.len() == 6) {
        if let Ok(number) = u32::from_str_radix(hex, 16) {
            return Color::Rgb((number >> 16) as u8, (number >> 8) as u8, number as u8);
        }
    }
    if let Ok(index) = value
        .strip_prefix("ansi-color-")
        .unwrap_or(value)
        .parse::<u8>()
    {
        return Color::Indexed(index);
    }
    Color::Reset
}

fn parse_style(value: &toml::Value) -> Result<Style, String> {
    if let Some(color) = value.as_str() {
        return Ok(Style::new().fg(parse_color(color)));
    }
    let table = value.as_table().ok_or("color must be a string or table")?;
    let mut style = Style::new();
    for (name, foreground) in [("fg", true), ("bg", false)] {
        if let Some(color) = table.get(name) {
            let color = color
                .as_str()
                .ok_or_else(|| format!("color {name} must be a string"))?;
            if !color.is_empty() {
                if foreground {
                    style.fg = Some(parse_color(color));
                } else {
                    style.bg = Some(parse_color(color));
                }
            }
        }
    }
    for (name, modifier) in [
        ("bold", Modifier::BOLD),
        ("italic", Modifier::ITALIC),
        ("underline", Modifier::UNDERLINED),
        ("strikethrough", Modifier::CROSSED_OUT),
        ("reverse", Modifier::REVERSED),
    ] {
        if let Some(value) = table.get(name) {
            if value
                .as_bool()
                .ok_or_else(|| format!("color {name} must be a boolean"))?
            {
                style = style.add_modifier(modifier);
            } else {
                style = style.remove_modifier(modifier);
            }
        }
    }
    Ok(style)
}

pub(super) fn color_layer(value: Option<&toml::Value>) -> Result<BTreeMap<String, Style>, String> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let table = value.as_table().ok_or("colors must be a table")?;
    let mut normalized = BTreeMap::new();
    // Resolve old spellings first so the explicit suffix wins within a layer.
    for suffix in [false, true] {
        for (key, value) in table {
            let (key, is_suffix) = normalize_selector(key);
            if is_suffix == suffix {
                normalized.insert(key, parse_style(value)?);
            }
        }
    }
    Ok(normalized)
}

pub(super) fn blend(value: &toml::Value, path: &str) -> Result<f64, String> {
    let number = value
        .as_float()
        .or_else(|| value.as_integer().map(|number| number as f64))
        .ok_or_else(|| format!("{path} must be a number"))?;
    if !number.is_finite() || !(0.0..=1.0).contains(&number) {
        return Err(format!(
            "invalid value for '{path}': expected 0.0 to 1.0, got {number}"
        ));
    }
    Ok(number)
}

impl Theme {
    pub fn parse(source: &str, dark: bool) -> Result<Self, String> {
        let table: toml::Table = toml::from_str(source).map_err(|error| error.to_string())?;
        let structured = ["colors", "light", "dark"].iter().any(|key| {
            table
                .get(*key)
                .and_then(toml::Value::as_table)
                .is_some_and(|table| {
                    table
                        .keys()
                        .any(|key| !COLOR_FIELDS.contains(&key.as_str()))
                })
        });
        if !structured {
            return Ok(Self {
                colors: color_layer(Some(&toml::Value::Table(table)))?,
                background_blend: 0.0,
                terminal: colors::TerminalColors::new(dark),
            });
        }
        for name in ["light", "dark"] {
            if let Some(value) = table
                .get(name)
                .and_then(|value| value.get("background_blend"))
            {
                blend(value, &format!("{name}.background_blend"))?;
            }
        }
        let mut colors = color_layer(table.get("colors"))?;
        let variant = table.get(if dark { "dark" } else { "light" });
        colors.extend(color_layer(variant.and_then(|value| value.get("colors")))?);
        let background_blend = variant
            .and_then(|value| value.get("background_blend"))
            .map(|value| blend(value, "background_blend"))
            .transpose()?
            .unwrap_or(0.0);
        Ok(Self {
            colors,
            background_blend,
            terminal: colors::TerminalColors::new(dark),
        })
    }

    pub fn resolve(
        config: &Configuration,
        dark: bool,
        kk_colors: &toml::Table,
    ) -> Result<Self, String> {
        let mode = if dark { "dark" } else { "light" };
        let name = match config.get(&["ui", "theme"]) {
            None => "",
            Some(toml::Value::String(name)) => name,
            Some(toml::Value::Table(modes)) => modes
                .get(mode)
                .map(|value| value.as_str().ok_or("theme name must be a string"))
                .transpose()?
                .unwrap_or(""),
            _ => return Err("ui.theme must be a string or table".into()),
        };
        let mut theme = if name.is_empty() {
            Self::parse(DEFAULT_THEME, dark)?
        } else {
            let path = config
                .paths
                .directory
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(""))
                .join("themes")
                .join(format!("{name}.toml"));
            let source = fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            Self::parse(&source, dark)?
        };
        // Match jjui's CLI color allowlist; UI roles belong to the TUI theme.
        let backend_colors = [
            "diff added",
            "diff renamed",
            "diff copied",
            "diff modified",
            "diff removed",
            "bookmark",
            "change_id",
            "commit_id",
            "conflict",
        ]
        .into_iter()
        .filter_map(|key| {
            kk_colors
                .get(key)
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect();
        theme
            .colors
            .extend(color_layer(Some(&toml::Value::Table(backend_colors)))?);
        theme
            .colors
            .extend(color_layer(config.get(&["ui", "colors"]))?);
        if let Some(value) = config.get(&["ui", "background_blend"]) {
            match value {
                toml::Value::Table(modes) => {
                    for (mode, value) in modes {
                        if mode == "light" || mode == "dark" {
                            blend(value, &format!("ui.background_blend.{mode}"))?;
                        }
                    }
                    if let Some(value) = modes.get(mode) {
                        theme.background_blend = blend(value, "ui.background_blend")?;
                    }
                }
                value => theme.background_blend = blend(value, "ui.background_blend")?,
            }
        }
        for (source, destination) in [
            ("diff added", "added"),
            ("diff renamed", "renamed"),
            ("diff copied", "copied"),
            ("diff modified", "modified"),
            ("diff removed", "deleted"),
        ] {
            if let Some(style) = theme.colors.get(source).copied() {
                theme.colors.insert(destination.into(), style);
            }
        }
        Ok(theme)
    }

    pub fn style(&self, scope: &str, component: &str, role: &str, selected: bool) -> Style {
        let base = candidates(scope, component, role);
        let mut keys = Vec::new();
        if selected {
            let context = candidates(scope, component, "");
            let roles: Vec<_> = base
                .iter()
                .filter(|key| !context.contains(key))
                .cloned()
                .collect();
            keys.extend(roles.iter().map(|key| format!("{key}:selected")));
            keys.extend(roles);
            keys.extend(context.iter().map(|key| format!("{key}:selected")));
            keys.push(":selected".into());
            keys.extend(context);
        } else {
            keys.extend(base);
        }
        keys.iter()
            .rev()
            .filter_map(|key| self.colors.get(key))
            .fold(Style::new(), |style, overlay| style.patch(*overlay))
    }

    pub fn blended(&self, scope: &str, component: &str, role: &str, selected: bool) -> Style {
        self.blend_background(
            self.style(scope, component, role, selected),
            scope,
            component,
            self.background_blend,
        )
    }

    pub fn selection(&self, scope: &str, component: &str, role: &str, selected: bool) -> Style {
        if selected {
            self.blended(scope, component, role, true)
        } else {
            self.style(scope, component, role, false)
        }
    }

    pub fn blend_background(
        &self,
        mut style: Style,
        scope: &str,
        component: &str,
        ratio: f64,
    ) -> Style {
        if ratio == 0.0 {
            return style;
        }
        let Some(base) = style.bg.and_then(|color| self.terminal.resolve(color)) else {
            return style;
        };
        let surface = self
            .style(scope, component, "", false)
            .bg
            .or_else(|| self.style(scope, component, "border", false).bg);
        let target = match surface {
            None | Some(Color::Reset) => self.terminal.background,
            Some(color) => self.terminal.resolve(color),
        };
        if let Some(target) = target {
            style.bg = Some(base.blend(target, ratio).color());
        }
        style
    }
}

fn candidates(scope: &str, component: &str, role: &str) -> Vec<String> {
    let mut result = Vec::new();
    for parts in [
        vec![scope, component, role],
        vec![scope, component],
        vec![scope, role],
        vec![scope],
        vec![component, role],
        vec![component],
        vec![role],
    ] {
        let key = parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !key.is_empty() && !result.contains(&key) {
            result.push(key);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::tui::config::ConfigPaths;

    fn config(directory: &Path) -> Configuration {
        Configuration::embedded(ConfigPaths {
            directory: Some(directory.into()),
            overrides_repository: false,
            history: directory.join("history"),
        })
        .unwrap()
    }

    #[test]
    fn default_theme_resolves_mode_variants() {
        let light = Theme::parse(DEFAULT_THEME, false).unwrap();
        let dark = Theme::parse(DEFAULT_THEME, true).unwrap();
        assert_eq!(light.background_blend, 0.4);
        assert_eq!(dark.background_blend, 0.4);
        assert_eq!(light.colors[":selected"].bg, Some(Color::Gray));
        assert_eq!(dark.colors[":selected"].bg, Some(Color::DarkGray));
        assert_eq!(light.colors["revset completion"].bg, Some(Color::Reset));
    }

    #[test]
    fn legacy_color_names_are_not_mistaken_for_structured_themes() {
        let theme = Theme::parse("light={fg='red'}\nselected={bg='blue'}", false).unwrap();
        assert_eq!(theme.colors["light"].fg, Some(Color::Red));
        assert_eq!(theme.colors[":selected"].bg, Some(Color::Blue));
    }

    #[test]
    fn suffix_selectors_win_over_legacy_spellings() {
        let theme = Theme::parse("'selected text'='red'\n 'text:selected'='blue'", true).unwrap();
        assert_eq!(theme.style("", "", "text", true).fg, Some(Color::Blue));
    }

    #[test]
    fn role_colors_remain_authoritative_when_selected_and_false_overrides_true() {
        let theme = Theme::parse(
            "text={fg='green',bold=true}\n 'revisions text'={bold=false}\n \
             selected={fg='white',bg='blue'}",
            true,
        )
        .unwrap();
        let style = theme.style("revisions", "", "text", true);
        assert_eq!(style.fg, Some(Color::Green));
        assert_eq!(style.bg, Some(Color::Blue));
        assert!(!style.add_modifier.contains(Modifier::BOLD));
        assert!(style.sub_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn explicit_default_background_overrides_inherited_selection() {
        let theme = Theme::parse(
            "selected={bg='blue'}\n'revisions:selected'={bg='default'}",
            true,
        )
        .unwrap();
        assert_eq!(
            theme.style("revisions", "", "", true).bg,
            Some(Color::Reset)
        );
    }

    #[test]
    fn custom_theme_replaces_default_then_kk_and_inline_colors_override() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("themes")).unwrap();
        fs::write(
            temp.path().join("themes/custom.toml"),
            "[colors]\ntitle='yellow'\n[dark]\nbackground_blend=0.2",
        )
        .unwrap();
        let mut config = config(temp.path());
        config
            .overlay(
                "[ui]\ntheme='custom'\n[ui.colors]\ninline='magenta'",
                temp.path(),
            )
            .unwrap();
        let kk = toml::from_str("change_id='cyan'").unwrap();
        let theme = Theme::resolve(&config, true, &kk).unwrap();
        assert_eq!(theme.colors["title"].fg, Some(Color::Yellow));
        assert_eq!(theme.colors["change_id"].fg, Some(Color::Cyan));
        assert_eq!(theme.colors["inline"].fg, Some(Color::Magenta));
        assert!(!theme.colors.contains_key("dimmed"));
        assert_eq!(theme.background_blend, 0.2);
    }

    #[test]
    fn cli_error_colors_do_not_override_flash_theme() {
        let config = config(Path::new(""));
        let cli: toml::Table = toml::from_str(include_str!("../config/colors.toml")).unwrap();
        let theme = Theme::resolve(&config, true, cli["colors"].as_table().unwrap()).unwrap();
        let error = theme.style("flash", "", "error", false);
        assert_eq!(error.fg, Some(Color::Red));
        assert_eq!(error.bg, None);
    }

    #[test]
    fn validates_inactive_variants_and_explicit_zero_blend() {
        assert!(Theme::parse("[dark]\nbackground_blend=1.5", false).is_err());
        let mut config = config(Path::new(""));
        config
            .overlay("[ui]\nbackground_blend=0", Path::new(""))
            .unwrap();
        assert_eq!(
            Theme::resolve(&config, true, &toml::Table::new())
                .unwrap()
                .background_blend,
            0.0
        );
        assert!(
            config
                .overlay("[ui]\nbackground_blend={light=nan}", Path::new(""))
                .is_err()
        );
        config.document["ui"]["background_blend"] =
            toml::Table::from_iter([("light".into(), toml::Value::Float(f64::NAN))]).into();
        assert!(Theme::resolve(&config, true, &toml::Table::new()).is_err());
    }

    #[test]
    fn terminal_color_spelling_and_indexed_colors_match_the_reference() {
        assert_eq!(parse_color("bright cyan"), Color::LightCyan);
        assert_eq!(parse_color("ansi-color-62"), Color::Indexed(62));
        assert_eq!(parse_color("#123456"), Color::Rgb(0x12, 0x34, 0x56));
        assert_eq!(parse_color("256"), Color::Reset);
    }
}
