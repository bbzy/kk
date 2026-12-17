source common.nu
def main [variant: string] {
    if $variant not-in [control candidate] or ('results' | path exists) or ('profiles' | path exists) { error make {msg:'Keep previous measurements'} }
    check-input
    verify-wc
    unwatch
    do {cd clean; ^sha256sum --quiet -c ../clean.sha}
    if $variant == candidate {
        do {cd control; ^sha256sum --quiet -c results/validated}
        do {cd candidate; ^sha256sum --quiet -c SHA256}
        if (open --raw candidate/revision | str trim) != $head {error make {msg:'Wrong candidate'}}
        list-cache | save control/cache-after.txt
        ^comm -23 initial-cache.txt control/cache-after.txt | ^cmp - /dev/null
        ^comm -13 initial-cache.txt control/cache-after.txt | save control/added-cache.txt
        mkdir extra-cache
        ^rsync -a --remove-source-files --files-from=control/added-cache.txt ./ extra-cache/
        ^wc -l control/added-cache.txt
        cp -f candidate/kk candidate/toolchain candidate/revision .
        ^sha256sum Cargo.lock kk revision toolchain kk-xxl | save -f SHA256
        ^cmp kk candidate/kk
    } else {
        ^cmp kk ($v1 | path join kk)
    }
    ^rsync -a --checksum --delete --exclude='lfs/objects' clean/ wc/.kk/
    do {cd wc/.kk; ^sha256sum --quiet -c ../../clean.sha}
    list-cache | ^cmp - initial-cache.txt
    check-input
    verify-wc
    mkdir ($variant | path join initial)
    metadata ($variant | path join initial)
    print $"(date now) ($variant) initializing"
    ^kk --version
    do {
        cd wc
        ^kk --config 'fsmonitor.backend="none"' util snapshot
        ^kk --config 'fsmonitor.backend="watchman"' debug watchman status
        ^kk --config 'fsmonitor.backend="watchman"' util snapshot
        ^kk-xxl audit out> ($root | path join $variant audited.txt)
    }
    ^cmp ($variant | path join audited.txt) ($v1 | path join results checks.txt)
    verify-wc
    print $"(date now) ($variant) audited"
}
