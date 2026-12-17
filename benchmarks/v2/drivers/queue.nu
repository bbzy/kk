source common.nu
^sha256sum -c pairs.SHA256
^sha256sum -c stats.SHA256
for driver in [series.nu batch.nu pairs.nu pair-load.nu start-pairs.nu verify.nu compare.nu reset.nu final-run.nu] {
    if not (nu-check -d $driver) {error make {msg:$"Driver failed to parse ($driver)"}}
}
print $"(date now) awaiting completion of both matrices"
let deadline = (date now) + 6hr
while not ('matrices-verified' | path exists) {
    if (date now) > $deadline or (open --raw init.log | str contains 'Error:') {error make {msg:'Check init.log'}}
    sleep 15sec
}
^nu -n start-pairs.nu out+err> pairs.log
print $"(date now) pairs and audit complete"
