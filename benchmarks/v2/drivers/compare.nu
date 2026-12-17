source common.nu
check-input
for variant in [control candidate] {
    do {cd $variant; ^sha256sum --quiet -c results/validated}
    ^cut -f1-3 ($variant | path join results timings.tsv) | ^cmp - checklist.tsv
}
^kk-xxl compare ($v1 | path join results) control/results candidate/results out> head-to-head.tsv
^cut -f1-3 head-to-head.tsv | ^cmp - checklist.tsv
^cut -f1-3 history.tsv | ^cmp - checklist.tsv
^cut -f1-14 history.tsv | ^cmp - ($v1 | path join results timings.tsv)
for name in [control candidate] {
    let rev = (open --raw ($name | path join revision) | str trim | str substring 0..<8)
    let new = (open --raw ($name | path join results timings.tsv) | lines)
    let labels = ($new | first | split row (char tab) | skip 2 | each {|key| $"2026-12-17_v2_($rev)_($key)"} | str join (char tab))
    let cols = ($new | skip 1 | each {|r| $r | split row (char tab) | skip 2 | str join (char tab)})
    [$labels ...$cols] | str join (char nl) | save -f $"($name)/columns.tsv"
}
let fields = [2026-12-17_v2_vs_same_round_v1_saved_pct 2026-12-17_v2_vs_historical_v1_saved_pct 2026-12-17_v2_vs_same_round_v1_speedup]
let entries = (^cut -f7-9 head-to-head.tsv | lines | skip 1)
[($fields | str join (char tab)) ...$entries] | str join (char nl) | save -f change.tsv
^paste history.tsv control/columns.tsv candidate/columns.tsv change.tsv out> comparison.tsv
^cut -f1-135 comparison.tsv | ^cmp - history.tsv
^wc -l comparison.tsv
print $"(date now) two matrices completed"
