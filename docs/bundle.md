# Bundles and SSH synchronization

`kk bundle` transfers a selected commit graph and its LFS contents through a
single file. It needs no remote configuration, server branch, or network access.
The versioned `.kkbundle` format is specific to kk; it is not a Git bundle.
`sync-to` automates incremental transfer over SSH using the same container.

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
SHA-256). Bundles do not replace `kk fetch --unshallow`: packing a selected
shallow boundary or restoring deliberately discarded commits is rejected.
An existing external parent may itself be a shallow boundary, provided its
snapshot is available. Replay onto another available parent does not restore
the source's omitted ancestors.

## Synchronizing over SSH

```shell
kk bundle sync-to build-host:~/project
kk bundle sync-to user@build-host:/work/project -r 'all()'
kk bundle sync-to build-host:~/project -r 'feature_a | feature_b' --no-edit
```

Both machines need a compatible kk installation, and the remote noninteractive
shell must find `kk` on its PATH. The sender invokes the system `ssh` executable,
so SSH aliases, keys, agent authentication, ports and jump hosts configured in
OpenSSH work normally. Destinations use `[user@]host:path` syntax, including
bracketed IPv6 addresses. Relative paths resolve from the remote login directory;
`~/` resolves from the remote home directory. Paths travel as protocol data, so
spaces and shell metacharacters do not execute remote shell commands. No rsync
protocol, kk remote, or remote bookmark is involved.

By default, `sync-to` snapshots the local working copy and selects `@` and all
its ancestors. `-r REVSET` changes the selection; ancestors are included to make
the imported graph complete. Use `-r 'all()'` for all visible history. Untracked
or ignored files excluded by the normal snapshot rules are not synchronized.

The receiver compares full commit IDs and verifies the LFS cache for every
selected historical snapshot and baseline. All missing commits and LFS objects
are sent in **one bundle**, even when they belong to different branches. Missing
historical LFS payloads are repaired even when their commits already exist.
Payloads already cached remotely need not exist in the sender's cache. With no
missing objects, no bundle is sent. Commits with the same change ID and different
commit IDs are retained as distinct versions; remote-only history is preserved.

Missing or empty destination directories are initialized as kk workspaces with
the source's hash algorithm. Existing nonempty directories without `.kk` are
rejected. Existing repositories must use the same hash algorithm as the source.

After import, the receiver normally edits the unique selected head. If there
are several heads, it edits source `@` when that revision is selected; otherwise
the command requires `--no-edit`. Before switching, normal snapshotting saves
remote working-copy changes. An immutable target is rejected. `--no-edit`
imports only the graph and LFS cache, without snapshotting or changing the remote
working-copy revision or files. It also allows importing immutable revisions.
Submodule repositories are not transferred; normal checkout may align already
loaded children to the imported pins using objects available on the receiver.
Saving remote edits follows normal kk snapshot rules, including moving existing
bookmarks that refer to rewritten commits; source bookmarks are never copied.

The receiver validates the full bundle before publishing its graph in one
transaction. Checkout follows publication. Blocked files, checkout errors, and
lost SSH completion responses are reported as failures; commits may already
have been imported. Retrying renegotiates the missing identities. A zero-bundle
retry can still switch the working copy and materialize cached LFS contents.
Concurrent remote edits are subject to the usual kk working-copy locking and
operation reconciliation rules.

Sync uses the hidden `bundle sync-receive` protocol endpoint. It transfers commit
objects and LFS contents, not the `.kk` directory, configuration, bookmarks,
tags, or operation/evolution history. Sync bundles use format V2, with multiple
external parents and references to existing commits for LFS-only repair.
`bundle apply` reads V1 and V2; V2 restores exact commits and rejects `--onto`.
`bundle pack` continues to produce replayable V1 bundles.
