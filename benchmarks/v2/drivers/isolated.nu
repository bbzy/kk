# A transient UID gives the benchmark its own inotify accounting.
# Paths, watch scope and binary are unchanged. No persistent service or account.
let root = '/data/tmp/kk-bench-v2'
let user = 'kkv2mon1217b'
let unit = 'kk-xxl-v2-1217b-mon.service'
let dir = ($root | path join daemon)
if $env.PWD != $root or (('wc' | path expand) != ($root | path join wc)) { error make {msg:'Require clean replica and no daemon'} }
if (^getent passwd $user | complete | get exit_code) == 0 or (^systemctl show $unit -p LoadState --value | str trim) != 'not-found' {error make {msg:'Name reserved'}}
if ($dir | path exists) and not (ls -a daemon | is-empty) {error make {msg:'Non-empty daemon state'}}
mkdir daemon
^cp -fp /root/.local/bin/watchman monitor-bin
^cmp monitor-bin /root/.local/bin/watchman
^getfacl -p . | save -f initial.acl
^systemd-run --quiet --collect --no-block $"--unit=($unit)" --property=DynamicUser=yes $"--property=User=($user)" '--property=ExecStartPre=/usr/bin/sleep 15' --property=ProtectSystem=strict --property=NoNewPrivileges=yes '--property=RestrictAddressFamilies=AF_UNIX' $"--property=ReadWritePaths=($dir) ($root)/wc" --property=RuntimeMaxSec=4h ($root | path join monitor-bin) --foreground --no-site-spawner $"--unix-listener-path=($dir)/sock" $"--statefile=($dir)/state" $"--pidfile=($dir)/pid" $"--logfile=($dir)/log"
mut ident = 0
for _ in 0..<80 {
    let pid = (^systemctl show $unit -p ControlPID --value | str trim | into int)
    if $pid > 1 and ($"/proc/($pid)/comm" | path exists) and ((open --raw $"/proc/($pid)/comm" | str trim) == 'sleep') {
        $ident = (^stat -c %u $"/proc/($pid)" | str trim | into int)
        break
    }
    if (^systemctl show $unit -p ActiveState --value | str trim) != 'activating' {error make {msg:'No prelaunch UID'}}
    sleep 100ms
}
if $ident < 61184 or $ident > 65519 {error make {msg:'Expected a dynamic UID'}}
$ident | into string | save -f monitor.uid
^setfacl -m $"u:($ident):--x" .
^setfacl -m $"u:($ident):rwx" daemon wc
for i in 0..<120 {
    if ('daemon/sock' | path exists) {break}
    sleep 250ms
}
^systemctl show $unit -p DynamicUser -p User -p ActiveState -p MainPID -p ProtectSystem -p NoNewPrivileges
^sha256sum monitor-bin /root/.local/bin/watchman
^./watchman get-sockname
^./watchman watch-list
