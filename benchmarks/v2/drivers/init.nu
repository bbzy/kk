source common.nu
if ('initial-modules.txt' | path exists) {error make {msg:'Use a fresh replica'}}
^sha256sum --quiet -c drivers.SHA256
^sha256sum --quiet -c client.SHA256
^sha256sum --quiet -c suite.SHA256
^cmp toolchain candidate/toolchain
cp kk-xxl Cargo.lock control/
do { cd control; ^sha256sum --quiet -c SHA256 }
do { cd candidate; ^sha256sum kk revision toolchain | save SHA256 }
^watchman get-sockname out> socket.json
if (open socket.json).sockname != ($root | path join daemon sock) {error make {msg:'Private server required'}}
if (^watchman watch-list | from json | get roots) != [] {error make {msg:'Expect an empty instance'}}
let deadline = (date now) + 70min
while not (open --raw seed.log | str contains 'generation complete') {
    if (date now) > $deadline or (open --raw seed.log | str contains 'Error:') {error make {msg:'Inspect seed.log'}}
    sleep 5sec
}
^cmp fingerprint ($v1 | path join fingerprint)
print $"(date now) populating"
^nu -n populate.nu out+err> populate.log
^watchman watch-list out> roots.json
if (open roots.json).roots != [($root | path join wc)] {error make {msg:'Unexpected roots'}}
check-input
print $"(date now) Fixture ready"
^nu -n all.nu out+err> matrix.log
print $"(date now) Matrices complete"
