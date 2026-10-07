# Offline Git synchronization

An ordinary Git repository and kk can share a working directory while keeping
independent object stores. If `.git` is absent, `kk sync-to-git` initializes an
ordinary non-bare Git repository using kk's object hash algorithm. Its initial
HEAD points directly to `@-`, and no index is generated. Local Git excludes
protect `.kk` and `.jj` metadata. Existing Git metadata is preserved
without reinitialization; both repositories must use the same object hash
algorithm. `kk sync-from-git` requires an existing `.git`. No network operations,
checkout, index refresh or submodule pin updates occur. Only first-time
initialization assigns HEAD: it detaches HEAD at the unique real commit `@-`
and exports that commit even when another selection was requested. An absent
or ambiguous parent stops initialization before creating `.git`. Existing HEAD
is preserved on subsequent exports.

```
kk sync-to-git [REVSET] [--bookmarks] [--tags]
kk sync-from-git [REVISIONS] [--branches] [--tags]
```

The optional expression selects commits using kk revsets or Git revisions.
Selected references additionally include their locally available history.
Expressions and reference selections combine by union. With no selection,
`sync-to-git` exports `@-`; `sync-from-git` requires a selection. Objects without
Git references are not guaranteed retention by GC;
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
Export updates shallow boundaries only for the exported commits. Existing shallow
entries for other commits are preserved without requiring their objects to exist
in Git or kk.
Git locks are waited for and reference publication checks previous values.

The currently checked-out Git branch may be moved or deleted. Git HEAD may then
resolve differently or become unborn, while the index and working files remain
unchanged. The user is responsible for subsequent Git working-directory state.
Legacy virtual Git views marked by `.git/kk-virtual.toml` cannot be synchronized
or migrated. Use an older kk version supporting `kk virtual-git clean` to remove
them first; current kk does not delete or convert them.

For build tools, run `kk sync-to-git` to create `.git` with a usable HEAD. Add
`--tags` to export tags for `git describe --tags`. The first export has no index,
so Git status may show working-directory differences; synchronization does not
prepare a clean Git working tree.

Synchronization reports its stages, selection counts, object-copy/reuse progress,
lock waits, concurrent-change retries, reference changes and a completion summary
on stderr. A terminal shows one updating line. Redirected stderr records
long-running phases and repeats the current progress every 10 seconds. Use
`--no-progress` to keep publication results and the completion summary, or
`--quiet` to suppress status output. Exported commit IDs remain on stdout for scripts.
