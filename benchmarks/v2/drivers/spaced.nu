source env.nu

# The only timed region is one complete command, including normal CLI startup.
def timed [file: string, cfg: string, args: list<string>] {
    let t = (date now)
    ^/usr/bin/time -f '%e %U %S %M %I %O %w %c' -o $"($file).time" timeout 600 kk --config $cfg ...$args out> $"($file).out" err> $"($file).err"
    let us = (((date now) - $t) / 1us)
    $"($us) (open --raw $'($file).time' | str trim)"
}

def main [tag: string, ...cases: string] {
    let root = $env.PWD
    let out = ($root | path join $tag)
    mkdir $out
    cd wc
    ^kk-xxl restored
    let pin = (^git --git-dir=../origins/child000 rev-parse --verify HEAD~ | str trim)
    for case in $cases {
        let rebase = (($case | str starts-with R) or $case == L10)
        let edit = ($case in [S02 S03 S04 S05 L02 L03 L04 L05 L06 L07 L08 L09])
        let restore = ($rebase or $case in [S02 S03 S04 S05 S06 L03 L04 L05 L08 L09])
        let reps = if $tag == 'pilot' { 1 } else if $case == R03 { 4 } else { 12 }
        for mode in [none watchman] {
            if $case == S07 and $mode == none { continue }
            let cfg = $"fsmonitor.backend=\"($mode)\""
            let group = ($out | path join $"($case)-($mode)")
            if ($group | path exists) { error make {msg: $"Preserve prior batch ($group)"} }
            mkdir $group
            ^kk --config $cfg util snapshot out+err> ($group | path join init.log)
            ^kk-xxl restored
            let op = (^kk --ignore-working-copy op log -n1 --no-graph -T id)
            $op | save ($group | path join anchor)
            for i in 0..<$reps {
                let seq = ($i + (if $mode == none { 1 } else { 21 }) + (if $tag == pilot { 100 } else { 0 }))
                let key = ($group | path join ($i | into string))
                let paths = if $edit {
                    prepare-paths $case $seq
                } else { [] }
                mut switch = ''
                if $case == S06 {
                    $switch = (timed $"($key).switch" $cfg [submodule load modules/child000 --revision $pin])
                }
                if $case == S07 {
                    ^watchman watch-del $env.PWD out> $"($key).watch"
                }
                let args = if $rebase {
                    let branch = if $case in [R07 R08] { 'R02' } else { $case }
                    let dst = if $case == R07 { 'same' } else if $case == R08 { 'pins' } else { 'dest' }
                    [rebase -s $"start($branch)" -o $dst --ignore-immutable]
                } else if $case == L01 {
                    [lfs list]
                } else if $case == L06 {
                    [lfs checkout ...$paths]
                } else {
                    [util snapshot]
                }
                if $case == L10 {
                    ^stat -c '%n %s %b %B' ...(glob .kk/repo/metadata.db*) out> $"($key).before"
                }
                let t = (date now)
                let measurement = (timed $key $cfg $args)
                if $case == L10 {
                    ^stat -c '%n %s %b %B' ...(glob .kk/repo/metadata.db*) out> $"($key).after"
                }
                ^kk-xxl check $case $seq $"($key).out"
                if $restore {
                    ^kk --config $cfg op restore $op out+err> $"($key).restore"
                    ^kk-xxl restored
                    if $case in [L03 L04 L05 L08] {
                        ^kk-xxl restore-files $case out> $"($key).hydration"
                    }
                }
                if $switch != '' {
                    $"pin-switch ($mode) ($i) ($switch)\n" | save -a ($group | path join samples.tsv)
                }
                $"($case) ($mode) ($i) ($measurement)\n" | save -a ($group | path join samples.tsv)
                let left = (1100ms - ((date now) - $t))
                if (($case == L09 and $mode == watchman) or $rebase) and $left > 0ms { sleep $left }
            }
            open --raw ($group | path join samples.tsv) | save -a ($out | path join samples.tsv)
            print $"(date now) ($case) ($mode) done"
        }
    }
}
