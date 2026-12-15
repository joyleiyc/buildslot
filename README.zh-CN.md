# Buildslot

[English](README.md) · [下载发行版](https://github.com/joyleiyc/buildslot/releases) · [通用 Agent Skill](skills/buildslot/SKILL.md) · [后续计划](TODO.md)

Buildslot 让 macOS 或 Linux 同一系统用户下的多个编程 Agent 和终端共用一个编译队列。多个仓库同时构建时，调度器为编辑器、Agent 会话和系统保留资源。

```sh
# Agent A 在后端仓库工作
BUILDSLOT_OWNER=api buildslot run -- cargo test --workspace

# Agent B 在另一个仓库打包前端
BUILDSLOT_OWNER=web buildslot run --mib 4096 -- npm run build
```

调度器决定何时可以开工。命令在原调用方执行，保留原来的工作目录、输出和退出码。一个 Rust 可执行文件同时提供服务、CLI 和进程监护，不依赖模型、账号或网络服务。

## 安装

运行 `uname -sm` 确认系统与架构，在[最新发行版](https://github.com/joyleiyc/buildslot/releases/latest)中下载对应的压缩包和 `SHA256SUMS`。每个包都含有程序、安装脚本、中英文指南、通用 Skill 和可选 OMP 扩展。

| 机器 | 文件名后缀 |
| --- | --- |
| Apple 芯片 Mac | `aarch64-apple-darwin` |
| Intel Mac | `x86_64-apple-darwin` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |
| Linux x86-64 | `x86_64-unknown-linux-gnu` |

以 Apple 芯片 Mac 为例，在下载目录执行以下命令。

```sh
archive=buildslot-v0.1.0-aarch64-apple-darwin.tar.gz
grep -F "  $archive" SHA256SUMS | shasum -a 256 -c -
tar -xzf "$archive"
cd "${archive%.tar.gz}"
./install.sh
export PATH="$HOME/.local/bin:$PATH"
buildslot --version
buildslot run --mib 128 -- /usr/bin/true
```

用当前登录用户安装，无需 `sudo`。如有需要，将 `~/.local/bin` 加到终端和 Agent 的 `PATH`。Linux 发行包面向 Debian 12 或兼容的 glibc 系统，需要 `libsqlite3.so.0`，可用 `sha256sum -c -` 校验。macOS 二进制未进行 Apple 公证。系统阻止运行时，请校验文件并按组织安全策略处理，或从源码编译。

安装脚本向 macOS `launchd` 或 Linux `systemd --user` 注册私有 Unix 套接字。首次请求唤醒单实例服务。没有活跃任务时，服务在 60 秒后退出，下一次请求自动唤醒。

没有用户级服务管理器时，可运行 `./install.sh --cli-only`，再在另一个终端保持 `buildslot serve --foreground` 运行。隔离测试可给服务和客户端指定相同的绝对路径 `BUILDSLOT_HOME`。请使用本地卷上的短路径，以适应 Unix 套接字路径长度限制。

## 接入编程 Agent

任何能执行 Shell 命令的 Agent 都可以使用 CLI。将 [Skill 目录](skills/buildslot/)放入相应工具的技能搜索目录，例如部分工具支持的 `~/.agents/skills/buildslot/`。工具不支持 Skill 时，可将以下要求写入项目规则。

> 本机构建、重测试和依赖安装使用 `BUILDSLOT_OWNER=<稳定任务ID> buildslot run -- <程序> <参数>`。每个任务使用独立且不含敏感信息的 ID，同一任务重复调用时保持一致。等原作业实际结束后再报告成功。保留其他任务的文件和共享缓存。

一张票只运行一个前台任务。外层工具有较短的命令时限时，使用其支持追踪的后台作业和等待功能。`--wait` 限制排队时间，`--exec-timeout` 从进程实际启动开始计时。单位为秒，默认不设限。Agent 工具自己的超时仍生效。

### 可选的 OMP 扩展

```sh
omp -e "$PWD/adapters/omp/buildslot.ts"
```

在解压目录运行上述示例，或从项目目录指定扩展的绝对路径。扩展支持普通会话和 Vibe worker，自动接入 `go test ./...`、`cargo build` 和 `npm run build` 等常见单条命令。自定义脚本用 `buildslot run -- ./script.sh`。避免多层包装。在 OMP 内用 `/buildslot status` 和 `/buildslot config` 查询。

扩展首次申请后返回 `Pending` 和排队位置。原负责人等待 `Wake` 通知，再在原目录用相同参数调用原命令，消费同一张许可。服务核对会话、目录、命令摘要和预算。真实进程结束后返回 `Ready` 及退出码。每次工具调用都可遵守有限超时。标准 CLI 在一次调用中完成等待和执行。

## 管理队列

| 命令 | 功能 |
| --- | --- |
| `buildslot status` | 以 JSON 输出最近的队列快照和当次资源采样。 |
| `buildslot config path` | 显示 TOML 配置绝对路径。 |
| `buildslot config` | 读取并校验当前配置。 |
| `buildslot config set max_jobs=3 threads=2` | 整组校验并写回文件，保留注释。 |
| `buildslot off` / `buildslot on` | 对整个用户关闭或恢复准入限制。 |
| `buildslot config reset` | 恢复默认配置并启用调度。 |
| `BUILDSLOT_OWNER=api buildslot cancel "$ticket"` | 用完整票号取消自己持有的任务。 |

`off` 会在严重资源压力下照常放行，保留登记和取消能力。重新开启时，在跑任务继续计入预算。省略 `BUILDSLOT_OWNER` 时，CLI 以当前终端会话标识归属。负责人 ID 用来防止误操作。同一系统账号下的程序共享信任边界。

队列消息写到标准错误。`Pending` 代表尚未执行。`Running` 表示进程已启动。`Ready` 给出实际结果。`cancelled` 表示排队票已撤销，`cancelling` 表示正在终止私有进程组。确认进程退出后再复用资源。超时返回 124，主动取消通常返回 130。子进程也可能自行返回这些值，请结合标准错误判断。服务不可用时 CLI 会报告错误。

## 调度策略

编辑 `~/.buildslot/config.toml` 或使用 CLI。运行时约每 1.5 秒检查配置，服务空闲退出后在下次唤醒时加载。文件无效则保留上次有效策略，使用 `buildslot config` 查看错误。省略的字段采用默认值。

| 参数 | 默认值 | 作用 |
| --- | --- | --- |
| `enabled` | `true` | 启用共享预算。 |
| `max_jobs`、`warning_max_jobs` | `2`、`2` | 总并发上限和内存警告时的上限，计入已发放的许可。 |
| `max_memory_percent` | `50` | 预约内存占物理内存的百分比上限。 |
| `reserve_mib`、`warning_reserve_mib` | `2048`、`2560` | 预留内存，至少保留总量的八分之一。 |
| `low_memory_mib` | `6144` | 可用内存低于此值、总内存低于 16 GiB 或出现内存警告时，仅允许轻量作业并行。 |
| `light_mib`、`default_mib`、`warning_max_mib` | `1024`、`3072`、`3072` | 轻量任务估值、常规估值、警告时单项上限。 |
| `threads`、`warning_threads` | `4`、`2` | 单项线程上限，另受可用核心数和并发数约束。 |
| `max_passes` | `2` | 队首重型任务因内存或并发受限时，最多可先行的轻量作业数量。 |
| `cpu_percent`、`cpu_hot_seconds`、`cpu_recover_seconds` | `95`、`60`、`20` | 整机 CPU 高负载线、持续多久进入等待和恢复窗口。 |
| `disk_low_mib`、`disk_resume_mib` | `12288`、`16384` | 状态卷可用空间低于告急线时等待，达到恢复线后继续。 |

服务区分小范围测试、单文件编译和完整构建。自动估值可以依据最近一次成功子进程的峰值 RSS 增加 25% 余量并向上修正，最多记录 256 个命令摘要。并行子进程的合计内存可能更高，建议对特殊任务用 `--mib` 明确估值。小内存机器应先核对配置，超出整个预算的任务将等待策略或资源变化。

macOS 使用系统内存压力信号。Linux 读取 `/proc` 和可见的 cgroup v2 内存限制。可用内存比例不超过 20% 时警告，不超过 10% 时为严重。严重时新任务保留排队。短时 CPU 峰值允许通过，持续高负载时可以降低运行中构建的优先级。

## 安全与恢复

- 准入采用协作机制。未接入的命令、容器守护进程及忽略并行参数的工具仍能使用系统资源。这里没有操作系统级内存硬限制。
- 命令和环境保留在调用方。服务将票据元数据、摘要和 SQLite 恢复状态保存在 `~/.buildslot/run/`。不要在负责人 ID 中使用凭据。JSON 文件只供查看。
- `TMPDIR`、`GOTMPDIR` 和 `BUILDSLOT_TMP` 是退出后清理的临时目录。交付物另存。磁盘告急时只回收已登记、超过一小时且不再活跃的临时目录，保留工作树、容器数据和共享缓存。
- 工具会收到 `CARGO_BUILD_JOBS`、`GOMAXPROCS`、`BUILDSLOT_THREADS` 等并行度提示。避免脱离进程组、嵌套申请以及长期服务。取消仅针对构建自己的进程组。
- 排队时 60 秒未收到心跳会允许其他任务先行，未消费的许可 90 秒后过期。服务恢复时核对还在运行的进程组。

## 从源码构建和验证

使用 Rust stable 1.89 或更新版本、C 链接器和 SQLite 开发文件。Debian 或 Ubuntu 可安装 `build-essential pkg-config libsqlite3-dev`，macOS 使用 Xcode Command Line Tools。

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
cargo build --locked --release
sh scripts/smoke.sh target/release/buildslot
./install.sh
```

冒烟测试在临时目录验证跨项目排队、负责人取消、临时文件清理和子进程退出码。Release 使用全程序链接时优化、单代码生成单元、去除符号和 panic 时中止来缩小体积，动态链接系统 SQLite。

升级前先结束在途任务，再执行新版 `./install.sh`。卸载使用 `./install.sh --uninstall`，保留 `~/.buildslot/` 和自行复制的 Skill、扩展。切换安装方式前请先停止前台服务。

[待办清单](TODO.md)已列入指定固定 Agent 会话和启动命令，通过 ACP 或其他本地协议提供可选的智能调度建议。
