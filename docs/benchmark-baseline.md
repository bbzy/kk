# KK 性能基线与改动对比

固定基线为 2026-11-26 的 `89c2e779bdce67403a1a570667beed152c5234ce`，KK ELF SHA-256 为 `e42e2953193ef9a74a1dc83cfe42fa7878921ce7e713c319a7f5174f2518c84b`。测试在 pyanodons（Linux x86-64，AMD EPYC 7K62）本机串行运行。数值均为毫秒。主矩阵和写入补测共 196 项，195 项有数值；另有 4 项确定性图专项。

## 使用方式

以「套件 / case / operation」匹配行。复测沿用对应归档的输入、缓存、Watchman、预热、正式样本数和计时边界。保留基线列和原顺序，在对应表右侧追加日期、候选修订和中位数列，标明未测或不可比。新负载另加行。

评估单个改动时，在同一环境中交替测其直接父版本与候选，在下方改动记录填写两版修订、样本数、同轮中位数及逐对耗时差；正差表示变慢。对固定基线的差值用于观察累计变化。每轮记录原始数据归档位置。

归档路径相对仓库根目录的 `.AGENT_PLAYGROUND/`，其中保留夹具指纹、驱动、校验与原始样本。Linux 替代夹具可用于相同输入的本机比较。历史 Mac 的结果与本轮分列；本轮没有同机 JJ 0.47.1 数值。

## 主矩阵

默认 Watchman。combined / state-and-lfs-cache-absent 因根与子模块共享 LFS 缓存，无法复现仅清根缓存的边界。 来源为 `kk-linux-history173-20261126-a1/COMPARISON.csv`。

