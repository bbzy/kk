# Terminal UI

Run `kk` without a subcommand in a repository to open the built-in terminal UI.
Use `kk -R <workspace>` to select a workspace. Explicit commands such as `kk log`,
`kk status`, `kk --help` and `kk --version` keep their command-line behavior.
Redirected input or output requires an explicit subcommand; the TUI exits with
an error instead of waiting for terminal input.

Use `kk -r '<revset>'` (for example, `kk -r '@-'`) to start with a revision
filter. It overrides the configured default for this session, survives refresh,
and becomes the default restored when the filter is cleared. It can be combined
with `-R`, but the top-level `-r` cannot be used with an explicit subcommand.

The UI is a native Rust port of kkui/jjui. It retains the existing layout,
keyboard and mouse controls, themes, action names, and Lua 5.1 APIs. It uses the
running `kk` executable for repository commands, including external editor
handoff and credential prompts. No separate kkui installation or Go runtime is
needed.

## Common shortcuts

| Key | Action |
| --- | --- |
| `j` / `k`, Down / Up | Select a revision |
| `l`, Right | Show revision files |
| Enter | Edit the description inline |
| Ctrl+S | Save the inline description |
| Shift+D | Describe in the external editor |
| `p` | Toggle the preview |
| Shift+L | Edit the revset |
| Ctrl+R | Refresh |
| `?` | Expand help for the current context |
| Escape | Cancel the active operation |
| `q` | Close the active view or quit |

Revision search (`/`) matches displayed text case-insensitively across the
current revset, loading more history in batches until a match is found or the
end is reached. Next/previous matches wrap around the history; wrapping backwards
requires loading the remaining history first. Escape clears the search and stops
requesting batches. Selecting another revision or refreshing cancels a pending
search. An explicitly configured `limit` still bounds the available history.

Bindings remain customizable. Contextual help reflects the active bindings.

## Existing configuration

Configuration keeps the inherited names and locations; no migration is needed:

- On Linux, use `$XDG_CONFIG_HOME/jjui`, or `~/.config/jjui` when unset.
- On macOS, existing configurations are searched under `~/.config/jjui`,
  `$XDG_CONFIG_HOME/jjui`, and `~/Library/Application Support/jjui`.
- On Windows, the configuration directory is `%APPDATA%/jjui`.
- Repository configuration is stored in `.jjui/config.toml` and
  `.jjui/config.lua` at the workspace root.
- An existing directory in `KKUI_CONFIG_DIR` overrides the normal configuration
  location and disables repository configuration.

Global TOML is loaded before repository TOML, followed by global Lua and
repository Lua. Existing binding profiles, `[[actions]]`, `[[bindings]]`, themes
under `themes/`, and `KKUI_*` environment variables retain their names. Command
and search histories retain the `jjui/history` cache location.

For example, this remains valid in `config.toml`:

```toml
[ui]
mouse_support = true
set_window_title = "base"

[[actions]]
name = "my.refresh"
lua = 'revisions.refresh(); flash("Refreshed")'

[[bindings]]
key = "f5"
scope = "ui"
action = "my.refresh"
```

The default configuration and action catalog are retained in
[`cli/src/tui/assets`](../cli/src/tui/assets). Repository settings such as
identity, revset aliases, templates and editors continue to use normal kk
configuration (`KK_CONFIG`, `KK_EDITOR`, and `--config`/`--config-file`).

Credential dialogs require Unix peer credentials. On other platforms, set
`askpass.enabled = false`, as required by the kkui reference implementation.

The kk command prompt shows matching commands, subcommands and options with brief
help while you type. The current command's usage appears above the candidates;
options that take a value show its parameter name. Tab fills the current word and
cycles forward through matches; Shift+Tab cycles backward. Other arguments stay
intact. Enter executes the text in the input, and Esc cancels. Up/Down and Ctrl+R
recall command history. Revision, bookmark and path values are not completed.
