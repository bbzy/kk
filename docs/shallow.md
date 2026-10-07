# Shallow history

Run `kk shallow` without arguments to reclaim all eligible old Git objects.
A commit is eligible only when it is immutable in every active workspace and
reachable from a locally recorded remote bookmark or tag. The command does not
contact the remote. Remote coverage describes the last recorded remote state; custom
immutable configuration alone does not prove publication. `--ignore-immutable`
does not relax these checks.

Before pruning, kk forgets untracked remote bookmarks and tags locally. The
server is unchanged. Publication and immutability are checked against the
original view, then the remaining references determine which snapshots to keep.
A forgotten reference alone cannot keep an obsolete graph head alive. To keep
a branch, run `kk bookmark track dev@origin` first. Use `kk tag track v1@origin`
for a tag. Local bookmarks and tags still protect their targets.

By default, each remaining immutable branch keeps its topmost immutable snapshot, ready
for `kk new`, and discards eligible ancestors. To retain more recent history,
use `kk shallow --before "7 days ago"` or `kk shallow --before 2026-10-01`.
Only commits with committer timestamps strictly before the cutoff are eligible.
Dates without a time use midnight in the local time zone.

Use `kk shallow --dry-run` or `kk shallow -n` to preview the same retention plan
and workspace checks. It lists the local tracking refs to forget and reports commit and boundary counts without removing
objects, resetting operation history, or changing workspace files and baselines.
Reclaimed byte counts are available only after actual collection. If maintenance
was interrupted, dry run fails without resuming it; run `kk shallow` to resume.

The command retains remaining reference targets, workspace revisions, mutable
and unpublished history, and their required development bases as complete
snapshots. Immutable snapshots can themselves become shallow boundaries without
keeping an extra parent. Merge parent edges are retained independently; a missing parent does not
hide another parent whose complete snapshot is retained. Commit dates need not be in ancestry order. Retained commit IDs do
not change. Old commits pinned by references can prevent some space from being
reclaimed.

Before pruning, kk saves the original comparison trees needed to display retained
commits' patches, including merge patches whose bases cross a cut. The saved
trees keep old-side file contents available to `show`, `log -p`, the TUI, and
single-commit `diff -r`. They do not add ancestors to the revision graph. Operations
that require original ancestry still need the parent history. Git-native
shallow roots continue to display as roots. When a planned cut needs an
original patch that can't be recovered locally, deepen the source first.

When only references are removed, previous operations remain available.
Removing commits resets the previous operation history, rebuilds the
commit index, updates every active workspace's operation baseline, and collects
loose and packed Git objects. Old `undo` and operation-restore positions are lost.
Workspace files and unsnapshotted edits are preserved. Every workspace in the
current repository view must have a recorded path, be accessible, and have current
revision/tree baselines. Path registrations for forgotten workspaces are ignored
and left unchanged. LFS caches are preserved.

Initialized submodules are processed recursively, including cached working copies,
with the same date cutoff and dry-run options. Shared repositories are processed
once; never-initialized children are skipped without downloading. Existing owner
history pins protect locally available child commits. Submodules are processed
before the owner, preserving their loaded state and local work. Repositories are
processed sequentially; a failure retains earlier completed cleanup. Resolve the
error and rerun `kk shallow` to resume the recorded cutoff. For a legacy
child repository, retry from a workspace where the child is initialized.
Owner-managed modules protect published pins, tips and unpublished history;
their collection policy uses recorded child remote heads. The root workspace's
custom immutable revset applies to root history.

Other kk commands hold shared repository locks; shallow maintenance requires
an exclusive lock. If interrupted after recording its intent, the repository
rejects normal commands until another `kk shallow` completes the recorded work.
The command reports the removed commit count and Git object storage bytes before
and after collection. Changes outside kk to the backing Git repository are not
coordinated by this lock.

## Fetch after shallow

A depth clone and a successful `kk shallow` enable shallow mode for the whole
repository, even if every commit fits in the requested depth or nothing can
be collected. Repositories with existing shallow boundaries also use this mode.

Ordinary `kk fetch` updates only tracked bookmarks and tags on the selected
remotes. With no tracked refs there is nothing to update. Use `kk fetch -b dev`
or `kk fetch -t v1` to select additional refs for one invocation. The usual
automatic tracking settings apply. Use `kk bookmark track dev@origin` for future
updates. Explicit patterns such as `-b '*' -t '*'` may add many isolated tips.

