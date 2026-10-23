# Offline bundles

`kk bundle` transfers a selected commit graph and its LFS contents through a
single file. It needs no remote configuration, server branch, or network access.
The versioned `.kkbundle` format is specific to kk; it is not a Git bundle.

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
