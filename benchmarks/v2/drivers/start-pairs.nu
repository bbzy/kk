source series.nu
if not ('matrices-verified' | path exists) or ('runs' | path exists) {error make {msg:'Complete both matrices before the supplemental series'}}
check-input
verify-wc
unwatch
^sha256sum --quiet -c pairs.SHA256
^sha256sum --quiet -c stats.SHA256
for variant in [control candidate] {
    do {cd $variant; ^sha256sum --quiet -c SHA256; ^sha256sum --quiet -c results/validated}
}
list-cache | save candidate/cache-after.txt
^comm -23 initial-cache.txt candidate/cache-after.txt | ^cmp - /dev/null
^comm -13 initial-cache.txt candidate/cache-after.txt | save candidate/added-cache.txt
^wc -l candidate/added-cache.txt
mkdir extra-candidate
^rsync -a --remove-source-files --files-from=candidate/added-cache.txt ./ extra-candidate/
list-cache | ^cmp - initial-cache.txt
do {cd clean; ^sha256sum --quiet -c ../clean.sha}
^rsync -a --checksum --delete --exclude='lfs/objects' clean/ wc/.kk/
do {cd wc/.kk; ^sha256sum --quiet -c ../../clean.sha}
verify-wc
mkdir inputs
do {
    cd wc
    ^cp -p src/d0000/f000000 ../inputs/original
    for seq in 21..32 {
        let paths = (prepare-paths S02 $seq)
        cp src/d0000/f000000 $"../inputs/($seq)"
    }
    ^cp -p ../inputs/original src/d0000/f000000
    ^kk --config $watch debug watchman status
    ^kk --config $watch util snapshot
}
^sha256sum ...(glob inputs/* | path relative-to $root) | save inputs.sha
check-monitor
verify-wc
^nu -n pairs.nu
check-input
verify-wc
list-cache | ^cmp - initial-cache.txt
^sha256sum --quiet -c inputs.sha
^sha256sum --quiet -c paired/validated
^watchman watch-list out> final-roots.json
check-monitor
unwatch
^watchman watch-list out> released.json
do {cd wc; ^kk-xxl audit out> ../final-audit.txt}
^cmp final-audit.txt ($v1 | path join results checks.txt)
verify-wc
touch audit-complete
print $"(date now) final audit complete"