For each selected tip, kk keeps paths that reach snapshots retained before the
fetch. A merge keeps every connecting parent edge and cuts any disconnected
side. A disconnected tip, including a force-pushed tracked branch, adds just
its snapshot. If a selected snapshot is the direct parent of an existing one,
their edge reconnects automatically. The fetch may temporarily download more
objects. Only selected snapshots, their required contents and annotated tags
are installed in the repository. There is no server-side filter requirement.

If publication is interrupted, retry the same fetch arguments to finish the
recorded update. A successful `kk fetch --unshallow` without `--since` exits
shallow mode once no history gaps remain. Date-limited restoration preserves
shallow mode.

## Add or extend local history fragments

Explicit finite fetches can
restore selected snapshots without restoring all their ancestors:

```shell
kk fetch -b feature --snapshot
kk fetch --commit <full-git-commit-id>
kk fetch -b feature --depth 20
kk fetch --commit <full-git-commit-id> --depth 5
```

Choose exactly one remote and either one exact branch or one or more `--commit`
IDs. Commit IDs must be complete and match the repository's hash format.
`--snapshot` and `--depth` are mutually exclusive. Finite fetches cannot be
combined with tags, `--tracked`, `--all-remotes`, `--unshallow`, or `--since`.
A commit selection defaults to depth one. Depth counts the target as layer one
and follows every merge parent. An upstream shallow boundary may limit the
available history; servers may reject requests for unadvertised commit IDs.

Each request adds to the existing history. Repeating it or requesting a smaller
depth does not remove snapshots. To add descendants, fetch their IDs or an updated
branch target. Commit-only requests create no bookmarks. Branch requests update
the selected remote bookmark and reconcile its tracked local bookmark using the ordinary fetch rules. Neither changes the working-copy revision or files.
Finite requests transfer Git snapshots; LFS downloads and submodule loading
retain their existing separate behavior.

Independent fragments reconnect as their direct parents become available. For a
merge with parents P and Q, restoring P reconnects its edge even while Q is
missing. Original commit IDs, signatures and parent order do not change. Log and
the native TUI show a missing-history edge. Operations requiring missing parent
trees or an unprovable merge base fail instead of inventing a complete ancestry;
checkout, explicit snapshot comparisons, and creating a child remain available.

Explicitly fetched snapshots are not permanently pinned: a later `kk shallow`
can remove eligible history under its normal publication, immutability and
reference rules.

The first graph update using independent parent edges records the format in the owner metadata database. Legacy stores use the `git-partial-history-v2` store marker. Older kk versions reject this store rather
than misread its graph. Git objects and the bundle wire format stay unchanged;
there is no automatic downgrade. The versioned shallow state records missing
edges, while Git's shallow file conservatively cuts every parent at those
commits. Collection protects the additional fragments that Git cannot traverse.

Finite fetches and snapshot imports journal graph publication. An interrupted
finite fetch must be retried with the same arguments before ordinary commands
can resume. Downloads are isolated until the selection is validated, and retries
publish the original commit IDs rather than a newly moved remote branch.

## Restore history

`kk fetch --unshallow` restores all history available from the selected remotes,
after either a shallow clone or `kk shallow`. To restore a time window instead,
use `kk fetch --unshallow --since "7 days ago"` or
`kk fetch --unshallow --since 2026-10-01`. The cutoff is inclusive and uses the
same committer timestamps and local date parsing as `--before`. Existing older
history is preserved, including when a later request uses a shorter time window.
History outside the window remains shallow; a shallow source may limit recovery
further. A remote that cannot satisfy a date request reports an error without
falling back to full restoration.

Restoration honors the usual remote, branch, tag, and `--tracked` selections.
No permanent list of pruned OIDs is maintained. The current shallow boundary
and verified snapshots determine the available graph. Commit
IDs, local work, and existing operation history are preserved; previously
discarded operations cannot be restored. Interrupted restoration requires the
same selection and `--since` expression on retry. Relative dates keep the
absolute cutoff recorded by the first attempt.

## History metadata upgrade

Current parent-edge projections are stored separately from temporary maintenance
intent. There is no permanent list of all commits removed by earlier operations.
An in-progress shallow journal retains its `to_prune` list for collection checks
and restart recovery; successful maintenance removes that journal.

The first regular writing command upgrades older owner databases under the
exclusive maintenance lock. Run `kk status` once if a read-only command reports
that an upgrade is required. Root and managed-module records are converted in
one transaction, preserving their graph projections. Pending maintenance must
finish first. Old-format recovery journals remain readable, but downgrade to an
older kk executable after upgrading is not supported. Existing immutable source
archives keep their original bytes; active imported history records are normalized.
The obsolete payload is removed logically; this upgrade does not run SQLite VACUUM.
