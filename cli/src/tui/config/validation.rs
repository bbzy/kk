use super::Configuration;
use crate::tui::theme;

enum Kind {
    Table,
    String,
    Integer,
    Number,
    Boolean,
    Strings,
}

impl Kind {
    fn accepts(&self, value: &toml::Value) -> bool {
        match self {
            Self::Table => value.is_table(),
            Self::String => value.is_str(),
            Self::Integer => value.is_integer(),
            Self::Number => value.is_float() || value.is_integer(),
            Self::Boolean => value.is_bool(),
            Self::Strings => value
                .as_array()
                .is_some_and(|values| values.iter().all(toml::Value::is_str)),
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Table => "a table",
            Self::String => "a string",
            Self::Integer => "an integer",
            Self::Number => "a number",
            Self::Boolean => "a boolean",
            Self::Strings => "an array of strings",
        }
    }
}

impl Configuration {
    pub(super) fn validate_values(&self) -> Result<(), String> {
        // Keep unknown keys available to Lua, as the Go decoder does. Validate
        // the fields consumed by the UI so mistyped values cannot become defaults.
        for (kind, paths) in [
            (
                Kind::Table,
                &[
                    "ui",
                    "suggest",
                    "suggest.exec",
                    "revisions",
                    "preview",
                    "oplog",
                    "git",
                    "askpass",
                    "bookmark",
                ][..],
            ),
            (
                Kind::String,
                &[
                    "bindings_profile",
                    "revisions.template",
                    "revisions.revset",
                    "git.default_remote",
                    "preview.position",
                    "suggest.exec.mode",
                ][..],
            ),
            (
                Kind::Integer,
                &[
                    "limit",
                    "ui.auto_refresh_interval",
                    "ui.flash_message_display_seconds",
                    "revisions.log_batch_size",
                    "oplog.limit",
                ][..],
            ),
            (
                Kind::Number,
                &[
                    "preview.width_percentage",
                    "preview.width_increment_percentage",
                ][..],
            ),
            (
                Kind::Boolean,
                &[
                    "ui.mouse_support",
                    "revisions.log_batching",
                    "preview.show_at_start",
                    "askpass.enabled",
                    "bookmark.interactive_bookmark_pane",
                ][..],
            ),
            (
                Kind::Strings,
                &[
                    "preview.revision_command",
                    "preview.evolog_command",
                    "preview.oplog_command",
                    "preview.file_command",
                ][..],
            ),
        ] {
            for path in paths {
                if let Some(value) = self.get(&path.split('.').collect::<Vec<_>>()) {
                    if !kind.accepts(value) {
                        return Err(format!("{path} must be {}", kind.name()));
                    }
                }
            }
        }
        if let Some(value) = self
            .get(&["preview", "position"])
            .and_then(toml::Value::as_str)
        {
            if !["auto", "bottom", "right"].contains(&value) {
                return Err("preview.position must be auto, bottom, or right".into());
            }
        }
        if let Some(value) = self.get(&["ui", "set_window_title"]) {
            if !value.is_bool() && !matches!(value.as_str(), Some("base" | "full")) {
                return Err("ui.set_window_title must be true, false, base, or full".into());
            }
        }
        if let Some(value) = self.get(&["ui", "theme"]) {
            match value {
                toml::Value::String(_) => {}
                toml::Value::Table(variants) => {
                    for name in ["light", "dark"] {
                        if variants.get(name).is_some_and(|value| !value.is_str()) {
                            return Err(format!("ui.theme.{name} must be a string"));
                        }
                    }
                }
                _ => return Err("ui.theme must be a string or table".into()),
            }
        }
        theme::color_layer(self.get(&["ui", "colors"]))?;
        if let Some(value) = self.get(&["ui", "background_blend"]) {
            if let Some(variants) = value.as_table() {
                for name in ["light", "dark"] {
                    if let Some(value) = variants.get(name) {
                        theme::blend(value, &format!("ui.background_blend.{name}"))?;
                    }
                }
            } else {
                theme::blend(value, "ui.background_blend")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::tui::config::ConfigPaths;

    #[test]
    fn mistyped_known_fields_fail_without_partially_applying_the_overlay() {
        let mut config = Configuration::embedded(ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "unused".into(),
        })
        .unwrap();
        let original = config.document.clone();
        for source in [
            "[ui]\nmouse_support = 'yes'",
            "[revisions]\nlog_batch_size = 5.5",
            "[preview]\nrevision_command = ['show', 3]",
            "[preview]\nposition = 'left'",
            "[ui]\nset_window_title = 'off'",
            "[ui]\ntheme = {light=3}",
            "[ui]\nbackground_blend = {dark=1.1}",
            "[ui.colors]\nerror = {bold='yes'}",
            "[askpass]\nenabled = 1",
            "preview = false",
            "[suggest]\nexec = 'regex'",
            "[[actions]]\nname='test'\nlua='return'\nkey='x'",
            "[[actions]]\nname='test'\nlua='return'\nkey='x'\nseq=['g','x']\nscope='ui'",
        ] {
            assert!(config.overlay(source, Path::new("")).is_err(), "{source}");
            assert_eq!(config.document, original, "{source}");
        }
        config
            .overlay(
                "[preview]\nwidth_percentage = 65\n[my_lua_config]\ncustom = 'retained'",
                Path::new(""),
            )
            .unwrap();
        assert_eq!(config.number(&["preview", "width_percentage"]), Some(65.0));
        assert_eq!(
            config
                .get(&["my_lua_config", "custom"])
                .and_then(toml::Value::as_str),
            Some("retained")
        );
    }
}
