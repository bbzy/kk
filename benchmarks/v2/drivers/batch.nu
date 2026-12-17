source series.nu

def main [pair:int, scenario:string, variant:string] {
    if $scenario not-in ['restored' 'continuous' 'path'] {error make {msg:'Unknown series'}}
    let name = $"($pair)-($scenario)-($variant)"
    let out = ($root | path join runs $name)
    start-group $out $variant
    let op = (open --raw ($out | path join anchor))
    cd wc
    for i in 0..<12 {
        let seq = ($i + 21)
        let key = ($out | path join ($i | into string))
        if $scenario == 'restored' {
            let paths = (prepare-paths S02 $seq)
        } else {
            ^cat $"../inputs/($seq)" out> src/d0000/f000000
        }
        sizes $"($key).before"
        let measurement = (timed $key $watch [util snapshot])
        sizes $"($key).after"
        ^kk-xxl check S02 $seq $"($key).out"
        if $scenario == 'restored' or $i == 11 {
            restore $op $key
            sizes $"($key).after-restore"
        } else if $scenario == 'path' {
            ^kk --config $watch restore src/d0000/f000000 out+err> $"($key).restore"
            ^cmp src/d0000/f000000 ../inputs/original
            sizes $"($key).after-restore"
        }
        $"S02 watchman ($i) ($measurement)\n" | save -a ($out | path join samples.tsv)
    }
    check-monitor
    let revision = (open --raw ($out | path join version) | str trim | split row '-' | last)
    for row in (open --raw ($out | path join samples.tsv) | lines) {
        [$scenario $pair $variant $revision ...($row | split row ' ')] | str join (char tab) | $"($in)\n" | save -a ../paired/samples.tsv
    }
    print $"(date now) ($name) checked"
}
