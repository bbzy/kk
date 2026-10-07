# Working copy

## Introduction

kk recognizes only `.kk` metadata for repositories, linked workspaces, and
submodules. Discovery uses the nearest ancestor containing `.kk`; `.jj` does
not select a workspace or its configuration. Foreign `.jj` metadata remains
protected during snapshots and checkout, and initialization preserves existing
Jujutsu destinations.

To reuse an older kk repository, move its metadata directory from `.jj` to
`.kk` and repair linked workspaces' `.kk/repo` pointers to the moved repository.
Loaded and cached submodule working copies also need `.kk` metadata and valid
repository pointers. These changes are manual; repository data and configuration
namespaces retain their formats.

The working copy is where the current working-copy commit's files are written so
you can interact with them. It is also where files are read from in order to
create new commits (though there are many other ways of creating new commits).

Unlike most other VCSs, Jujutsu will automatically create commits from the
working-copy contents when they have changed. Most `jj` commands you run will
commit the working-copy changes if they have changed. The resulting revision
will replace the previous working-copy revision.

Also unlike most other VCSs, added files are implicitly tracked by default. That
means that if you add a new file to the working copy, it will be automatically
committed once you run e.g. `jj status`. Similarly, if you remove a file from the
working copy, it will implicitly be untracked.

