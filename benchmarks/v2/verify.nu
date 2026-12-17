# Recompute all three comparable exports on py. This command never opens the synthetic repository.
cd $env.FILE_PWD
let seal = '/data/tmp/kk-bench-v2'
^sha256sum --quiet -c archive.SHA256
^sha256sum --quiet -c evidence/sources.sha256
do {
    cd drivers
    for file in [drivers.SHA256 suite.SHA256 pairs.SHA256] {^sha256sum --quiet -c $file}
}
do {
    cd $seal
    for file in [evidence.SHA256 client.SHA256 stats.SHA256] {^sha256sum --quiet -c $file}
    for version in [control candidate] {
        do {cd $version; ^sha256sum --quiet -c SHA256}
    }
}
^cmp baseline/revision ($seal | path join candidate revision)
^cmp control/revision ($seal | path join control revision)
let compare = ($seal | path join kk-xxl)
^$compare compare historical control baseline | ^cmp - head-to-head.tsv
^cut -f1-3 head-to-head.tsv | ^cmp - drivers/checklist.tsv
^cut -f1-135 comparison.tsv | ^cmp - drivers/history.tsv
^cut -f1-14 comparison.tsv | ^cmp - historical/timings.tsv
^cut -f1-17 paired/comparison.tsv | ^cmp - drivers/paired-history.tsv
^sha256sum --quiet -c paired/validated
let kit = $env.PWD
let check = (^mktemp -d /data/tmp/kk-v2-check.XXXXXXXX | str trim)
let calc = ($seal | path join kk-pairs)
let failure = try {
    do {
        cd $check
        mkdir paired
        for item in [[table columns]; [control/timings.tsv '136-147'] [baseline/timings.tsv '148-159'] [head-to-head.tsv '160-162']] {
            let fields = if $item.table == 'head-to-head.tsv' {'7-9'} else {'3-'}
            ^cut -f $fields ($kit | path join $item.table) | ^tail -n +2 out> expected
            ^cut -f $item.columns ($kit | path join comparison.tsv) | ^tail -n +2 | ^cmp - expected
            rm expected
        }
        ^cut -f4- ($kit | path join paired pairs.tsv) out> new.tsv
        ^paste ($kit | path join drivers paired-history.tsv) new.tsv | ^cmp - ($kit | path join paired comparison.tsv)
        for name in [samples.tsv validated] {cp ($kit | path join paired $name) paired/}
        ^$calc
        for name in [pairs.tsv summary.tsv] {^cmp ($kit | path join paired $name) ('paired' | path join $name)}
    }
    null
} catch {|err| $err.msg}
if ($check | path expand) == $check and ($check | str starts-with '/data/tmp/kk-v2-check.') {rm -r $check}
if $failure != null {error make {msg:$failure}}
print 'Verified the kit, both products, the 61 original groups, the 24 Watchman pairs and both history prefixes.'
