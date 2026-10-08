---
title: Git compatibility
---

Jujutsu has two backends for storing commits. One of them uses a regular Git
repo, which means that you can collaborate with Git users without them even
knowing that you're not using the `git` CLI.

See `jj help git` for help about the `jj git` family of commands, and e.g.
`jj help git push` for help about a specific command (use `jj git push -h` for
briefer help).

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
* **Authentication: Yes.** `git` is used for remote operations under the hood.
* **Branches: Yes.** You can read more about
  [how branches work in Jujutsu](bookmarks.md)
  and [how they interoperate with Git](#branches).
* **Tags: Partial.** You can check out tagged commits by name (pointed to by
  either annotated or lightweight tags). You can also create lightweight tags,
  but you cannot create annotated tags.
* **.gitignore: Yes.** Patterns in `.gitignore` files are supported. So are
  ignores in `.git/info/exclude` or configured via Git's `core.excludesFile`
  config. Since working-copy files are snapshotted by almost every `jj` command,
  you might need to run `jj file untrack` to exclude newly ignored files from the
  working-copy commit. It's recommended to set up the ignore patterns earlier.
  The `.gitignore` support uses a native implementation, so please report a bug
  if you notice any difference compared to `git`.
* **.gitattributes: No.** There's [#53](https://github.com/jj-vcs/jj/issues/53)
  about adding support for at least the `eol` attribute.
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
* **Garbage collection: Yes.** It should be safe to run `git gc` in the Git
  repo, but it's not tested, so it's probably a good idea to make a backup of
  the whole workspace first. There's [no garbage collection and repacking of
  Jujutsu's own data structures yet](https://github.com/jj-vcs/jj/issues/12),
  however.
* **Bare repositories: Yes.** kk uses internal bare storage and can clone
  an existing bare Git repository.
* **Submodules: Yes.** Use `kk submodule` to manage Git-compatible gitlinks
  with kk child repositories. See [Submodules](#submodules).
* **Partial clones: No.**
* **Shallow clones: Kind of.** Shallow commits all have the virtual root commit
  as their parent. However, deepening or fully unshallowing a repository is
  currently not yet supported and will cause issues.
* **git-worktree: No.** However, there's native support for multiple working
  copies backed by a single repo. See the `jj workspace` family of commands.
* **Sparse checkouts: No.** However, there's native support for sparse
  checkouts. See the `jj sparse` command.
* **Signed commits: Yes.**
  You can sign commits automatically [by configuration](config.md#commit-signing),
  or use the `jj sign` command.
* **Git LFS: No.** ([#80](https://github.com/jj-vcs/jj/issues/80))

## Submodules

kk stores submodules as standard Git gitlinks and `.gitmodules` declarations,
while each checked-out submodule is an independent kk repository with internal
bare Git storage. Ordinary Git submodule directories are rejected and must be
migrated separately.

```shell
kk submodule add <URL> <PATH>
kk submodule unload <PATH>
kk submodule update --recursive
kk submodule status --recursive
kk submodule remove <PATH>
```

`update` automatically initializes missing repositories and checks out the exact
recorded commit as the child's `@`, without creating an extra empty working-copy
commit. `update` and `status` accept optional submodule paths and `--recursive`;
without recursion they operate on direct submodules. There is no separate `init`
command.

`unload <PATH>...` keeps `.gitmodules` and gitlinks, caches each selected child
repository together with all its local files in the containing workspace's
`.jj/working_copy/submodule_cache/`, and leaves an empty directory at the original
path. Nested children, unpublished commits, ignored files, and operation history
are retained. Normal command snapshotting happens before unloading. Parent
snapshots skip unloaded children, and `status` reports them as `unloaded`.
`update` restores a cached child before fetching; the same pinned revision can
be restored offline. A non-empty destination is refused rather than overwritten.
`remove` also checks unloaded caches and recursively checks nested caches before
deleting them; its existing local-work protections still apply.

Each `status` row contains `STATE PATH TARGET ACTUAL`. `TARGET` is the child
commit recorded by the parent gitlink; `ACTUAL` is the checked-out child's current
`@`. Matching IDs indicate a synchronized checkout, and `-` indicates that an ID
is unavailable. Output uses the normal jj theme: states have semantic colors,
paths are bold, targets use `commit_id`, and actual IDs use the working-copy
commit style. Existing `--color` choices and `[colors]` overrides apply.

Cloning or switching the parent repository does not download or check out child
repositories. Run `kk submodule update` after switching to synchronize them.
Until that update, parent snapshots preserve the selected gitlink rather than
recording the stale child checkout.

Normal parent snapshots first snapshot initialized child workspaces, including
already checked-out descendants, and record each child's current `@` as its
submodule commit. Child files are never tracked as ordinary parent files.
Historical operations and `--ignore-working-copy` do not snapshot children.
Referenced child commits are retained locally across garbage collection.

Publish child commits using their existing bookmarks and `kk git push` before
publishing a parent commit that references them. Parent push does not publish
submodules. The gitlink records the full `@` commit, including empty working-copy
commits. Publishing through the child's trunk can create another empty `@` under
kk's usual immutability rules; use a mutable bookmark to publish the exact
revision intended for the parent, and `kk new` before modifying a published
child revision. `update` refuses to leave unpublished work behind when switching a
child's revision. `remove` deletes the declaration, gitlink, and child directory
only after checking all selected repositories and descendants for conflicts,
untracked or ignored files, and unpublished active or retained commits.
Publication checks use the most recently imported remote references; publish
or fetch child references as needed before retrying.

Relative URLs are resolved against `origin`, otherwise the sole remote, or the
workspace when no remote exists. Multiple remotes without `origin` require an
absolute URL. Parent and child Git object formats must match. kk updates pinned
commits directly; it does not execute Git-specific merge, rebase, or custom
submodule update strategies. Resolve declaration or gitlink conflicts with
existing revision and restore commands before updating.

## Creating an empty repo

Use `kk git init <name>`. Git data is stored in `.jj/repo/store/git`; the
workspace has no top-level `.git` directory. Initialization refuses a
destination containing a `.git` directory or worktree file.

## Using an existing Git repository

Use `kk git clone <path-to-existing-Git-repo> <destination>` to copy its
history into a separate kk workspace. The source may be a regular Git
worktree or a bare repository. kk does not share the source's working copy or
object database.

To clone another kk repository, obtain its backing directory with
`kk git root` and use that directory as the source.

## Creating a repo by cloning a Git repo

To create a Jujutsu repo from a remote Git URL, use `jj git clone <URL>
[<destination>]`. For example, `jj git clone
https://github.com/octocat/Hello-World` will clone GitHub's "Hello-World" repo
into a directory by the same name.

By default, the remote repository will be named `origin`. You can use a name of
your choice by adding `--remote <remote name>` to the `jj git clone` command.

## <a name="colocated-jujutsugit-repos"></a>Repository layout and Git interoperability

kk supports internal bare Git storage only. Existing colocated and
external-backed repositories are rejected without conversion; use jj to
access them or clone their Git history into a new kk workspace.

Ordinary kk commands do not synchronize a Git working copy, Git index, or
Git HEAD. Fetch and push exchange data with remotes. Use `kk git import` and
`kk git export` explicitly when inspecting or modifying refs in the internal
Git repository. `kk git root` prints its path.

Multiple kk workspaces can share one kk repository through `kk workspace`.
Each workspace must be independent of a Git working directory.

## Branches

TODO: Describe how branches are mapped

## Format mapping details

Paths are assumed to be UTF-8. I have no current plans to support paths with
other encodings.

Commits created by `jj` have a ref starting with `refs/jj/` to prevent GC.

Commit metadata that cannot be represented in Git commits (such as the Change
ID and information about conflicts) is stored outside of the Git repo (currently
in `.jj/store/extra/`).

Commits with conflicts cannot be represented in Git. They appear in the Git
commit as root directories called`.jjconflict-base-*/` and
`.jjconflict-side-*/`. Note that the purpose of this representation is only to
prevent GC of the relevant trees; the authoritative information is in the
Git-external storage mentioned in the paragraph above. As long as you use `jj`
commands to work with them, you won't notice those paths. If, on the other hand,
you use e.g. `git switch` to check one of them out, you will see those
directories in your working copy. If you then run e.g. `jj status`, the
resulting snapshot will contain those directories, making it look like they
replaced all the other paths in your repo. You will probably want to run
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
