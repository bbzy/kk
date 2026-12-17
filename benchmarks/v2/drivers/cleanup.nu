source common.nu
check-input
verify-wc
let expected = (open --raw delivered | str trim)
let check = (^sha256sum records/archive.sha | split row ' ' | first)
if $expected != $check {error make {msg:'Ensure retrieved archive is verified before cleanup'}}
do {
    cd records
    ^sha256sum --quiet -c archive.sha
}
if not ('audit-complete' | path exists) {error make {msg:'Complete paired audit first'}}
^sha256sum --quiet -c pairs.SHA256
^sha256sum --quiet -c paired/validated
^sha256sum --quiet -c stats.SHA256
^sha256sum --quiet -c client.SHA256
for d in [control candidate] {
    do {cd $d; ^sha256sum --quiet -c SHA256; ^sha256sum --quiet -c results/validated}
}
^cmp control/kk ($v1 | path join kk)
^cmp candidate/kk kk
^cmp lfs.tsv ($v1 | path join lfs.tsv)
^cmp origins.tsv ($v1 | path join origins.tsv)
list-cache | ^cmp - initial-cache.txt
^cmp final-audit.txt ($v1 | path join results checks.txt)
^df -h .
^df -i .
if (^watchman get-sockname | from json | get sockname) != ($root | path join daemon sock) {error make {msg:'Only stop our private Watchman instance'}}
let work = ($root | path join wc)
if $work in (^watchman watch-list | from json | get roots) {
    ^watchman watch-del $work
}
if $work in (^watchman watch-list | from json | get roots) {error make {msg:'Monitor still registered'}}
if (^watchman watch-list | from json | get roots | is-not-empty) {error make {msg:'Unexpected watch registrations'}}
let pid = (open --raw daemon/pid | str trim)
if ('monitor.uid' | path exists) {
    if ($root | path expand) != $root or (open --raw monitor.uid | str trim) != (^stat -c %u daemon/pid | str trim) {error make {msg:'Unexpected owner'}}
    ^cmp monitor-bin /root/.local/bin/watchman
}
if (^watchman get-pid | from json | get pid | into string) != $pid {error make {msg:'Unexpected monitor PID'}}
^watchman shutdown-server
for attempt in 0..<80 {
    if not ($"/proc/($pid)" | path exists) {break}
    sleep 250ms
}
if ($"/proc/($pid)" | path exists) {error make {msg:'Wait for private daemon exit'}}
print 'Private Watchman exited.'
if ('monitor.uid' | path exists) {
    ^setfacl -b .
    ^getfacl -p . | ^cmp - initial.acl
    if ('before-wc.acl' | path exists) {
        ^setfacl -b wc
        ^getfacl -p wc | ^cmp - before-wc.acl
    }
    rm monitor-bin
    print 'Transient monitor stopped. Replica ACL restored.'
}
^cat -v daemon/log out> watchman.log
if $env.PWD != '/data/tmp/kk-bench-v2' or ($root | path expand) != $root {error make {msg:'Unexpected fixture directory'}}
let dirs = [wc origins pool clean extra-cache extra-candidate interrupted-extra interrupted2-extra interrupted3-extra pre-isolation-extra inputs daemon]
let copies = [kk lfs.tsv origins.tsv initial-cache.txt control/cache-after.txt candidate/cache-after.txt control/added-cache.txt candidate/added-cache.txt]
for entry in ($dirs | append $copies) {
    if ($entry | path exists) and ($entry | path expand) != ($root | path join $entry) {error make {msg:'Refuse indirect fixture paths'}}
}
for dir in $dirs {
    if ($dir | path exists) { rm -r $dir }
}
for file in $copies { rm $file }
for entry in ($dirs | append $copies) {
    if ($entry | path exists) {error make {msg:$"Cleanup incomplete ($entry)"}}
}
for previous in [interrupted interrupted2 interrupted3 pre-isolation] {
    if ($previous | path exists) {
        if $previous == 'pre-isolation' {
            do {cd pre-isolation/control; ^sha256sum --quiet -c results/validated}
        } else {
            do {cd $previous; ^sha256sum --quiet -c partial.sha}
        }
        let out = $"($previous).SHA256"
        ^find $previous -type f -print0 | ^sort -z | ^xargs -0 sha256sum out> $out
        ^sha256sum --quiet -c $out
    }
}
do {
    cd $v1
    for name in [SHA256 fingerprint evidence.SHA256 results/validated] {^sha256sum --quiet -c $name}
}
^find candidate control runs paired records -type f -print0 | ^sort -z | ^xargs -0 sha256sum out> raw.SHA256
^sha256sum --quiet -c raw.SHA256
^sha256sum --quiet -c client.SHA256
^sha256sum --quiet -c evidence.SHA256
^sha256sum --quiet -c stats.SHA256
^df -h .
^df -i .
print 'Synthetic copies removed. Retained programs, raw samples and v1 input verified.'
