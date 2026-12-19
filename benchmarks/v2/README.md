# KK XXL 基准 v2

## 正式比较必须使用全优化发布版

从 2026 年 12 月 19 日起，新比较的固定参照为 [`c1e20490`](release-2026-12-19/README.md)，使用 [已验证的结果目录](release-2026-12-19/baseline/)。[同轮对照](release-2026-12-19/head-to-head.tsv) 和 [续接历史表](release-2026-12-19/comparison.tsv) 可直接查阅。[Watchman 专项](release-2026-12-19/paired/comparison.tsv) 单列。

**固定参照、同轮对照和候选的 KK 都必须按同一套全优化参数构建。** 在 bpg 用 `cor craft` 的发布流程构建 Linux x86_64，在 py 的隔离 XXL 副本测量。产品包用 `cargo build --release --locked -p jj-cli --bin kk --target x86_64-unknown-linux-gnu`，对应以下 Cargo 发布配置。

```toml
[profile.release]
opt-level = 3
codegen-units = 1
incremental = false
lto = "fat"
```

1. 在构建环境中核对 `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1`、`CARGO_PROFILE_RELEASE_INCREMENTAL=false`、`CARGO_PROFILE_RELEASE_LTO=fat` 或效果相同的设置。使用同一工具链、目标和特性集，沿用默认线程栈。核对实际构建参数和安装产物的 SHA-256，记录源码提交、依赖锁文件及工具版本。仅指定 `--release` 无法证明优化设置一致。
2. 用相同输入、设备、缓存起点、场景顺序和采样规则，同轮重跑对照及候选。Watchman 仍分关和开两组，S07 仅开。异常中止或扩大线程栈的诊断单列。
3. 缺少全优化对照时，按相同发布参数重新构建并测量。配置不同或无法核实的旧成绩只作历史记录，不用于计算正式优化收益。将新列按日期追加到上述历史表的副本，保留原始样本。

在 py 上将本书签的 `benchmarks/v2` 放入独立目录，进入该目录后用 `/data/tmp/kk-bench-v1/kk-xxl compare release-2026-12-19/baseline before/results after/results` 比较这三份已验证的结果。工具输出的 `v1_ms` 取自首个目录。专项沿用 8 对顺序，另存新表。设备或输入不一致时另表记录。

## 原始 v2 记录

[2026-12-17 历史报告](REPORT.md) · [交互对照](compare.html) · [61 组对照](head-to-head.tsv) · [Watchman 专项](paired/summary.tsv) · [版本与构建](baseline/BUILD.md) · [设备](baseline/device.txt)

本地书签 `benchmark/v2` 的原始报告记录 12 月 17 日的测量，产品代码与任务开始时 `bbzy/kk` 的 `99c6c096` 一致。对照 A 为封存的 v1，B 为 2026 年 12 月 17 日 py 上已安装的版本。两者均复制到独立目录后核对 SHA-256。和 v1 一样，只有一个 XXL 合成仓，不访问业务仓或远程 LFS 服务。

- [historical](historical/) 是 12 月 15 日的固定 v1 样本。[control](control/) 是同轮先跑的 v1，[baseline](baseline/) 是 v2。每份 `validated` 保留原始 `results/samples.tsv` 文件名，比较工具验证摘要时按同目录的 `samples.tsv` 读取。
- [comparison.tsv](comparison.tsv) 逐字保留[此前 135 列](drivers/history.tsv)，追加本轮 A、B 各 12 列及 3 个比较值。首 14 列取自 v1。三方对照中的 `v1_ms` 为历史 v1，`parent_ms` 为同轮 A，`candidate_ms` 为 B。`saved_pct` 是 100 × (A − B) / A，负值表示变慢。累计列以历史 v1 为分母。速度倍数为 A / B。
- [paired](paired/) 单独保存两项新增负载和原 S02 的交错复测。其 [comparison.tsv](paired/comparison.tsv) 保留[上轮专项的 17 列](drivers/paired-history.tsv)，追加日期和版本明确的 4 列。原表的 `change_pct` 是耗时增幅，新列 `saved_pct` 是耗时降幅。上轮专项的 A 和 B 分别是 `990e8389` 与 `6aa459fc`，本轮为 `c2ed28dd` 与 `a770de36`。

