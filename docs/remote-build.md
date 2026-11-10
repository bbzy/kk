# Remote builds

`kk rbuild` captures local kk revisions, transfers missing commits and LFS
contents over SSH, runs a remote command, and retrieves verified artifacts.
The implementation is part of kk; no separate `rbuild` executable is needed.
This command currently supports Linux and macOS on both ends and requires
compatible kk versions and OpenSSH. Source objects and artifacts are transferred
by kk itself; Git and rsync executables are not required. Windows support is not
yet implemented. The build toolchain must already be available in the remote
account's noninteractive environment.

## Configuration and commands

Start in the directory from which you will submit builds:

```sh
kk rbuild init
# Edit kk-rbuild.toml: host, command and artifacts must match your project.
kk rbuild debug
```

`init` creates a complete annotated template with debug/release profiles. It
requires no repository or SSH connection and creates no runtime state. It refuses
to overwrite an existing configuration at either supported location, even if the
existing file is invalid. Run `kk rbuild --help` for setup and usage, or
`kk rbuild init --help` for template generation details.

Configuration is read from `kk-rbuild.toml`, otherwise
`.kk-rbuild/kk-rbuild.toml`, under the invocation directory. Discovery does
not search parent directories. Local paths use the invocation directory, except
`build-files`, which uses the TOML file's directory. Whether to track or ignore the
configuration is your choice. The directory can be a kk repository or an ordinary
project directory containing several kk repositories. The old
`remote-build/config.toml` location is no longer read or migrated automatically.

For example, put this in `kk-rbuild.toml`:

```toml
[defaults]
host = 'builder'
remote-dir = '/data/builds'
command = './gradlew assembleDebug'
artifacts = ['app/build/outputs/apk/debug/*.apk']

[defaults.env]
JAVA_HOME = '/opt/jdk-17'
ANDROID_HOME = '/opt/android-sdk'

[profiles.debug]

[profiles.release]
command = './gradlew assembleRelease'
artifacts = ['app/build/outputs/apk/release/*.apk']
```

```sh
kk rbuild debug
kk rbuild release --command './gradlew assembleRelease --offline'
kk rbuild status <job-id>
kk rbuild logs <job-id>
kk rbuild fetch <job-id>
```

Without configuration, supply the build settings directly:

```sh
kk rbuild --no-config --host builder --command 'cargo build --release' \
  --artifacts 'target/release/my-app'
```

Every build setting is available on the command line, in both `kk rbuild` and
`kk rbuild build`. `--no-config` skips discovery and reading of rbuild TOML,
including invalid files, and cannot be combined with a profile. It does not skip
kk's own configuration or disable `.kk-rbuild/` runtime state.

```sh
kk rbuild --no-config --host builder-a --host builder-b \
  --command 'sh scripts/build.sh' --build-files scripts \
  --env BUILD_MODE=release \
  --env-extend 'PATH={prepend=["/opt/toolchain/bin"],append=["/opt/extra/bin"]}' \
  --artifacts 'out/**/*'
```

Settings are merged in this order: defaults, selected profile, command line.
Artifact and `build-files` lists replace the previous list; environment entries merge by key.

`build-files` uploads extra files or recursively selected directories separately
from repository snapshots. TOML paths are relative to the TOML file's directory;
`--build-files` paths are relative to the invocation directory. Repeat the option
to supply multiple files or directories; the CLI list replaces the entire TOML
list. Both forms preserve the same relative layout under the remote work root. For example, put an ignored
script beside `.kk-rbuild/kk-rbuild.toml` and configure:

```toml
[defaults]
build-files = ["build-remote.sh"]
command = "sh build-remote.sh"
```

The script does not need to be tracked. Normal kk automatic tracking still applies
to nonignored source files; use ignore rules for scripts that should stay untracked.
`command` still runs in `build-dir` (the work root by default), so a nondefault
`build-dir` needs a corresponding relative script path. Persistent dirty records
compare device/inode, size, nanosecond modification/change times and permissions.
Unchanged local files reuse `.kk-rbuild/build-file-cache/` without reading or
copying their contents. Changed files are captured once, computing a checksum
while copying; edits during capture abort the submission. No file watcher or
background process is required: each invocation scans metadata.

