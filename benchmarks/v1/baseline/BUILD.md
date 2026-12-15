# 版本与构建记录

| 对象 | 标识 |
|---|---|
| 基准工具与报告 | `benchmark/v1` |
| 实测 KK 0.48.0 源码提交 | `c2ed28dd86e2ace8a66bdeab95d0d16162996285` |
| 2026-12-14 空编辑节点 | `0fe3f070a17520be2903eb1bd33172a52fdb879d` |
| 当日旧二进制 SHA-256 | `81fdd4940088f27d919cea5d7a15bf6d56a9fc8f008766670157d287db780a8f` |
| 本次构建时同步的空编辑节点 | `44181f0845576515f6da274e937a03821d8b8972` |
| 本次 KK SHA-256 | `e483759ddd51a6e79161954205892809aa0b1ede107639ecd39ad1d87d1c5200` |
| 本次 KK ELF Build ID | `91d46602dcfcacb118b2c9cc0a706411581b47e8` |
| kk-xxl SHA-256 | `e5ff12447a5c783e1834a4c217a5952fc1a454b0da189ac51ae221fef8e67055` |
| kk-evidence SHA-256 | `f31297e718bdacd5cb9b14313324921839afe2d23bfdf602a92bec507cf6654f` |

两个空编辑节点的源码均与实测提交相同。构建产品时工具目录还未创建，
bpg 校验同步节点 ID，显式设置 NIX_KK_GIT_HASH 为实测提交。旧二进制单独
保留在 py 的 `/data/tmp/kk-perf-1214a`，没有用于本轮计时。

bpg 通过 cor craft 使用 63 个编译任务，目标 x86_64-unknown-linux-gnu。
Rust 1.100.0、LLVM 23.1.5、Cargo 1.100.0，release，16 个 codegen units，
增量编译。产品构建使用 Cargo 的 `--release --locked -p jj-cli --bin kk`。
独立工具使用 `--release --locked --offline`，通过格式检查、严格 Clippy 和
6 个单元测试。统计工具单独编译后复核 kk-xxl 摘要未变。
计时版本、编译器、输入摘要详见 [device.txt](device.txt) 和 [SHA256](SHA256)。

合成主提交为 `e1c6d00c844eab912a77b44c2ae7c12de0bc730b`。
正式造数和试跑的 [输入指纹](fingerprint)、[主树](main-tree) 与模块清单一致。
已有试跑日志位于 py 上实验根的 `trial/`，不计入正式统计。
