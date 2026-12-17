# Count main separately after timing. Evaluating empty() can populate caches.
source env.nu
^sha256sum --quiet -c results/validated
cd wc
^kk-xxl restored
for expr in ['root()..main' '::main & merges()' '::main & merges() & empty()' '::main & conflicts()'] {
    let ids = (^kk --ignore-working-copy log -r $expr --no-graph -T '"x"')
    print $"($expr)\t($ids | str length)"
}
^kk-xxl restored