| Case | Operation | 正式样本 | 基线中位 ms | 最小 ms | 最大 ms | 夹具或状态 |
|---|---|---:|---:|---:|---:|---|
| combined | add-100 | 20 | 197.186462 | 193.600351 | 207.312296 | linux-analogue |
| combined | add-1000 | 20 | 208.502465 | 204.013700 | 211.083510 | linux-analogue |
| combined | cache-write-failure | 9 | 262.234277 | 260.500902 | 265.784333 | linux-analogue |
| combined | delete-100 | 20 | 166.222388 | 163.257350 | 170.956493 | linux-analogue |
| combined | diff-current | 20 | 45.983356 | 45.258137 | 62.222891 | linux-analogue |
| combined | edit-100 | 20 | 168.572084 | 162.798050 | 173.805493 | linux-analogue |
| combined | edit-1000 | 20 | 594.893048 | 575.559362 | 611.256746 | linux-analogue |
| combined | edit-one | 20 | 85.678240 | 83.124040 | 93.967328 | linux-analogue |
| combined | file-list | 20 | 170.247437 | 168.147342 | 172.308570 | linux-analogue |
| combined | file-read | 20 | 43.495592 | 42.274745 | 44.209405 | linux-analogue |
| combined | log-10000 | 20 | 416.999979 | 405.554493 | 454.969241 | linux-analogue |
| combined | log-200 | 20 | 57.292417 | 56.362597 | 64.444210 | linux-analogue |
| combined | log-readonly | 20 | 395.897091 | 387.088917 | 476.455018 | linux-analogue |
| combined | op-log | 20 | 46.898825 | 46.063202 | 49.928664 | linux-analogue |
| combined | rename-100 | 20 | 169.493902 | 167.036089 | 172.838785 | linux-analogue |
| combined | restore-100 | 20 | 157.731434 | 155.655242 | 178.966869 | linux-analogue |
| combined | revset-ids | 20 | 192.591025 | 188.991353 | 198.445869 | linux-analogue |
| combined | state-and-lfs-cache-absent | 0 | — | — | — | blocked |
| combined | state-cache-absent | 3 | 262.003702 | 260.829991 | 262.668735 | linux-analogue |
| combined | state-cache-corrupt | 3 | 266.479212 | 262.986354 | 266.521792 | linux-analogue |
| combined | status-unchanged | 20 | 43.703333 | 42.614505 | 44.583218 | linux-analogue |
| large | add-100 | 20 | 90.321795 | 84.922313 | 94.182974 | linux-analogue |
| large | add-1000 | 20 | 98.349973 | 96.851794 | 103.311816 | linux-analogue |
| large | binary-edit-4MiB | 3 | 119.806873 | 118.958566 | 122.189893 | linux-analogue |
| large | cache-write-failure | 9 | 50.916028 | 49.448093 | 51.470752 | linux-analogue |
| large | clone | 3 | 6157.733229 | 6114.764570 | 6311.149470 | linux-analogue |
| large | commit | 20 | 65.910550 | 62.514109 | 77.839252 | linux-analogue |
| large | delete-100 | 20 | 109.652209 | 106.207434 | 125.887846 | linux-analogue |
| large | describe | 20 | 63.326051 | 60.264255 | 66.506983 | linux-analogue |
| large | diff-current | 20 | 274.018194 | 271.915694 | 278.842956 | linux-analogue |
| large | edit-100 | 20 | 103.094467 | 99.839734 | 117.654146 | linux-analogue |
| large | edit-1000 | 20 | 511.843585 | 489.025726 | 540.575860 | linux-analogue |
| large | edit-ancestor | 20 | 48.170643 | 46.148652 | 59.822183 | linux-analogue |
| large | edit-one | 20 | 50.182492 | 47.146150 | 52.151976 | linux-analogue |
| large | fetch | 5 | 157.979847 | 155.768465 | 1016.288909 | linux-analogue |
| large | file-list | 20 | 386.935610 | 376.868092 | 404.132108 | linux-analogue |
| large | file-read | 20 | 276.064679 | 270.584020 | 293.831931 | linux-analogue |
| large | log-10000 | 20 | 656.044574 | 633.153213 | 769.477213 | linux-analogue |
| large | log-200 | 20 | 284.103726 | 282.336597 | 289.016022 | linux-analogue |
| large | log-readonly | 20 | 399.869830 | 390.604400 | 432.330773 | linux-analogue |
| large | new | 20 | 45.694443 | 43.577524 | 59.139988 | linux-analogue |
| large | op-log | 20 | 274.301252 | 270.480925 | 286.359905 | linux-analogue |
| large | push | 5 | 164.540866 | 163.382666 | 9424.594624 | linux-analogue |
| large | rebase-10 | 20 | 158.697566 | 155.354554 | 169.438479 | linux-analogue |
| large | rename-100 | 20 | 113.724809 | 110.550954 | 131.437746 | linux-analogue |
| large | restore-100 | 20 | 109.513983 | 106.312881 | 123.353589 | linux-analogue |
| large | revset-ids | 20 | 188.192752 | 179.620917 | 208.880948 | linux-analogue |
| large | sparse-expand | 3 | 3949.368412 | 2196.085488 | 4453.863982 | linux-analogue |
| large | sparse-shrink | 3 | 1746.884612 | 1700.967621 | 1916.477255 | linux-analogue |
| large | squash | 20 | 69.659480 | 65.106246 | 72.043171 | linux-analogue |
| large | state-and-lfs-cache-absent | 3 | 42.878758 | 42.763952 | 44.499300 | linux-analogue |
| large | state-cache-absent | 3 | 51.327934 | 49.509298 | 51.356187 | linux-analogue |
| large | state-cache-corrupt | 3 | 50.060586 | 50.059915 | 50.977714 | linux-analogue |
| large | status-unchanged | 20 | 271.497564 | 266.980971 | 287.565914 | linux-analogue |
| large | undo | 20 | 42.245010 | 40.013230 | 45.835880 | linux-analogue |
| lfs-missing | add-100 | 20 | 183.270947 | 178.189623 | 187.690396 | linux-analogue |
| lfs-missing | add-1000 | 20 | 193.644712 | 190.370567 | 199.502867 | linux-analogue |
| lfs-missing | attributes-comment | 20 | 135.554019 | 132.509181 | 141.710170 | linux-analogue |
| lfs-missing | cache-write-failure | 9 | 71.301787 | 70.494867 | 71.985385 | linux-analogue |
| lfs-missing | delete-100 | 20 | 147.240819 | 143.134440 | 162.774585 | linux-analogue |
| lfs-missing | diff-current | 20 | 236.791488 | 235.175513 | 241.559121 | linux-analogue |
| lfs-missing | edit-100 | 20 | 129.066599 | 121.012255 | 239.167702 | linux-analogue |
| lfs-missing | edit-1000 | 20 | 530.991796 | 518.604127 | 558.044792 | linux-analogue |
| lfs-missing | edit-one | 20 | 71.431569 | 68.707501 | 88.037172 | linux-analogue |
| lfs-missing | file-list | 20 | 366.634493 | 363.472701 | 372.577057 | linux-analogue |
| lfs-missing | file-read | 20 | 235.355472 | 233.329431 | 239.599957 | linux-analogue |
| lfs-missing | log-10000 | 20 | 614.848524 | 605.577508 | 725.516713 | linux-analogue |
| lfs-missing | log-200 | 20 | 254.496834 | 246.255846 | 264.377156 | linux-analogue |
| lfs-missing | log-readonly | 20 | 401.280328 | 390.301060 | 434.350273 | linux-analogue |
| lfs-missing | op-log | 20 | 237.784886 | 235.386321 | 239.143037 | linux-analogue |
| lfs-missing | rename-100 | 20 | 149.842208 | 146.965055 | 154.185578 | linux-analogue |
| lfs-missing | restore-100 | 20 | 137.272126 | 131.231929 | 152.432720 | linux-analogue |
| lfs-missing | revset-ids | 20 | 186.158489 | 182.307731 | 244.936624 | linux-analogue |
| lfs-missing | state-and-lfs-cache-absent | 3 | 68.123480 | 67.509022 | 68.340660 | linux-analogue |
| lfs-missing | state-cache-absent | 3 | 72.625832 | 71.737940 | 74.418868 | linux-analogue |
| lfs-missing | state-cache-corrupt | 3 | 70.512130 | 69.982052 | 70.633108 | linux-analogue |
| lfs-missing | status-unchanged | 20 | 235.645627 | 233.351982 | 248.608813 | linux-analogue |
| lfs-present | attributes-rule | 3 | 1109.233847 | 1095.009432 | 1138.634057 | linux-analogue |
| lfs-present | diff-current | 20 | 47.816865 | 46.977256 | 50.014922 | linux-analogue |
| lfs-present | file-list | 20 | 176.891027 | 175.331747 | 182.559498 | linux-analogue |
| lfs-present | file-read | 20 | 44.791107 | 44.099601 | 46.372368 | linux-analogue |
| lfs-present | log-10000 | 20 | 427.069225 | 417.721184 | 493.729910 | linux-analogue |
| lfs-present | log-200 | 20 | 58.676400 | 57.823044 | 62.542124 | linux-analogue |
| lfs-present | log-readonly | 20 | 401.454467 | 391.986371 | 410.159487 | linux-analogue |
| lfs-present | op-log | 20 | 47.850555 | 47.241003 | 48.761403 | linux-analogue |
| lfs-present | revset-ids | 20 | 192.084676 | 181.120810 | 232.555563 | linux-analogue |
| lfs-present | status-unchanged | 20 | 45.104361 | 44.051551 | 46.169146 | linux-analogue |
| medium | add-100 | 20 | 52.234344 | 48.798425 | 55.029205 | historical-logical-match |
| medium | add-1000 | 20 | 66.761030 | 63.254269 | 69.577072 | historical-logical-match |
| medium | binary-edit-4MiB | 3 | 118.104338 | 117.636467 | 122.706986 | historical-logical-match |
| medium | clone | 3 | 770.916983 | 768.429152 | 780.946558 | historical-logical-match |
| medium | commit | 20 | 47.737980 | 44.776920 | 57.398874 | historical-logical-match |
| medium | delete-100 | 20 | 61.113331 | 58.100253 | 70.604977 | historical-logical-match |
| medium | describe | 20 | 48.270101 | 45.187652 | 64.461108 | historical-logical-match |
| medium | diff-current | 20 | 31.042249 | 29.978072 | 32.527629 | historical-logical-match |
| medium | edit-100 | 20 | 84.350904 | 80.152235 | 95.478185 | historical-logical-match |
| medium | edit-1000 | 20 | 309.879327 | 295.759817 | 335.581727 | historical-logical-match |
| medium | edit-ancestor | 20 | 38.503865 | 35.897727 | 48.667519 | historical-logical-match |
| medium | edit-one | 20 | 43.063933 | 40.689170 | 52.333394 | historical-logical-match |
| medium | fetch | 5 | 61.747764 | 60.140832 | 232.204994 | historical-logical-match |
| medium | file-list | 20 | 45.454184 | 44.251260 | 47.696992 | historical-logical-match |
| medium | file-read | 20 | 28.567248 | 26.878001 | 30.256855 | historical-logical-match |
| medium | log-10000 | 20 | 111.443553 | 107.554772 | 138.359399 | historical-logical-match |
| medium | log-200 | 20 | 41.056041 | 38.943306 | 43.670339 | historical-logical-match |
| medium | log-readonly | 20 | 103.134589 | 95.515786 | 116.752987 | historical-logical-match |
| medium | new | 20 | 45.416915 | 34.945767 | 49.123767 | historical-logical-match |
| medium | op-log | 20 | 31.730760 | 30.123866 | 35.114404 | historical-logical-match |
| medium | push | 5 | 64.680461 | 63.840743 | 841.087200 | historical-logical-match |
| medium | rebase-10 | 20 | 109.819558 | 102.380039 | 118.916825 | historical-logical-match |
| medium | rename-100 | 20 | 64.007961 | 61.595287 | 72.884584 | historical-logical-match |
| medium | restore-100 | 20 | 83.455004 | 80.169949 | 95.524833 | historical-logical-match |
| medium | revset-ids | 20 | 58.817753 | 54.754730 | 68.832872 | historical-logical-match |
| medium | sparse-expand | 3 | 319.417931 | 316.323159 | 325.791060 | historical-logical-match |
| medium | sparse-shrink | 3 | 261.697853 | 246.731771 | 275.161199 | historical-logical-match |
| medium | squash | 20 | 50.939467 | 48.508610 | 62.191820 | historical-logical-match |
| medium | status-unchanged | 20 | 28.188666 | 27.034215 | 39.660665 | historical-logical-match |
| medium | undo | 20 | 33.452283 | 31.154114 | 37.388663 | historical-logical-match |
| partial | diff-current | 20 | 254.146839 | 252.130135 | 259.020687 | linux-analogue |
| partial | file-list | 20 | 355.389280 | 352.059820 | 383.896592 | linux-analogue |
| partial | file-read | 20 | 255.696031 | 250.484711 | 267.941661 | linux-analogue |
| partial | log-10000 | 20 | 624.297463 | 604.960779 | 667.118117 | linux-analogue |
| partial | log-200 | 20 | 264.755885 | 261.743380 | 272.127683 | linux-analogue |
| partial | log-readonly | 20 | 396.680029 | 384.635782 | 477.789499 | linux-analogue |
| partial | op-log | 20 | 258.142672 | 252.063131 | 266.683224 | linux-analogue |
| partial | revset-ids | 20 | 196.632036 | 177.493845 | 213.879211 | linux-analogue |
| partial | status-unchanged | 20 | 252.358780 | 249.728889 | 260.830742 | linux-analogue |
| shallow | diff-current | 20 | 266.943391 | 260.738779 | 277.074408 | linux-analogue |
| shallow | file-list | 20 | 365.687264 | 358.380764 | 369.392338 | linux-analogue |
| shallow | file-read | 20 | 263.444905 | 257.871113 | 268.709262 | linux-analogue |
| shallow | log-10000 | 20 | 634.656776 | 613.255933 | 675.885316 | linux-analogue |
| shallow | log-200 | 20 | 275.432479 | 270.637099 | 291.926807 | linux-analogue |
| shallow | log-readonly | 20 | 396.146877 | 377.728108 | 450.494190 | linux-analogue |
| shallow | op-log | 20 | 264.502569 | 259.569199 | 274.632735 | linux-analogue |
| shallow | revset-ids | 20 | 184.700167 | 179.044693 | 216.433796 | linux-analogue |
| shallow | status-unchanged | 20 | 263.453746 | 255.459669 | 268.498807 | linux-analogue |
| small | add-100 | 20 | 43.213665 | 40.575197 | 52.114944 | historical-logical-match |
| small | binary-edit-4MiB | 3 | 115.648849 | 113.613079 | 116.517313 | historical-logical-match |
| small | clone | 3 | 121.360302 | 119.509120 | 121.626834 | historical-logical-match |
| small | commit | 20 | 44.665140 | 42.147494 | 55.605861 | historical-logical-match |
| small | delete-100 | 20 | 48.933309 | 45.916013 | 63.537372 | historical-logical-match |
| small | describe | 20 | 42.108181 | 39.375220 | 47.142150 | historical-logical-match |
| small | diff-current | 20 | 30.532561 | 29.652981 | 31.715491 | historical-logical-match |
| small | edit-100 | 20 | 76.125536 | 72.880345 | 88.912905 | historical-logical-match |
| small | edit-ancestor | 20 | 37.325047 | 34.155140 | 43.145270 | historical-logical-match |
| small | edit-one | 20 | 40.206843 | 38.438336 | 42.971854 | historical-logical-match |
| small | fetch | 5 | 50.890881 | 49.791163 | 163.716810 | historical-logical-match |
| small | file-list | 20 | 28.664296 | 27.447723 | 29.671556 | historical-logical-match |
| small | file-read | 20 | 27.644052 | 26.936951 | 29.295899 | historical-logical-match |
| small | log-10000 | 20 | 40.172353 | 37.835042 | 42.311453 | historical-logical-match |
| small | log-200 | 20 | 40.662641 | 38.992820 | 61.142987 | historical-logical-match |
| small | log-readonly | 20 | 31.952873 | 29.503129 | 35.490672 | historical-logical-match |
| small | new | 20 | 35.125971 | 33.357750 | 41.643756 | historical-logical-match |
| small | op-log | 20 | 32.376538 | 30.297473 | 134.649771 | historical-logical-match |
| small | push | 5 | 58.678441 | 56.300026 | 83.493031 | historical-logical-match |
| small | rebase-10 | 20 | 59.925527 | 55.561116 | 64.141106 | historical-logical-match |
| small | rename-100 | 20 | 50.709154 | 47.578660 | 65.345092 | historical-logical-match |
| small | restore-100 | 20 | 72.705067 | 68.017940 | 87.275786 | historical-logical-match |
| small | revset-ids | 20 | 26.897171 | 25.050052 | 28.860059 | historical-logical-match |
| small | sparse-expand | 3 | 55.005572 | 53.123972 | 62.683996 | historical-logical-match |
| small | sparse-shrink | 3 | 44.420399 | 43.586732 | 53.889422 | historical-logical-match |
| small | squash | 20 | 47.023697 | 42.813227 | 49.802663 | historical-logical-match |
| small | status-unchanged | 20 | 28.061607 | 27.038913 | 29.168950 | historical-logical-match |
| small | undo | 20 | 32.906581 | 30.744132 | 34.255848 | historical-logical-match |
| small | version | 20 | 13.190027 | 12.398763 | 13.953037 | historical-logical-match |
| submodule | diff-current | 20 | 43.131247 | 42.396765 | 43.667976 | linux-analogue |
| submodule | file-list | 20 | 147.814467 | 146.614125 | 150.625061 | linux-analogue |
| submodule | file-read | 20 | 40.340412 | 39.491010 | 41.136424 | linux-analogue |
| submodule | log-10000 | 20 | 425.339742 | 413.128982 | 519.411747 | linux-analogue |
| submodule | log-200 | 20 | 54.316994 | 53.144825 | 58.222757 | linux-analogue |
| submodule | log-readonly | 20 | 404.723469 | 390.434720 | 444.357617 | linux-analogue |
| submodule | op-log | 20 | 43.488804 | 43.074059 | 44.463603 | linux-analogue |
| submodule | revset-ids | 20 | 192.287884 | 183.496136 | 208.499161 | linux-analogue |
| submodule | status-unchanged | 20 | 40.312700 | 38.881673 | 40.958690 | linux-analogue |

