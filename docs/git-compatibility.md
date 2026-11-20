# Git compatibility

Jujutsu has two backends for storing commits. One of them uses a regular Git
repo, which means that you can collaborate with Git users without them even
knowing that you're not using the `git` CLI.

See `kk help` for the command list, and `kk help push` or `kk push -h`
for help about pushing to a Git remote.

## Supported features

The following list describes which Git features Jujutsu is compatible with. For
a comparison with Git, including how workflows are different, see the
[Git-comparison doc](git-comparison.md).

* **Configuration: Partial.** The only configuration from Git (e.g. in
  `~/.gitconfig`) that's respected is the following. Feel free to file a bug if
  you miss any particular configuration options.
  * The configuration of remotes (`[remote "<name>"]`). Simple fetch refspecs
    are respected when branches are not explicitly specified on the CLI.
    (`git` is used for remote operations)
  * `core.excludesFile`
  * `lfs.storage` for native LFS conversion. LFS
    transfer configuration and credential settings are delegated to git-lfs.
* **Authentication: Yes.** `git` is used for remote operations under the hood.
* **Branches: Yes.** You can read more about
  [how branches work in Jujutsu](bookmarks.md)
  and [how they interoperate with Git](#branches).
* **Tags: Partial.** You can check out tagged commits by name (pointed to by
  either annotated or lightweight tags). You can also create lightweight tags,
  but you cannot create annotated tags.
* **.gitignore: Yes.** Patterns in `.gitignore` files are supported. So are
  global ignores configured via Git's `core.excludesFile` config. Hidden
  `info/exclude` files are ignored. Since working-copy files are snapshotted by
  almost every `jj` command,
  you might need to run `jj file untrack` to exclude newly ignored files from the
  working-copy commit. It's recommended to set up the ignore patterns earlier.
  The `.gitignore` support uses a native implementation, so please report a bug
  if you notice any difference compared to `git`.
* **.gitattributes: Partial.** kk recognizes `filter=lfs`, `text`, and `eol`
  including nested files and root attribute macros. EOL uses kk settings and
  repository attributes only; Git config and external/info EOL attributes are
  ignored. LFS also uses project attributes only; `core.attributesFile` and
  global/system attributes are ignored. Attribute patterns are case-sensitive,
  independent of Git `core.ignoreCase`. Explicit legacy EOL settings
  override repository EOL rules. Other Git filters,
  encoding conversion, and `core.safecrlf` are not implemented.
* **Hooks: No.** There's [#405](https://github.com/jj-vcs/jj/issues/405)
  specifically for providing the checks from <https://pre-commit.com>.
* **Merge commits: Yes.** Octopus merges (i.e. with more than 2 parents) are
  also supported.
* **Detached HEAD: Yes.** Jujutsu supports anonymous branches, so this is a
  natural state.
* **Orphan branch: Yes.** Jujutsu has a virtual root commit that appears as
  parent of all commits Git would call "root commits".
* **Staging area: Kind of.** The staging area will be ignored. For example,
  `jj diff` will show a diff from the Git HEAD to the working copy. There are
  [ways of fulfilling your use cases without a staging
  area](git-comparison.md#the-index).
* **Garbage collection: Yes.** Use `kk util gc` to clean up unreachable kk
  metadata and Git objects. Commits retained by kk's operation history remain
  protected. Unreferenced objects and operations are removed immediately.
  Migration cleanup belongs to `kk migrate`; garbage collection does not remove
  Git indexes or local refs.
* **Bare repositories: Yes.** kk uses internal bare storage and can clone
  an existing bare Git repository.
* **Submodules: Yes.** Use `kk submodule` to manage Git-compatible gitlinks
  with kk child repositories. See [Submodules](#submodules).
* **Partial clones: No.**
* **Shallow clones: Yes.** Use `kk clone --depth N` to limit initial history and
  `kk fetch --unshallow` to restore the history available on the selected remote.
  Add `--since "7 days ago"` or `--since 2026-10-01` to restore only history
  since that date while preserving existing older history.
  This also restores commits removed by `kk shallow`, but not its discarded
  operation history. Ordinary fetch keeps the existing shallow boundaries. Previously pruned
  objects may be fetched again; there is no historical OID blacklist. If the source is shallow, some history remains
  unavailable. Existing complete repositories are fetched normally.
  Interrupted restoration can be resumed by repeating the same fetch selection
  with `--unshallow` and the same `--since` expression, if used. Relative dates
  retain the cutoff recorded at the first attempt. Missing parents are recorded independently: available merge-parent edges remain
  visible. Use `kk fetch -b BRANCH --snapshot` or `--depth N`, or
  `kk fetch --commit FULL_ID`, to add finite history fragments explicitly.
  The first independent-edge update upgrades the local store format; older kk
  versions reject it. See the shallow-history documentation for details.
* **git-worktree: No.** However, there's native support for multiple working
  copies backed by a single repo. See the `jj workspace` family of commands.
* **Sparse checkouts: No.** However, there's native support for sparse
  checkouts. See the `jj sparse` command.
* **Signed commits: Yes.**
  You can sign commits automatically [by configuration](config.md#commit-signing),
  or use the `jj sign` command.
* **Git LFS: Yes.** Native working-copy conversion and explicit payload
  transfers are supported. See [Git LFS](#git-lfs).

## Git LFS

kk tracks standard Git LFS v1 pointers in its revision trees. Explicitly select
paths by adding patterns to `.gitattributes`, for example:

```text
*.bin filter=lfs diff=lfs merge=lfs -text
```

Ordinary snapshots store file contents in the LFS cache and record their SHA-256
pointers in Git. Newly tracked ordinary files above `snapshot.max-new-file-size`
also use LFS without changing `.gitattributes`; kk records these paths in a
generated, versioned `.kklfs` file. Already tracked ordinary files are not
converted based on size. Explicit filter attributes take precedence, and shared
repository attributes remove duplicate list entries. Ordinary Git clients do
not interpret `.kklfs`, so they need their own attribute rules for automatic
LFS filtering. LFS files preserve their exact bytes. New working-copy paths
start as pointers, even when their contents are cached. Snapshots leave pointers
in place. Switching revisions or submodule pins keeps an already checked-out
file materialized when the target contents are available locally. If the target
LFS object is unavailable, kk writes its pointer and reports the reason. `kk diff`,
`kk file show`, and the kk TUI continue displaying the recorded pointers. Pointer
conflicts are merged as whole objects rather than independent text lines.

Push publishes tracked revisions together with their LFS contents:

| Command | Effect |
| --- | --- |
| `kk clone`, `fetch` | Transfer Git data, including pointer blobs. |
| `kk push` | Upload selected targets' LFS contents and history, then push Git refs. |
| `kk lfs list` | List current-revision LFS files, object IDs, sizes, and cache presence. |
| `kk lfs fetch [PATH]...` | Download selected current-revision payloads and restore their unchanged working pointers. |
| `kk lfs checkout [PATH]...` | Restore unchanged working pointers from the local LFS cache. |

The `kk lfs` commands use the recorded working-copy revision without
snapshotting or rewriting it. Run `kk lfs fetch assets/foo.bin` to download one
file, or `kk lfs fetch assets/foo.bin assets/bar.bin` to download several.
Each argument is an exact file path relative to the current directory.
Explicit paths override `lfs.fetchinclude` and `lfs.fetchexclude`. With no
paths, fetch uses the existing Git LFS filters for the recorded revision.
Select revisions with ordinary kk commands. Download remotes follow
`remote.lfsdefault`, then the single remote or `origin`. Uploads use the remote
selected by `kk push`, including its push URL and configured LFS endpoint;
independent LFS push-remote defaults are ignored.

`kk lfs list` prints one line per recorded LFS file, including paths excluded by
sparse checkout: SHA-256 object ID, size in bytes, `present` or `missing` in the
local cache, and file path. It uses recorded attributes and leaves local edits
untouched. Conflicted files have one line per distinct pointer alternative,
marked `(conflicted)`. Cache presence checks whether the object path exists;
checkout verifies its size and SHA-256. Listing never downloads objects and
does not require `git-lfs`.

Listing uses the configured color theme: object IDs are blue, sizes gray,
present cache entries green, missing entries yellow, paths bold, and conflict
markers red. It respects the global color setting; use `kk --color=always lfs
list` to force colors. Cache presence describes the local object cache, not
whether the working file has been materialized or the remote has the object.

Use `kk lfs checkout` for cached objects, or `kk lfs fetch` to download and
restore them. Before publishing edits, use `kk push`: it uploads the selected bookmarks' and tags'
contents from newly published history before updating any remote refs. Like
ordinary commits, previously published history is trusted. Selecting an unchanged
bookmark or tag does not audit or repair remote LFS contents.
Upload failure prevents reference updates; already uploaded contents remain
available for retry. `--dry-run` and deletion-only pushes do not upload.
Repositories without selected LFS contents do not require `git-lfs`.
For HTTP LFS endpoints, objects already present remotely do not require local
copies. The git-lfs standalone adapter for `file://` endpoints can still require
local copies even when the destination already contains them.

`kk lfs checkout` and `kk lfs fetch` preserve edited files, user deletions,
conflicts, and sparse exclusions. Checkout uses only cached objects. It also
accepts exact paths into loaded submodules. Run it without paths from inside a
loaded submodule to restore all of that submodule’s unchanged pointers. A
missing or damaged object leaves the pointer in place and produces a warning. Fetch restores successful downloads
even if another download fails, leaves unavailable objects as pointers, and
reports failure. With `--ignore-working-copy`, `--no-integrate-operation`, or
historical operation selection, fetch updates only the cache. LFS objects can
be shared by workspaces, while each workspace has its own checked-out files.

Install the external `git-lfs` client for `kk lfs fetch` and LFS-enabled `kk push`.
Local conversion and checkout do not require it, and no Git hooks or global filter installation
are needed. The cache is shared with git-lfs under the actual backing bare
repository's `lfs/objects/` directory, respecting `lfs.storage`. Transfer settings
and authentication are delegated to git-lfs; the selected revision's
`.lfsconfig` is used, with Git configuration taking precedence.

Push preparation reuses repository-local object summaries and pointer manifests.
Repeated pushes still check every selected remote for missing historical payloads.
When lock checks or client compatibility require it, git-lfs scans the original
history. See [derived repository data](technical/derived-data.md) for cache
invalidation, transfer eligibility and storage tradeoffs.

LFS stream-extension pointers remain intact and are not natively materialized.
kk does not migrate existing history. `kk util gc` collects unreferenced LFS
payloads after Git object collection, including caches in stored submodule
repositories. Payloads referenced by retained history, old operations, conflict
alternatives, or other surviving Git objects are preserved. Unreferenced payloads
are removed immediately, regardless of their age.
External `lfs.storage` directories are preserved because other repositories may
share them. Other LFS commands operate only on the selected repository.

## Submodules

kk stores submodules as standard Git gitlinks and `.gitmodules` declarations.
Each child is an independent kk repository with internal bare Git storage kept
permanently in its owner's repository metadata. Its working copy contains a
`.kk/repo` pointer, not the repository itself. Ordinary Git submodule directories
are rejected.

For example, `deps/engine/.kk/repo` points to
`.kk/repo/submodules/repositories/<key>/repo`; its bare Git backend is
`repo/store/git`. The key identifies the declaration name and resolved source URL
within one parent repository. All parent workspaces share this child repository,
including its Git objects, default LFS cache, bookmarks and operation history.
Each parent workspace has a separate child workspace with its own files, revision
and sparse patterns. Use `kk new` for independent development, as with ordinary
kk workspaces. Nested repositories use the same arrangement recursively.

The former workspace-specific submodule repository layout is unsupported and is
not migrated or deleted automatically. See [shared submodule storage](design/git-submodule-storage.md).

```shell
kk submodule add <URL> <PATH>
kk submodule load --recursive
kk submodule list --recursive
kk submodule unload <PATH>
kk submodule unload --all
kk submodule remove <PATH>
```

`load` creates missing child repositories in the owner's local backing storage,
downloads their recorded commits as needed, and places them at their declared
paths. A new child starts at the exact recorded commit as its `@`, without an
extra empty working-copy commit. An unloaded child is restored with its existing
revision, files, and operation history. If its working-copy directory was deleted,
`load` recreates it from the stored repository's saved working-copy revision;
it does not reset an existing repository to a different owner pin. Already loaded children are left alone:
`load` never fetches, snapshots, or changes their revision, even when the owner's
gitlink points elsewhere. Use kk commands inside the child to change revisions
or fetch remote updates. Owner checkout also moves loaded children to its pins.
If a loaded module's target commit is missing locally, owner checkout warns
and keeps the module unloaded with its previous working files in the cache.
Use `kk submodule load --revision <commit> <path>` to load the recorded commit.
`load --all` explicitly selects all direct submodules, like `load` without paths.
It can be combined with `--recursive`, but not with paths or `--revision`.
`load` and `list` accept optional paths and `--recursive`;
without recursion they operate on direct children. `init`, `update`, and `status`
are not submodule commands.

`unload <PATH>...` keeps declarations and gitlinks, caches this binding's working
files and metadata under `submodules/workspaces/<owner-id>/<key>/working_copy/`,
and leaves an empty directory at the original path. Shared repositories stay in
place. Nested working copies, unpublished commits and ignored files are retained.
`unload --all` unloads every direct submodule, including nested contents.
Specify either paths or `--all`; omitting both is an error.
`load` restores the cache offline even when the parent's current pin differs.
Non-empty destinations are refused. `remove` protects the selected working copies'
local files and unpublished work, then removes their declarations, gitlinks and
working copies. It retains shared repositories, including when the last working
copy is removed. Other workspaces and their unpublished work are unaffected.

`kk util gc` recursively collects objects and LFS caches in all stored child
repositories, including unloaded and detached children. It also immediately deletes
shared repositories after their last retained owner reference disappears, provided
they contain no loaded or cached working copy and no unpublished historical work.
Retained owner declarations and locally available gitlinks protect child storage;
retained descendants protect their containing repositories. Old owner operations
can therefore keep removed submodules alive until those operations are abandoned.
GC requires exclusive maintenance locks and never downloads or removes working
files. A failure stops collection; earlier successful collection remains completed.

`kk shallow` recursively processes initialized submodules with the same
`--before` and `--dry-run` (`-n`) options as the owner repository. It operates
on loaded and cached child workspaces without loading, unloading, or downloading
them. Never-initialized children are skipped; initialized children without an
available working copy must be repaired first. Shared repositories are processed
once, with all their active workspace baselines checked and updated.

Locally available gitlinks in the owner's existing indexed history, including
hidden history and conflicting pins, are conservatively protected. Child
repositories are processed before the owner, so pins from the history present at
the start of the command remain protected for this pass. Child mutable
and unpublished work remains protected. Cleanup resets each child's old operation
history and does not remove LFS payloads. Repositories are processed sequentially;
if a later repository fails, earlier cleanup remains completed. Retry the same
command after resolving the error to resume interrupted cleanup.

Each `list` row contains `STATE PATH TARGET_CHANGE TARGET_COMMIT ACTUAL_CHANGE
ACTUAL_COMMIT`. TARGET identifies the revision recorded by the owner's gitlink;
ACTUAL identifies the loaded child's current `@`. Locally available revisions
use the same short change IDs, commit IDs, and colors as normal kk output. If a
revision is unavailable locally, its change ID is `-` and the recorded full
commit ID is shown. Missing actual revisions are shown as `- -`. Paths are bold;
existing `--color` choices, ID-formatting template aliases, and `[colors]`
overrides apply. `synced` means the IDs match the initial checkout, `local-work`
means the child has moved or rewritten its revision since loading, `different`
means the owner selected another pin, and `unloaded` means the child is cached.
A child can have local work while the owner points elsewhere; `different` takes
precedence in that case. File edits without a child command are not reflected
in this revision listing.

Owner snapshots observe only the child working-copy revision metadata. They do
not scan or snapshot child contents. When a child's change ID changes, the owner
records its new exact commit ID as the gitlink. Rewriting a child commit while
keeping the same change ID leaves the owner's gitlink unchanged. The change ID
last observed is remembered per workspace. Ordinary owner snapshots do not move
child revisions, and `load` leaves existing children at their selected revision.
Historical reads and `--ignore-working-copy` do not update these observations.
Recorded child commits are retained locally across garbage collection. Child
files are never tracked as ordinary owner files.

Checking out an owner revision, including `new`, `edit`, `undo`, `redo`, operation
restore, and stale workspace recovery, checks out its exact recorded commits in
already loaded children and their loaded descendants. `kk edit @` re-applies the
current pins without creating another owner change. Checkout updates all local
checkout and observation baselines, so the next owner snapshot does not import
an obsolete child revision. Unloaded children remain unloaded; use `load` to
place missing working copies. Children removed by the selected revision are
cached before their paths disappear or become ordinary files.

Before switching a loaded child, checkout saves its current files as a revision
and retains that revision locally. Unpublished work remains available through
child history and operations. Checkout refuses conflicts or untracked/ignored
files when switching a child. It never fetches: if a recorded child commit is
missing, fetch it inside the child and retry. Missing-commit and local-file
checks happen before committing the owner's checkout.

Publish the exact recorded child commits through their bookmarks and `kk push` before publishing an owner that references them. Owner push does not
publish children. Gitlinks include empty working-copy commits. `remove` refuses
conflicts, untracked or ignored files, and unpublished active or retained commits,
including nested cached work. Its publication checks use the most recently
imported remote references; publish or fetch child references as needed.

Relative URLs resolve against `origin`, otherwise the sole remote, or the
workspace when no remote exists. Multiple remotes without `origin` require an
absolute URL. Owner and child Git object formats must match. Resolve declaration
or gitlink conflicts with existing kk revision and restore commands.

## Creating an empty repo

Use `kk init <name>`. Git data is stored in `.kk/repo/store/git`; the
workspace normally has no top-level `.git` directory.
An independent ordinary `.git` repository may coexist with `.kk`. Use
[`kk sync-from-git` and `kk sync-to-git`](git-sync.md) for explicit offline
exchange; initialization does not automatically import Git history.

## Using an existing Git repository

Use `kk clone <path-to-existing-Git-repo> <destination>` to copy its
history into a separate kk workspace. The source may be a regular Git
worktree or a bare repository. kk does not share the source's working copy or
object database.

To clone another kk repository, first push its bookmarks to a Git remote,
then use that remote as the clone source.

## Creating a repo by cloning a Git repo

To create a Jujutsu repo from a remote Git URL, use `kk clone <URL>
[<destination>]`. For example, `kk clone
https://github.com/octocat/Hello-World` will clone GitHub's "Hello-World" repo
into a directory by the same name.

By default, the remote repository will be named `origin`. You can use a name of
your choice by adding `--remote <remote name>` to the `kk clone` command.

## <a name="colocated-jujutsugit-repos"></a>Repository layout and Git interoperability

kk supports internal bare Git storage only. Use `kk migrate` to convert an
ordinary Git or colocated Jujutsu repository in place. Run it from the repository
or select it with `kk -R <workspace> migrate`. Stop concurrent Git/Jujutsu writers
first. Migration never snapshots or checks out files and does not collect objects.
Rerun the command to recover an interruption.

### Ordinary Git repositories

An ordinary Git repository must have one working directory and a `.git`
directory. Migration moves that directory into `.kk/repo/store/git`, imports
local branches as same-name kk bookmarks, lightweight tags, and real remote
refs, and preserves remote configuration, Git objects, shallow boundaries, and
cached LFS payloads. Missing LFS payloads do not prevent migration. SHA-1 and
SHA-256 repositories are supported.

Git HEAD becomes the parent of a new empty working change, including for a
detached HEAD. An unborn repository starts at the root. Working files, including
pending edits, untracked files, and ignored files, remain unchanged. Their edits
are recorded only by a subsequent normal snapshot. Existing branch upstreams
become tracked remote bookmarks when the local and remote branch names match;
other remote records remain untracked.

Staged changes (including intent-to-add), stash entries, annotated tags, unknown
reference namespaces, and upstream mappings that kk cannot represent stop
migration before changes. Preserve or resolve these states first. Linked Git
worktrees, sparse checkout, partial clones, external object storage, per-worktree
configuration, explicit `core.worktree`, configuration includes, and the reserved
remote name `git` are unsupported. Loaded Git submodules and retained Git submodule
storage must be resolved as described below; unloaded submodule pins are preserved.

Migration removes the Git index, reflogs, local branch/tag mirrors, and obsolete
bookkeeping after importing their retained history. It leaves no `.git` backup;
the Git objects and LFS cache are in the internal bare store. Failures before
the import is committed restore the original Git configuration and storage.
After that point, rerunning finishes cleanup. Ordinary kk commands reject an
incomplete migration. A successful rerun makes no further operation.

### Colocated Jujutsu repositories

Migration converts all shared Jujutsu workspaces. Run it
from any workspace, or select one with `kk -R <workspace> migrate`. No Jujutsu
executable is needed for migration itself. Migration renames every workspace's
`.jj` directory to `.kk` and updates shared repository pointers. Ordinary kk
commands continue to recognize only `.kk`; they do not open `.jj` repositories.

Migration preserves commits, change IDs, local bookmarks and tags, real remote
records, operation history, LFS cache, workspace revisions, sparse patterns,
and local files. It never snapshots or checks out working copies. One new
operation removes obsolete Git HEAD, local mirror-ref, and synthetic `@git`
bookkeeping; commits referenced by that bookkeeping remain visible. Migration
also removes Git indexes (including split indexes and linked-worktree indexes),
reflogs, local branch/tag mirrors (loose and packed), stale `FETCH_HEAD`,
`ORIG_HEAD`, `AUTO_MERGE`, commit/merge message files, and rerere caches. It leaves
an unborn HEAD and disables reflog creation. Objects, real remote refs, LFS,
configuration, hooks, and attributes remain available. kk operations do not
create reflogs or a Git working-copy index.

Git-only staged content, unrecorded reference names/targets, and tag annotations
without a retaining remote tag stop migration before any files change. Previously
recorded names and targets are recognized through retained operation history.
Migration does not collect objects; run `kk util gc` afterward to reclaim
unreachable objects. Rerunning `kk migrate` also completes this cleanup for older
migrations. A clean repository succeeds without another operation.

Workspace directories may be reached through symlinks, including registered
workspace paths and Git pointers. Migration resolves their actual directories,
preserves the symlink entries, and repairs shared repository pointers relative
to the actual workspace locations. The same entries can resume an interrupted
migration.

If Git storage was already moved into the internal repository, migration also
recognizes linked-worktree pointers that still name its former `.git` location.
The matching registration must point back to that workspace; its Git HEAD,
index, and locks are checked at the new location before cleanup. These
disconnected worktrees no longer synchronize HEAD with Jujutsu, so their old HEAD
need not match the current workspace revision or Git synchronization record.
Migration removes the stale pointer and registration only after verifying that
the HEAD commit and staged content remain reachable through retained Jujutsu
operation history. Git-only commits or staged content still stop migration.

Stop concurrent Git/Jujutsu writers before migrating. All affected workspaces must
be accessible and their paths known. Jujutsu defines the migrated workspace revisions,
bookmarks, and tags. Git HEAD and local refs do not need to match Jujutsu's current
state or synchronization records, including in active Git worktrees. Migration
does not import Git state or switch Jujutsu workspaces to Git HEAD. Before removing
Git metadata, it verifies that the commits, staged content, and reference names
and targets being removed are retained by Jujutsu history, as described above.
Preflight failures leave the repository unchanged. Filesystem failures before
commit are rolled back; interrupted migrations are recovered by rerunning
`kk migrate`. Ordinary KK commands refuse an incomplete migration, and recovery
refuses unexpected changes to the files or operation history it would restore.
Once the migration operation is committed, rerunning finishes any remaining
metadata renames and pointer updates.

Migration first lists initialized Git submodule paths and their workspaces.
Preserve local submodule changes, then run `git submodule deinit` for those paths
in each affected workspace while their Git storage is still available. Once no
initialized submodules remain, migration reports the path of any remaining
nonempty Git submodule storage directory, including `modules` inside each Git
worktree registration. These checks finish before cleanup reads file contents;
submodule repositories and LFS payloads are never treated as worktree metadata.
Preserve any needed data before moving or removing that storage and rerunning
`kk migrate`. Unknown worktree metadata files also stop migration before changes.
Migration journals encode binary metadata compactly; interrupted migrations
using the earlier integer-array encoding remain recoverable.

External backing, Git-only worktrees, locked Git worktrees, Git submodule
storage, per-worktree Git configuration, explicit `core.worktree`, and
conditional Git configuration includes are unsupported by migration. Regular
KK commands continue rejecting shared or external Git backing stores. An
independent `.git` beside internal `.kk` storage is supported. Use Git or Jujutsu
to access unsupported repositories or clone their Git history into a new KK
workspace; cloning does not retain Jujutsu's full operation or workspace state.

Ordinary kk commands do not synchronize a Git working copy, Git index, or
Git HEAD. `kk clone`, `kk fetch`, and `kk push` exchange data with Git
repositories; `kk remote` manages the configured remotes. Importing and
exporting backing refs are internal library operations.

Multiple kk workspaces can share one kk repository through `kk workspace`.
Each workspace must be independent of a Git working directory.

## Branches

TODO: Describe how branches are mapped

## Format mapping details

Paths are assumed to be UTF-8. I have no current plans to support paths with
other encodings.

Commits created by `jj` have a ref starting with `refs/jj/` to prevent GC.

Commits with conflicts cannot be represented in Git. They appear in the Git
commit as root directories called`.jjconflict-base-*/` and
`.jjconflict-side-*/`. Note that the purpose of this representation is only to
prevent GC of the relevant trees; the authoritative information is in a
non-standard `jj:trees` commit header. As long as you use `jj`
commands to work with them, you won't notice those paths. If, on the other hand,
you use e.g. `git switch` to check one of them out, you will see those
directories in your working copy. If you then run e.g. `jj status`, the
resulting snapshot will contain the contents of the first side of the conflict
as well as the `.jjconflict-*/` directories, making it look like they
were added to your working copy. You will probably want to run
`jj abandon` to get back to the state with the unresolved conflicts.

Change IDs are stored in git commit headers as reverse hex encodings. This is
a non-standard header and is not preserved by all `git` tooling. For example,
the header is preserved by a `git commit --amend`, but is not preserved through
a rebase operation. GitHub and other major forges seem to preserve them for the
most part. The header is written by default in commits created by `jj` (since
version `0.30.0`) and this functionality can be turned off using the
`git.write-change-id-header` setting.

Note that `git show` and `git log` do not print this header. To verify presence
of a `change-id` commit header using `git` itself, use
[`git-cat-file`](https://git-scm.com/docs/git-cat-file) like this:

```shell
git cat-file -p <commit ref>
```
