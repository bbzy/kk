source env.nu
^sha256sum -c SHA256
^sha256sum -c fingerprint
if ('results' | path exists) { error make {msg: "Use a fresh directory to keep previous samples."} }
mkdir results
cp fingerprint main-tree SHA256 results/
^nu -n machine.nu out> results/machine.txt
^nu -n device.nu out> results/device.txt
cd wc
^kk-xxl inventory out> ../results/history.tsv
^kk-xxl restored
cd ..
^nu -n measure.nu results S01 S06 S02 S03 S04 S05 L01 L02 L03 L04 L05 L06 L07 L08 L09 after-writes
^nu -n measure.nu results R01 R02 R03 R04 R05 R06 R07 R08 R09 R10 L10 after-rebase
^nu -n measure.nu results S07 after-monitor
^nu -n finish.nu
