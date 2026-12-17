source common.nu
let monitor = (job spawn --auto-kill { ^nu -n load.nu })
^nu -n prepare.nu
^nu -n matrix.nu control
^nu -n matrix.nu candidate
^nu -n compare.nu
touch matrices-verified
while $monitor in (job list | get id) { sleep 100ms }
