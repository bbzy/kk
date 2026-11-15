# kk

kk is a version control system forked from Jujutsu (jj).

Build from this directory:

```nu
cargo build -p jj-cli --bin kk
```

The local `.kk-rbuild/kk-rbuild.toml` also defines a complete default remote
build: run `kk rbuild` from this directory without additional arguments. It builds
Linux x86_64 and macOS arm64 binaries, reuses the configured server toolchains and
Cargo caches, and retrieves `target/remote-build/linux/kk` and
`target/remote-build/macos/kk` into the job's local artifact directory. The build
uploads the ignored `build-remote.sh` beside the TOML through `build-files`, then
runs it remotely; no installer staging is required. The first configured host is
selected unless `--host` overrides it. Building alone does not install either binary.
The default command runs parallel builds with `/bin/sh` and explicitly configured
toolchain paths. It invokes the native Zig executable directly, without requiring
Nushell or a Python interpreter on the build server.

For this local development checkout, `.local/install` submits the local source
to bpg, builds Linux x86_64 and macOS arm64 binaries, and installs verified
artifacts to `~/.cargo/bin/kk` on this Mac, apg and bpg. The ignored `.local/`
directory contains the Nushell installer, deployment script and shared helpers.
Installation uses the same `build-files`, command and artifacts as `kk rbuild`;
`build-remote.sh` is the only build implementation. The installer verifies the
downloaded binaries and revision before signing, deploying and writing receipts.
Remote build scripts, configuration and job state live separately in
`.kk-rbuild/`; both directories are ignored.
Run it from any directory with `nu --no-config-file /Users/bbzy/Develop/kk/.local/install`.
It requires a KK binary with `build-files` support. Older installed
binaries stop before network or installation work. The submitting and build hosts
must use compatible remote-build protocol versions. It does not fall back to apg
source or submission.

The bpg worker uses the toolchain environment in `.kk-rbuild/kk-rbuild.toml` and the existing
parallel Release caches under `/data/tmp/open-source-builds/cache/cargo-target/kk/`.
Release incremental compilation uses 16 codegen units.
Run records and the latest installation receipt are kept in `.local/runs/` and
`.local/installed.json`. Failed runs retain their remote helper files for recovery;
run `kk rbuild status/logs/fetch JOB_ID` from the repository root to inspect or fetch a job.
Installation is atomic per executable, but not a transaction across all hosts;
`.local/runs/<run-id>/status.json` records completed hosts.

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
- [Remote builds and shared repository pools](docs/remote-build.md)

## Upstream and license

kk is derived from [Jujutsu](https://github.com/jj-vcs/jj). Upstream links,
compatibility identifiers, and copyright notices retain their original names.
The project is licensed under the Apache License, Version 2.0; see [LICENSE](LICENSE).
The native TUI includes code and assets ported from kkui/jjui and other projects;
their license notices are retained in [cli/src/tui/assets](cli/src/tui/assets).
The inherited logo's attribution and license are in
[docs/images/LICENSE](docs/images/LICENSE). This is not a supported Google product.
