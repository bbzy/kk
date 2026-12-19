# KK XXL 基准 v3

[报告](REPORT.md) · [三版交互对照](compare.html) · [三版明细](three-versions.tsv) · [主表](comparison.tsv) · [Watchman 专项](paired/summary.tsv) · [设备](baseline/device.txt)

**后续正式比较以 `benchmark/v3` 的 [baseline](baseline/) 为固定参照。对照和候选都要用优化全开的发布配置，在同一轮测量。** v3 直接采用 2026 年 12 月 19 日（北京时间）在 py 测得的安装版成绩。原始记录位于 `benchmark/v2`（`31be6173`）的 `benchmarks/v2/release-2026-12-19`。此次定版没有新增计时或重复追加历史列。

## 版本与配置

| 数据目录 | 被测提交 | py 留存程序 |
|---|---|---|
| [baseline](baseline/timings.tsv) · v3 | `c1e204901b11aa3ee0150b18caec88aaeb5ca72d` | `buffer/kk` |
| [control](control/timings.tsv) · 同轮对照 | `ae6fd4a498be67617b6ddd6722d731766bc86085` | `bufferold/kk` |

bpg 用 Rust / Cargo 1.100.0、LLVM 23.1.5 构建 `x86_64-unknown-linux-gnu` 的 `jj-cli` 包、`kk` 二进制。两版都使用 `--release --locked`、opt-level 3、CGU 1、增量关闭、Fat LTO，运行时保留默认线程栈。产品 Cargo.lock 的 SHA-256 为 `c5376ce6c4bca860be6f9a4b89c4899289e0907a025d31328bfa5a0ed9149a21`。设备记录里的 Cargo.lock 属于测试工具。

对照在旧主干 `56c9abaa` 的同树节点 `17493bad` 上只加了 v3 同款 LFS 栈溢出修复。两版都能在默认栈下跑完。py 实装的 Linux 程序与 v3 实测程序逐字节相同，SHA-256 为 `7bf65d62cdb135cd7bf218613d50eb47c8df7881b7c4e7f928b92de115e8cfd0`。[py.SHA256](py.SHA256) 固定两版程序、版本、工具链、比较工具与关键测量脚本。

## 测量条件

- py（pyanodons）运行 TencentOS Server 4，KVM，AMD EPYC 7K62，16 核、32 vCPU，62.3 GiB 内存，ext4。Watchman 版本为 `20261122.093329.0`。两版的[设备](control/device.txt)、[输入指纹](baseline/fingerprint)、[主树](baseline/main-tree)和[重写历史](baseline/history.tsv)可交叉核对。
- 一个离线 XXL 合成仓。主历史 50 万个提交，含 20 万个合并，其中 19 万个空合并。父仓 50 万个普通文件，128 个直接子模块各 5,000 个普通文件，每个模块下还有一个含 20 个普通文件的嵌套模块。
- 20 万条 LFS 路径分布于父仓、直接模块和嵌套模块，各 10 万、8 万和 2 万条。逻辑大小 32 GiB，16 万份已物化且有缓存，4 万份仅保留指针且缺少本地对象。全程使用本地数据源。
- 沿用 v2 主表的 61 组。除 S07 仅开启 Watchman，其余场景分别关闭和开启。普通组预热 2 次再取 10 次，R03 预热 1 次再取 3 次。[v3 样本](baseline/samples.tsv)和[对照样本](control/samples.tsv)各 716 条，其中 596 条进入稳态统计。首轮为预热首次值。L10 单独保留[数据库体积](baseline/l10-files.tsv)。
- 计时包括进程启动、命令执行和输出。文件准备、结果校验、恢复及等待在计时外。重写组与开启 Watchman 的 L09 保持最小轮次间隔 1.1 秒。L06 在计时结束后剔除进度行再核对结果。每版开始时恢复合成仓和初始缓存，组间复用对象库，不清主机页缓存。
- 父仓单文件专项分别测操作恢复、连续编辑、按路径恢复后再编辑，仅计快照。每项 8 对，A 为同轮对照，B 为 v3，顺序为 AB、BA、BA、AB、BA、AB、AB、BA。详见[专项样本](paired/samples.tsv)和[统计方法](REPORT.md)。

## 复核与下一轮比较

在本目录执行 `sha256sum --quiet -c archive.SHA256` 可离线检查[全部归档文件](archive.SHA256)。在 py 的本目录执行 `nu -n verify.nu` 还会核验实测程序和驱动、复算[同轮表](head-to-head.tsv)并比对两张历史表的前缀。该步骤只读，依赖 py 的 `/data/tmp/kk-v2-replay.bIFCgFRZ` 和 `/data/tmp/kk-bench-v2/kit`。

- 三版表中的 v1 和 v2 使用 12 月 17 日在 py 同轮测得的 `c2ed28dd` 和 `a770de36`。主表前 162 列保留原记录，包含 12 月 15 日最早的 v1。最后 27 列为 12 月 19 日的对照和 v3 各 12 列及 3 个比较值。[专项表](paired/comparison.tsv)保留原 21 列，另有同轮 4 列。
- 原比较器按位置命名列。本轮 `v1_ms` 是历史 v2，`parent_ms` 是同轮对照，`candidate_ms` 是 v3。`saved_pct` 以同轮对照为分母，`cumulative_saved_pct` 以历史 v2 为分母，`speedup` 为同轮对照耗时除以 v3 耗时。
- 后续在 py 的独立副本中复用原输入和驱动。以 `/data/tmp/kk-v2-replay.bIFCgFRZ/buffer/kk` 为 v3 对照，先核对摘要。v2 的 `stage.nu` 和 `kk-pairs` 固定了旧版本，不能直接用于 v3。主表沿用 `matrix78.nu` 的实际顺序，专项沿用 `balanced-s02.nu` 的轮换方案。不要在封存目录执行测量。
- 下一轮取得两份新结果后，在本目录用 `/data/tmp/kk-v2-replay.bIFCgFRZ/kk-xxl compare baseline /path/to/control/results /path/to/candidate/results` 计算比较值，第一列历史耗时即 v3。在新版本目录续接两张历史表。配置、机器或输入与本轮不同的结果另列。
