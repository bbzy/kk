# Shared submodule storage

A parent repository stores one complete kk child repository for each declaration
name and resolved source URL. Its workspaces register independent working copies
in that child repository. Different declarations and independent parent
repositories do not share storage, even when their URLs are identical.

## Identity and layout

The storage key hashes the declaration name and URL after the normal relative-URL
resolution. Placement paths and parent workspace names are not repository
identities. Changing the declaration name or source selects another repository;
changing only its path reuses the repository and cached working copy.

```text
.kk/repo/submodules/
  format                         # shared-v1
  repositories/<key>/
    identity.toml
    repo/                        # complete kk repository, including store/git/lfs
  workspaces/<stable-owner-id>/
    bindings.toml                # placement paths -> child workspace identities
    <key>/
      state.toml                 # retained initialization and checkout state
      working_copy/              # unloaded working files and metadata
```

Loaded children contain a relative `.kk/repo` pointer. Git objects, default LFS
storage, bookmarks, remotes, configuration and operation history are shared.
Working files, workspace revisions, sparse patterns and parent observation state
are independent. Native kk multi-workspace semantics apply: rewriting a change
shared by two workspaces is visible to both. Use `kk new` for independent work.
Nested submodules follow the same model under their immediate parent repository.

Repository initialization and loading do not create or read `submodule_store`.
That obsolete directory is not required, including its former `type` marker.
After deliberately discarding old child storage and working copies,
`kk submodule load` creates the current shared layout from the owner's recorded
pins. No old storage is imported or migrated.

## Lifecycle

`load` restores its own cached workspace or creates its own registered workspace
at the parent's exact pin. It uses existing shared objects before fetching. A
successful branch fetch is committed even if subsequently fetching the requested
pin fails. Downloads remain available for the next attempt. Initialization state
belongs to a binding, never to the shared repository as a whole.

Repository creation is staged before publication. Per-repository lifecycle locks
serialize initialization and placement changes. Failed, unpublished checkouts
are private to their binding and are recreated by repeating `load`; other
workspaces and repository history are not rolled back.

### Selecting a replacement revision

`kk submodule load <path> --revision <revision>` loads a replacement version and
updates the gitlink in the parent's current change. Exactly one direct submodule
path is required. The revision can be a full Git commit ID, an `origin` branch,
or an `origin` tag. Branches and tags are refreshed before resolving them; use
`refs/heads/<name>` or `refs/tags/<name>` when their names overlap. A locally
available commit ID can be selected offline. This is not a kk revset argument.

The old pin need not be downloadable. An explicit revision overrides both the
recorded pin and the retained checkout, including for loaded or cached children.
Existing local work is saved in child history before switching; blocking files
are not overwritten. Other workspaces keep their own checkouts. `.gitmodules`
and the storage format are unchanged.

With `--recursive`, only the selected child uses the supplied revision; its
children load at the pins recorded by that revision. Without `--revision`, load
continues to restore cached work and leave already loaded revisions alone.

Resolution or download failure does not replace the pin, and downloaded objects
are retained. Checkout or recursive loading may fail after some work completes;
the command reports failure and can be retried after resolving the cause. In
particular, a nested load failure does not undo the selected child's new pin.

`unload` caches only the selected working copy. `remove` protects local files and
unpublished work in the selected working copies, then removes their declarations,
gitlinks and registrations. Shared repository storage is retained even after the
last working copy is removed. Other workspaces' unpublished commits do not block
this removal. Retained pins remain protected from Git object collection. This
retention is reconciled by `kk util gc` against the owner's surviving Git objects.

`kk util gc` recursively processes permanent repositories, including detached and
unloaded children. Storage is removed immediately once retained owner declarations
and available gitlinks no longer refer to it, no live or cached workspaces remain,
and every retained nonempty or described child commit is published. Unpublished
history and retained descendants protect the containing storage. GC removes stale
bindings with collected repositories; a later load creates a fresh binding.
Maintenance and lifecycle locks serialize collection with commands in parent and
child repositories.
Collected repositories are atomically moved to `submodules/gc/<key>` before
recursive deletion. A later GC finishes any interrupted deletion from there.

Parent checkout preserves old placements when a declaration or source changes;
it never repoints another workspace's repository. Loaded children with unchanged
identity continue to follow parent pins; unloaded children stay unloaded.

## Format boundary

The former per-parent-workspace repository layout is unsupported. It is neither
migrated nor automatically deleted. Submodule operations reject legacy and
unknown storage formats without modifying their contents. `kk migrate` is not
extended by this storage change. Git gitlinks and `.gitmodules` remain unchanged.