## 历史写入

默认 Watchman。逐样本校验结果图、树和恢复状态。 来源为 `kk-linux-write-supplements-20261126-a1/history173/COMPARISON.csv`。

| Case | Operation | 正式样本 | 基线中位 ms | 最小 ms | 最大 ms | 夹具或状态 |
|---|---|---:|---:|---:|---:|---|
| small | insert-before | 20 | 48.6416005 | 45.947383 | 55.426514000000005 | historical-logical-match |
| small | merge | 20 | 45.0136015 | 40.777466999999994 | 52.517531999999996 | historical-logical-match |
| small | abandon | 20 | 52.2078095 | 46.925773 | 67.536676 | historical-logical-match |
| small | absorb | 20 | 52.9420055 | 51.19206 | 62.279005999999995 | historical-logical-match |
| medium | insert-before | 20 | 56.5516855 | 53.780367000000005 | 60.429776999999994 | historical-logical-match |
| medium | merge | 20 | 52.2815285 | 49.09754 | 68.71266700000001 | historical-logical-match |
| medium | abandon | 20 | 58.873208 | 56.234615000000005 | 73.16261899999999 | historical-logical-match |
| medium | absorb | 20 | 56.5028595 | 53.941250000000004 | 65.853499 | historical-logical-match |
| large | insert-before | 20 | 103.982845 | 99.467801 | 114.460845 | large-replacement |
| large | merge | 20 | 98.68172799999999 | 95.548029 | 105.224049 | large-replacement |
| large | abandon | 20 | 108.65918450000001 | 105.203405 | 113.995025 | large-replacement |
| large | absorb | 20 | 67.45361199999999 | 65.26827 | 97.52396900000001 | large-replacement |

