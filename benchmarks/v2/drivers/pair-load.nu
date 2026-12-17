if $env.PWD != '/data/tmp/kk-bench-v2' { error make {msg: 'Wrong experiment'} }
for i in 0..<900 {
    if ('pairs-completed' | path exists) or ('halt-monitor' | path exists) { break }
    let load = (open --raw /proc/loadavg | str trim)
    let cpu = (open --raw /proc/stat | lines | first)
    let mem = (^grep '^MemAvailable:' /proc/meminfo | str trim)
    $"(date now | format date '%FT%T%z') ($load) ($cpu) ($mem)\n" | save -a paired/host-load.txt
    sleep 3sec
}
