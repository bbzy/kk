# Shallow history

Run `kk shallow` without arguments to reclaim old Git objects. A commit is
eligible only when its committer timestamp is strictly more than seven days
old, it is immutable in every active workspace, and it is reachable from
a locally recorded remote bookmark or tag. The command does not contact the
remote. Remote coverage describes the last recorded remote state; custom
immutable configuration alone does not prove publication. `--ignore-immutable`
does not relax these checks.

Use `kk shallow --dry-run` or `kk shallow -n` to preview the same retention plan
and workspace checks. It reports the commit and boundary counts without removing
objects, resetting operation history, or changing workspace files and baselines.
Reclaimed byte counts are available only after actual collection. If maintenance
was interrupted, dry run fails without resuming it; run `kk shallow` to resume.

The command retains current reference targets, workspace revisions, mutable
and unpublished history, and the immediate parents needed as complete boundary
snapshots. All merge parents participate in the calculation; commit dates need
not be in ancestry order. Retained commit IDs do not change. Old commits pinned
by references can therefore prevent some space from being reclaimed.

Successful maintenance resets the previous operation history, rebuilds the
commit index, updates every active workspace's operation baseline, and collects
loose and packed Git objects. Old `undo` and operation-restore positions are lost.
Workspace files and unsnapshotted edits are preserved. Every workspace in the
current repository view must have a recorded path, be accessible, and have current
revision/tree baselines. Path registrations for forgotten workspaces are ignored
and left unchanged. LFS caches and submodule repositories are outside this
command's scope.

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
If this is unavailable or dependencies cannot be verified, the affected refs
are skipped with a reason. There is no fallback to downloading their trees or
blobs. A tag target not available locally or in an advertised branch's inspected
history is conservatively skipped: an opaque tag may name a blob, and explicitly
requesting that object could defeat the metadata-only filter.

These fetch restrictions apply only to repositories with recorded history
discarded by `kk shallow`. Ordinary shallow clones retain their existing fetch
behavior. There is no restoration or deepening command in this initial version.