## 写入压力

fsmonitor=none。各档沿用历史输入与结果树。 来源为 `kk-linux-write-supplements-20261126-a1/matrix/COMPARISON.csv`。

| Case | Operation | 正式样本 | 基线中位 ms | 最小 ms | 最大 ms | 夹具或状态 |
|---|---|---:|---:|---:|---:|---|
| resolve-small | resolve | 7 | 37.750334 | 35.302229 | 40.124701 | 历史结果树匹配 |
| resolve-large | resolve | 5 | 614.756469 | 599.90405 | 650.528953 | 历史结果树匹配 |
| resolve-stress | resolve | 3 | 3236.001167 | 2739.666459 | 3654.927027 | 历史结果树匹配 |
| absorb-small | absorb | 7 | 67.07016 | 60.931582 | 73.524682 | 历史结果树匹配 |
| absorb-large | absorb | 5 | 354.782385 | 339.271687 | 365.959631 | 历史结果树匹配 |
| absorb-stress | absorb | 3 | 1019.25076 | 1014.395007 | 1032.733504 | 历史结果树匹配 |
| squash-small | squash-range | 7 | 35.908129 | 34.183896 | 36.770912 | 历史结果树匹配 |
| squash-large | squash-range | 5 | 349.394599 | 344.342906 | 354.234615 | 历史结果树匹配 |
| squash-stress | squash-range | 3 | 1380.487555 | 1365.315476 | 1394.895712 | 历史结果树匹配 |
| resolve-stress-builtin | resolve | 3 | 198.274981 | 197.895827 | 202.761583 | 历史结果树匹配 |

