# Shallow history

Run `kk shallow` without arguments to reclaim all eligible old Git objects.
A commit is eligible only when it is immutable in every active workspace and
reachable from a locally recorded remote bookmark or tag. The command does not
contact the remote. Remote coverage describes the last recorded remote state; custom
immutable configuration alone does not prove publication. `--ignore-immutable`
does not relax these checks.

By default, each immutable branch keeps its topmost immutable snapshot, ready
for `kk new`, and discards eligible ancestors. To retain more recent history,
use `kk shallow --before "7 days ago"` or `kk shallow --before 2026-10-01`.
Only commits with committer timestamps strictly before the cutoff are eligible.
Dates without a time use midnight in the local time zone.

Use `kk shallow --dry-run` or `kk shallow -n` to preview the same retention plan
and workspace checks. It reports the commit and boundary counts without removing
objects, resetting operation history, or changing workspace files and baselines.
Reclaimed byte counts are available only after actual collection. If maintenance
was interrupted, dry run fails without resuming it; run `kk shallow` to resume.

The command retains current reference targets, workspace revisions, mutable
and unpublished history, and their required development bases as complete
snapshots. Immutable snapshots can themselves become shallow boundaries without
keeping an extra parent. Merge parent edges are retained independently; a missing parent does not
hide another parent whose complete snapshot is retained. Commit dates need not be in ancestry order. Retained commit IDs do
not change. Old commits pinned by references can prevent some space from being
reclaimed.

Successful maintenance resets the previous operation history, rebuilds the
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
error and rerun `kk shallow` to resume.

Other kk commands hold shared repository locks; shallow maintenance requires
an exclusive lock. If interrupted after recording its intent, the repository
rejects normal commands until another `kk shallow` completes the recorded work.
The command reports the removed commit count and Git object storage bytes before
and after collection. Changes outside kk to the backing Git repository are not
coordinated by this lock.

## Fetch after shallow

After history has actually been discarded, `kk fetch` first inspects commit
metadata before fetching snapshots. If any parent of a new target depends on a
discarded commit, that bookmark or tag is skipped. This also applies to a new
merge on the main branch. An existing skipped remote reference keeps its old
local target; it is not treated as deleted. Other verified references continue
to update, and genuinely deleted remote references are still pruned.

Dependency inspection stops at a locally retained commit, including an existing
shallow boundary. Accepted commits receive complete snapshots, even when those
snapshots reuse content that was previously collected. The payload fetch uses
the exact object IDs inspected, so a moving remote ref cannot substitute an
uninspected target.

Metadata inspection requires remote support for Git's `filter tree:0` transfer.
Inspection is bounded to ancestor depths 32, 128, 512, 2048 and 8192, with a
cumulative 32 MiB metadata pack budget per remote. If filtering or shallow
negotiation is unavailable, or dependencies cannot be verified, the affected
refs are skipped with a reason and counted in a per-remote summary. There is no fallback to downloading their trees or
blobs. A tag target not available locally or in an advertised branch's inspected
history is conservatively skipped: an opaque tag may name a blob, and explicitly
requesting that object could defeat the metadata-only filter.

A branch advertised by the remote still exists when dependency inspection skips
its update. It is not reported as a missing branch, even if it has never been
imported locally.

These fetch restrictions apply only to repositories with recorded history
discarded by `kk shallow`. Ordinary shallow clones retain their existing fetch
behavior.

## Add or extend local history fragments

Ordinary fetch retains discarded-history protection. Explicit finite fetches can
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
only their remote bookmark. Neither changes the working-copy revision or files.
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
reference rules. Only explicitly restored commits lose discarded protection.

The first graph update using independent parent edges upgrades the local store
marker to `git-partial-history-v2`. Older kk versions reject this store rather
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
Only verified restored commits lose their discarded-history protection. Commit
IDs, local work, and existing operation history are preserved; previously
discarded operations cannot be restored. Interrupted restoration requires the
same selection and `--since` expression on retry. Relative dates keep the
absolute cutoff recorded by the first attempt.
