# 项目整体 Review 与优化改造方案（2026-12）

> **现状（2026-12-07）**：**进行中**。这一轮由两个 Claude 会话分工做，计划原先只存在于会话上下文里，上下文一压缩就会丢，所以落到这里。
>
> 架构以 [architecture.md](../architecture.md) 为准，具体问题和修法以 [regression-cases.md](regression-cases.md) 为准，这份文件只管「这一轮要做什么、做到哪了、还剩什么」。上一轮见 [review-and-refactor-plan-2026-11.md](review-and-refactor-plan-2026-11.md)。

## 一、起因

用户 2026-12-06 要求对当时的 main（#277 已合）做一次整体 review，七个问题：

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

#275、#276、#277 在这次请求之前就已合并，不算在这一轮里。

| 批次 | 内容 | PR | 状态 |
|---|---|---|---|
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
| **D-a2b** | 跨 crate 去重：流 opener、PNG 头校验、setup 就绪判定、HEVC AP 遍历 | #292 | 已合 |
| **D-a3** | 任务令牌、cookie（v3 带时间戳）、CSRF、HTTP MCP 会话上限、取消记账 | #296 | 已合 |
| **D-c1** | 性能：MJPEG relay 下沉、跳过 HEVC 环内滤波、passthrough 退避、stale-ack 冲刷 | #294 | 已合 |
| **D-b1** | 测试隔离与时序：`Config::for_test`、TLS 重载改可注入时钟、临时目录自动清理、`CheckState` 异步写盘且锁跟着写 | #303 | 已合 |
| — | idevice → v0.1.68-6，修 CoreDeviceProxy 隧道卡死（回归用例 324） | #304 | 已合 |
| **E1-a** | `Persisted` 退出线协议：快照只带外部真正读取的字段，`state.json` 格式不变 | #305 | 已合 |
| **E1-b** | 数据、设置、运行目录的解析收敛成可注入环境的纯函数，现有位置不变，只有空的 `HOME` 改按未设置处理 | #306 | 已合 |
| — | 无障碍超时的结构化诊断；写卡住时重建隧道，不再误重启手机上的无障碍服务（回归用例 326） | #307 | 已合 |
| — | E1 之后的清理：没人用的包装函数、收紧可见性、文档与 CHANGELOG 补齐 | #308 | 已合 |
| — | `FileLock` 释放时显式解锁，所有文件锁统一由它持有，删掉各处等锁的重试（回归用例 327） | #309 | 已合 |
| — | 按 Home、启动 App 后无障碍服务卡死（回归用例 328） | #312 | 已合 |
| — | SpringBoard 重启后读不到系统弹窗，输入误报成功（见第六节） | — | 开发中 |
| **E2** | 范围要先和用户对齐才能开工 | — | 等用户确认 |
| — | CI 稳定性：smoke teardown 不再在 PASS 之后崩、ax wedge 去时序依赖 | #295 | 已合 |

E1 排在最后，是因为它改 crate 边界和协议快照，横跨 6 个以上的 crate，放在前面会和 A–D 批大面积冲突。原计划里还有 E1-c：从 `ictl-protocol` 拆出一个只放值类型的 crate。2026-12-07 评审后决定不做，理由见 [decisions.md](../decisions.md) 的 D22。

另外两个自维护仓库这一轮各合了两个 PR 并打了 tag：jktcp `v0.1.8-2`、idevice `v0.1.68-5`；之后 idevice 又合了 #10（打了 `v0.1.68-6`）和 #11（只动文档示例和 CI，没打 tag）。两个仓库都补了 CI，并且用「故意制造 fmt / clippy / 测试各一处违例，确认新 CI 真的会红」的方式验收过——一个永远绿的 workflow 等于没加。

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

主机上接着 iPhone（iOS 27，原生控制）和 iPad（iPadOS 26.7.3，WDA/MJPEG），但这一轮 review 会话**只测了 iPhone**，没有切到 iPad：iPad 上启动 WDA 可能要用户手输密码。

iPhone（iPhone16,2，iOS 27.2.1，USB）在 `173306a` 上的结果：第一轮 SpringBoard 崩溃，`run.py` 和 `scenarios.py` 各失败 1 项（见第六节）；重跑 `run.py` 160 次、`scenarios.py --lock --url` 75 项全部通过，耗时和 `5ad3197` 相当；「点标签后立刻按 Home」40 轮没有卡住，修复前 40 轮卡 11 轮。

下面这些项都还没在真机上验过。