The remote checks its cache against saved metadata receipts, without rehashing
clean contents. Only missing or dirty entries are uploaded, and a receipt is
published only after complete reception and checksum verification. Interrupted
uploads remain missing and are retried. Renames or permission-only changes can
reuse matching remote contents; identical contents at multiple paths upload once.
Stat-based detection assumes filesystem metadata reliably records changes; it
does not detect silent data corruption that leaves all recorded metadata intact.
Each build still copies cached inputs into its isolated working files before
execution. These copies and their cleanup are checked by metadata receipts, so
builds cannot modify the shared cache. Legacy interrupted journals without
receipts use a checksum check during cleanup.
This is file-level incremental synchronization implemented by kk, without an rsync
executable on either end. Changed files are transferred in full; block-level delta
transfer is not implemented. This cache is independent of repository tracking and commits. There are no
glob patterns or absolute paths; missing files, symlinks and VCS metadata paths
are rejected. Do not select the whole `.kk-rbuild` state directory, including
its jobs; select individual scripts or a dedicated scripts directory.

Uploads never overwrite existing remote files, including tracked source files.
They are removed after execution, on both success and failure; an interrupted
job's owned files are cleaned before the next source checkout. Files changed by
the build or another process are preserved and reported for inspection. Empty
parent directories may remain. Captured contents remain in the build-file cache;
`fetch` retrieves outputs without uploading or rerunning scripts.

Environment strings replace the inherited value literally, without expanding
`$VARIABLE` or shell expressions. To extend a remote environment variable, use:

```toml
[defaults.env]
PATH = { prepend = ["/opt/toolchain/bin"], append = ["/opt/extra/bin"] }
RUSTFLAGS = { append = ["-C debuginfo=1"], separator = " " }
```

Extensions are resolved on the remote worker before launching the account shell,
using that worker's inherited environment, not the submitting machine's values.
The order is `prepend`, the inherited nonempty value, then `append`; the default
separator is `:`. Missing or empty inherited values add no separator. Extension
items must be nonempty strings. Profiles and `--env KEY=VALUE` replace the whole
entry for that key, rather than combining extension lists. Existing string-only
saved jobs remain readable; both peers must use protocol version 9 for new sessions.
The CLI equivalent is `--env-extend 'KEY={prepend=[...],append=[...],separator=":"}'`.
Its table accepts the same fields and validation as TOML. Each entry replaces the
configured rule for that key. Repeating a key within `--env` or `--env-extend`
uses its last value. Specifying the same key through both options is an error.
`--env` remains literal, including values that look like TOML tables.

`host` accepts either a string or a nonempty array of SSH aliases or `user@host`
strings, for example `host = ["builder-a", "builder-b"]`. All entries must be
valid hosts. A profile's host list replaces the defaults; `--host builder-c`
overrides it with one host. Repeat `--host` to replace it with an ordered list. Currently the first entry is selected, without load
balancing or failover. The job saves its selected host, so later status, logs and
fetch operations keep using that host even if the configuration changes.
`kk rbuild build [PROFILE]` runs a build; `build` may be omitted.
Subcommands take precedence in shorthand form. Use `kk rbuild build list`
to build a profile named `list` (likewise for other subcommand names).
`status`, `logs`, and `fetch` each require their own job ID argument and expose
their usage through `--help`. The build command accepts only an optional profile,
not a job ID. Without a profile, defaults and command-line options apply.
The general kk `--config` and `--config-file` options do not set build settings.

| Setting / option | Meaning |
| --- | --- |
| `host` | SSH alias or `user@host`, or a nonempty array of them; first entry is used; SSH config supplies ports and IPv6 |
| `local-dir` | Source directory; defaults to the invocation directory |
| `remote-dir` | Absolute remote storage root; defaults to remote `TMPDIR`, then the system temporary directory |
| `remote-repo-dir` | Exact repo directory for one independent repo; flat parent for multiple repos; defaults to `<remote-dir>/kk-repo/<clone-name>` |
| `remote-work-dir` | Exact work root; defaults to `<remote-dir>/kk-work/<clone-name>` for a root repo, otherwise `<remote-dir>/kk-work` |
| `build-dir` | Directory within the transferred source layout; defaults to `.` |
| `command` | Build command interpreted by the remote account's shell |
| `build-files` | Extra files/directories; relative to the TOML directory in config, invocation directory on CLI; repeat `--build-files` for a list |
| `artifacts` | File globs relative to `build-dir`; every configured glob must match |
| `output-dir` | Local artifact destination; defaults to `.kk-rbuild/artifacts/<profile>/` (`default` without a profile) |
| `post-command` | Optional command run locally after verified retrieval |
| `post-dir` | Local postprocessing directory; defaults to the invocation directory |
| `env` | Remote environment table; repeated `--env KEY=VALUE` or `--env-extend KEY=TABLE` on CLI |
| `--no-config` | Skip rbuild TOML; cannot be combined with a profile |

