source env.nu
^sha256sum -c fingerprint
cd wc
^kk-xxl populate
^kk --config 'fsmonitor.backend="none"' util snapshot
^kk-xxl audit
^kk --config 'fsmonitor.backend="watchman"' debug watchman status
^kk --config 'fsmonitor.backend="watchman"' util snapshot
^kk --ignore-working-copy submodule list --recursive | save -f ../initial-modules.txt

