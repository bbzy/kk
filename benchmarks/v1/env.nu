# Run only inside the isolated fixture root on the measurement host.
$env.PATH = ($env.PATH | prepend $env.PWD)
$env.GIT_ALLOW_PROTOCOL = 'file'
$env.GIT_TERMINAL_PROMPT = '0'
$env.GIT_CONFIG_NOSYSTEM = '1'
$env.GIT_CONFIG_GLOBAL = '/dev/null'
$env.KK_CONFIG = ($env.PWD | path join 'fixture.toml')
$env.NO_COLOR = '1'
$env.LC_ALL = 'C'
$env.TZ = 'UTC'

# Never dispatch a pathless checkout if the preparation command failed.
def prepare-paths [case: string, seq: int] {
    let prepared = (^kk-xxl prepare $case $seq | complete)
    if $prepared.exit_code != 0 { error make {msg: $prepared.stderr} }
    $prepared.stdout | lines
}