## 输入

- 主历史 500,000 个可达提交，200,000 个合并。每 100 个合并中
  95 个直接采用自动合并结果，其余另外写入文件。单独的重写分支和
  3 个目标不计入这 500,000 个提交。
- 父仓 500,000 个普通样本文件。128 个直接模块，每个 5,000 个普通文件，
  每个还有一个含 20 个普通文件的嵌套模块。规则、历史写入等辅助文件另计。
- 200,000 条 LFS 路径分布为父仓 100,000、直接模块 80,000、嵌套模块 20,000。
  当前版本逻辑内容为 32 GiB，160,000 个工作文件物化且缓存可读，
  40,000 个保留规范指针且没有缓存。每千份包含 1 份 32 MiB、100 份
  1 MiB 和 899 份小资源，其中 20 份重复。所有测试媒体由确定性字节流产生。
- 使用相对模块 URL、固定时间戳及固定分叉算法。比较 `fingerprint` 中的
  路径清单和各源仓头指纹，以及 `main-tree` 和 `history.tsv`。
  `origins/` 是唯一被测仓的只读本地对象来源，供构造和独立校验使用。
- `git fast-import` 仅构造合成的裸源仓，Git 只读命令核验对象。
  工作副本、书签、模块、快照和重写由实际 KK CLI 管理。

## 主测试

[逐项清单](drivers/checklist.tsv) 保持 v1 表中 61 行的顺序和有效样本数。表的顺序与[实际执行顺序](drivers/final-run.nu)不同。逐组先关闭再开启 Watchman，S07 仅开启。普通组先预热 2 次再取 10 次，R03 先预热 1 次再取 3 次。每版记录 716 次，其中 596 次用于稳态统计。保留首轮、区间、中位数和每条 GNU time 记录。首轮是组内第一个预热值，未清空主机页缓存。

- [reset.nu](drivers/reset.nu) 在 A 和 B 开始前撤销专用监听并恢复同一份 .kk 元数据，核对文件摘要、起始缓存路径、工作提交、模块、书签和树。A 新增的 LFS 缓存先移出测试仓。已有内容的 SHA-256 由全量审计核验。共用的 Linux 页缓存及机器负载无法回滚。
- 墙钟从发起 GNU time 前计到命令返回，包括 timeout、KK 进程启动、正常处理与输出。超时为 600 秒。准备文件、校验、恢复、等待和采样都在计时外。原始行依次记录场景、模式、序号、墙钟微秒、GNU time 墙钟秒、用户和系统 CPU 秒、峰值 RSS KiB、读写块、自愿和非自愿切换。CPU 秒可跨线程累加。
- 在写入前、普通与 LFS 写入后、重写后、反复重建监听后分别测 S01、after-writes、after-rebase、after-monitor。同一版本保留对象缓存、操作日志和数据库。组间的运行顺序会影响首轮复用。两个模式单列。
- [spaced.nu](drivers/spaced.nu) 与 v1 [measure.nu](drivers/measure.nu) 只有一处差别。沿用上一轮，对开启 Watchman 的 L09 也设置 1.1 秒最小轮次间隔，防止相同内容和秒级时间戳重复。重写组原本就有该间隔。等待发生在计时之外，仍可能影响缓存和后台活动。主表其余组沿用原有条件。
- 写操作检查实际变化后按场景还原操作，核对 22 对本地与 origin 书签及工作提交树。L03、L04、L05、L08 还核实恢复后的工作文件。恢复成规范指针时仅用已校验的本地对象重新物化，记录在 [materialization.tsv](baseline/materialization.tsv)。
- L01 只列父仓，模块记录由独立审计覆盖。L06 要求实际恢复父仓 744 个文件和每个模块 1 个，共 1,000 个。L10 重写历史指针，保留[每次数据库体积](baseline/l10-files.tsv)，不将工作副本切到历史分支。
- 每版完成后另跑 [profile.nu](drivers/profile.nu)，对两种模式下的 S01、L01、L06、R03、L10 记录调用栈，S01 另以 strace 统计系统调用。eu-stack 仅附加可执行文件与工作目录均匹配的 KK 子进程。S01 采集全部线程，其余只采主线程，最多 55 帧，轮次之间等待 20 ms。符号出现的栈数可重叠，不能当作 CPU 百分比。诊断命令的用时未纳入成绩。

