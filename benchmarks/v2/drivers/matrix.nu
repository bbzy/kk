source common.nu
def main [variant:string] {
    if $variant not-in [control candidate] {error make {msg:'Bad comparison'}}
    ^nu -n reset.nu $variant
    ^nu -n final-run.nu
    ^nu -n verify.nu $variant
}
