# 存档范围

本目录是 py 上 `/data/tmp/kk-bench-v1/results` 的可携带文本子集。
运行上级目录中的 `kk-xxl compare` 时可以直接传入本目录。

- `samples.tsv` 包含预热和正式样本。字段顺序见[测试方法](../README.md)。
  `validated` 记录其 SHA-256，文件名按远程实验根下的原始相对路径保存。
- `timings.tsv` 和 `table.md` 由相同的原始样本生成。
  `history.tsv` 依次为源分支、提交数、合并数、空合并数、冲突数。
  R07 与 R08 共用 R02 源分支。主线另见 `main-history.tsv`。
- `machine.txt` 用于同机比较。`device.txt` 包含本轮环境的更多细节。
  `SHA256` 是计时输入清单，二进制留在 py。生成源仓时工具版本见
  `generate.SHA256`，正式造数与计时使用同一版工具。
  `fingerprint` 由资源清单和各源仓主分支提交 ID 清单的摘要组成。
- `checks.txt`、`modules.txt`、`bookmarks.txt`、`release.json`
  保留最终复核与撤销本仓监控的结果。`main-tree` 为预期 Git 树 ID。
- 完整的各轮 stdout、stderr、GNU time、恢复日志和分组样本保留在远端
  `results/<case>-<backend>/`。独立采样在同级 `profiles/`，没有计入样本。
  生成所用 `origins/`、工作副本 `wc/` 以及大文件内容也只在 py。
