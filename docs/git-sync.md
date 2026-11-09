# Offline Git synchronization

An ordinary Git repository and kk can share a working directory while keeping
independent object stores. If `.git` is absent, `kk sync-to-git` initializes an
ordinary non-bare Git repository using kk's object hash algorithm. Its initial
HEAD follows Git's initialization defaults, and no index is generated. Local
Git excludes protect `.kk` and `.jj` metadata. Existing Git metadata is preserved
without reinitialization; both repositories must use the same object hash
algorithm. `kk sync-from-git` requires an existing `.git`. No network operations,
checkout, index refresh, HEAD assignment or submodule pin updates occur.

```
kk sync-to-git [REVSET] [--bookmarks] [--tags]
kk sync-from-git [REVISIONS] [--branches] [--tags]
```

The optional expression selects commits using kk revsets or Git revisions.
Selected references additionally include their locally available history.
Expressions and reference selections combine by union. At least one selection
is required. Objects without Git references are not guaranteed retention by GC;
the export prints their commit IDs and creates no hidden refs.

By default existing branches only fast-forward and existing tags cannot move.
Use `--force-bookmarks` (to Git), `--force-branches` (from Git), or
`--force-tags` to authorize overwrites. `--force` authorizes both selected types.
Use `--delete-bookmarks`, `--delete-branches`, or `--delete-tags` to delete
corresponding destination-only names. `--delete` applies to both selected types.
Deletion is mirroring: destination-only names are deleted even if independently
created there. These options require explicit selection of the affected types.

Annotated and signed tags become lightweight tags; annotations and signatures
are not preserved. Remote-tracking references and remote configuration are not
synchronized. Unresolved index conflicts and selected kk conflicts are rejected.
Missing parents remain shallow; missing required snapshot objects are errors.
Git locks are waited for and reference publication checks previous values.

The currently checked-out Git branch may be moved or deleted. Git HEAD may then
resolve differently or become unborn, while the index and working files remain
unchanged. The user is responsible for subsequent Git working-directory state.
Virtual Git views cannot be synchronized. Run `kk virtual-git clean` before
using this workflow; see [Virtual Git metadata](virtual-git.md) for the
lightweight, one-way alternative.

Synchronization reports its stages, selection counts, object-copy/reuse progress,
lock waits, concurrent-change retries, reference changes and a completion summary
on stderr. Progress updates are limited to once per second, with phase boundaries
and final counts always reported. Use the existing global `--quiet` option to
suppress status output. Exported commit IDs remain on stdout for scripts.
