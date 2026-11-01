use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use super::bindings::Binding;
use super::bindings::Keys;

mod validation;

const DEFAULT_CONFIG: &str = include_str!("assets/config.toml");
const DEFAULT_BINDINGS: &str = include_str!("assets/bindings.toml");
const ACTION_CATALOG: &str = include_str!("assets/actions.toml");

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Action {
    pub name: String,
    pub lua: String,
    pub args: toml::Table,
    pub desc: String,
    pub key: Keys,
    pub seq: Keys,
    pub scope: String,
}

#[derive(Clone, Debug)]
pub struct ConfigPaths {
    pub directory: Option<PathBuf>,
    pub overrides_repository: bool,
    pub history: PathBuf,
}

impl ConfigPaths {
    pub fn from_environment(env: &HashMap<OsString, OsString>) -> Self {
        let value = |key: &str| {
            env.get(std::ffi::OsStr::new(key))
                .filter(|value| !value.is_empty())
        };
        let home = value("HOME")
            .or_else(|| value("USERPROFILE"))
            .map(PathBuf::from);
        let override_directory = value("KKUI_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
        let mut candidates = Vec::new();
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = &home {
                candidates.push(home.join(".config"));
            }
            if let Some(xdg) = value("XDG_CONFIG_HOME") {
                candidates.push(PathBuf::from(xdg));
            }
            if let Some(home) = &home {
                candidates.push(home.join("Library/Application Support"));
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(appdata) = value("APPDATA") {
                candidates.push(PathBuf::from(appdata));
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            if let Some(xdg) = value("XDG_CONFIG_HOME") {
                candidates.push(PathBuf::from(xdg));
            } else if let Some(home) = &home {
                candidates.push(home.join(".config"));
            }
        }
        let directory = override_directory.clone().or_else(|| {
            candidates
                .iter()
                .map(|path| path.join("jjui"))
                .find(|path| path.join("config.toml").exists())
                .or_else(|| candidates.first().map(|path| path.join("jjui")))
        });
        #[cfg(target_os = "macos")]
        let cache = home.as_ref().map(|path| path.join("Library/Caches"));
        #[cfg(target_os = "windows")]
        let cache = value("LOCALAPPDATA").map(PathBuf::from);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let cache = value("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|path| path.join(".cache")));
        let temporary = value("TEMP_DIR")
            .or_else(|| value("TMPDIR"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self {
            directory,
            overrides_repository: override_directory.is_some(),
            history: cache.unwrap_or(temporary).join("jjui/history"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Configuration {
    pub document: toml::Table,
    pub bindings: Vec<Binding>,
    pub actions: Vec<Action>,
    pub paths: ConfigPaths,
    pub lua_sources: Vec<(PathBuf, String)>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Builtin {
    pub name: String,
    pub scopes: Vec<String>,
}

pub fn builtins() -> Result<BTreeMap<String, Builtin>, String> {
    #[derive(Deserialize)]
    struct Catalog {
        actions: Vec<Builtin>,
    }
    let mut catalog: Catalog = toml::from_str(ACTION_CATALOG).map_err(|error| error.to_string())?;
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        catalog
            .actions
            .retain(|action| action.name != "ui.open_rbuild");
    }
    Ok(catalog
        .actions
        .into_iter()
        .map(|action| (action.name.clone(), action))
        .collect())
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn merge_table(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        if let (Some(toml::Value::Table(previous)), toml::Value::Table(next)) =
            (base.get_mut(&key), &value)
        {
            merge_table(previous, next.clone());
        } else {
            base.insert(key, value);
        }
    }
}

fn merge_configuration(base: &mut toml::Table, overlay: toml::Table) {
    if let (Some(previous), Some(next)) = (
        base.get_mut("ui").and_then(toml::Value::as_table_mut),
        overlay.get("ui").and_then(toml::Value::as_table),
    ) {
        // The reference's variant decoders retain the scalar fallback when a
        // later layer supplies only one appearance mode.
        for key in ["theme", "background_blend"] {
            if next.get(key).is_some_and(toml::Value::is_table) {
                if let Some(value) = previous.get_mut(key).filter(|value| !value.is_table()) {
                    *value = toml::Value::Table(
                        [
                            ("light".into(), value.clone()),
                            ("dark".into(), value.clone()),
                        ]
                        .into_iter()
                        .collect(),
                    );
                }
            }
        }
        // Color selectors are map entries: replacing one must also clear its
        // old foreground and modifiers, while retaining unmentioned selectors.
        if let (Some(previous), Some(next)) = (
            previous
                .get_mut("colors")
                .and_then(toml::Value::as_table_mut),
            next.get("colors").and_then(toml::Value::as_table),
        ) {
            for key in next.keys() {
                previous.remove(key);
            }
        }
    }
    merge_table(base, overlay);
}

impl Configuration {
    pub fn load(paths: ConfigPaths, repository: &Path) -> Result<Self, String> {
        let mut config = Self::embedded(paths)?;
        let mut directories = Vec::new();
        if let Some(path) = &config.paths.directory {
            directories.push(path.clone());
        }
        if !config.paths.overrides_repository {
            directories.push(repository.join(".jjui"));
        }
        for directory in &directories {
            let path = directory.join("config.toml");
            if let Some(source) = read_optional(&path)? {
                config
                    .overlay(&source, directory)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
            }
        }
        for directory in directories {
            let path = directory.join("config.lua");
            if let Some(source) = read_optional(&path)? {
                config.lua_sources.push((path, source));
            }
        }
        Ok(config)
    }

    pub fn embedded(paths: ConfigPaths) -> Result<Self, String> {
        let mut config = Self {
            document: toml::Table::new(),
            bindings: Vec::new(),
            actions: Vec::new(),
            paths,
            lua_sources: Vec::new(),
            warnings: Vec::new(),
        };
        config.overlay(DEFAULT_CONFIG, Path::new(""))?;
        let bindings = DEFAULT_BINDINGS
            .lines()
            .filter(|line| {
                cfg!(any(target_os = "linux", target_os = "macos"))
                    || !line.contains("ui.open_rbuild")
            })
            .collect::<Vec<_>>()
            .join("\n");
        config.overlay(&bindings, Path::new(""))?;
        Ok(config)
    }

    pub fn overlay(&mut self, source: &str, base_directory: &Path) -> Result<(), String> {
        // Apply to a copy so invalid user configuration never partially replaces
        // a usable configuration during a live reload.
        let mut next = self.clone();
        next.apply_overlay(source, base_directory)?;
        *self = next;
        Ok(())
    }

    fn apply_overlay(&mut self, source: &str, base_directory: &Path) -> Result<(), String> {
        let mut overlay: toml::Table = toml::from_str(source).map_err(|error| error.to_string())?;
        for (section, warning) in [
            (
                "custom_commands",
                "[custom_commands] is no longer supported; define [[actions]] and [[bindings]] \
                 instead",
            ),
            (
                "leader",
                "[leader] is no longer supported; use sequence bindings via [[bindings]].seq",
            ),
        ] {
            if overlay.contains_key(section) {
                self.warnings.push(warning.into());
            }
        }
        if let Some(profile) = overlay.get("bindings_profile") {
            let profile = profile
                .as_str()
                .ok_or("bindings_profile must be a string")?;
            if !profile.is_empty() && profile != ":builtin" {
                let path = base_directory.join(profile);
                let source = fs::read_to_string(&path).map_err(|error| {
                    format!("loading bindings profile {}: {error}", path.display())
                })?;
                #[derive(Deserialize)]
                struct Profile {
                    #[serde(default)]
                    bindings: Vec<Binding>,
                }
                let profile: Profile =
                    toml::from_str(&source).map_err(|error| error.to_string())?;
                self.bindings = profile.bindings;
            }
        }
        if let Some(actions) = overlay.remove("actions") {
            let actions: Vec<Action> = actions
                .try_into()
                .map_err(|error: toml::de::Error| error.to_string())?;
            for action in actions {
                if !action.key.as_slice().is_empty() || !action.seq.as_slice().is_empty() {
                    self.bindings.push(Binding {
                        action: action.name.clone(),
                        scope: action.scope.clone(),
                        desc: action.desc.clone(),
                        key: action.key.clone(),
                        seq: action.seq.clone(),
                        args: toml::Table::new(),
                    });
                }
                self.actions.push(action);
            }
        }
        if let Some(bindings) = overlay.remove("bindings") {
            let bindings: Vec<Binding> = bindings
                .try_into()
                .map_err(|error: toml::de::Error| error.to_string())?;
            self.bindings.extend(bindings);
        }
        merge_configuration(&mut self.document, overlay);
        self.validate()
    }

    pub fn get(&self, path: &[&str]) -> Option<&toml::Value> {
        let (first, rest) = path.split_first()?;
        let mut value = self.document.get(*first)?;
        for key in rest {
            value = value.as_table()?.get(*key)?;
        }
        Some(value)
    }

    pub fn number(&self, path: &[&str]) -> Option<f64> {
        self.get(path).and_then(|value| {
            value
                .as_float()
                .or_else(|| value.as_integer().map(|value| value as f64))
        })
    }

    pub fn action(&self, name: &str) -> Option<&Action> {
        self.actions
            .iter()
            .rev()
            .find(|action| action.name.trim() == name)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_values()?;
        if let Some(value) = self.get(&["suggest", "exec", "mode"]) {
            super::suggestions::Mode::parse(
                value.as_str().ok_or("suggest.exec.mode must be a string")?,
            )?;
        }
        let catalog = builtins()?;
        for action in &self.actions {
            if action.name.trim().is_empty() || action.lua.trim().is_empty() {
                return Err("actions: name and lua are required".into());
            }
            if !action.args.is_empty() {
                return Err("actions.args is not supported; pass args in binding or lua".into());
            }
            let key = !action.key.as_slice().is_empty();
            let seq = !action.seq.as_slice().is_empty();
            if key && seq {
                return Err("actions: must set exactly one of key or seq".into());
            }
            if (key || seq) && action.scope.trim().is_empty() {
                return Err("actions: scope is required when key or seq is set".into());
            }
        }
        for binding in &self.bindings {
            if binding.action.trim().is_empty() {
                continue;
            }
            // An omitted scope disables the binding, but the reference still
            // validates its action name and arguments.
            if !binding.scope.trim().is_empty() {
                binding.validate()?;
            }
            if self.action(binding.action.trim()).is_some() {
                continue;
            }
            if !catalog.contains_key(binding.action.trim()) {
                return Err(format!("unknown action {:?}", binding.action));
            }
            validate_arguments(binding.action.trim(), &binding.args)?;
        }
        Ok(())
    }
}

pub fn validate_arguments(name: &str, args: &toml::Table) -> Result<(), String> {
    let (field, kind, required) = match name {
        "diff.show" | "ui.preview.show" => ("content", "string", true),
        "revisions.details.select_file" => ("file", "string", true),
        "revisions.diff_range.target_picker" => ("target", "enum:to|from", true),
        "revisions.duplicate.set_target"
        | "revisions.rebase.set_target"
        | "revisions.revert.set_target" => ("target", "enum:onto|after|before|insert", true),
        "revisions.new_between.set_target" => ("target", "enum:before|after", true),
        "revisions.rebase.set_source" => ("source", "enum:revision|branch|source", true),
        "revisions.open_set_bookmark" => ("value", "string", false),
        "revset.set" => ("value", "string", true),
        "ui.change_theme" => ("name", "string", true),
        "revset.edit" => ("clear", "bool", false),
        "annotation.confirmation.apply"
        | "bookmark_pane.confirmation.apply"
        | "revisions.abandon.apply"
        | "revisions.apply"
        | "revisions.bookmark_target.apply"
        | "revisions.details.confirmation.apply"
        | "revisions.duplicate.apply"
        | "revisions.evolog.apply"
        | "revisions.inline_describe.accept"
        | "revisions.inline_describe.confirmation.apply"
        | "revisions.rebase.apply"
        | "revisions.revert.apply"
        | "revisions.squash.apply"
        | "revisions.target_picker.apply" => ("force", "bool", false),
        _ => ("", "", false),
    };
    if required && !args.contains_key(field) {
        return Err(format!("action {name:?} requires argument {field:?}"));
    }
    for (key, value) in args {
        if key != field {
            return Err(format!("action {name:?} does not accept argument {key:?}"));
        }
        let valid = match kind {
            "string" => value.is_str(),
            "bool" => value.is_bool(),
            kind => kind.strip_prefix("enum:").is_some_and(|variants| {
                value
                    .as_str()
                    .is_some_and(|value| variants.split('|').any(|variant| variant == value))
            }),
        };
        if !valid {
            return Err(format!("action {name:?} argument {key:?} must be {kind}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(directory: &Path, override_repository: bool) -> ConfigPaths {
        ConfigPaths {
            directory: Some(directory.to_owned()),
            overrides_repository: override_repository,
            history: directory.join("history"),
        }
    }

    #[test]
    fn frozen_defaults_cover_the_action_inventory() {
        let catalog = builtins().unwrap();
        assert_eq!(
            catalog.len(),
            if cfg!(any(target_os = "linux", target_os = "macos")) {
                362
            } else {
                361
            }
        );
        assert!(catalog.values().all(|action| !action.scopes.is_empty()));
        let config = Configuration::embedded(paths(Path::new(""), false)).unwrap();
        assert!(config.bindings.len() > 300);
        assert_eq!(
            config
                .get(&["preview", "show_at_start"])
                .and_then(toml::Value::as_bool),
            Some(false)
        );
        assert!(config.action("revisions.evolog.split").is_some());
    }

    #[test]
    fn arguments_match_the_frozen_reference_for_every_builtin() {
        #[derive(Deserialize)]
        struct Case {
            name: String,
            args: toml::Table,
            valid: bool,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("assets/action-arguments.json")).unwrap();
        for case in cases {
            let result = validate_arguments(&case.name, &case.args);
            assert_eq!(
                result.is_ok(),
                case.valid,
                "{} {:?}: {result:?}",
                case.name,
                case.args
            );
        }
    }

    #[test]
    fn overlays_keep_unmentioned_values_and_replace_color_selectors() {
        let mut config = Configuration::embedded(paths(Path::new(""), false)).unwrap();
        config
            .overlay(
                "[ui]\nmouse_support = false\n[ui.colors]\ncustom = { fg = 'red', bold = false }",
                Path::new(""),
            )
            .unwrap();
        config
            .overlay("[ui.colors]\ncustom = { bg = 'blue' }", Path::new(""))
            .unwrap();
        assert_eq!(
            config
                .get(&["ui", "mouse_support"])
                .and_then(toml::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            config
                .get(&["ui", "colors", "custom", "fg"])
                .and_then(toml::Value::as_str),
            None
        );
        assert_eq!(
            config
                .get(&["ui", "colors", "custom", "bold"])
                .and_then(toml::Value::as_bool),
            None
        );
    }

    #[test]
    fn layered_configuration_matches_the_reference() {
        #[derive(Deserialize)]
        struct Case {
            layers: Vec<String>,
            valid: bool,
            theme_light: Option<String>,
            theme_dark: Option<String>,
            blend_light: Option<f64>,
            blend_dark: Option<f64>,
            colors: Option<BTreeMap<String, serde_json::Value>>,
        }
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("assets/config-layers.json")).unwrap();
        for case in cases {
            let mut config = Configuration::embedded(paths(Path::new(""), false)).unwrap();
            let result = case
                .layers
                .iter()
                .try_for_each(|layer| config.overlay(layer, Path::new("")));
            assert_eq!(result.is_ok(), case.valid, "{:?}: {result:?}", case.layers);
            if !case.valid {
                continue;
            }
            for (mode, theme, blend) in [
                ("light", case.theme_light, case.blend_light),
                ("dark", case.theme_dark, case.blend_dark),
            ] {
                let variant = |key| {
                    config.get(&["ui", key]).and_then(|value| {
                        value
                            .as_table()
                            .map_or(Some(value), |table| table.get(mode))
                    })
                };
                assert_eq!(
                    variant("theme").and_then(toml::Value::as_str).unwrap_or(""),
                    theme.as_deref().unwrap(),
                    "{:?}: {mode}",
                    case.layers
                );
                assert_eq!(
                    variant("background_blend").map(|value| {
                        super::super::theme::blend(value, "background_blend").unwrap()
                    }),
                    blend,
                    "{:?}: {mode}",
                    case.layers
                );
            }
            for (name, expected) in case.colors.unwrap() {
                let color = config.get(&["ui", "colors", &name]).unwrap();
                let field = |key| color.as_table().and_then(|table| table.get(key));
                let mut actual = serde_json::Map::new();
                for (go, rust) in [("Fg", "fg"), ("Bg", "bg")] {
                    let value = field(rust)
                        .and_then(toml::Value::as_str)
                        .or_else(|| (rust == "fg").then(|| color.as_str()).flatten());
                    actual.insert(go.into(), value.unwrap_or("").into());
                }
                for (go, rust) in [
                    ("Bold", "bold"),
                    ("Italic", "italic"),
                    ("Underline", "underline"),
                    ("Strikethrough", "strikethrough"),
                    ("Reverse", "reverse"),
                ] {
                    actual.insert(go.into(), field(rust).and_then(toml::Value::as_bool).into());
                }
                assert_eq!(
                    serde_json::Value::Object(actual),
                    expected,
                    "{:?}",
                    case.layers
                );
            }
        }
    }

    #[test]
    fn profile_replaces_defaults_and_inline_actions_precede_explicit_bindings() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(
            temp.path().join("keys.toml"),
            "bindings = [{ key = 'x', action = 'ui.quit', scope = 'ui' }]",
        )
        .unwrap();
        let mut config = Configuration::embedded(paths(temp.path(), false)).unwrap();
        config
            .overlay(
                r#"
            bindings_profile = "keys.toml"
            [[actions]]
            name = "custom"
            lua = "flash('custom')"
            key = "x"
            scope = "ui"
            [[bindings]]
            key = "x"
            scope = "ui"
            action = "ui.open_help"
        "#,
                temp.path(),
            )
            .unwrap();
        let names: Vec<_> = config
            .bindings
            .iter()
            .map(|binding| binding.action.as_str())
            .collect();
        assert_eq!(names, ["ui.quit", "custom", "ui.open_help"]);
    }

    #[test]
    fn failed_overlay_retains_previous_configuration() {
        let mut config = Configuration::embedded(paths(Path::new(""), false)).unwrap();
        let before = config.document.clone();
        let count = config.bindings.len();
        let error = config
            .overlay(
                "limit = 10\n[[bindings]]\nkey='x'\nscope='ui'\naction='missing'",
                Path::new(""),
            )
            .unwrap_err();
        assert!(error.contains("unknown action"));
        assert_eq!(config.document, before);
        assert_eq!(config.bindings.len(), count);
    }

    #[test]
    fn global_and_repository_configuration_order_matches_kkui() {
        let temp = tempfile::tempdir().unwrap();
        let global = temp.path().join("global");
        let repository = temp.path().join("repo");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(repository.join(".jjui")).unwrap();
        fs::write(global.join("config.toml"), "limit=10").unwrap();
        fs::write(global.join("config.lua"), "return 'global'").unwrap();
        fs::write(repository.join(".jjui/config.toml"), "limit=20").unwrap();
        fs::write(repository.join(".jjui/config.lua"), "return 'repo'").unwrap();
        let config = Configuration::load(paths(&global, false), &repository).unwrap();
        assert_eq!(
            config.get(&["limit"]).and_then(toml::Value::as_integer),
            Some(20)
        );
        assert_eq!(config.lua_sources.len(), 2);
        assert!(config.lua_sources[0].1.contains("global"));
        let config = Configuration::load(paths(&global, true), &repository).unwrap();
        assert_eq!(
            config.get(&["limit"]).and_then(toml::Value::as_integer),
            Some(10)
        );
        assert_eq!(config.lua_sources.len(), 1);
    }

    #[test]
    fn environment_override_requires_an_existing_directory() {
        let temp = tempfile::tempdir().unwrap();
        let mut env = HashMap::from([
            (OsString::from("HOME"), temp.path().as_os_str().to_owned()),
            (
                OsString::from("KKUI_CONFIG_DIR"),
                temp.path().join("missing").into_os_string(),
            ),
        ]);
        assert!(!ConfigPaths::from_environment(&env).overrides_repository);
        env.insert("KKUI_CONFIG_DIR".into(), temp.path().as_os_str().to_owned());
        let paths = ConfigPaths::from_environment(&env);
        assert!(paths.overrides_repository);
        assert_eq!(paths.directory, Some(temp.path().to_owned()));
    }

    #[test]
    fn builtin_argument_validation_rejects_wrong_types_and_unknown_fields() {
        let mut config = Configuration::embedded(paths(Path::new(""), false)).unwrap();
        for (name, args) in [
            ("revisions.rebase.set_source", "source='invalid'"),
            ("ui.quit", "force=true"),
            ("revset.set", ""),
            ("revset.edit", "clear='true'"),
        ] {
            let source = format!(
                "[[bindings]]\nkey='x'\nscope='ui'\naction='{name}'\n[bindings.args]\n{args}"
            );
            assert!(config.overlay(&source, Path::new("")).is_err(), "{source}");
        }
    }
}
