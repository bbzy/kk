# Virtual Git metadata

Some build tools require Git metadata even when kk owns the working directory.
This lightweight view is separate from [offline Git synchronization](git-sync.md):
generation and cleanup refuse to overwrite an ordinary `.git` repository, and
Git synchronization refuses generated views.
Run `kk virtual-git generate` before invoking those tools. Add `--recursive`
to include local nested kk repositories and loaded submodules. Missing submodules
are skipped without being loaded.

Generation reports phase changes and progress on stderr. Each remote fetch shows
Git's live progress; idle periods do not produce periodic status messages.
The remote cache count describes downloaded packed object entries (which may
include duplicates), separately from objects processed by the current export
pass. Export progress includes queued checks; those may overlap, and the total
is reported as unknown until traversal completes. Snapshot checks, inventory
scanning, boundary validation, reference writes and publication report their
current phase. Repetitive progress is limited to roughly once per second.
Use the global `--quiet` option to suppress status messages.

A regular `.git/kk-virtual.toml` file marks the directory as a kk compatibility
view and stores effective depth, unshallow, trees, blobs and recursive parameters.
HEAD represents `@-`. Old `kk-virtual` markers are no longer recognized.
On first generation only depth-one commit records are exported: original IDs, messages,
authors, dates and parent relationships. No trees, file contents or index are
generated. Plain `git log` and `git rev-parse` work; file queries, patches,
statistics and accurate status require `--blobs`.

- `--depth N`: export N commit layers; N must be positive.
- `--unshallow`: export all available ancestors; downloading requires
  `--from-remote`.
- `--from-remote [NAME]`: supplement missing objects from the configured kk remote
  for this invocation only. Without a name, use the same remote selection as
  `kk fetch`: `git.fetch` configuration, the sole remote, or `origin`. If the
  selection includes multiple remotes, try them until the needed objects are
  obtained. Each recursive target resolves its own defaults. Depth and object
  modes still apply. Before export, locally known missing history and snapshot
  frontiers are collected and deduplicated. Tips with the same remaining depth
  are fetched together in batches of up to 4096, allowing Git to negotiate and
  pack shared ancestors once. The plan reports tip and batch counts before
  downloading; missing objects found later still receive on-demand repair.
  On servers supporting object filters, downloads also honor
  these modes: commit-only by default, no file contents with `--trees`, and full
  snapshots with `--blobs`. For example,
  `kk virtual-git generate --from-remote origin --unshallow --blobs` fills
  missing history and snapshots without fetching into kk. HEAD and references
  continue to reflect kk. The remote name is not saved; later offline generation
  reuses exported objects. With an explicit name and `--recursive`, each loaded
  child uses its own remote of that name. Missing remotes or required objects fail that target
  without replacing its previous view.
- `--trees`: export directory trees, without file contents or an index.
- `--blobs`: export file contents and an index; implies `--trees`, enabling
  status and diff. The former `--objects` flag is removed.

`--depth` and `--unshallow` conflict. The former `--shallow` option is removed.
Combine any mode with `--recursive`; each local target uses the same selection.
Source shallow boundaries are preserved unless `--from-remote` supplies the
selected history beyond them. All exported tips start at depth one;
shared ancestors use their shortest parent-edge distance from those tips.
Subsequent invocations reuse saved parameters. Explicit flags only expand depth
and capabilities; unshallow, trees, blobs and recursive never revert by omission.
Each recursive target merges the inherited request with its own saved parameters.
Use `clean` before generating again to reduce the selection or disable capabilities.
Parameters are published together with the generated metadata; invalid TOML
stops generation without replacing the existing view.
Bookmarks, tags, remote references and addresses are exported where unambiguous.
Each repository's effective kk `user.name` and `user.email` are refreshed.

Repeat the command to refresh after kk commits or revision changes. Object files
needed by the selected snapshots are reused incrementally, while references and
the index are rebuilt from kk. All existing objects, including packs and objects
no longer reachable from current refs, are retained. New commits connect to
available parent history instead of re-shallowing existing history. Enabling
trees or blobs fills in snapshots for that retained history when locally available.
Generation is manual: later kk operations do not automatically refresh the view.
Git reads the current working files, but uses the last generated HEAD and index.
Git writes are never imported into kk and are discarded by regeneration.

Multi-parent working commits, unresolved conflicts, and ambiguous references
cause generation to fail without replacing the previous view. Each repository
in a recursive run is handled independently; failures are reported after the
remaining repositories have been processed.

`kk virtual-git clean` always recurses through local nested kk repositories and
loaded submodules. It removes only compatibility views with a valid kk virtual
marker. Ordinary Git metadata is neither overwritten nor removed.

Git objects are independent of kk's object database. Do not treat this view as
a second version-control workflow: kk remains the source of truth.