| 场景 | 操作 |
|---|---|
| S01 | 无变化的 kk util snapshot |
| S02 / S03 | 父仓修改 1 / 1,000 个普通文件 |
| S04 / S05 | 修改 1 / 128 个直接子模块，各 1 个文件 |
| pin-switch / S06 | 切换到同树不同提交，再测无变化快照 |
| S07 | 计时前撤销当前合成根监控，测首次重建与回退扫描 |
| R01 / R02 / R03 | 重写 100 / 1,000 / 10,000 个提交 |
| R04 | 1,000 个线性提交 |
| R05 / R06 | 各 1,000 个提交，400 个合并均为空 / 均非空 |
| R07 / R08 | 将 R02 移到同树目标 / 只改 gitlink 的目标 |
| R09 / R10 | 各 1,000 个提交，400 个空合并，侧分支回溯上限 1 / 200 |
| L01 | kk lfs list 输出并检查父仓当前树全部 100,000 条记录 |
| L02 | 仅更新 1,000 个已物化小文件的 mtime，内容不变 |
| L03 | 修改一个 32 MiB 文件 |
| L04 | 修改 1,000 个 36 KiB 文件 |
| L05 | 删除 1,000 个文件并新增 1,000 个不同内容的文件 |
| L06 | 将 1,000 个本地缓存命中的文件换回指针，用 kk lfs checkout 恢复 |
| L07 | 更新全部 40,000 个缺失指针的 mtime 并快照 |
| L08 | 128 个直接模块和 128 个嵌套模块各改一个 LFS 文件 |
| L09 | 增加等效的 .gitattributes 匹配规则，不做格式迁移 |
| L10 | 重写含 200 次 LFS 指针更新和 400 个合并的 1,000 个提交 |

## Watchman 单文件专项

每个场景有 8 对，每对 AB 或 BA 顺序固定为 AB、BA、BA、AB、BA、AB、AB、BA。每组从同一份元数据起步，保持唯一的合成根监听，先执行两次初始化，再将父仓 `src/d0000/f000000` 顺次改成 21 至 32 号内容。每次都验证变更路径和文件内容，只计 `kk util snapshot`。

| 场景 | 每轮快照后的处理 |
|---|---|
| restored | 用 `kk op restore` 返回起始操作，复核原 S02 |
| continuous | 直接继续编辑，组尾才恢复 |
| path | 执行 `kk restore src/d0000/f000000`，逐字对照原文件再改，组尾恢复起始操作 |

[驱动](drivers/pairs.nu) 在奇偶对之间轮换前两个场景的先后，最后测 path。每组前 2 次预热、后 10 次正式，单版本单场景 80 个有效样本。三个场景总计 576 次，480 次正式。首轮另取每组的第一个样本，单版本单场景共 8 个。[原始记录](paired/samples.tsv) 在主表格式前增加场景、配对号、版本角色和完整提交号。[统计工具](src/bin/kk-pairs.rs) 严格校验顺序、版本、组数和序号。P95 为排序后第 ⌈0.95 × n⌉ 个样本。合并样本的中位数和逐对中位数之差分别报告。

## 在 py 上复核

在 py 的封存目录 `/data/tmp/kk-bench-v2/kit` 执行 `nu -n verify.nu`。校验文件摘要、v1 核心驱动、三份主表的全部样本及汇总、两张历史表前缀，独立重算配对统计。无需生成仓库。使用 Node.js 的环境还可以运行 `node --test support/dashboard.test.cjs`，复核 61 组图表数据、筛选排序、明细展开和 24 对专项数据。其他机器可用 `sha256sum -c archive.SHA256` 核对文本包。

