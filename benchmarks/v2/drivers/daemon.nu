let root = '/data/tmp/kk-bench-v2'
if $env.PWD != $root or ('daemon' | path exists) {error make {msg:'Expect a new private instance'}}
mkdir daemon
let dir = ($root | path join daemon)
^/root/.local/bin/watchman --foreground --no-site-spawner $"--unix-listener-path=($dir)/sock" $"--statefile=($dir)/state" $"--pidfile=($dir)/pid" $"--logfile=($dir)/log"
