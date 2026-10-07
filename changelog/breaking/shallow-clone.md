`kk clone --depth N` now defaults to fetching only the remote's default branch
and no tags. Subsequent fetches use the same selection. To keep fetching all
branches and tags, pass `-b '*' -t '*'` when cloning.
