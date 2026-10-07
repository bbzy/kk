# Local gix-path patch

Based on the crates.io `gix-path` 0.14.1 archive, SHA-256
`83976e926a485e6fb4b8d9a0d7a30c53c1f607b81b5d310f06f92fd8385bf16a`.
The source, published manifest and licenses are retained from that archive.

On Unix, installation configuration discovery checks the first executable
`git` found in the child process's PATH. If it is not an ELF, Mach-O or PE binary
and a later executable `git` is native, that directory is prepended only to
the configuration-query child's PATH. A native first match, unavailable Git,
unreadable executable, or script without a later native binary keeps the
original lookup. Symlinks are inspected through their targets.

When bypassing a wrapper, discovery starts the selected binary by its absolute
path, preserving `argv[0]` and the same child PATH. This allows Rust to use
`posix_spawn` where supported instead of falling back to `fork` for a bare
executable name with a modified PATH. Attribute inputs are still checked on
every snapshot; no persistent cache or loader-environment override is added.

Three upstream test return types use the standard boxed-error result because
the published archive omits its path-only `gix-testtools` dependency.

The runtime patch changes `src/env/git/mod.rs`, with a new private
`src/env/git/executable.rs` implementation and unit tests. No process-wide
environment mutation, new configuration, or change to other Git subprocesses
is introduced. Windows keeps the upstream `git.exe` discovery behavior.
The local `rustfmt.toml` preserves the dependency's existing formatting.

The root workspace patches this dependency so normal builds and tests use the
same implementation. Run `cargo test -p gix-path`; update this note and rerun
the tests when updating the vendored version.