The `snapshot.auto-track` config option controls which paths get automatically
tracked when they're added to the working copy. See the
[fileset documentation](filesets.md) for the syntax. Files with paths matching
[ignore files](#ignored-files) are never tracked automatically.

If you set `snapshot.auto-track` to a non-default value, untracked files can be
tracked with `jj file track`.

You can use `jj file untrack` to untrack a file while keeping it in the working
copy. However, first [ignore](#ignored-files) them or remove them from the
`snapshot.auto-track` patterns; otherwise they will be immediately tracked again.

## Conflicts

When you check out a commit with conflicts, those conflicts need to be
represented in the working copy somehow. However, the file system doesn't
understand conflicts. Jujutsu's solution is to add conflict markers to
conflicted files when it writes them to the working copy. It also keeps track of
the (typically 3) different parts involved in the conflict. Whenever it scans
the working copy thereafter, it parses the conflict markers and recreates the
conflict state from them. You can resolve conflicts by replacing the conflict
markers by the resolved text. You don't need to resolve all conflicts at once.
You can even resolve part of a conflict by updating the different parts of the
conflict marker.

To resolve conflicts in a commit, use `jj new <commit>` to create a working-copy
commit on top. You would then have the same conflicts in the working-copy
commit. Once you have resolved the conflicts, you can inspect the conflict
resolutions with `jj diff`. Then run `jj squash` to move the conflict
resolutions into the conflicted commit. Alternatively, you can edit the commit
with conflicts directly in the working copy by using `jj edit <commit>`. The
main disadvantage of that is that it's harder to inspect the conflict
resolutions.

With the `jj resolve` command, you can use an external merge tool to resolve
conflicts that have 2 sides and a base. There is not yet a good way of
resolving conflicts between directories, files, and symlinks
(<https://github.com/jj-vcs/jj/issues/19>). You can use `jj restore` to choose
one side of the conflict, but there's no way to even see where the involved
parts came from.

## Ignored files

You probably don't want build outputs and temporary files to be under version
control. You can tell Jujutsu to not automatically track certain files by using
`.gitignore` files (there's no such thing as `.jjignore` yet). See
<https://git-scm.com/docs/gitignore> for details about the format. `.gitignore`
files are supported in any directory in the working copy, as well as in
`$XDG_CONFIG_HOME/git/ignore` or the configured global ignore file. kk does not
read the internal Git repository's `info/exclude`.

Ignored files are never tracked automatically (regardless of the value of
`snapshot.auto-track`), but files that were already tracked will remain tracked
even if they match ignore patterns. You can untrack such files with the
`jj file untrack` command.

### Cleaning ignored content

`kk clean` deletes ignored, untracked files and directories recursively. It uses
the same ignore rules as snapshotting, without invoking Git. Ordinary untracked
files and tracked files (including local modifications) are preserved, even if
a tracked path now matches an ignore rule.

```shell
kk clean -n                 # Preview without deleting anything
kk clean                    # Delete ignored content below the current directory
kk clean build/             # Limit cleaning to the selected paths or filesets
```

`--dry-run` is the long form of `-n`. Paths are relative to the current directory.
Without paths, only that directory and its descendants are cleaned; when using
`-R` from outside the selected workspace, the default is the whole workspace.
The current directory and workspace root are retained. Submodules, nested
repositories, and `.kk`, `.jj`, and `.git` metadata are protected. Symlinks are
not followed; an ignored, untracked symlink itself can be removed.

When an entire directory can be cleaned, it is processed as one task and printed
once, such as `Removed "build"`. Preview uses the same grouping. Directories
containing protected or unselected paths are cleaned selectively. On a partial
failure, completed removals are printed before the error.

Cleaning does not snapshot files, update stale workspaces, merge concurrent
operations, or create an operation. Resolve stale or divergent state before
retrying. `--at-operation` and `--no-integrate-operation` are not supported;
`--ignore-working-copy` can only be combined with a dry run. The complete scan
must succeed before deletion starts. A deletion failure stops the command with
a nonzero exit status; earlier removals remain in effect and a retry scans again.
**Deleted content cannot be recovered with `kk undo`.**

## Workspaces

You can have multiple working copies backed by a single repo. Use
`jj workspace add` to create a new working copy. The working copy will have a
`.kk/` directory linked to the main repo. The working copy and the `.kk/`
directory together is called a "workspace". Each workspace can have a different
commit checked out.

Having multiple workspaces can be useful for running long-running tests in one
while you continue developing in another, for example. If needed,
`jj workspace root --name <workspace>` prints the root path of the specified
workspace (defaults to the current one).

`jj workspace list` shows every workspace together with its available root path.

When you're done using a workspace, use `jj workspace forget` to make the repo
forget about it. The workspace directory and files are left on disk. This is
useful when the workspace path is no longer accessible or when you want to keep
the files around.

Use `kk workspace remove [NAME...]` to forget a workspace and remove its directory
from disk. Without names, it removes the current workspace, selected by the
current directory or `-R`; for example, `kk -R my-workspace workspace remove`.
Tracked changes are snapshotted before the directory is removed, but
ignored files in that directory are deleted. The main workspace cannot be
removed. Removing the current workspace works on Unix, but Windows won't remove
a directory that a process is running in; run the command from another directory
using `kk -R` instead.

With Watchman support, removal asks the running daemon to release a watch
whose root matches the workspace directory. Pruning also checks for leftover
watches on missing workspace directories. Shared parent watches stay active,
as do watches on directories kept by `workspace forget` or by pruning only
missing `.kk` metadata.

Use `kk workspace prune` after manually deleting workspace directories. It
removes registrations and recorded paths when the workspace directory or its
`.kk` directory is missing, including stale paths left by `kk workspace forget`.
If only `.kk` was deleted, all remaining files in the directory are preserved.
Pruning does not snapshot or check out files, collect objects, or delete
submodule storage, submodule namespaces, or LFS caches.

Workspaces with unknown paths, inaccessible paths, or existing but invalid
metadata are kept with a warning. The current workspace and paths containing
the shared repository are always kept. Cleanup is immediate, so make
temporarily unmounted workspaces accessible before running the command.

Pruning removes active registrations in one operation, then clears the path
records. If path cleanup fails, rerun `kk workspace prune` to finish it.
`kk undo` restores active registrations but cannot restore cleared path records
or missing directories. Cleaning only leftover paths does not create an
operation. Pruning supports `--ignore-working-copy`, but cannot be combined
with `--at-operation` or `--no-integrate-operation`.

Use `kk workspace repair` inside an existing workspace to restore a forgotten
registration or correct its recorded path. This includes the main workspace,
even if every workspace has been forgotten. Only the current workspace is
repaired by default; `kk workspace repair <path>...` selects other directories.
Paths are relative to the directory where the command was invoked.

Use `kk workspace repair --all` from any workspace to repair all known
workspaces together. It includes recorded paths (even forgotten registrations),
the current workspace, and the main workspace containing the shared repository,
even when the main workspace has no recorded path. Symlinks are resolved and
duplicate paths are processed once. `--all` cannot be combined with explicit
paths. Missing or invalid targets stop the command before any repairs; if an
additional workspace has no known path, repair it by explicit path first.

Repair uses the workspace name, operation, and tree baseline in
`.kk/working_copy` to find its original working-copy commit. It restores that
commit, including an abandoned empty commit, without reverting later repository
operations. An already registered workspace keeps its current commit and stale
state. Files are never snapshotted or checked out; uncommitted changes, sparse
patterns, submodule storage and namespaces, and LFS caches are preserved.

If moving a directory or editing `.kk/repo` broke its repository pointer, run
`kk -R <available-workspace> workspace repair .` from the affected workspace.
Repair validates its recorded operation in the selected repository before
writing a corrected relative pointer. A main repository directory cannot be
replaced by a pointer. Missing history, invalid working-copy metadata, and an
existing workspace at another path with the same identity stop the repair.

Repair holds the exclusive maintenance lock and validates every target before
publishing registration changes in one operation. It then atomically updates
individual pointers, path records, and restored checkout operation IDs. If a
write fails, completed updates remain in place; rerun the same command to finish.
Path-only repairs do not create operations. Undo affects registrations, but
does not undo path or pointer corrections. Like prune, repair supports
`--ignore-working-copy`, but rejects `--at-operation` and
`--no-integrate-operation`.

## Stale working copy

Almost all commands go through three main steps:

1. Snapshot the working copy (which gets recorded as an operation)
2. Create new commits etc. "in memory" and record that as a new operation
3. Update the working copy to match the new operation, i.e. to the commit that
   the operation says that `@` should point to

If step 3 doesn't happen for some reason, the working copy is considered
"stale". We can detect that because the working copy (`.kk/working_copy/`)
keeps track of which operation it was last updated to. When the working copy is
stale, use `jj workspace update-stale` to update the files in the working copy.

A common reason that step 3 doesn't happen for a working copy is that you
rewrote the commit from another workspace. When you modify workspace A's
working-copy commit from workspace B, workspace A's working copy will become
stale.

A working copy can also become stale because some error, such as `^C` prevented
step 3 from completing. It's also possible that it was successfully updated in
step 3 but the operation has then been lost (e.g. by `jj op abandon` or
"spontaneously" by certain storage backends). If the operation has been lost,
then `jj workspace update-stale` will create a recovery commit with the
contents of the working copy but parented to the current operation's
working-copy commit.
