# 实测程序与构建记录

2026 年 12 月 17 日，bpg 构建工具，py（pyanodons）运行基准。两个产品程序都从已有交付复制并核对版本与 SHA-256。本轮只构建工具，没有重编译或安装产品。工具和结果放在本地书签 `benchmark/v2`。

|项目|A · v1 封存版|B · v2 已安装版|
|---|---|---|
|KK 0.48.0 版本输出中的提交|`c2ed28dd86e2ace8a66bdeab95d0d16162996285`|`a770de364f77078f7b825c992de1141ab262809b`|
|对应源码提交|`c2ed28dd86e2ace8a66bdeab95d0d16162996285`|`99c6c0967e28bcb611c4ca11aba0a7da33f77bef`|
|Linux ELF Build ID|`91d46602dcfcacb118b2c9cc0a706411581b47e8`|`a85f48dbc9b2e25a365357da402583c9e12b3cf6`|
|程序 SHA-256|`e483759ddd51a6e79161954205892809aa0b1ede107639ecd39ad1d87d1c5200`|`7bb25da4616b5bdc5757583dc2b87b88ae19d9f459ed4b0094f25849e9d08bca`|
|产品 Cargo.lock SHA-256|`223ac3ce76d78d8c4a406d5b4e30e11d3dc21cf4f97cff50c6135e857a533627`|`c5376ce6c4bca860be6f9a4b89c4899289e0907a025d31328bfa5a0ed9149a21`|
|初始来源|`/data/tmp/kk-bench-v1/kk`|`/root/.local/bin/kk`|
|py 封存位置|`/data/tmp/kk-bench-v2/control/kk`|`/data/tmp/kk-bench-v2/candidate/kk`|

A 来自本地书签 `benchmark/v1`（`85bedcad`）的原始测量。B 是 bpg 安装作业 `09847546cc964c0dbe1e310aa7689e7f` 的 Linux 产物。安装时版本来自主线之上的空编辑节点 `a770de36`，与父提交 `99c6c096` 的源码差异为空。两次交付之间有 [17 个源码提交](../evidence/changes.txt)，包含本次接入的 13 个优化提交和主线的其他 4 个提交。

测试进行期间，另一个安装任务把 py 的 PATH 程序更新到了 `d33fa72fd679a5a03cd1ccdf366b9a7f3e304a6b`。18 时 18 分复核，PATH 程序的 SHA-256 是 `b0d37b85b165c56b1f84fb6fab4f3133ebdf35e7b2041d3de9f017bc7a3de43a`，实验内 B 仍为上表数值。[驱动环境](../drivers/env.nu) 将实验目录放在 PATH 最前，专项再选择已封存的 A 或 B。两版的测量标识保持不变，报告不覆盖后续安装。

## 编译条件

- 目标为 x86_64-unknown-linux-gnu，Rust / Cargo 1.100.0，LLVM 23.1.5。两轮核对[工具链记录](toolchain)。v1 的构建记录列明 release、locked、16 个 codegen units、增量编译。
- 已安装版使用打包命令 `cargo build --release --locked -p jj-cli --bin kk --target x86_64-unknown-linux-gnu`。该脚本未显式设置上述两个编译选项，源码的 release 配置为 1 个 codegen unit，剥离调试信息。两版比较衡量实际交付物的整体差异，包含构建和依赖变化。未将差值分配给某个特定提交。
- [A 设备记录](../control/device.txt) 和 [B 设备记录](device.txt) 各含当时的工具链、程序及输入摘要。[A ELF](../control/elf.txt) 和 [B ELF](elf.txt) 来自采样前的 readelf。两轮使用未经插桩的实测程序。

## 工具与身份校验

- 为避免生成和统计漂移，正式运行沿用 v1 封存的 kk-xxl 和 kk-evidence。v2 的 Cargo workspace 保留同一核心包版本 1.0.0 和锁文件，另加专项统计二进制 kk-pairs。[核心工具摘要](../evidence/evidence.SHA256) 覆盖原始两个工具和基准用 Cargo.lock。[本轮统计程序](../evidence/stats.SHA256) 与 [Watchman 客户端](../evidence/client.SHA256) 各有独立摘要。各结果目录的 SHA256 所列 Cargo.lock 指基准工具锁文件。
- 在 bpg 上通过 cor craft 复用 `/data/tmp/cor/space/jj`，保留 1 核，Cargo 使用 63 个编译任务。工具作业 `b3a1fdf6337940ca934a056280aaa2ee` 检查 [源文件摘要](../evidence/sources.sha256)，使用 locked、offline、release 构建，格式检查、8 个单元测试及严格 Clippy 通过。新构建的 kk-xxl 和 kk-evidence 仅校验可构建性。专项使用新构建的 kk-pairs。
- 客户端作业 `6f5caf778a004d5cb2e7d72184eab3fd` 用 `rustc --edition=2024 -O` 构建 [套接字转发器](../support/watchman.rs)。它调用 py 的原版 Watchman 客户端，固定新目录的 Unix 套接字。服务进程使用相同 Watchman 文件的逐字副本，实际 [进程和程序摘要](../evidence/isolated.log) 已记录。
- 所有远程构建只通过本地未跟踪的 .cor 传递脚本。交付物直接从 bpg 到 py。构建临时目录与交付副本已清理。
