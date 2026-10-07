# Bundles and SSH synchronization

`kk bundle` transfers a selected commit graph and its LFS contents through a
single file. It needs no remote configuration, server branch, or network access.
The versioned `.kkbundle` format is specific to kk; it is not a Git bundle.
`sync-to` and `sync-from` automate incremental transfer over SSH using the same
container.

```shell
kk bundle pack 'base..tip' ../work.kkbundle
# Transfer the file to the receiving machine, then run in its kk repository:
kk bundle apply ../work.kkbundle
kk bundle apply ../work.kkbundle --onto destination
```

## Selecting commits

`pack` requires an explicit revset and an output path that does not already
exist. Store the file outside the working copy to avoid tracking it on a later
snapshot. The commands use the normal working-copy snapshot behavior;
`--ignore-working-copy` selects recorded state instead.

The selected commits must have exactly one distinct direct parent outside the
selection. Branches, merges, multiple heads, conflicts, and empty commits are
supported. For example, both arms of a diamond and their merge can be packed
together if their only external parent is the diamond's base. A selection with
gaps that introduces additional external parents is rejected. The virtual root
commit cannot be included, but it can be the external parent.

The bundle includes the selected commits, complete file trees, conflict terms
and labels, and each commit's original merged-parent baseline. Objects are
deduplicated and packed; the baseline's ancestor history is not included.
Consequently, the file can be larger than a textual patch.

LFS payloads needed by all included snapshots and baselines are included once
per content hash, including intermediate versions and conflict bases. Missing,
corrupt, or unsupported extension payloads stop packing without publishing the
output file. Obtain missing payloads separately before retrying. Submodules
carry their gitlink pins only, without recursively including child repositories.
LFS selection uses the sender's attribute rules. The file records the selected
pointer objects so import does not depend on matching global or local attribute
configuration. Later checkouts still follow the receiver's own attribute rules.

## Applying a bundle

Without `--onto`, the receiving repository must already know the original
external parent's exact commit ID. Application preserves the original commit
IDs, change IDs, author/committer information, signatures, topology, and
conflicts. Reapplying already visible commits is a no-op. Existing metadata for
the same commit ID must agree; it is never overwritten to resolve a mismatch.

With `--onto`, a single destination commit is required. The original parent
does not need to exist locally: the saved baselines provide the input to the
same three-way tree merge used by rebase. Internal parent order and topology,
change IDs, authors, descriptions, and empty commits are retained. New commits
use the receiver's committer and signing configuration. Original signatures
cannot survive changed commit contents. Selecting the original parent uses the
exact-restore path.

Replayed conflicts are stored as normal kk conflicts. Application completes the
whole graph and reports conflicts rather than stopping halfway. Existing local
versions of a change are retained, so applying another version may produce
`divergent` changes. Repeated replay onto a different parent creates another
version; it does not replace previous imports.

Application prints the resulting heads and leaves the current workspace,
bookmarks, tags, and remote configuration in place. Use `kk edit` or `kk new`
afterwards to work on a result. LFS objects are available for later checkouts
without another transfer. The bundle does not carry operation or evolution
history, bookmarks, tags, or repository configuration.

The file checksum, object graph, metadata, and LFS hashes are checked before the
result is published in one operation. A failed or interrupted application may
leave verified objects or cache entries, but does not publish a partial graph;
retry the command. `kk undo` can revert the published history operation, while
content caches remain available.

Source and destination must use the same Git object hash algorithm (SHA-1 or
SHA-256). Replayable `bundle pack` rejects selected shallow boundaries; snapshot
synchronization below supports them. Previously pruned OIDs are not blacklisted. Bundle import checks the current
selection, available dependencies and snapshot integrity.
An existing external parent may itself be a shallow boundary, provided its
snapshot is available. Replay onto another available parent does not restore
the source's omitted ancestors.

## Preparing a remote checkout of one revision

```shell
kk sync-current build-host:~/project
kk sync-current -r main build-host:~/project
```

By default, the source snapshots its working copy once and sends that commit.
With `-r` or `--revision`, the revset must resolve to one non-root commit.
The source reads recorded history without snapshotting or switching the working
copy. In particular, `-r @` uses the last recorded working-copy commit.

