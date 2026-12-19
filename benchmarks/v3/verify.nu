# 在 py 上复核归档与实测程序，只读已有数据。
const run = '/data/tmp/kk-v2-replay.bIFCgFRZ'
const v2 = '/data/tmp/kk-bench-v2/kit'
cd $env.FILE_PWD
^sha256sum --quiet -c archive.SHA256
let hashes = ($env.PWD | path join py.SHA256)
do {
    cd $run
    ^sha256sum --quiet -c $hashes
}
^($run | path join kk-xxl) compare ($v2 | path join baseline) control baseline | ^cmp - head-to-head.tsv
^cut -f1-162 comparison.tsv | ^cmp - ($v2 | path join comparison.tsv)
^cut -f1-21 paired/comparison.tsv | ^cmp - ($v2 | path join paired comparison.tsv)
print 'benchmark/v3 verified'
