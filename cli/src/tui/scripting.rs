use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use mlua::Function;
use mlua::Lua;
use mlua::LuaSerdeExt as _;
use mlua::MultiValue;
use mlua::Table;
use mlua::Thread;
use mlua::Value;
use mlua::Variadic;

use super::bindings::Binding;
use super::config::Action;
use super::config::Configuration;
use super::config::builtins;

pub trait Host {
    fn kk(&self, arguments: Vec<String>) -> Result<String, String>;
    fn copy_to_clipboard(&self, text: String) -> Result<(), String>;
    fn change_workspace(&self, path: String) -> Result<String, String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    Revision,
    Commit,
    File,
    Operation,
}

#[derive(Clone, Debug)]
pub struct Selected {
    pub kind: SelectionKind,
    pub change_id: Option<String>,
    pub commit_id: Option<String>,
    pub file: Option<String>,
    pub operation_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct State {
    pub highlighted: Option<Selected>,
    pub checked: Vec<Selected>,
    pub revset: String,
    pub default_revset: String,
    pub workspace: String,
    pub dark: bool,
    pub properties: BTreeMap<String, serde_json::Value>,
}

pub struct Vm {
    lua: Lua,
    state: Rc<RefCell<State>>,
}

pub struct Script {
    thread: Thread,
}

#[derive(Debug, PartialEq)]
pub enum Progress {
    Complete,
    Yield(serde_json::Value),
}

fn runtime_error(error: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(error.to_string())
}

fn scope_table(lua: &Lua, root: &Table, path: &str) -> mlua::Result<Table> {
    let mut current = root.clone();
    for component in path.split('.').filter(|component| !component.is_empty()) {
        let next = match current.raw_get::<Value>(component)? {
            Value::Table(table) => table,
            _ => {
                let table = lua.create_table()?;
                current.raw_set(component, table.clone())?;
                table
            }
        };
        current = next;
    }
    Ok(current)
}

fn arguments(values: Variadic<Value>) -> mlua::Result<Vec<String>> {
    if let Some(Value::Table(table)) = values.first() {
        return table
            .clone()
            .sequence_values::<Value>()
            .filter_map(|entry| match entry {
                Ok(Value::String(value)) => Some(value.to_str().map(|value| value.to_owned())),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect();
    }
    values
        .iter()
        .map(|value| match value {
            Value::String(value) => value.to_str().map(|value| value.to_owned()),
            _ => Err(runtime_error("expected string argument")),
        })
        .collect()
}

impl Vm {
    pub fn new(
        state: Rc<RefCell<State>>,
        host: Rc<dyn Host>,
        config_directory: Option<&Path>,
    ) -> mlua::Result<Self> {
        // kkui configurations are executable user code and expose the full Lua
        // 5.1 standard libraries, including debug, io, and os.
        let lua = unsafe { Lua::unsafe_new() };
        if let Some(directory) = config_directory {
            let package: Table = lua.globals().get("package")?;
            let existing: String = package.get("path")?;
            let prefix = [directory.join("?.lua"), directory.join("?/init.lua")];
            let mut paths: Vec<_> = prefix
                .iter()
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .filter(|path| !existing.split(';').any(|entry| entry == path))
                .collect();
            paths.push(existing);
            package.set("path", paths.join(";"))?;
        }
        let vm = Self { lua, state };
        vm.register(host)?;
        Ok(vm)
    }

    fn register(&self, host: Rc<dyn Host>) -> mlua::Result<()> {
        let lua = &self.lua;
        let root = lua.create_table()?;
        let context = lua.create_table()?;
        let revisions = lua.create_table()?;
        let revset = lua.create_table()?;
        root.set("context", context.clone())?;
        root.set("revisions", revisions.clone())?;
        root.set("revset", revset.clone())?;
        for name in ["change_id", "commit_id", "file", "operation_id"] {
            let state = self.state.clone();
            context.set(
                name,
                lua.create_function(move |_, ()| {
                    let state = state.borrow();
                    Ok(state.highlighted.as_ref().and_then(|item| match name {
                        "change_id"
                            if matches!(
                                item.kind,
                                SelectionKind::Revision | SelectionKind::File
                            ) =>
                        {
                            item.change_id.clone()
                        }
                        "commit_id" if item.kind != SelectionKind::Operation => {
                            item.commit_id.clone()
                        }
                        "file" if item.kind == SelectionKind::File => item.file.clone(),
                        "operation_id" if item.kind == SelectionKind::Operation => {
                            item.operation_id.clone()
                        }
                        _ => None,
                    }))
                })?,
            )?;
        }
        for name in ["checked_files", "checked_change_ids", "checked_commit_ids"] {
            let state = self.state.clone();
            context.set(
                name,
                lua.create_function(move |lua, ()| {
                    let values: Vec<_> = state
                        .borrow()
                        .checked
                        .iter()
                        .filter_map(|item| match name {
                            "checked_files" if item.kind == SelectionKind::File => {
                                item.file.clone()
                            }
                            "checked_change_ids"
                                if matches!(
                                    item.kind,
                                    SelectionKind::Revision | SelectionKind::File
                                ) =>
                            {
                                item.change_id.clone()
                            }
                            "checked_commit_ids" if item.kind != SelectionKind::Operation => {
                                item.commit_id.clone()
                            }
                            _ => None,
                        })
                        .collect();
                    lua.create_sequence_from(values)
                })?,
            )?;
        }
        let state = self.state.clone();
        revisions.set(
            "current",
            lua.create_function(move |_, ()| {
                Ok(state
                    .borrow()
                    .highlighted
                    .as_ref()
                    .filter(|item| item.kind == SelectionKind::Revision)
                    .and_then(|item| item.change_id.clone()))
            })?,
        )?;
        let state = self.state.clone();
        revisions.set(
            "checked",
            lua.create_function(move |lua, ()| {
                lua.create_sequence_from(
                    state
                        .borrow()
                        .checked
                        .iter()
                        .filter(|item| item.kind == SelectionKind::Revision)
                        .filter_map(|item| item.change_id.clone()),
                )
            })?,
        )?;
        for name in ["current", "default"] {
            let state = self.state.clone();
            revset.set(
                name,
                lua.create_function(move |_, ()| {
                    Ok(if name == "current" {
                        state.borrow().revset.clone()
                    } else {
                        state.borrow().default_revset.clone()
                    })
                })?,
            )?;
        }
        let backend_host = host.clone();
        root.set(
            "jj",
            lua.create_function(move |_, values: Variadic<Value>| {
                Ok(match backend_host.kk(arguments(values)?) {
                    Ok(output) => (Some(output), None),
                    Err(error) => (None, Some(error)),
                })
            })?,
        )?;
        let clipboard_host = host.clone();
        root.set(
            "copy_to_clipboard",
            lua.create_function(move |_, text: String| {
                Ok(match clipboard_host.copy_to_clipboard(text) {
                    Ok(()) => (Some(true), None),
                    Err(error) => (None, Some(error)),
                })
            })?,
        )?;
        let state = self.state.clone();
        root.set(
            "change_workspace",
            lua.create_function(move |_, path: String| {
                Ok(match host.change_workspace(path) {
                    Ok(path) => {
                        state.borrow_mut().workspace = path;
                        (Some(true), None)
                    }
                    Err(error) => (None, Some(error)),
                })
            })?,
        )?;
        root.set(
            "split_lines",
            lua.create_function(|lua, (text, keep_empty): (String, Option<bool>)| {
                lua.create_sequence_from(
                    text.split('\n')
                        .map(|line| line.strip_suffix('\r').unwrap_or(line))
                        .filter(|line| !line.is_empty() || keep_empty.unwrap_or(false)),
                )
            })?,
        )?;
        lua.globals().set("jjui", root.clone())?;
        lua.load(
            r#"
            local function step(kind, payload)
                return coroutine.yield({kind = kind, payload = payload})
            end
            local function command_args(...)
                local args = {...}
                if #args == 1 and type(args[1]) == 'table' then return args[1] end
                return args
            end
            local synchronous_jj = jjui.jj
            jjui.jj = function(...)
                if coroutine.running() then return step('jj', command_args(...)) end
                return synchronous_jj(...)
            end
            jjui.flash = function(value)
                if type(value) ~= 'table' then value = {text = value} end
                return step('flash', value)
            end
            jjui.set_theme = function(name) return step('theme', name) end
            jjui.jj_async = function(...) return step('jj_async', command_args(...)) end
            jjui.jj_interactive = function(...) return step('jj_interactive', command_args(...)) end
            jjui.exec_shell = function(command) return step('shell', command) end
            jjui.choose = function(...) return step('choose', {...}) end
            jjui.input = function(...) return step('input', {...}) end
            jjui.wait_close = function() return step('wait_close', {}) end
            jjui.wait_refresh = function() return step('wait_refresh', {}) end
            jjui.revisions.refresh = function(args) return step('refresh', args or {}) end
            jjui.revisions.navigate = function(args) return step('navigate', args or {}) end
            __jjui_actions = {}
            __jjui_action_counter = 0
        "#,
        )
        .exec()?;
        let utility_aliases: Vec<_> = [
            "jj",
            "jj_async",
            "jj_interactive",
            "flash",
            "set_theme",
            "copy_to_clipboard",
            "exec_shell",
            "split_lines",
            "choose",
            "input",
            "wait_close",
            "wait_refresh",
            "change_workspace",
        ]
        .into_iter()
        .map(|name| root.get::<Value>(name).map(|value| (name, value)))
        .collect::<mlua::Result<_>>()?;
        let factory: Function = lua.load(r#"
            return function(name, builtin, positional)
                return function(args)
                    if positional ~= '' and type(args) == 'string' then args = {[positional] = args} end
                    if args ~= nil and type(args) ~= 'table' then error('expected table or nil') end
                    return coroutine.yield({kind='action', name=name, builtin=builtin, args=args or {}})
                end
            end
        "#).eval()?;
        let builtin_root = lua.create_table()?;
        root.set("builtin", builtin_root.clone())?;
        for action in builtins().map_err(runtime_error)?.into_values() {
            let positional = match action.name.as_str() {
                "diff.show" | "ui.preview.show" => "content",
                "revisions.details.select_file" => "file",
                "revset.set" => "value",
                "ui.change_theme" => "name",
                _ => "",
            };
            for scope in &action.scopes {
                let token = action.name.rsplit('.').next().unwrap_or(&action.name);
                for (root, builtin) in [(&root, false), (&builtin_root, true)] {
                    let table = scope_table(lua, root, scope)?;
                    if table.raw_get::<Value>(token)?.is_nil() {
                        let function: Function =
                            factory.call((action.name.clone(), builtin, positional))?;
                        table.set(token, function.clone())?;
                        if token == "cancel" && table.raw_get::<Value>("close")?.is_nil() {
                            table.set("close", function)?;
                        }
                    }
                }
            }
        }
        let state = self.state.clone();
        scope_table(lua, &root, "revisions.inline_describe")?.set(
            "content",
            lua.create_function(move |lua, ()| {
                match state
                    .borrow()
                    .properties
                    .get("revisions.inline_describe.content")
                {
                    None | Some(serde_json::Value::Null) => Ok(Value::Nil),
                    Some(value) if !value.is_array() && !value.is_object() => lua.to_value(value),
                    Some(_) => Err(runtime_error("unsupported queried state type")),
                }
            })?,
        )?;
        for pair in root.pairs::<String, Value>() {
            let (name, value) = pair?;
            if name != "builtin" {
                lua.globals().set(name, value)?;
            }
        }
        for (name, value) in utility_aliases {
            lua.globals().set(name, value)?;
        }
        Ok(())
    }

    pub fn setup(&self, config: &mut Configuration, source: &str, name: &str) -> mlua::Result<()> {
        let lua = &self.lua;
        let config_value = lua.to_value(&config.document)?;
        let Value::Table(table) = config_value else {
            return Err(runtime_error("invalid configuration table"));
        };
        table.set("actions", lua.to_value(&config.actions)?)?;
        table.set("bindings", lua.to_value(&config.bindings)?)?;
        table.set("repo", self.state.borrow().workspace.clone())?;
        let terminal = lua.create_table()?;
        terminal.set("dark_mode", self.state.borrow().dark)?;
        terminal.set("bg", "")?;
        terminal.set("fg", "")?;
        table.set("terminal", terminal)?;
        let registrar: Function = lua.load(r#"
            return function(config)
                config.action = function(name, fn, opts)
                    if type(name) ~= 'string' or type(fn) ~= 'function' then error('expected action name and function') end
                    opts = opts or {}
                    if opts.key ~= nil and opts.seq ~= nil then error('opts.key and opts.seq are mutually exclusive') end
                    if (opts.key ~= nil or opts.seq ~= nil) and (not opts.scope or opts.scope == '') then
                        error('opts.scope is required when key or seq is set')
                    end
                    __jjui_action_counter = __jjui_action_counter + 1
                    local id = 'action_' .. __jjui_action_counter
                    __jjui_actions[id] = fn
                    table.insert(config.actions, {name=name, lua='__jjui_actions["' .. id .. '"]()'})
                    if opts.key ~= nil or opts.seq ~= nil then
                        table.insert(config.bindings, {action=name, key=opts.key, seq=opts.seq, scope=opts.scope, desc=opts.desc or ''})
                    end
                end
                config.bind = function(binding) table.insert(config.bindings, binding) end
            end
        "#).eval()?;
        registrar.call::<()>(table.clone())?;
        lua.load(source).set_name(name).exec()?;
        match lua.globals().get::<Value>("setup")? {
            Value::Nil => return Ok(()),
            Value::Function(setup) => setup.call::<()>(table.clone())?,
            _ => return Err(runtime_error("config.lua: setup is not a function")),
        }
        let mut next = config.clone();
        next.actions = lua.from_value::<Vec<Action>>(table.get("actions")?)?;
        next.bindings = lua.from_value::<Vec<Binding>>(table.get("bindings")?)?;
        for name in ["actions", "bindings", "action", "bind", "repo", "terminal"] {
            table.raw_remove(name)?;
        }
        next.document = lua.from_value(Value::Table(table))?;
        next.validate().map_err(runtime_error)?;
        *config = next;
        Ok(())
    }

    pub fn start(&self, source: &str) -> mlua::Result<Script> {
        let function = self.lua.load(source).into_function()?;
        Ok(Script {
            thread: self.lua.create_thread(function)?,
        })
    }

    pub fn set_cancellation(&self, cancelled: Arc<AtomicBool>) -> mlua::Result<()> {
        self.lua.set_global_hook(
            mlua::HookTriggers::new().every_nth_instruction(10_000),
            move |_, _| {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(runtime_error("Lua execution cancelled"));
                }
                Ok(mlua::VmState::Continue)
            },
        )
    }

    pub fn resume(&self, script: &Script, arguments: MultiValue) -> mlua::Result<Progress> {
        let result: Value = script.thread.resume(arguments)?;
        if script.thread.is_finished() {
            return Ok(Progress::Complete);
        }
        Ok(Progress::Yield(self.lua.from_value(result)?))
    }

    pub fn resume_values(
        &self,
        script: &Script,
        values: &[serde_json::Value],
    ) -> mlua::Result<Progress> {
        let arguments = values
            .iter()
            .map(|value| {
                if value.is_null() {
                    Ok(Value::Nil)
                } else {
                    self.lua.to_value(value)
                }
            })
            .collect::<mlua::Result<MultiValue>>()?;
        self.resume(script, arguments)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::tui::config::ConfigPaths;

    #[derive(Default)]
    struct TestHost {
        commands: RefCell<Vec<Vec<String>>>,
    }

    impl Host for TestHost {
        fn kk(&self, arguments: Vec<String>) -> Result<String, String> {
            self.commands.borrow_mut().push(arguments);
            Ok("output".into())
        }
        fn copy_to_clipboard(&self, _text: String) -> Result<(), String> {
            Ok(())
        }
        fn change_workspace(&self, path: String) -> Result<String, String> {
            Ok(path)
        }
    }

    fn vm() -> (Vm, Rc<RefCell<State>>, Rc<TestHost>) {
        let state = Rc::new(RefCell::new(State {
            workspace: "/repo".into(),
            ..State::default()
        }));
        let host = Rc::new(TestHost::default());
        (
            Vm::new(state.clone(), host.clone(), None).unwrap(),
            state,
            host,
        )
    }

    fn config() -> Configuration {
        Configuration::embedded(ConfigPaths {
            directory: None,
            overrides_repository: false,
            history: "history".into(),
        })
        .unwrap()
    }

    #[test]
    fn setup_registers_actions_and_bindings_and_preserves_explicit_false() {
        let (vm, _, _) = vm();
        let mut config = config();
        vm.setup(
            &mut config,
            r#"
            function setup(config)
                config.ui.mouse_support = false
                config.action('custom', function() marker = 'ok' end,
                    {key='x',scope='revisions',desc='custom action'})
            end
        "#,
            "config.lua",
        )
        .unwrap();
        assert_eq!(
            config
                .get(&["ui", "mouse_support"])
                .and_then(toml::Value::as_bool),
            Some(false)
        );
        assert_eq!(config.bindings.last().unwrap().action, "custom");
        let script = vm.start(&config.action("custom").unwrap().lua).unwrap();
        assert_eq!(
            vm.resume(&script, MultiValue::new()).unwrap(),
            Progress::Complete
        );
        assert_eq!(vm.lua.globals().get::<String>("marker").unwrap(), "ok");
    }

    #[test]
    fn scope_is_required_for_inline_action_bindings() {
        let (vm, _, _) = vm();
        assert!(
            vm.setup(
                &mut config(),
                "function setup(config) config.action('bad', function() end, {key='x'}) end",
                "config.lua"
            )
            .unwrap_err()
            .to_string()
            .contains("scope is required")
        );
    }

    #[test]
    fn builtin_actions_yield_until_the_caller_resumes_after_completion() {
        let (vm, _, _) = vm();
        let script = vm
            .start("jjui.builtin.revisions.move_down(); marker='done'")
            .unwrap();
        let Progress::Yield(value) = vm.resume(&script, MultiValue::new()).unwrap() else {
            panic!("expected action");
        };
        assert_eq!(value["name"], "revisions.move_down");
        assert_eq!(value["builtin"], true);
        assert!(vm.lua.globals().get::<Value>("marker").unwrap().is_nil());
        assert_eq!(
            vm.resume(&script, MultiValue::new()).unwrap(),
            Progress::Complete
        );
        assert_eq!(vm.lua.globals().get::<String>("marker").unwrap(), "done");
    }

    #[test]
    fn dialog_aliases_yield_and_resume_with_empty_strings_or_nil() {
        let (vm, _, _) = vm();
        let script = vm
            .start(
                "selected = choose({options={'one','two'}, ordered=true}); entered = \
                 input({value=selected}); cancelled = input(); assert(cancelled == nil)",
            )
            .unwrap();
        let Progress::Yield(choice) = vm.resume_values(&script, &[]).unwrap() else {
            panic!("expected choose");
        };
        assert_eq!(choice["kind"], "choose");
        assert_eq!(
            choice["payload"][0]["options"],
            serde_json::json!(["one", "two"])
        );
        let Progress::Yield(input) = vm.resume_values(&script, &["two".into()]).unwrap() else {
            panic!("expected input");
        };
        assert_eq!(input["payload"][0]["value"], "two");
        assert!(matches!(
            vm.resume_values(&script, &["".into()]).unwrap(),
            Progress::Yield(_)
        ));
        assert_eq!(
            vm.resume_values(&script, &[serde_json::Value::Null])
                .unwrap(),
            Progress::Complete
        );
        assert_eq!(vm.lua.globals().get::<String>("entered").unwrap(), "");
    }

    #[test]
    fn context_and_state_queries_follow_live_selection() {
        let (vm, state, _) = vm();
        state.borrow_mut().highlighted = Some(Selected {
            kind: SelectionKind::File,
            change_id: Some("change".into()),
            commit_id: Some("commit".into()),
            file: Some("path".into()),
            operation_id: None,
        });
        assert_eq!(
            vm.lua
                .load("return context.change_id(), context.file(), revisions.current()")
                .eval::<(String, String, Option<String>)>()
                .unwrap(),
            ("change".into(), "path".into(), None)
        );
        state
            .borrow_mut()
            .properties
            .insert("revisions.inline_describe.content".into(), "draft".into());
        assert_eq!(
            vm.lua
                .load("return jjui.revisions.inline_describe.content()")
                .eval::<String>()
                .unwrap(),
            "draft"
        );
        state.borrow_mut().highlighted = None;
        assert!(
            vm.lua
                .load("return context.change_id()")
                .eval::<Value>()
                .unwrap()
                .is_nil()
        );
    }

    #[test]
    fn checked_ids_preserve_order_and_item_types() {
        let (vm, state, _) = vm();
        for kind in [
            SelectionKind::Revision,
            SelectionKind::Commit,
            SelectionKind::File,
            SelectionKind::Operation,
        ] {
            state.borrow_mut().checked.push(Selected {
                kind,
                change_id: Some(format!("{kind:?}")),
                commit_id: Some(format!("{kind:?}")),
                file: Some("file".into()),
                operation_id: Some("op".into()),
            });
        }
        assert_eq!(
            vm.lua
                .load(
                    "return #context.checked_change_ids(), #context.checked_commit_ids(), \
                     #context.checked_files(), #revisions.checked()"
                )
                .eval::<(usize, usize, usize, usize)>()
                .unwrap(),
            (2, 3, 1, 1)
        );
    }

    #[test]
    fn backend_alias_and_split_lines_keep_legacy_lua_behavior() {
        let (vm, _, host) = vm();
        assert_eq!(
            vm.lua
                .load("return jj({'log', '-r', '@'})")
                .eval::<(String, Option<String>)>()
                .unwrap(),
            ("output".into(), None)
        );
        assert_eq!(host.commands.borrow()[0], ["log", "-r", "@"]);
        assert_eq!(
            vm.lua
                .load("return #split_lines('a\\r\\n\\nb\\n'), #split_lines('a\\r\\n\\nb\\n', true)")
                .eval::<(usize, usize)>()
                .unwrap(),
            (2, 4)
        );
    }

    #[test]
    fn requires_plugins_relative_to_the_existing_configuration_directory() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("plugins")).unwrap();
        fs::write(
            temp.path().join("plugins/test.lua"),
            "return {value='loaded'}",
        )
        .unwrap();
        let vm = Vm::new(
            Rc::new(RefCell::new(State::default())),
            Rc::new(TestHost::default()),
            Some(temp.path()),
        )
        .unwrap();
        assert_eq!(
            vm.lua
                .load("return require('plugins.test').value")
                .eval::<String>()
                .unwrap(),
            "loaded"
        );
    }
}
