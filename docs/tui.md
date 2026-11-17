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
keyboard and mouse controls, themes, and built-in actions. It uses the
running `kk` executable for repository commands, including external editor
handoff and credential prompts. No separate kkui installation or Go runtime is
needed.

Startup displays recorded history while the working copy is snapshotted in the
background. An unchanged operation keeps the initial history query; changes
trigger a refresh while preserving selection and drafts. Terminal appearance is
detected asynchronously, with a dark fallback until the terminal replies.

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
| `w` | Manage workspaces |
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
- Repository configuration is stored in `.jjui/config.toml` at the workspace root.
- An existing directory in `KKUI_CONFIG_DIR` overrides the normal configuration
  location and disables repository configuration.

Global TOML is loaded before repository TOML. Binding profiles, `[[bindings]]`,
themes under `themes/`, and `KKUI_*` environment variables retain their names.
Command and search histories retain the `jjui/history` cache location.

Lua is no longer supported. `config.lua` files are not loaded; `[[actions]]`
configuration produces an error. Bind shortcuts directly to built-in actions:

```toml
[ui]
mouse_support = true
set_window_title = "base"

[[bindings]]
key = "f5"
scope = "ui"
action = "revisions.refresh"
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

## Remote builds

On Linux and macOS, press **Alt+B** in the revision view to build the current
workspace (`ui.open_rbuild`, customizable through the normal bindings).
Configuration is read from the current workspace root: `kk-rbuild.toml`, then
`.kk-rbuild/kk-rbuild.toml`. Missing configuration is reported with a hint
to run `kk rbuild init`.

One dialog contains both the profile and host choices, with a highlighted row
showing the current focus. Arrow keys change the selected option. Enter confirms
the profile and moves to host selection; Enter on the host starts the build.
With only one host, confirming the profile starts the build immediately.
Tab/Shift+Tab switch between fields that have multiple choices. Escape cancels.
Single choices are selected automatically; when both are unique the build starts
directly.
Without named profiles the defaults are used. Changing the profile updates its
host choices, including inherited defaults.

For multiple hosts, kk queries their current CPU and memory usage through its
SSH RPC channel. CPU usage is measured over 250 ms; memory is shown as used/total
GiB (Linux excludes available memory; macOS counts active, wired and compressed
pages). Results are sampled once per host while the dialog is open, with an
eight-second timeout, and are not continuously refreshed. A failed query is
shown beside that host and does not prevent selecting it. The remote kk must
support resource queries; an older peer can still be selected for a build.

The selected host is passed explicitly to `kk rbuild`. Source capture, artifact
retrieval and configured postprocessing retain their CLI behavior. Selecting a
historical revision in the TUI does not change the build source. Execution hands
the terminal to the build so its logs remain visible. After success, failure or
Ctrl+C, **press any key to return to the TUI**; mouse and resize events do not
dismiss the output.

## Workspaces

Press `w` in the revision view to open the workspace list
(`ui.open_workspaces`). Rows reuse the normal `kk workspace list` template and
colors, including the configured `templates.workspace_list`. The default shows
one line per workspace. The popup shrinks to fit the list.
Use `j`/`k` or Up/Down to select, Ctrl+R to refresh, and Esc or `q` to close.

- `d`: delete the selected workspace with `kk workspace remove`. This removes
  the directory and its contents. Tracked changes are snapshotted according to
  the CLI's rules; ignored files are lost and undo cannot restore deleted files.
- `f`: stop tracking the selected workspace with `kk workspace forget`, keeping
  its files on disk.
- `p`: run `kk workspace prune` for the whole repository, clearing registrations
  and path records for missing directories or missing `.kk` directories. Make
  temporarily unmounted workspaces accessible first. Existing files are preserved.

Each operation requires confirmation, initially set to Cancel. Left/Right or Tab
changes the choice; Enter applies it. PgUp/PgDn scrolls long confirmation text.
Esc returns to the list. The current
workspace cannot be deleted or forgotten from this dialog, and the CLI prevents
deletion of a workspace containing repository storage. Workspace operations keep
the dialog open and refresh both the list and revision history after completion,
including failures. Warnings and command output remain in command history.

Bindings in the `workspaces` and `workspaces.confirmation` scopes can be
customized through the normal binding configuration.
