# 项目整体 Review 与优化改造方案（2026-12）

> **现状（2026-12-06）**：**进行中**。这一轮由两个 Claude 会话分工做，计划原先只存在于会话上下文里，上下文一压缩就会丢，所以落到这里。
>
> 架构以 [architecture.md](../architecture.md) 为准，具体问题和修法以 [regression-cases.md](regression-cases.md) 为准，这份文件只管「这一轮要做什么、做到哪了、还剩什么」。上一轮见 [review-and-refactor-plan-2026-11.md](review-and-refactor-plan-2026-11.md)。

## 一、起因

用户 2026-12-05 要求对当时的 main 做一次整体 review，七个问题：

1. 架构设计是否合理、是否有腐化迹象、能否改进；
2. 功能实现是否合理、代码是否优雅、有无潜在缺陷、临时修复、未处理的技术债、可优化空间；
3. 有无失效文件和无效代码可清理、可精简；**项目里的单元测试是否都合理、有效**；
4. 服务能否稳定提供、有无稳定性风险；
5. 性能能否进一步优化；
6. 文档和项目 page 页内容是否与实际一致；
7. 已迁到自维护仓库的 [idevice](https://github.com/Derrors/idevice) 如有必要可一并更新优化。

随后用户追加三条验收要求：

1. **优化改造务必彻底，不留技术债**；
2. 及时清理过时代码和文件，该重构就重构，该重写就重写；
3. **流程**：一个会话负责 review 并合 PR，另一个负责开发和测试，开好 PR 发回 review，过了再合并并推进下一项。

两个自维护仓库（[idevice](https://github.com/Derrors/idevice)、[jktcp](https://github.com/Derrors/jktcp)）需要改动时直接在自己的仓库里改。注意 `v*` tag 上有 ruleset，只允许创建，不允许挪动或删除。

## 二、分工

| 角色 | 职责 |
|---|---|
| review 会话 | 读改动、判测试有效性、提退回意见、CI 绿后合并、推进下一项、本机部署与 iPhone 冒烟 |
| 开发会话 | 实现、补测试、跑本地全量与 Docker 内的 CI 工具链、开 PR |

review 会话在独立 worktree 里工作，不碰开发会话的工作树和两个 fork 的检出目录。

## 三、批次总表

| 批次 | 内容 | PR | 状态 |
|---|---|---|---|
| — | 共享 HEVC hub、流水线化 AX、流式 PNG、端到端工具性能 | #275 | 已合 |
| — | 文档与站点对齐（架构图、16 crate、VitePress、skill、MCP 工具描述） | #276 | 已合 |
| — | 首轮 review 的 P1/P2 问题与日志 I/O | #277 | 已合 |
| — | idevice → v0.1.68-3，去掉手写的码率补丁 | #283 | 已合 |
| — | 解锁逐位输入与 `DisableStore` 不变量的测试 | #284 | 已合 |
| — | idevice → v0.1.68-4，改用 `ProcessControlClient::launch_with_options` | #286 | 已合 |
| — | 全部动作与回退路由统一到 `Daemon::route`（穷举 4 变体 `match`） | #289 | 已合 |
| — | idevice → v0.1.68-5、jktcp → v0.1.8-2 | #291 | 已合 |
| **A** | 真 bug + 零风险清理：HEVC AUD、隧道关闭超时、死代码与文档清理 | #282 | 已合 |
| **B1+B2** | 旋转写入统一到 `observe_rotation`，`HidState`/`SessionCaches` 分组 | #285 | 已合 |
| **C1+C2+C4** | GOP 追帧重放、MJPEG 延迟踢、协议枚举容错 | #287 | 已合 |
| **C3** | HTTP 会话重建后保住设备切换守卫（principal 指纹 + 会话守卫头） | #288 | 已合 |
| **D-a2a** | 并发、附着身份（`Gate::generation`）、退避、持久化加固 | #290 | 已合 |
| **D-a2b** | 跨 crate 去重：流 opener、PNG 头校验、setup 就绪判定、HEVC AP 遍历 | #292 | review 中（已退回补一个测试） |
| **D-a3** | 任务令牌、cookie（v3 带时间戳）、CSRF、HTTP MCP 会话上限、取消记账 | #296 | review 中 |
| **D-c1** | 性能：MJPEG relay 下沉、跳过 HEVC 环内滤波、passthrough 退避、stale-ack 冲刷 | #294 | review 中（已退回 3 项 + 要求 rebase） |
| **E1** | *待补* | — | 未开始 |
| **E2** | *待补*；**要先和用户对齐威胁模型才能开工** | — | 未开始 |
| — | CI 稳定性：smoke teardown 不再在 PASS 之后崩、ax wedge 去时序依赖 | #295 | 已合 |

> E1/E2 两格留空是有意的：这两项的准确范围在开发会话的上下文里，本文件作者没有可靠记录，不凭印象填。补的时候连动机和「为什么排最后」一起写。

另外两个自维护仓库这一轮各合了两个 PR 并打了 tag：jktcp `v0.1.8-2`、idevice `v0.1.68-5`。两个仓库都补了 CI，并且用「故意制造 fmt / clippy / 测试各一处违例，确认新 CI 真的会红」的方式验收过——一个永远绿的 workflow 等于没加。

## 四、评审方法：变异测试

用户第 3 问特别点了「单元测试是否都合理、有效」。这一轮对每个 PR 都用**变异测试**回答这个问题，而不是看测试数量或覆盖率：**故意改坏一个不变量，看有没有具名测试变红**。存活的变异体再分三类，不一律当缺口：

| 分类 | 处理 |
|---|---|
| 真缺口 | 要求补测试，或者改代码让这个错误不可能被写出来 |
| 等价变异 | 记录理由，不要求补。例：去掉某个提前返回后只是多睡 200 ms，返回的错误和调用计数都不变 |
| 固有不可单测 | 归到真机测量。例：把 256 KiB 缓冲改成 8 字节，功能测试照样过——吞吐不该用墙上时钟断言去钉 |

这一轮几条可复用的判断：

- **提取出的 helper 被单测了，但调用点没被钉住**，是最常见的真缺口。典型：`Ev::Tick` 里新加的冲刷调用删掉后，那个名字里带 `tick_` 的测试依然全绿——它测的是被提取的函数，不是 tick 分支。
- **一个布尔返回值承载两种含义**时，补测试不如直接删掉它。典型：`request_keyframe` 用 `true` 同时表示「写成功」和「被节流，继续」、`false` 表示「写失败，退出」，调用处 `if !request_keyframe(..) { return; }` 读起来是反的。
- **去重时最该钉的是被合并的几个调用方之间的语义分歧**。典型：6 处 HEVC AP 遍历里只有 `is_param_only_payload` 遇截断是 `return false`、其余 5 处是 `break`；统一成一种行为会悄悄把截断的包当成「只含参数集」。
- **三态返回值（`None` 回退 / `Some(Err)` 硬错误 / `Some(Ok)`）提取后要三态都钉**。只钉两态时，把资源上限的拒绝退化成「静默回退」不会被任何测试发现。
- **看到和被改代码无关的测试变红，先重跑几次**确认不是积压的 flake 冒充。曾有一个落盘变异体看起来「被抓住」，其实是 `tls` 那个时钟 flake 同时抽风，真实状态是没覆盖。
- 判断 main 上的红是不是自己刚合的 PR 引起的，**用 tree hash 最快**：`git rev-parse refs/pr/N^{tree}` 与 `origin/main^{tree}` 相同就说明字节一致，PR run 绿而 main 红在逻辑上不可能是它引起的。

## 五、真机回归清单（要用户配合）

review 会话所在的主机只接了 iPhone（iOS 27，原生控制路径），**iPad 的 WDA/MJPEG 路径、双机回归、jktcp 抓包都做不了**。代码层面变异测试能给到相当强的保证，但「手机上真的还好用」这件事下面这些项还没人验过。

| # | 项目 | 要验什么 |
|---|---|---|
| 1 | A2 断网（#282） | Wi-Fi 手机静默消失后，`Tunnel::close` 不再把守护进程拖进 600 秒看门狗重启 |
| 2 | 横竖屏旋转（#285） | 过期的 `view` 令牌被拒、新的点击落点准确、进行中的拖拽会释放 |
| 3 | WDA 后台拉起（#286） | `ProcessControlClient::launch_with_options`；需要 iPad mini 5 / iPadOS 26.7.3，或显式指定 WDA 后端 |
| 4 | C2 画面（#287） | 在 iPad（WDA/MJPEG 路径）上比对改前后的观感延迟和 ffmpeg CPU，对应 D21 的重新评估条件 |
| 5 | C1 多页面（#287） | 局域网上开两个浏览器标签，把一个短暂切到后台，确认恢复是即时的（本机复现不出慢路径，所以这项存在） |
| 6 | jktcp `v0.1.8-2` | 抓包 + 两台设备回归 |
| 7 | idevice `v0.1.68-5` | 两台设备回归（本机只冒烟过 iPhone/iOS 27 原生路径） |
| 8 | D-c1 性能（#294，合并后） | iPad 上比对 MJPEG relay 下沉前后的观感延迟与 ffmpeg CPU |
| 9 | D-c1 settle（#294，合并后） | `-skip_loop_filter all` 改变了解码像素值，而缩略图喂给 `VISUAL_STILL`/`LOCAL_MOTION` 阈值；单测只校验了 argv 顺序，**settle 还能否正常收敛必须真机验** |
| 10 | D-c1 冻结修复（#294，合并后） | 静止画面下丢掉最后一个 ack，画面不应冻结在倒数第二帧 |

第 8–10 项以 #294 合并为前提。

本机能自测、不用找用户的：弱网模式和画面码率（取令牌后直接数字节速率，两个顺序各跑一次排除首帧关键帧突发）。注意 `src=device`（手机硬件 HEVC 直通）和它背后的码率协商**只有 iOS 27+ 走得到**，iPad 走 WDA。

## 六、已知遗留项

| 项 | 说明 |
|---|---|
| `tls::tests::a_certificate_another_viewer_made_is_taken_without_a_restart` | CI 三个已知 flake 里**唯一还没修的**。依赖 `sleep(RELOAD_EVERY + 100ms)` 和「not tried again within a second」，空载单跑 3/3 过，全量并行下偶发 |
| `supervise/session.rs` 的 `CheckState::save` | 仍是同步写盘（`settle` 里两处 + 一个同步的 `try_lead`）。24 小时一次，影响小；可以加 `CheckState::save_async` |
| idevice 上游的 23 个 doctest | 编译不过，未处理 |
| `ictl-video` 的 `serve` 循环零测试覆盖 | `Encoders` 依赖真 ffmpeg，那个 150 行的 select 循环整体没有单测。D-c1 的冻结修复正落在里面，所以这条是真技术债，不只是「测试少」 |
| `watch.rs` 的 `short_temp_dir` 调用点不清理 | 每跑一轮测试在 `/tmp` 漏一个目录。改动前就漏，不是回归；彻底的做法是让它返回 `Drop` 时删除的 guard |

## 七、环境与流程约束

开发和 review 两边都踩过，写在这里省得再踩：

- **主机没有 Rust**，编译和跑测试都在 `ictl-rust:bookworm`（1.89，自带 clippy）里，配 `ictl-cargo-cache` / `ictl-cargo-git` 卷；容器里跑测试要给可写 `HOME`，否则 `ictl-daemon` 有 5 个用例报 Permission denied。CI 用的是 Rust 1.99.1，推送前用它跑 clippy。
- **不要 `cargo fmt --all`**：会重排 `vendor/`；按 CI 的做法逐个包 `-p` 格式化。
- 本机 `curl` 必须写死 `--noproxy '127.0.0.1,localhost'` 并加引号。曾因 `*` 被 shell 展开，把 owner 令牌经 `HTTP_PROXY` 发到外部域名。
- 看日志**别对整行 `grep error`**：URL 和设备名里都有 owner 名 `derrors`。判 CI 任务用 `gh pr checks N --json name,bucket`。
- `git fetch origin pull/N/head:refs/pr/N` **不加 `+` 时，非快进更新会被静默拒绝**。对端 force-push 后必须用 `+refs/pull/N/head:refs/pr/N`，并和 `gh pr view N --json headRefOid` 对一遍，否则会评审到旧 head。
- 两个 fork 的 PR 要带 `-R Derrors/idevice` / `-R Derrors/jktcp`，否则 `gh` 会去上游仓库解析编号。
- 本机不装发布版，用 `ictl-deploy.sh` 部署 `origin/main`，每次合并后都跑。手机锁着时重启守护进程建不起隧道：先预编译、再经 MCP 按 Home 解锁、**等 30 秒左右**再部署（间隔太短会触发 axauditd 卡死，放着约 10 秒会自己恢复）。