The receiver saves its own changes, then checks out a new child with the same
file tree as the selected commit. To build a parent that is missing beyond a
shallow boundary on the receiver, select it directly with `-r @-` or its full
commit ID. A missing or empty destination is initialized. Existing KK workspaces
can share a repository with other working copies.

Submodules follow the pins in the captured tree, including nested pins and
pins cached by unloaded modules. Both sides reuse cached Git and LFS objects.
When neither side has a module pin or LFS payload, the destination keeps the
gitlink unloaded or the LFS pointer in place and reports the path. Missing
contents can be repaired on a later run. The command does not fetch from
upstream. It requires a compatible kk installation on the remote host.
Repositories with submodules use owner-managed submodule storage.

For an older shallow module pin with a single parent and no saved patch
baseline, sync can reconstruct the baseline from a locally available parent
snapshot. If that parent is absent, run `kk submodule load --revision <pin> <path>`
on the source with the full recorded pin, then retry. This explicit load may
fetch the parent snapshot from origin. It preserves the shallow boundary and
stores only the comparison trees and their contents.

On success, stdout contains one JSON record with the full `source_commit` and
`remote_commit` IDs. Progress and warnings go to stderr. Build callers can
hold their own workspace lock from synchronization through compilation.
A failed checkout or lost SSH response can leave imported objects on the
destination. Retrying negotiates the objects again before creating a child.

## Pulling from another workspace

```shell
kk bundle sync-from build-host:~/project
kk bundle sync-from user@build-host:/work/project -r '::@' --no-edit
kk -R ./empty-directory bundle sync-from build-host:~/project
```

`sync-from` is the reverse of `sync-to`. It snapshots the remote working copy
and selects remote `@` by default. `-r REVSET` is resolved in the remote
workspace, including its aliases, and selects exactly those commits. The source
must be an existing kk workspace root; it is never initialized automatically.

The local destination is the current workspace (including invocation from a
subdirectory), or the workspace selected by `-R`. Outside a workspace, an empty
current directory or absent/empty `-R` destination is initialized using the
source's object hash algorithm. Nonempty non-kk destinations are rejected.

By default, local changes are saved before editing the unique selected head,
or remote `@` if several heads are selected and it is among them. Otherwise,
use `--no-edit`: this imports only the graph and LFS cache, without snapshotting
or changing local files or the working-copy revision. Immutable targets also
require `--no-edit`. Operation and working-copy overrides (`--at-operation`,
`--no-integrate-operation`, `--ignore-working-copy`) are rejected.

Both directions use the incremental transfer, shallow-history, LFS, checkout,
and recovery rules below. Source bookmarks, configuration and operation history
are not copied. Pulling requires a remote kk version supporting `sync-from`;
an older endpoint fails without falling back to a different transfer method.
A lost completion response or failed SSH exit is an error even if local import
has already completed; retrying negotiates the remaining objects again.

## Synchronizing over SSH

```shell
kk bundle sync-to build-host:~/project
kk bundle sync-to user@build-host:/work/project -r 'all()'
kk bundle sync-to build-host:~/project -r 'feature_a | feature_b' --no-edit
```

Both machines need a compatible kk installation, and the remote noninteractive
shell must find `kk` on its PATH. The initiating machine invokes the system
`ssh` executable, so SSH aliases, keys, agent authentication, ports and jump hosts configured in
OpenSSH work normally. Destinations use `[user@]host:path` syntax, including
bracketed IPv6 addresses. Relative paths resolve from the remote login directory;
`~/` resolves from the remote home directory. Paths travel as protocol data, so
spaces and shell metacharacters do not execute remote shell commands. No rsync
protocol, kk remote, or remote bookmark is involved.

By default, `sync-to` snapshots the local working copy and selects only `@`.
`-r REVSET` selects exactly those revisions, without adding ancestors. Untracked
or ignored files excluded by the normal snapshot rules are not synchronized.

The first transfer sends the selected commits, the complete trees and blobs for
their snapshots and original patch baselines, and locally available LFS contents.
Commit IDs, change IDs, original parent IDs, and conflicts are preserved. Missing parents become shallow boundaries.
The imported snapshots can be checked out and their original patches can be
displayed without downloading ancestor history. If a native shallow source lacks
the baseline for a selected commit, deepen the source before retrying.
An already complete destination keeps its history.

