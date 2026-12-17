source series.nu

check-input
verify-wc
check-monitor
do {cd control; ^sha256sum --quiet -c SHA256}
do {cd candidate; ^sha256sum --quiet -c SHA256}
^sha256sum --quiet -c pairs.SHA256
^sha256sum --quiet -c stats.SHA256
^cmp candidate/toolchain control/toolchain
^cmp initial-bookmarks.txt ($v1 | path join results bookmarks.txt)
if ('runs' | path exists) { error make {msg:'Preserve previous run'} }
mkdir runs paired
let jobs = (job spawn --auto-kill { ^nu -n pair-load.nu })
# Balanced order by version and by scenario. Each group starts again at clean.sha.
for p in 1..8 {
    let order = if $p in [1 4 6 7] { [control candidate] } else { [candidate control] }
    let groups = if ($p mod 2) == 1 { [restored continuous] } else { [continuous restored] }
    for scenario in $groups {
        for variant in $order {
            ^nu -n batch.nu $p $scenario $variant
        }
    }
}
# Keep the historic sequence unchanged. Then measure explicit file restores.
for p in 1..8 {
    let order = if $p in [1 4 6 7] { [control candidate] } else { [candidate control] }
    for variant in $order {
        ^nu -n batch.nu $p path $variant
    }
}
touch pairs-completed
while $jobs in (job list | get id) { sleep 100ms }
check-monitor
verify-wc
^sha256sum paired/samples.tsv | save paired/validated
^kk-pairs
^cut -f1-3 paired/pairs.tsv out> paired/order.tsv
^cut -f1-3 paired-history.tsv | ^cmp - paired/order.tsv
^cut -f4- paired/pairs.tsv out> paired/new.tsv
^paste paired-history.tsv paired/new.tsv out> paired/comparison.tsv
^cut -f1-17 paired/comparison.tsv | ^cmp - paired-history.tsv
print $"(date now) paired sequences complete"