在 bpg 复用已有 cor 目录，通过 `cor craft` 构建，保留 1 核。远程构建脚本仅放本地未跟踪的 .cor，并通过 craft-files 传送。独立的 Cargo workspace 沿用 v1 核心包和锁文件。在本目录对所有目标执行 release、locked、offline 的测试、Clippy 和构建。专用 [Watchman 客户端](support/watchman.rs) 单独用 Rust 2024 的优化模式编译。它只连接可执行文件同级 `daemon/sock`，禁止自动启动和本地回退。主测试实际使用 v1 原封存的 kk-xxl 和 kk-evidence。

## 复现 2026 年 12 月 17 日的历史测量

以下 `stage.nu` 固定使用封存的两个旧程序。新一轮正式比较需另备全优化的对照和候选，不能直接沿用这两个文件。

只在 py 上使用。需要 GNU time、GNU coreutils、Git、Nu、Watchman、systemd、getfacl、setfacl、rsync、strace、eu-stack、readelf、c++filt、至少 100 GiB 可用空间和 400 万个可用 inode。需保留 `/data/tmp/kk-bench-v1` 与 `/data/tmp/kk-bench-v2` 两份封存。脚本会改写合成副本、还原操作、切换模块和撤销专用监听。禁止在日常仓库或封存根直接执行驱动。

1. 在 kit 中执行 `nu -n stage.nu`。它用 mktemp 创建独立目录，复制驱动和已封存的工具，替换本轮绝对路径，固定使用封存 B，重新计算驱动摘要。后续命令全部在打印出的新目录运行。
2. 在 py 上为本轮单独使用 systemd 临时身份。先生成副本，再按下列顺序启动独立服务。监控目录只有合成工作树，程序、监听机制和根路径由启动日志核对。请勿并发运行两个同名临时服务。
3. 在新目录运行以下命令。每条成功后才继续。两版串行，不在同一目录内重复追加失败的组。运行期间避免其他重负载。

```nu
nu -n seed.nu out+err> seed.log
cp /data/tmp/kk-bench-v2/candidate/toolchain candidate/
getfacl -p wc out> before-wc.acl
nu -n isolated.nu out+err> isolated.log
./watchman get-sockname
./watchman watch-list
nu -n init.nu out+err> init.log
nu -n start-pairs.nu out+err> pairs.log
nu -n gather.nu
```

4. [isolated.nu](drivers/isolated.nu) 按本轮最终计时的方式启动 Watchman。确认套接字指向新目录的 `daemon/sock` 且初始监听列表为空。systemd 临时身份单独计入 inotify 配额，服务只能使用 Unix 套接字。工作树根的临时 ACL 允许创建同步用的 cookie，子目录不新增 ACL。服务最多保留 4 小时。服务退出后由清理脚本还原临时 ACL。若服务意外消失，应保留失败日志，将不完整轮次与有效数据隔离，重新从已审计的起点执行。
5. [seed.nu](drivers/seed.nu) 只读复用 v1 生成器、清单、程序和历史结果，重新生成该轮合成源与工作副本。只允许 file 传输，禁止 Git 交互。[init.nu](drivers/init.nu) 在物化和审计后启动两轮完整矩阵。也可另启 [queue.nu](drivers/queue.nu) 等待两轮成功后自动启动专项，此时跳过手动 start-pairs。
6. 将 records 复制到新的结果目录并在副本中验证 `sha256sum --quiet -c archive.sha`。核对独立副本的 archive.sha 摘要后，将这个 64 位十六进制值写入运行目录的 `delivered`。仅在该运行目录执行 `nu -n cleanup.nu`。它再次检查结果、输入、工作树及私有服务，关闭专用监听，清除合成仓库、物化池及额外缓存，保留程序、工具和原始测量。若中断，先查看日志和专用套接字，保留未完成记录，避免操作系统默认的 Watchman。