Each selected tree keeps its original files and gitlinks, even when
`.gitmodules` cannot be parsed. Module objects are optional. Sync discovers
unambiguous declarations, skips unusable bindings, and treats identical
declarations as one. The same rules apply inside nested modules. The receiver
can use its own caches or leave an unavailable pin unloaded. Repeating the sync
after the sender obtains a pin transfers its objects even if the owning commit
is already present. Unavailable LFS contents leave their pointers intact.

The receiver compares commit, tree, and blob IDs and verifies required LFS cache
contents. All missing objects travel in **one bundle**. Unchanged files are not
resent, even when the selected commit is new. Selected snapshots and their patch
baselines contribute LFS payloads. A later sync repairs missing payloads even when their commits
already exist. Payloads cached remotely need not exist in the sender's cache.
With no missing objects, no bundle is sent. Different commit IDs with the same change ID remain distinct versions;
remote-only history is preserved.

To deepen a destination, explicitly include the required ancestors:

```sh
kk bundle sync-to build-host:~/project -r '::@' --no-edit
```

Use `-r 'all()' --no-edit` for all visible history. Previously transferred objects
are reused. Once all parents of a boundary are available, kk reconnects its
original edges and rebuilds the commit index. A merge remains shallow until all
parents are available. Shallow source repositories can also send their available
snapshots. Snapshots previously removed by `kk shallow` can be imported again when their
required objects and contents are complete. Incidental pack objects do not
automatically reconnect existing shallow edges.

Missing or empty destination directories are initialized as kk workspaces with
the source's hash algorithm. Existing nonempty directories without `.kk` are
rejected. Existing repositories must use the same hash algorithm as the source.

After import, the receiver normally edits the unique selected head. If there
are several heads, it edits source `@` when that revision is selected; otherwise
the command requires `--no-edit`. Before switching, normal snapshotting saves
remote working-copy changes. An immutable target is rejected. `--no-edit`
imports only the graph and LFS cache, without snapshotting or changing the remote
working-copy revision or files. It also allows importing immutable revisions.
SSH synchronization includes available pinned submodule snapshots and their LFS
contents. Normal checkout may align already loaded children to the imported pins.
Saving remote edits follows normal kk snapshot rules, including moving existing
bookmarks that refer to rewritten commits; source bookmarks are never copied.

The receiver validates the full bundle before publishing its graph in one
transaction. Boundary and index updates hold the exclusive maintenance lock and
use a durable recovery journal. An interruption blocks ordinary commands until
`sync-to`, `sync-from`, `bundle apply`, or `kk sync-from-git` resumes the pending
import. Existing workspace files and refs are preserved during recovery.
Checkout follows publication. Blocked files, checkout errors, and lost SSH
completion responses report failure even when commits have already been imported. Retrying renegotiates the missing identities. A zero-bundle
retry can still switch the working copy. Use `kk lfs checkout` to restore
pointers from synchronized LFS objects.
Closing the initiating SSH connection stops commit preparation, packing, or
validation on the remote endpoint. If the import has already written its
recovery journal, it finishes publishing the commits before honoring the
disconnect. A checkout that has already started finishes, and retrying sync
can perform a checkout that was skipped.
Other remote commands cannot run during the import's exclusive maintenance lock.

Both directions use the hidden `bundle sync-receive` protocol endpoint. It
transfers commit objects and LFS contents, not the `.kk` directory, configuration, bookmarks,
tags, or operation/evolution history. SSH peers stream inventories in bounded frames and require compatible
protocol versions. Sync produces V4 snapshot bundles, whose object dependencies
may already exist at the receiver. `bundle apply` restores V4 snapshots at the
current operation and supports interrupted-import recovery. `bundle pack`
continues to produce replayable V1 bundles.

SSH peers must support commit and patch fingerprints in the commit inventory
(protocol 6, or 7 with submodule bindings). Both sides check these fingerprints
before accepting a zero-transfer result. Incoming inventories have a cumulative 256 MiB
wire-size limit. One snapshot transfer may carry up to 64 GiB and must fit in
half of the free space on the receiver’s temporary volume for staging and
validation. The receiver releases the repository lock during the transfer
and reopens the repository before import. A stalled I/O operation times out
after 15 minutes.
