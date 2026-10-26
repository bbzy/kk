# Remote builds

`kk remote-build` captures local kk revisions, transfers missing commits and LFS
contents over SSH, runs a remote command, and retrieves verified artifacts.
`kk rbuild` is an alias for `kk remote-build`, with the same arguments and job
commands.
The implementation is part of kk; no separate `rbuild` executable is needed.
This command currently requires Linux on both ends, compatible kk versions,
OpenSSH, Git, and rsync. The build toolchain must already be available in the remote
account's noninteractive environment.

## Configuration and commands

Run from a directory containing `remote-build.toml`, or
`remote-build/config.toml`. The first takes precedence. Discovery uses only the
current directory; it does not search parent directories. Configuration can be
tracked. The directory can be a kk repository or an ordinary project directory
containing several kk repositories.

For example, put this in `remote-build.toml`:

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
kk remote-build debug
kk remote-build release --command './gradlew assembleRelease --offline'
kk remote-build status <job-id>
kk remote-build logs <job-id>
kk remote-build fetch <job-id>
```

Without configuration, supply the build settings directly:

```sh
kk remote-build --host builder --command 'cargo build --release' \
  --artifacts 'target/release/my-app'
```

Settings are merged in this order: defaults, selected profile, command line.
Artifact lists replace the previous list; environment entries merge by key.
`status`, `logs`, and `fetch` are reserved names and take an existing job ID.

| Setting / option | Meaning |
| --- | --- |
| `host` | SSH alias or `user@host`; use SSH configuration for ports and IPv6 |
| `local-dir` | Source directory; defaults to the invocation directory |
| `remote-dir` | Absolute remote storage root; defaults to remote `TEMP_DIR`, then the system temporary directory |
| `build-dir` | Directory within the transferred source layout; defaults to `.` |
| `command` | Build command interpreted by the remote account's shell |
| `artifacts` | File globs relative to `build-dir`; every configured glob must match |
| `output-dir` | Local artifact destination; defaults inside `.remote-build/artifacts/` |
| `post-command` | Optional command run locally after verified retrieval |
| `post-dir` | Local postprocessing directory; defaults to the configuration directory |
| `env` | Remote environment table; CLI accepts repeated `--env KEY=VALUE` |

Local paths written in TOML are relative to the configuration file's directory.
CLI local paths are relative to the invocation directory. For a nested config,
an explicit `local-dir = '..'` selects its parent; leaving `local-dir` unset also
selects the invocation directory. `build-dir` is always relative to the remote
source layout. Shell commands are passed as strings to the account shell with
`-c`; interactive startup configuration is not assumed.

Local state, task records, logs, and downloads live in `.remote-build/` under the
invocation directory. kk creates its ignore file and rejects already tracked
runtime state. Run recovery commands from that same directory. Existing rbuild
configuration and jobs are not automatically migrated.

## Shared repository storage

Remote storage has this layout:

```text
<remote-dir>/kk-remote-build/
  repo/<repository-hash>/.kk/       shared objects, empty sparse checkout
  work/<configuration-hash>/
    source/                       persistent build workspace and source layout
```

Independent repositories use SHA-256 of their fetch URL, preferring `origin`,
then a single configured remote. Multiple remotes without `origin` are
ambiguous and rejected. Without a remote URL, the repository directory name is
hashed instead, in a separate identity domain. Equal names without remotes
intentionally share a pool. URLs are used as recorded, without alias
normalization.

The pool is initialized locally on the remote host and populated with kk
bundles from the submitting machine. Each repository transfers only its captured
input commit, its complete file tree, and the LFS contents referenced there;
formal submodules transfer only their captured pins. Missing parents form shallow
boundaries while original commit IDs remain intact. No ancestor history or
historical LFS download is required. It does not clone from an upstream server
or check out source files. Subsequent submissions negotiate missing commit,
tree, blob, and LFS objects against that pool, reusing unchanged files. History
already present in the pool is retained. Different profiles and local configuration
instances get distinct workspaces pointing to shared repository storage. A
profile reuses its workspace across builds, preserving untracked build caches.
Changing the profile's command does not discard its cache. Removing or rebinding
an independent repository in an existing layout is rejected rather than using
obsolete source directories.

Independent repositories beneath `local-dir` retain their relative paths,
including repositories inside ignored directories. Loose files outside those
repositories are not transferred. Nested repositories overlapping tracked files
are rejected. Conflicted input trees must be resolved before building.

Input commits are captured before entering the remote queue. Each independent
build workspace gets a private child change of its input commit, so build-time
file edits cannot rewrite the shared input. Later local changes do not enter an
already queued job.

Formal submodules follow the local working copy's loaded state, recursively.
Unloaded children are excluded, even when their storage or working-copy cache
is present locally. This allows platform-specific builds without downloading
submodules for other platforms. Loaded children use the exact pins recorded by
their parent.
Child working copies are not snapshotted to update those pins. Existing kk
parent snapshot rules still apply: a child with a new change ID may update the
parent pin, while a rewrite of the same change does not. Loaded children's pinned
objects and LFS contents must be locally available; missing content or invalid
loaded metadata stops the build. Reused remote workspaces unload children omitted
from the current job and restore their cached working copies when selected again,
preserving repository storage and build caches. Remote child repositories retain
kk's owner-managed submodule storage rather than becoming independent top-level
pools.

## Execution and recovery

One remote account queue serializes reservation, synchronization, checkout,
build, and artifact archiving. Its records and lock live under
`WORKSPACE_DIR/kk-remote-build-state` when set, otherwise
`XDG_STATE_HOME/kk/remote-build` or `~/.local/state/kk/remote-build`.
Use a consistent state location for that account.

The command prints a job ID and remote host before submission. Lock contention
prints the waiting job ID, lock purpose and full path immediately, then reports
acquisition when the wait ends. Remote queue notices are also saved in the
job's build log; local output notices are saved in its local log. A concurrent
`fetch` reports the existing local worker's lease path before following it.
Lock files remain on disk when unlocked; do not delete them to unblock a job.

Accepted builds run in detached workers and survive a disconnected client.
Repeated submission of the same internal task ID is deduplicated. A failed
synchronization never starts the build. A dead worker is reported as interrupted;
remote execution is not automatically repeated. Submit a new build when rerunning
is intended.

Workers explicitly release remote queue and job locks after the command and
artifact handling finish, on success or failure. Local postprocessing similarly
releases its job and output locks. Background descendants do not keep completed
jobs locked. If a worker exits abruptly during execution, surviving command
descendants retain the inherited locks until they exit, protecting in-flight
work from a subsequent job.

Before building, old files matching artifact patterns are removed. Patterns
that would remove tracked source files are rejected. Successful artifacts are
archived per job and verified by size and SHA-256 before publication locally.
An existing output directory must be empty or owned by this configuration.

`fetch` retrieves a successful job without rebuilding it. It can retry failed
downloads and explicitly retry failed or interrupted local postprocessing.
Use an explicit `output-dir` when a post-command needs a stable artifact path.
A recorded successful post-command is not repeated;
fetch also preserves subsequent local edits to that job's published output.
If the post-command exits before its completion can be recorded, an explicit
retry can repeat its side effects, so make retryable commands idempotent.

Task records, archived artifacts, pools, and persistent workspaces are retained;
there is no automatic cleanup or remote deployment command.
