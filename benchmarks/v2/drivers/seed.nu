let src = '/data/tmp/kk-bench-v1'
let root = '/data/tmp/kk-bench-v2'
if $env.PWD != $root or ('kk' | path exists) {error make {msg:'Require a new isolated experiment'}}
do {
    cd $src
    for file in [SHA256 fingerprint evidence.SHA256 results/validated] {^sha256sum --quiet -c $file}
}
^df -h .
^df -i .
if ((^df -PB1 . | lines | last | split row -r '\s+' | get 3 | into int) < 107374182400) {error make {msg:'Insufficient free space'}}
if ((^df -Pi . | lines | last | split row -r '\s+' | get 3 | into int) < 4000000) {error make {msg:'Insufficient free inodes'}}
for name in [kk kk-xxl kk-evidence SHA256 toolchain revision Cargo.lock fixture.toml evidence.SHA256] {
    cp ($src | path join $name) .
}
cp ...(glob ($src | path join '*.nu')) .
^sha256sum -c SHA256
^sha256sum -c evidence.SHA256
if (open --raw revision | str trim) != 'c2ed28dd86e2ace8a66bdeab95d0d16162996285' {error make {msg:'Unexpected v1'}}
mkdir control candidate
cp kk revision toolchain SHA256 control
cp /root/.local/bin/kk candidate
'a770de364f77078f7b825c992de1141ab262809b' | save candidate/revision
for item in [[file hash]; [kk 'e483759ddd51a6e79161954205892809aa0b1ede107639ecd39ad1d87d1c5200'] [candidate/kk '7bb25da4616b5bdc5757583dc2b87b88ae19d9f459ed4b0094f25849e9d08bca']] {
    if (^sha256sum $item.file | split row ' ' | first) != $item.hash {error make {msg:'Product hash mismatch'}}
}
for variant in [control candidate] {
    let exe = ($root | path join $variant kk)
    let version = (^$exe --version)
    if not ($version | str trim | str ends-with (open --raw ($variant | path join revision) | str trim)) {error make {msg:'Unexpected binary revision'}}
    print $version
}
^nu -n machine.nu | ^cmp - ($src | path join results machine.txt)
print $"(date now) beginning isolated fixture"
^nu -n generate.nu out+err> generate.log
^cmp fingerprint ($src | path join fingerprint)
print $"(date now) generation complete"