Local paths written in TOML or supplied through CLI options are relative to the
invocation directory, except TOML `build-files`, which uses the TOML directory. An
explicit `local-dir = '.'` selects the invocation directory at either location,
as does leaving it unset. `build-dir` is always relative to the remote source
layout. Shell commands are passed as strings to the account shell with `-c`;
interactive startup configuration is not assumed.

Local state, task records, logs, and downloads live in `.kk-rbuild/` under the
invocation directory. kk creates a default ignore file only if one does not
exist; existing ignore rules remain unchanged. Configuration and `.gitignore`
may be tracked there, but tracked runtime state is rejected before transfer.
Run recovery commands from that same directory. Existing rbuild
configuration and jobs are not automatically migrated.

## Shared repository storage

For a repository named `kk`, remote storage defaults to:

```text
<remote-dir>/
  kk-repo/kk/.kk/       shared objects; new pools have an empty sparse checkout
  kk-work/kk/          persistent build workspace
```

`remote-dir` defaults to remote `TMPDIR`, then the system temporary directory.
Repository names use the same destination-name parser as `kk clone`: prefer the
`origin` fetch URL, otherwise the sole fetch URL, and fall back to the local
repository folder name when there are no remotes. Multiple fetch remotes without
`origin` are rejected. SSH and HTTPS URLs yielding the same name share storage,
as do different sources with the same name, provided their object formats match.

`remote-repo-dir` overrides the final repository path when the input has one
independent repository. With multiple independent repositories, it overrides the
flat parent directory containing each inferred name. Formal submodules do not
count as independent repositories. `remote-work-dir` always overrides the exact
work root, without appending any names. All explicit remote paths are absolute.

When `local-dir` is a container rather than a repository, the default work root
is `<remote-dir>/kk-work`, preserving the local relative repository layout. Repos
still use the flat `<remote-dir>/kk-repo/<clone-name>` layout. Profiles share these
defaults; give profiles different `remote-work-dir` values for independent build
caches and concurrent execution. No directory-name hashes are added.

An existing main repository or attached workspace at a work location uses its
actual storage, without opening or creating that repository's configured pool.
Existing changes are saved before checking out a private child of the captured
input. Untracked build caches are preserved; the previous working revision is
not restored after the build. A nonempty work target without valid kk metadata
is rejected. New workspaces attach to their resolved pool; existing pool repos
retain their refs, history and work state.

Pools are initialized on the remote host and populated with kk bundles from the
submitting machine. Each repository transfers its captured commit, file tree,
and locally available LFS contents, negotiating only missing objects on repeat
builds. There is no upstream clone or ancestor-history download. Different work
paths share the pool, while build caches remain local to each work path.
Removing or renaming an independent repository in a previously recorded work
layout is rejected to avoid building stale sources. Select a fresh work path or
inspect the old layout before reuse.

Old hash-based directories are not moved or deleted automatically. Historical
job recovery uses its saved paths. Both hosts must run the same remote-build
protocol version; incompatible versions fail before submission.

Independent repositories beneath `local-dir` retain their relative paths,
including repositories inside ignored directories. Loose files outside those
repositories are not transferred. Nested repositories overlapping tracked files
are rejected. Conflicted input trees must be resolved before building.

Input commits are captured before entering the remote queue. Each independent
build workspace gets a private child change of its input commit, so build-time
file edits cannot rewrite the shared input. Later local changes do not enter an
already queued job.

Unavailable LFS contents do not block synchronization. Remote caches are reused;
files missing from both sides remain LFS pointers. The build log lists these
paths and the build command decides whether their contents are needed. Corrupt
or unreadable cached objects still fail. No automatic LFS download is performed.
After contents become available locally, another build transfers and materializes
them even when the input commit has not changed.