## 写入扩展

384 文件、320 个目标提交、每文件 128 行。 来源为 `kk-linux-write-supplements-20261126-a1/matrix/ABSORB-OVER-CAP-COMPARISON.csv`。

| Case | Operation | 正式样本 | 基线中位 ms | 最小 ms | 最大 ms | 夹具或状态 |
|---|---|---:|---:|---:|---:|---|
| absorb-over-cap | absorb | 3 | 662.934822 | 658.304952 | 668.974094 | 历史结果树匹配 |

## 确定性图专项

50,259 个 Git 提交，fsmonitor=none。索引项仅计普通边共同祖先查询；fork_point 计整条命令壁钟。来源为 `merge-base-linux-baseline-20261126-a1/linux-summary.json`。

| Case | Operation | 正式样本 | 基线中位 ms | 最小 ms | 最大 ms |
|---|---|---:|---:|---:|---:|
| long | common_ancestors_pos | 20 | 0.850555 | 0.837416 | 0.906124 |
| long | fork_point | 5 | 40.982951 | 40.579452 | 41.385949 |
| short | common_ancestors_pos | 20 | 0.000321 | 0.00027 | 0.002294 |
| short | fork_point | 5 | 40.401859 | 39.70657 | 41.065256 |

## 改动记录

2026-11-26，父版本 `89c2e779`，候选为叠加适配 `882b1827` 的 `89c2e779+overlay.edc72062f1f1`。以下按同轮 AB/BA 配对统计，单位 ms。归档为 `merge-base-linux-paired-20261126-a1/REPORT.md`。

