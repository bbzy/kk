source common.nu
const watch = 'fsmonitor.backend="watchman"'

# The only timed region is one complete command, including normal CLI startup.
def timed [file: string, cfg: string, args: list<string>] {
    let t = (date now)
    ^/usr/bin/time -f '%e %U %S %M %I %O %w %c' -o $"($file).time" timeout 600 kk --config $cfg ...$args out> $"($file).out" err> $"($file).err"
    let us = (((date now) - $t) / 1us)
    $"($us) (open --raw $'($file).time' | str trim)"
}

def check-monitor [] {
    if (^watchman get-sockname | from json | get sockname) != ($root | path join daemon sock) {error make {msg:'Private daemon required'}}
    if (^watchman watch-list | from json | get roots) != [($root | path join wc)] {error make {msg:'Unexpected watch root'}}
}

# Only the metadata of the disposable replica is reset. LFS contents never change.
def --env start-group [name:string, variant:string] {
    check-monitor
    if ($env.PWD != $root) or ($variant not-in ['control' 'candidate']) or ($name | path exists) {error make {msg:'Need a fresh group on the experiment host'}}
    if ($name | path dirname | path expand) != ($root | path join runs) {error make {msg:'Invalid destination'}}
    if ('wc/.kk' | path expand) != ($root | path join wc .kk) {error make {msg:'Invalid fixture path'}}
    do {cd clean; ^sha256sum --quiet -c ../clean.sha}
    mkdir $name
    ^rsync -a --checksum --delete --exclude='lfs/objects' clean/ wc/.kk/
    do {cd wc/.kk; ^sha256sum --quiet -c ../../clean.sha}
    $env.PATH = ($env.PATH | prepend ($root | path join $variant))
    ^kk --version out> ($name | path join version)
    let rev = if $variant == 'candidate' { $head } else { $base }
    ^grep -Fq $rev ($name | path join version)
    ^stat -c '%n %s %b %B' ...(glob wc/.kk/repo/metadata.db*) out> ($name | path join initial)
    do {
        cd wc
        ^kk-xxl restored
        for i in 0..<2 { ^kk --config $watch util snapshot out+err>> ($name | path join init.log) }
        ^kk-xxl restored
        ^kk --ignore-working-copy op log -n1 --no-graph -T id | save ($name | path join anchor)
    }
    print $"(date now) ($name | path basename) initialized"
}

def sizes [log:string] {
    ^stat -c '%n %s %b %B' ...(glob .kk/repo/metadata.db*) out> $log
}

def restore [op:string, key:string] {
    ^kk --config $watch op restore $op out+err> $"($key).restore"
    ^kk-xxl restored
}