Formal submodules follow the local working copy's loaded state, recursively.
Unloaded children are excluded, even when their storage or working-copy cache
is present locally. This allows platform-specific builds without downloading
submodules for other platforms. Loaded children use the exact pins recorded by
their parent.
Child working copies are not snapshotted to update those pins. Existing kk
parent snapshot rules still apply: a child with a new change ID may update the
parent pin, while a rewrite of the same change does not. Loaded children's pinned
Git objects must be locally available; missing commits or invalid loaded metadata
stop the build. LFS contents follow the same optional transfer policy as parent
repositories. Reused remote workspaces unload children omitted
from the current job and restore their cached working copies when selected again,
preserving repository storage and build caches. Remote child repositories retain
kk's owner-managed submodule storage rather than becoming independent top-level
pools.

## Execution and recovery

Independent workspaces build concurrently. Each workspace holds a lock from
allocation through artifact archiving. Shared repository pools are locked in sorted
key order during preparation, synchronization, checkout and old-artifact cleanup;
these locks are released before executing the build command. Formal submodules
are covered by their top-level owner's pool lock.

Work locks, storage locks, layout records, job records and logs live under
`XDG_STATE_HOME/kk/remote-build` or `~/.local/state/kk/remote-build`. Lock keys use
canonical paths: identical work paths serialize, and different workspaces share
storage locks only during preparation, synchronization, checkout and artifact
cleanup. Actual build commands can run concurrently after releasing storage
locks. Internal lock filenames and task IDs may contain hashes; repo and work
paths do not. Old workers using the previous layout are not coordinated by this
locking scheme and must finish before starting new builds against their storage.

The command prints a job ID and remote host before submission. Lock contention
prints the waiting job ID, lock purpose and full path immediately, then reports
acquisition when the wait ends. Remote resource lock notices are also saved in the
job's build log; local output notices are saved in its local log. A concurrent
`fetch` reports the existing local worker's lease path before following it.
Lock files remain on disk when unlocked; do not delete them to unblock a job.

Repository progress and failures identify the operation and full workspace path.
Synchronization failures include both the local source and remote destination.
Underlying error causes and recovery hints are preserved. If a source working
copy is stale, update the reported directory with
`kk -R <workspace-path> workspace update-stale`, then retry the build.

Accepted builds run in detached workers and survive a disconnected client.
The client reuses one SSH RPC session for submission, log polling and status
checks. The detached local download worker uses its own session for the manifest
and all artifact files. Source synchronization uses separate connections.
Sessions are not automatically reconnected: after a disconnect, use `logs` or
`fetch` with the saved job ID. Both peers must be upgraded for persistent sessions;
saved job records remain compatible.

Repeated submission of the same internal task ID is deduplicated. A failed
synchronization never starts the build. A dead worker is reported as interrupted;
remote execution is not automatically repeated. Submit a new build when rerunning
is intended.

Workers explicitly release remote workspace and job locks after the command and
artifact handling finish, on success or failure. Local postprocessing similarly
releases its job and output locks. Background descendants do not keep completed
jobs locked. If a worker exits abruptly during execution, surviving command
descendants retain the inherited locks until they exit, protecting in-flight
work from a subsequent job.

Before building, old files matching artifact patterns are removed. Patterns
that would remove tracked source files are rejected. Successful artifacts are
verified by size and SHA-256 before publication.
Each profile retains one artifact set: locally in its fixed output directory,
and remotely under the account state directory at `artifacts/<project>/<profile>/`.
New successful builds replace the previous set; failed builds preserve it.
Downloads hold a shared archive lock so publication cannot replace files during
a transfer. Download intermediates are removed after local publication.
An existing output directory must be empty or owned by this configuration.

`fetch` retrieves a successful job without rebuilding it. It can retry failed
downloads and explicitly retry failed or interrupted local postprocessing.
Use an explicit `output-dir` when a post-command needs a stable artifact path.
A recorded successful post-command is not repeated;
fetch also preserves subsequent local edits to that job's published output.
If the post-command exits before its completion can be recorded, an explicit
retry can repeat its side effects, so make retryable commands idempotent.

Task records and logs remain available, but superseded artifacts cannot be fetched.
Pools and persistent workspaces retain their build caches independently.
Existing hash-based outputs and per-job archives from older versions are not
migrated or deleted automatically. Both hosts require protocol version 9.
There is no remote deployment command.

### List build hosts

`kk rbuild list` prints profiles and their hosts, followed by a separate target
list with current CPU and memory usage. Each target is shown and queried once
over SSH. Unreachable
hosts display `unavailable`; no build or job state is created.