| 专项 case / operation | 配对数 | 同轮父版本 | 候选 | 配对差中位 | 配对差范围 |
|---|---:|---:|---:|---:|---|
| long / common_ancestors_pos | 20 | 0.860 | 1.365 | +0.507 | +0.272 至 +0.626 |
| short / common_ancestors_pos | 20 | 0.000331 | 0.000421 | +0.000075 | −0.000290 至 +0.001663 |
| long / fork_point | 5 | 41.164 | 41.398 | −0.339 | −1.083 至 +1.917 |
| short / fork_point | 5 | 39.529 | 39.556 | +0.027 | −0.872 至 +0.891 |

### 871d5ba3 提前结束根位置搜索

2026-11-26，以开发线 `3dfe2ee07052` 为对照，在同一修订上适配候选。以下均为 ms，配对差按候选减对照计算。归档为 `merge-base-root-linux-20261126-a1/REPORT.md`。原 Mac 的 37 项因缺少 WeChat 夹具尚未在 Linux 重测。

| 专项 case / operation | 配对数 | 同轮开发线 | 候选 | 配对差中位 | 配对差范围 |
|---|---:|---:|---:|---:|---|
| heap-zero-long-chain / compressed::common_ancestors | 20 | 0.000926 | 0.197071 | 0.196119 | 0.194003 至 0.344999 |
| heap-zero-long-disconnected-chain / compressed::common_ancestors | 20 | 0.000891 | 0.195623 | 0.194726 | 0.193624 至 0.349126 |
| heap-zero-long-dag / compressed::common_ancestors | 20 | 0.097037 | 0.026366 | -0.067472 | -0.0899 至 -0.049084 |
| heap-zero-short / compressed::common_ancestors | 20 | 0.000491 | 0.000381 | -0.000116 | -0.000401 至 0.00005 |
| heap-zero-incomparable / compressed::common_ancestors | 20 | 0.000962 | 0.000737 | -0.00018 | -0.000762 至 0.0002 |
| heap-zero-dominated / compressed::common_ancestors | 20 | 0.00014 | 0.00014 | 0.000001 | -0.00004 至 0.00009 |
| heap-zero-both / compressed::common_ancestors | 20 | 0.00012 | 0.00015 | 0.00004 | -0.00005 至 0.00007 |
| short-no-zero / compressed::common_ancestors | 20 | 0.000231 | 0.00027 | 0.00004 | -0.000101 至 0.00014 |
| short-shared-two-roots / compressed::common_ancestors | 20 | 0.000656 | 0.000651 | 0.00001 | -0.000221 至 0.000301 |
| sweep-disconnected / compressed::common_ancestors | 20 | 0.130119 | 0.130044 | -0.000155 | -0.42026 至 0.026409 |
| sweep-shared-base / compressed::common_ancestors | 20 | 0.132529 | 0.130746 | -0.002023 | -0.432823 至 0.053621 |
| sweep-shared-zero / compressed::common_ancestors | 20 | 0.076899 | 0.130 | -0.000611 | -0.012905 至 0.787812 |
| heap-zero-linear / 祖先交集 CLI | 5 | 34.265 | 34.008 | -0.228 | -0.926 至 0.024 |
| heap-zero-dag / 祖先交集 CLI | 5 | 34.822 | 34.467 | -0.445 | -0.880 至 0.412 |
| long-intersection / 祖先交集 CLI | 5 | 36.003 | 36.047 | 0.201 | -0.484 至 0.968 |
| short-intersection / 祖先交集 CLI | 5 | 34.752 | 34.416 | -0.128 | -0.809 至 0.364 |
