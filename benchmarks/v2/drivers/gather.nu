source common.nu
if not ('audit-complete' | path exists) or not ('matrices-verified' | path exists) {error make {msg:'Finish both matrices before export'}}
check-input
verify-wc
unwatch
for d in ['control' 'candidate'] {
    do {cd $d; ^sha256sum --quiet -c results/validated}
    ^cmp ($d | path join results checks.txt) ($v1 | path join results checks.txt)
    ^cmp ($d | path join results modules.txt) initial-modules.txt
    ^cmp ($d | path join results bookmarks.txt) initial-bookmarks.txt
}
do {cd candidate; ^sha256sum --quiet -c SHA256}
^kk-xxl compare ($v1 | path join results) control/results candidate/results | ^cmp - head-to-head.tsv
^cut -f1-135 comparison.tsv | ^cmp - history.tsv
^sha256sum --quiet -c pairs.SHA256
^sha256sum --quiet -c stats.SHA256
^sha256sum --quiet -c paired/validated
^cmp final-audit.txt control/results/checks.txt
^cut -f1-17 paired/comparison.tsv | ^cmp - paired-history.tsv
list-cache | ^cmp - initial-cache.txt
^wc -l initial-cache.txt control/cache-after.txt control/added-cache.txt candidate/cache-after.txt candidate/added-cache.txt | save -f cache-inventory.txt
^sha256sum initial-cache.txt control/cache-after.txt control/added-cache.txt candidate/cache-after.txt candidate/added-cache.txt | save -a cache-inventory.txt
let data = ($root | path join records)
mkdir $data
def collect [target: path, patterns:list<string>] {
    for pattern in $patterns {
        for file in (glob $pattern --no-dir) {
            let dst = ($target | path join ($file | path relative-to $env.PWD))
            mkdir ($dst | path dirname)
            cp -fp $file $dst
        }
    }
}
collect $data ['socket.json' 'roots.json' 'final-roots.json' 'released.json' 'client.SHA256' 'stats.SHA256' 'pairs.SHA256' 'suite.SHA256' 'paired-history.tsv' 'paired/*' 'inputs.sha' 'final-audit.txt']
collect $data ['*.nu' 'seed.log' 'init.log' 'queue.log' 'matrix.log' 'pairs.log' 'populate.log' 'host-load.txt' 'cache-inventory.txt' 'clean.sha' 'fixture.toml' 'initial-id' 'initial-modules.txt' 'initial-bookmarks.txt' 'fingerprint' 'main-tree' 'evidence.SHA256' 'drivers.SHA256' 'history.tsv' 'checklist.tsv' 'change.tsv' 'comparison.tsv' 'head-to-head.tsv']
for d in [control candidate] {
    for pattern in ['results/*' 'profiles/*.sys' 'profiles/elf.txt' 'profiles/*-version.txt' 'profiles/release.json' 'initial/db-sizes.txt' 'after/db-sizes.txt' 'audited.txt' 'toolchain' 'revision' 'SHA256' 'columns.tsv'] {
        collect $data [$"($d)/($pattern)"]
    }
}
if ('interrupted' | path exists) {
    ^sha256sum --quiet -c retry.SHA256
    do {cd interrupted; ^sha256sum --quiet -c partial.sha}
    collect $data ['interrupted/failure.txt' 'interrupted/partial.sha' 'interrupted/matrix.log' 'interrupted/host-load.txt' 'failure.log' 'retry.SHA256']
}
if ('interrupted2' | path exists) {
    ^sha256sum --quiet -c restart.SHA256
    do {cd interrupted2; ^sha256sum --quiet -c partial.sha}
    collect $data ['interrupted2/failure.txt' 'interrupted2/partial.sha' 'interrupted2/matrix.log' 'failure2.log' 'restart.SHA256' 'marks.txt']
}
if ('interrupted3' | path exists) {
    do {cd interrupted3; ^sha256sum --quiet -c partial.sha}
    collect $data ['interrupted3/failure.txt' 'interrupted3/partial.sha' 'interrupted3/matrix.log' 'failure3.log' 'isolated.SHA256' 'isolated.log' 'same-instance.log' 'isolated-watch.json' 'isolated-clock.json']
}
if ('pre-isolation' | path exists) {
    do {cd pre-isolation/control; ^sha256sum --quiet -c results/validated}
    collect $data ['pre-isolation/control/results/*' 'pre-isolation/host-load.txt' 'pre-isolation/matrix.log']
}
if ('monitor.uid' | path exists) {
    if (^watchman get-pid | from json | get pid | into string) != (open --raw daemon/pid | str trim) {error make {msg:'Monitor changed'}}
    ^cmp monitor-bin /root/.local/bin/watchman
}
let clocks = (^grep -a 'Failed do_clock_check' daemon/log | complete)
if $clocks.exit_code > 1 {error make {msg:'Could not read monitor log'}}
$clocks.stdout | save -f records/daemon-clock.txt
^grep -a 'crawl complete' daemon/log | ^cat -v out> records/daemon-crawls.txt
^grep -E '(initializing|audited|done|all groups validated|evidence complete|both matrices verified)' matrix.log out> records/timeline.txt
mkdir records/historical
for name in [samples.tsv timings.tsv validated main-tree fingerprint history.tsv machine.txt SHA256 l10-files.tsv] {
    cp ($v1 | path join results $name) records/historical
}
cd $data
for d in [control candidate] {do {cd $d; ^sha256sum --quiet -c results/validated}}
let files = (^find . -type f | lines | sort | where {|p| $p not-in ['./archive.sha' './manifest.txt' './all.sha'] })
^sha256sum ...$files | save -f all.sha
let nonempty = (^find . -type f -size +0c | lines | sort | where {|p| $p not-in ['./archive.sha' './manifest.txt'] })
let bad = (^grep -IL -e '' ...$nonempty | complete | get stdout | lines)
if not ($bad | is-empty) { error make {msg: $"Non-text files ($bad)"} }
^sha256sum ...$nonempty | save -f archive.sha
$nonempty | append [archive.sha manifest.txt] | str join (char nl) | save -f manifest.txt
^sha256sum --quiet -c archive.sha
print $"Archived ($nonempty | length) nonempty text files."
