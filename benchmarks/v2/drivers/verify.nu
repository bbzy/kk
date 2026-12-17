source common.nu
def main [variant:string] {
    if $variant not-in [control candidate] {error make {msg:'Unknown experiment'}}
    check-input
    verify-wc
    ^sha256sum -c results/validated
    ^cut -f1-3 results/timings.tsv | ^cmp - checklist.tsv
    for file in [checks.txt history.tsv modules.txt bookmarks.txt machine.txt] {
        ^cmp ($v1 | path join results $file) ('results' | path join $file)
    }
    mkdir ($variant | path join after)
    metadata ($variant | path join after)
    ^wc -l results/samples.tsv results/timings.tsv
    print $"(date now) ($variant) all groups validated"
    ^nu -n profile.nu
    ^nu -n inventory.nu out> results/main-history.tsv
    ^kk-evidence
    for file in [main-history.tsv materialization.tsv] {
        ^cmp ('results' | path join $file) ($v1 | path join results $file)
    }
    verify-wc
    ^sha256sum --quiet -c results/validated
    unwatch
    mv results profiles $variant
    do {cd $variant; ^sha256sum --quiet -c results/validated}
    print $"(date now) ($variant) evidence complete"
}
