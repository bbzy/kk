# Optional diagnostics after finish.nu. Never mix traces with wall-time samples.
source env.nu
$env.DEBUGINFOD_URLS = ''
let root = $env.PWD
let launcher = $nu.pid
^sha256sum -c SHA256
^sha256sum -c results/validated
if ('profiles' | path exists) { error make {msg: 'Keep previous profiles intact.'} }
mkdir profiles
^readelf -n kk out> profiles/elf.txt
^eu-stack --version out> profiles/stack-version.txt
^strace --version out> profiles/strace-version.txt
cd wc
^kk-xxl restored
for case in [S01 L01 L06 R03 L10] {
    for mode in [none watchman] {
        let cfg = $"fsmonitor.backend=\"($mode)\""
        let prefix = ($root | path join profiles $"($case)-($mode)")
        ^kk --config $cfg util snapshot out+err> $"($prefix).init"
        let op = (^kk --ignore-working-copy op log -n1 --no-graph -T id)
        let args = match $case {
            L01 => { [lfs list] }
            L06 => {
                let files = (prepare-paths L06 101)
                [lfs checkout ...$files]
            }
            R03 => { [rebase -s startR03 -o dest --ignore-immutable] }
            L10 => { [rebase -s startL10 -o dest --ignore-immutable] }
            _ => { [util snapshot] }
        }
        let scope = if $case == S01 { [] } else { ['-1'] }
        let job = (job spawn --auto-kill {
            while not ($"($prefix).stop" | path exists) {
                let children = (^pgrep -x -P $launcher kk | complete | get stdout | lines)
                for pid in $children {
                    let exe = (^readlink $"/proc/($pid)/exe" | complete | get stdout | str trim)
                    let dir = (^readlink $"/proc/($pid)/cwd" | complete | get stdout | str trim)
                    if $exe == ($root | path join kk) and $dir == ($root | path join wc) {
                        let frames = (^eu-stack -p $pid ...$scope -n 55 | complete)
                        $frames.stdout | save -a $"($prefix).stacks"
                        $frames.stderr | save -a $"($prefix).errors"
                    }
                }
                sleep 20ms
            }
        })
        ^kk --config $cfg ...$args out> $"($prefix).out" err> $"($prefix).err"
        touch $"($prefix).stop"
        while $job in (job list | get id) { sleep 25ms }
        ^kk-xxl check $case 101 $"($prefix).out"
        if $case in [R03 L10] {
            ^kk --config $cfg op restore $op out+err> $"($prefix).restore"
        }
        ^kk-xxl restored
        print $"($case) ($mode) sampled"
    }
}
for mode in [none watchman] {
    let cfg = $"fsmonitor.backend=\"($mode)\""
    let prefix = $"../profiles/S01-($mode)"
    ^kk --config $cfg util snapshot
    ^strace -f -c -o $"($prefix).sys" kk --config $cfg util snapshot out+err> $"($prefix).trace-log"
    ^kk-xxl restored
}
^watchman watch-del $env.PWD out> ../profiles/release.json
