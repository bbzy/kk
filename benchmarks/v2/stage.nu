# Prepare an isolated replay on py without modifying either archive.
let kit = $env.FILE_PWD
let source = '/data/tmp/kk-bench-v2'
let input = '/data/tmp/kk-bench-v1'
cd $kit
^sha256sum --quiet -c archive.SHA256
do {
    cd drivers
    for file in [suite.SHA256 drivers.SHA256 pairs.SHA256] {^sha256sum --quiet -c $file}
}
do {
    cd $source
    ^sha256sum --quiet -c client.SHA256
    ^sha256sum --quiet -c stats.SHA256
    do {cd candidate; ^sha256sum --quiet -c SHA256}
    ^cmp candidate/revision ($kit | path join baseline revision)
    ^cmp candidate/toolchain ($input | path join toolchain)
}
let run = (^mktemp -d /data/tmp/kk-v2-replay.XXXXXXXX | str trim)
print $"Replay directory ($run)"
cd $run
cp ...(glob ($kit | path join drivers '*')) .
for file in [watchman client.SHA256 kk-pairs stats.SHA256] {
    cp ($source | path join $file) .
}
# Limit substitution to the run directory and the frozen executable used for B.
for script in (glob '*.nu') {
    let content = (open --raw $script | str replace --all $source $run | str replace --all '/root/.local/bin/kk' ($source | path join candidate kk))
    $content | save -f $script
}
for file in [suite.SHA256 pairs.SHA256] {
    let names = (open --raw $file | lines | each {|r| $r | split row '  ' | last})
    ^sha256sum ...$names | save -f $file
}
for file in [suite.SHA256 pairs.SHA256 drivers.SHA256 client.SHA256 stats.SHA256] {^sha256sum --quiet -c $file}
for script in (glob '*.nu') {nu-check -d $script | ignore}
print $"Ready in ($run)"
