source env.nu
cd wc
^kk-xxl audit out> ../results/checks.txt
^kk --ignore-working-copy submodule list --recursive | save -f ../results/modules.txt
^kk --ignore-working-copy bookmark list --all-remotes | save -f ../results/bookmarks.txt
^watchman watch-del $env.PWD out> ../results/release.json
cd ..
^sha256sum -c fingerprint
^sha256sum -c SHA256
# Preserve GNU time's original space-separated values in the individual groups.
open --raw results/samples.tsv | str replace --all ' ' "\t" | save -f results/formatted.tsv
mv -f results/formatted.tsv results/samples.tsv
^sha256sum results/samples.tsv | save -f results/validated
^kk-xxl report
^kk-xxl compare results results results out> results/self-check.tsv
