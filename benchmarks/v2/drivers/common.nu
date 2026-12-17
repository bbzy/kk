source env.nu
const root = '/data/tmp/kk-bench-v2'
const v1 = '/data/tmp/kk-bench-v1'
const base = 'c2ed28dd86e2ace8a66bdeab95d0d16162996285'
const head = 'a770de364f77078f7b825c992de1141ab262809b'
if $env.PWD != $root {error make {msg:'Unexpected fixture directory'}}
def check-input [] {
    ^sha256sum --quiet -c fingerprint
    ^sha256sum --quiet -c SHA256
    ^sha256sum --quiet -c drivers.SHA256
    ^sha256sum --quiet -c evidence.SHA256
    ^sha256sum --quiet -c client.SHA256
    ^sha256sum --quiet -c suite.SHA256
    if (^watchman get-sockname | from json | get sockname) != ($root | path join daemon sock) {error make {msg:'Private instance required'}}
    ^cmp fingerprint ($v1 | path join fingerprint)
    ^cmp main-tree ($v1 | path join main-tree)
    ^cmp initial-modules.txt ($v1 | path join initial-modules.txt)
    ^cmp toolchain ($v1 | path join toolchain)
    ^nu -n machine.nu | ^cmp - ($v1 | path join results machine.txt)
}
def verify-wc [] {
    do {
        cd wc
        ^kk-xxl restored
        ^kk --ignore-working-copy log -r @ --no-graph -T commit_id | ^cmp - ../initial-id
        ^kk --ignore-working-copy submodule list --recursive | ^cmp - ../initial-modules.txt
        ^kk --ignore-working-copy bookmark list --all-remotes | ^cmp - ../initial-bookmarks.txt
    }
}
def unwatch [] {
    let work = ($root | path join wc)
    if $work in (^watchman watch-list | from json | get roots) { ^watchman watch-del $work }
    if $work in (^watchman watch-list | from json | get roots) {error make {msg:'Monitor still active'}}
}
def list-cache [] {
    ^find wc/.kk -type f -path '*/lfs/objects/??/??/*' -printf '%p\n' | ^sort
}
def metadata [name: string] {
    ^stat -c '%n %s %b %B' ...(glob wc/.kk/repo/metadata.db*) out> ($name | path join db-sizes.txt)
    ^find wc/.kk/repo/store -type f -name '*.pack' -printf '%s\t%p\n' | ^sort | save ($name | path join packs.tsv)
}