| # | 项目 | 要验什么 |
|---|---|---|
| 1 | A2 断网（#282） | Wi-Fi 手机静默消失后，`Tunnel::close` 不再把守护进程拖进 600 秒看门狗重启 |
| 2 | 横竖屏旋转（#285） | 过期的 `view` 令牌被拒、新的点击落点准确、进行中的拖拽会释放 |
| 3 | WDA 后台拉起（#286） | `ProcessControlClient::launch_with_options`；需要 iPad mini 5 / iPadOS 26.7.3，或显式指定 WDA 后端 |
| 4 | C2 画面（#287） | 在 iPad（WDA/MJPEG 路径）上比对改前后的观感延迟和 ffmpeg CPU，对应 D21 的重新评估条件 |
| 5 | C1 多页面（#287） | 局域网上开两个浏览器标签，把一个短暂切到后台，确认恢复是即时的（本机复现不出慢路径，所以这项存在） |
| 6 | jktcp `v0.1.8-2` | 抓包 + 两台设备回归 |
| 7 | idevice `v0.1.68-6` | 两台设备回归（本机只冒烟过 iPhone/iOS 27 原生路径） |
| 8 | D-c1 性能（#294） | iPad 上比对 MJPEG relay 下沉前后的观感延迟与 ffmpeg CPU |
| 9 | D-c1 settle（#294） | `-skip_loop_filter all` 改变了解码像素值，而缩略图喂给 `VISUAL_STILL`/`LOCAL_MOTION` 阈值；单测只校验了 argv 顺序，**settle 还能否正常收敛必须真机验** |
| 10 | D-c1 冻结修复（#294） | 静止画面下丢掉最后一个 ack，画面不应冻结在倒数第二帧 |

本机能自测、不用找用户的：弱网模式和画面码率（取令牌后直接数字节速率，两个顺序各跑一次排除首帧关键帧突发）。注意 `src=device`（手机硬件 HEVC 直通）和它背后的码率协商**只有 iOS 27+ 走得到**，iPad 走 WDA。

## 六、已知遗留项

**SpringBoard 重启后读不到系统弹窗（修复开发中）**。2026-12-07 在 `173306a` 的 iPhone 回归里发现，和 #312 无关：同一时段新旧两版交替跑，都正常。

- 起因是手机上的 SpringBoard 崩溃重启（主线程栈溢出，键盘窗口的完成回调嵌套了约 4545 层）。这是 iOS 的缺陷，多半由自动测试反复呼出键盘累积而成。
- SpringBoard 换了进程号，守护进程还在用缓存的旧号。读已退出进程的根元素返回的是「空、读不出来」，不是错误，所以不触发重查，最长要等 10 分钟缓存过期。这一条是读代码得出的，真机验证待做。
- 这期间「允许粘贴」没人点，文字没进输入框，`iphone_type_text` 却回答已输入。
- 测试脚本把 Siri 建议里的图标当成了输入结果，没有发现。

除了这一条、上面没做完的批次和真机清单，目前没有别的遗留项。原先记在这里的几条分别由 #303（测试时序、`CheckState` 写盘、`serve` 循环的测试、临时目录清理）和 idevice #11（23 个编译不过的 doctest，CI 现在会跑）解决。

## 七、环境与流程约束

开发和 review 两边都踩过，写在这里省得再踩：

- **主机没有 Rust**，编译和跑测试都在 `ictl-rust:bookworm`（1.89，自带 clippy）里，配 `ictl-cargo-cache` / `ictl-cargo-git` 卷；容器里跑测试要给可写 `HOME`，否则 `ictl-daemon` 有 5 个用例报 Permission denied。CI 用的是 Rust 1.99.1，推送前用它跑 clippy。
- **不要 `cargo fmt --all`**：会重排 `vendor/`；按 CI 的做法逐个包 `-p` 格式化。
- 本机 `curl` 必须写死 `--noproxy '127.0.0.1,localhost'` 并加引号。曾因 `*` 被 shell 展开，把 owner 令牌经 `HTTP_PROXY` 发到外部域名。
- 看日志**别对整行 `grep error`**：URL 和设备名里都有 owner 名 `derrors`。判 CI 任务用 `gh pr checks N --json name,bucket`。
- `git fetch origin pull/N/head:refs/pr/N` **不加 `+` 时，非快进更新会被静默拒绝**。对端 force-push 后必须用 `+refs/pull/N/head:refs/pr/N`，并和 `gh pr view N --json headRefOid` 对一遍，否则会评审到旧 head。
- 两个 fork 的 PR 要带 `-R Derrors/idevice` / `-R Derrors/jktcp`，否则 `gh` 会去上游仓库解析编号。
- 本机不装发布版，用 `ictl-deploy.sh` 部署 `origin/main`，每次合并后都跑。手机锁着时重启守护进程建不起隧道：先预编译、再经 MCP 按 Home 解锁、再部署。
