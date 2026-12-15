source env.nu
^sha256sum -c SHA256
^kk --version
^df -h .
^df -hi .
^kk-xxl seed
^sha256sum lfs.tsv origins.tsv | save fingerprint
^kk clone $"file://($env.PWD)/origins/parent" wc
cd wc
let refs = [R01 R02 R03 R04 R05 R06 R09 R10 L10]
let names = ($refs | append ($refs | each {|r| $"start($r)" }) | append [dest same pins] | each {|r| $"($r)@origin" })
^kk --ignore-working-copy bookmark track ...$names
^kk submodule load --recursive
^kk --ignore-working-copy submodule list --recursive | save ../loaded.txt
^kk --ignore-working-copy log --no-graph -r '@' -T commit_id | save ../initial-id

