source common.nu
check-input
if (open --raw revision | str trim) != $base or ('clean' | path exists) {error make {msg:'Need fresh v1'}}
^cmp kk ($v1 | path join kk)
do {cd control; ^sha256sum --quiet -c SHA256}
do {cd candidate; ^sha256sum --quiet -c SHA256}
do { cd wc; ^kk --ignore-working-copy bookmark list --all-remotes | save ../initial-bookmarks.txt }
^cmp initial-bookmarks.txt ($v1 | path join results bookmarks.txt)
verify-wc
unwatch
^rsync -a --exclude='lfs/objects' wc/.kk/ clean/
do {cd clean; ^sha256sum ...(glob repo/metadata.db* | path relative-to $env.PWD) | save ../clean.sha}
list-cache | save initial-cache.txt
^wc -l initial-cache.txt
print $"(date now) starting point saved"
