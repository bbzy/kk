# Derived repository data

`DerivedDataStore` owns rebuildable storage shared by workspaces. A typed
namespace identifies an algorithm, serialization version and semantic context.
Keys are fixed-width immutable object IDs. Completed values, including negative
answers, are distinct from missing entries. Failures and pending work are never
stored as answers.

Non-LFS small values use checksummed JSON shards. Writers merge under a per-shard file
lock and atomically replace the shard; batch publication writes each shard once.
Readers retain a snapshot until refreshed. A separate computation claim can
serialize producers: claim, refresh, recheck, compute, publish. Computation and
network operations never hold a shard write lock. Claims must not nest.

Large values use immutable checksummed content-addressed blocks. Publish all
dependencies before their index entries. Readers must validate referenced
blocks and recompute if any are missing or damaged. Cache write failures may
leave an accurate result available in memory; errors reading the source remain
errors. Storage does not recreate a deleted or moved repository. There is no
daemon, automatic eviction or change to repository GC policy for these clients.

## LFS metadata

LFS clients use the repository-local `lfs-cache.sqlite` database. Object
classifications, history and policy results, push summaries and metadata blocks
are independently checksummed records. A publication batches its rows and block
dependencies into one synchronous SQLite transaction; it does not rewrite a JSON
namespace. WAL permits concurrent readers with a single writer. Lock waits are
bounded; a failed publication retains computed results in memory. Payload files
remain in the existing LFS object store, outside SQLite.

Working-copy directory indexes have stable identities, scoped to a working copy.
Each identity maps to its current Git tree OID, direct candidate records and
stable child identities. Separate counts distinguish pointer presence from
candidate presence, including empty files. A pointer-content update does not
change a parent's child identity. Producers pass changed entry names and final
values after child trees finish; unchanged contributions do not propagate.
Writers without complete deltas retain a reconstruction fallback. Checkout and
reset reconcile the same index with their new tree.

Root bindings and all graph changes commit atomically, conditional on the
previous binding. Immutable OID facts are separate from mutable directory
identities, so historical queries cannot accidentally reuse another tree's
current contents. Candidate enumeration reads a consistent database snapshot.
Unambiguous directory moves retain identities, copies allocate independent
identities, and detached unreferenced directory records are reclaimed.

Legacy LFS namespaces and their reachable, verified blocks are imported on first
use. Old cache files are not removed, and new writes only use SQLite. Missing or
invalid cache records fall back to source computation; missing source objects
remain errors. Database replacement after corruption requires exclusive
ownership of the cache lifecycle lock. No background daemon is introduced.

## Clients

Merge-empty checks retain their original cheap index checks and exact algorithm.
Their cache retains `empty-cache/<context>`, the existing bool checksum encoding
and the existing background worker. The context includes merge options and
shallow boundaries. Existing cache files remain usable without conversion.

LFS push preparation caches blob and tree summaries independently of history.
Commit summaries and target manifests include the shallow boundary fingerprint.
History summaries form a DAG of pointer candidates instead of copying every
ancestor's pointer set. Only selected targets get complete manifests and compact
frontiers. A later ordinary commit scans its new objects and reuses the frontier.
Raw candidate blobs are retained, including candidates the native pointer parser
does not recognize, so git-lfs still owns pointer extensions and transfer rules.

Every selected remote is checked for historical payloads on every push. Remote
availability is deliberately not cached. For SHA-1 repositories with the verified git-lfs 3.4.1 client,
standalone transfers or explicitly disabled lock verification can scan a cached
pointer tree instead of the original history. The subprocess keeps the selected
revision's `.lfsconfig`, endpoint, credentials and original batch ref. No synthetic
commit or reference is created. HTTP batch negotiation still permits a missing
local payload when the server already has it.

Enabled or unknown locking, another client release, and configuration that cannot
be resolved conservatively use the original full-history transfer. In particular,
URL aliases and SSH endpoint conversion require endpoint-independent explicit
lock disabling; conflicting URL-specific lock settings remain conservative.
Upload/authentication/network failures are returned without switching paths.
All payload transfers finish before any remote Git refs are published.

The caches trade disk space and a slower first scan for incremental and repeat
pushes. They contain only local derived information and can be discarded for
rebuilding; they do not replace the LFS payload cache.
