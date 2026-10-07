# kk

kk is a version control system forked from Jujutsu (jj).

Build from this directory:

```nu
cargo build -p jj-cli --bin kk
```

The executable is `kk`. Git data is stored internally in a bare repository at
`.kk/repo/store/git`; colocation and external backing repositories are
unsupported. An independent `.git` repository may coexist with `.kk`; use
`kk sync-from-git` and `kk sync-to-git` for explicit offline exchange.
`kk sync-to-git` also creates an ordinary `.git` for build tools when absent,
with HEAD detached at `@-`; subsequent exports preserve existing HEAD.
Only `.kk` metadata is opened; `.jj` is foreign VCS metadata and
remains protected against tracking and overwriting. Use `kk clone` to copy Git
history into a separate workspace. Environment variables use `KK_*`, including
`KK_CONFIG` and `KK_EDITOR`; editor comments use the `KK:` prefix. Internal package
names and configuration keys retain upstream names, including `jj-cli` and `git.*`.

`kk shallow` reclaims old published immutable history while preserving commit
IDs and current workspace files. See [shallow history](docs/shallow.md) for the
retention rules, operation-history reset, and subsequent fetch behavior.

## Usage

```shell
kk init my-repo
kk clone <git-url> my-checkout
kk status
kk log
kk help
kk help -k tutorial
```

Run `kk` with no subcommand to open the built-in terminal UI, with native
layout, shortcuts and TOML configuration. It is compiled into `kk` and
does not require a separate `kkui` executable or Go runtime. See
[Terminal UI](docs/tui.md) for configuration and common shortcuts.

Git commands are available directly as `kk clone`, `kk fetch`, `kk init`,
`kk push`, and `kk remote`. Use `kk migrate` to convert an existing colocated Jujutsu
repository and its registered workspaces in place.

## Documentation

- [Tutorial](docs/tutorial.md)
- [Configuration](docs/config.md)
- [Terminal UI](docs/tui.md)
- [Command reference](docs/cli-reference.md)
- [Git compatibility and migration](docs/git-compatibility.md)
- [Offline Git synchronization](docs/git-sync.md)
- [Shallow history](docs/shallow.md)
- [Commit bundles and SSH synchronization](docs/bundle.md)

## Upstream and license

kk is derived from [Jujutsu](https://github.com/jj-vcs/jj). Upstream links,
compatibility identifiers, and copyright notices retain their original names.
The project is licensed under the Apache License, Version 2.0; see [LICENSE](LICENSE).
The native TUI includes code and assets ported from kkui/jjui and other projects;
their license notices are retained in [cli/src/tui/assets](cli/src/tui/assets).
The inherited logo's attribution and license are in
[docs/images/LICENSE](docs/images/LICENSE). This is not a supported Google product.
