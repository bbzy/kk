# Derived repository data

`DerivedDataStore` owns rebuildable storage shared by workspaces. A typed
namespace identifies an algorithm, serialization version and semantic context.
Keys are fixed-width immutable object IDs. Completed values, including negative
answers, are distinct from missing entries. Failures and pending work are never
stored as answers.

Small values use checksummed JSON shards. Writers merge under a per-shard file
lock and atomically replace the shard; batch publication writes each shard once.
Readers retain a snapshot until refreshed. A separate computation claim can
serialize producers: claim, refresh, recheck, compute, publish. Computation and
network operations never hold a shard write lock. Claims must not nest.

Large values use immutable checksummed content-addressed blocks. Publish all
dependencies before their index entries. Readers must validate referenced
blocks and recompute if any are missing or damaged. Cache write failures may
leave an accurate result available in memory; errors reading the source remain
errors. Storage does not recreate a deleted or moved repository. There is no
new database, daemon, automatic eviction or change to repository GC policy.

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
