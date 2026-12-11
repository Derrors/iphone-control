# 项目整体 Review 与优化改造方案（2026-12）

> **现状（2026-12-09 已完结）**：本轮全部批次均已合并并随 `v0.4.0` / `v0.4.1` 发布。新一轮全面改造方案见 [review-and-refactor-plan-2026-12-v2.md](review-and-refactor-plan-2026-12-v2.md)。
>
> 架构以 [architecture.md](../architecture.md) 为准，具体问题和修法以 [regression-cases.md](regression-cases.md) 为准。上一轮记录已归档至 [archive/review-and-refactor-plan-2026-11.md](archive/review-and-refactor-plan-2026-11.md)。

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
| — | SpringBoard 重启后读不到系统弹窗，输入误报成功（回归用例 329） | #313 | 已合 |
| **E2** | Codex 任务隔离：只留手机工具、不读用户的 Codex 配置、版本太旧就拒绝（D23） | #321 | 用户 2026-12-08 定了范围，已实现 |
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

iPhone（iPhone16,2，iOS 27.2.1，USB）在 `f46f48a` 上的结果：`run.py` 170 次、`scenarios.py --lock --url` 77 项全部通过。耗时和 `173306a` 基本持平，输入文字的中位数从 3.44 秒变成 3.69 秒。「点标签后立刻按 Home」40 轮没有卡住，#312 之前 40 轮卡 11 轮；「不点标签直接按 Home」40 轮里有 1 轮花了 8.86 秒（见第六节）。

macOS（arm64，Darwin 27.2.0，未装 `ffmpeg`）+ iPhone（iPhone19,7，iOS 27.2.1）在 `d4c484b`（`v0.3.8`）上的全量回归结果（2026-12-07）：

- **离线与宿主端**：`cargo fmt`（16 crates）、`cargo clippy --all-targets --all-features -D warnings`、`cargo doc`（含私有项 `-D warnings`）、`cargo test --workspace --all-features --locked`（1,121 passed / 0 failed）、`tests/viewer/*.test.mjs`（59/59）、`tests/check_regression_cases.py`（330 cases / 670 names / 0 missing）、`tests/device/test_*.py`（22/22）、`tests/terminal.py`（PTY）、`tests/viewer/smoke.mjs`（无头 Chrome 7/7）、`packaging/test_installer.py`（18/18）全部通过。
- **USB 原生控制（iOS 27）**：`run.py --repeat 3`（51/51，51.9 s）、`scenarios.py --lock --url`（77/77，413.8 s）、`tasks.py` HTTP `/mcp` + Viewer（94/94，47.4 s，含 macOS `libproc` 409 自控拦截）、`tasks.py` stdio + `restart`（75/75，48.4 s，确认 #274 重启标为 `interrupted`）、#312 按 Home 压测（点标签+Home 15 轮中位 1.07 s / 最慢 1.10 s；直接 Home 15 轮中位 1.05 s / 最慢 1.14 s，0 错）、Viewer 认证/v3 Cookie/CSRF/只读令牌/SSE/重复 feed 409、HTTP MCP 跨 `viewer restart` 自动重连、#306 空 `HOME` 路径隔离、#257 英文切换、`kill -9` 异常重启自感知与残留屏幕流清理、开发者工具 `iphone_crash_reports` / `iphone_app_logs` 均通过（`#51 iphone_web_targets` 因手机未开 Safari 网页检查器未测）。
- **USB WDA 后端（`ICTL_IOS_BACKEND=wda` + `IPHONE_CONTROL_VIEWER_CODEC=videotoolbox`）**：`resign --force`（`rsa 0.10` / `apple-codesign`）签名安装、后台拉起（3.9 s 就绪）与守护进程重启 0.75 s 无损接管、`run.py --repeat 3`（51/51，34.3 s）、`scenarios.py --lock --url`（77/77，445.9 s，5 次 WDA 逐位自动解锁 11.0–11.4 s）、`tasks.py` HTTP `/mcp` + `restart`（98/98，56.2 s）、`/stream` MJPEG、双标签并发 VideoToolbox 硬件 H.264（39 fps、`viewer` CPU 0.7%，无 `ffmpeg`）均通过。
- **纯 Wi-Fi 原生控制**：`run.py --repeat 3`（51/51，61.4 s）、`scenarios.py --lock --url`（77/77，455.7 s，含 3 次 Wi-Fi 自动解锁 13.2–14.2 s）、`tasks.py` HTTP `/mcp` + Viewer（94/94，56.3 s）、双标签并发 Wi-Fi 原生 HEVC、#282 飞行模式静默断网、#295/#297 日志与清理、#298 离线 `wifi on` 提示、`ICTL_WIFI_DISCOVERY=self` 自研 Bonjour 发现（1.77 s 发现、3.86 s 就绪、`run.py` 17/17，21.5 s）及 Wi-Fi → USB 热切回（0.61 s）均通过。三条路径全程 `daemon.log` / `viewer.log` 零 `WARN`、零 `ERROR`（拔线与断网瞬间的预期 HID 未确认告警除外）。

真机清单状态如下：

| # | 项目 | 状态 | 要验什么 / 实测结果 |
|---|---|---|---|
| 1 | A2 断网（#282） | **已通过** | iPhone19,7 / macOS：Wi-Fi 飞行模式静默断网后立即进 `Phone not connected`、30 s 记 `Phone offline`，`Tunnel::close` 未卡主循环，守护进程 PID 存活且未触发 600 s 看门狗重启（另见第六节 `usbmuxd` 重发现记录） |
| 2 | 横竖屏旋转（#285） | **部分通过** | 已通过 `/api/swipe` 携带过期 `view` 令牌被拒（`ok: false`）；物理横竖屏旋转后的新点击落点准确度与拖拽中释放待补测 |
| 3 | WDA 后台拉起（#286） | **已通过** | iPhone19,7 显式 `ICTL_IOS_BACKEND=wda`：3.9 s 后台拉起（无 XCTest 会话），`service restart` 后 0.75 s 无损接管；2026-12-12 iPad11,1（iPadOS 26.7.3）USB 后台拉起（无 XCTest 会话）与守护进程重启 3.3–4.1 s 无损接管、拔线切纯 Wi-Fi 7.5 s 后台拉起均通过 |
| 4 | C2 画面（#287） | **已通过** | 2026-12-12 iPad11,1（WDA/MJPEG → Linux 宿主机 VAAPI H.264）：满码率 `/video` 1097 kbps（`ffmpeg` CPU 均 0.9% / 峰 2.0%）、弱网 653 kbps（均 0.7% / 峰 1.6%），20 KB/s 慢链路秒表 25 s 停止后 0.46 s 收尾，延迟与 CPU 均表现良好 |
| 5 | C1 多页面（#287） | 未测 | 局域网上开两个浏览器标签，把一个短暂切到后台，确认恢复是即时的（本机已验双路并发 HEVC / VideoToolbox 共享广播，局域网真浏览器切后台待测） |
| 6 | jktcp `v0.1.8-2` / `v0.1.8-3` | **部分通过** | iPhone（USB/Wi-Fi 原生与 WDA）与 iPad11,1（USB/纯 Wi-Fi WDA 含 `v0.1.8-3` 半关闭，2026-12-12）两台真机全量回归均已通过，0 WARN/ERROR；手工抓包核对仍未做 |
| 7 | idevice `v0.1.68-6` / `v0.1.68-7` | **已通过** | iPhone（USB/Wi-Fi 原生与 WDA）及 iPad11,1（USB/纯 Wi-Fi WDA，2026-12-12）两台真机全量回归均已通过 |
| 8 | D-c1 性能（#294） | **已通过** | iPhone19,7（WDA + VideoToolbox，无 ffmpeg）双标签 39 fps 滚动时 `viewer` CPU 0.7%；2026-12-12 iPad11,1（WDA MJPEG relay → VAAPI H.264）滚动满码率 `ffmpeg` CPU 均 0.9%、弱网 0.7%、20 KB/s 慢链路 0.3%，均无卡顿或积压 |
| 9 | D-c1 settle（#294） | **已通过** | `-skip_loop_filter all` 仅作用于 iOS 27 原生 HEVC 缩略图解码（`feed_settle.rs`）；2026-12-11 在装有 `ffmpeg 8.1.1` 的 Linux 宿主机上对 iPhone16,2（USB + 纯 Wi-Fi）完成全套 `run.py`（300+ 次）与 `scenarios.py --lock --url`（81/81），视觉 `settle` 全部正常收敛 |
| 10 | D-c1 冻结修复（#294） | **已通过** | iPhone19,7（WDA + VideoToolbox）：发 `/api/video/ack` 进入流控后主动丢弃后续 ack 并按 Home 切静屏，距末次 ack 约 3 s（`REPORTS_STALE`）后服务端准时冲刷全部 77 帧至静屏，未冻结在倒数第二帧 |

弱网模式和画面码率（已自测通过，`d4c484b` / iPhone19,7，双向顺序各跑一次排除首帧突发）：
- USB 原生 HEVC（`src=device`）：正常 → 弱网 `3731 → 709 kbps`；弱网 → 正常 `1447 → 1747 kbps`。
- Wi-Fi 原生 HEVC（`src=device`）：正常 → 弱网 `3294 → 1055 kbps`；弱网 → 正常 `1726 → 2390 kbps`。
- WDA + macOS VideoToolbox H.264（`/video`）：正常 → 弱网 `17989 → 11665 kbps`；弱网 → 正常 `12013 → 16646 kbps`。

## 六、已知遗留项

- **按 Home 偶发一次 8.86 秒**。2026-12-07 在 `f46f48a` 上「打开时钟、不点标签、直接按 Home」40 轮里出现 1 次，按键最终返回，没有重启 `axauditd`，info 日志里没有记录。随后开着调试日志把同一组重跑 200 轮，没有复现（最慢 1.69 秒）。在 `d4c484b`（iPhone19,7）上复测 30 轮同样未复现（最慢 1.14 秒）。2026-12-08 查到慢在哪一步：重连无障碍服务时端口连接没有应答，等满 8 秒才重建隧道；在真机上让它无应答一次，耗时同样是 8.86 秒。已把这一步的时限缩短到 3 秒（实测 3.87 秒），并在重建时记日志（#323，回归用例 336）。手机为什么没有应答仍不明。
- **macOS 上 USB → Wi-Fi 拔线首连命中 60 秒退避（实测 68.4 秒恢复）**。2026-12-07 在 `d4c484b`（macOS + iPhone19,7）上拔掉 USB 后 10 ms，`native_online` 立即经 `usbmuxd` 的 Wi-Fi 连接建隧道报 `Developer disk image: idevice: device socket io failed`（此时无线通道尚未就绪），随后命中 `machine.rs` 的通用初始退避 `BACKOFF_START = 60s`，68.4 s 后下一轮巡检一次就绪。已修（#322，回归用例 334）：刚换链路时先短间隔重试；macOS 真机待复测。
- **macOS 默认 `usbmuxd` 在手机断网恢复 Wi-Fi 后未自动重列 Wi-Fi 端点**。同一实测中，手机开飞行模式约 15 秒再恢复 Wi-Fi 后，局域网 Bonjour（`_apple-mobdev2._tcp`）已正常广播，但 macOS 默认 `ICTL_WIFI_DISCOVERY=auto`（`usbmuxd`）超过 3 分钟未重新列出 Wi-Fi 设备（插回 USB 重启后仍仅见 `USB`）；切到自研 Bonjour 发现 `ICTL_WIFI_DISCOVERY=self` 后 1.77 s 即找回设备、3.86 s 就绪。

除了以上三条、上面没做完的批次和真机清单未测项，目前没有别的遗留项。原先记在这里的几条分别由 #303（测试时序、`CheckState` 写盘、`serve` 循环的测试、临时目录清理）和 idevice #11（23 个编译不过的 doctest，CI 现在会跑）解决。

## 七、环境与流程约束

开发和 review 两边都踩过，写在这里省得再踩：

- **主机没有 Rust**，编译和跑测试都在 `ictl-rust:bookworm`（1.89，自带 clippy）里，配 `ictl-cargo-cache` / `ictl-cargo-git` 卷；容器里跑测试要给可写 `HOME`，否则 `ictl-daemon` 有 5 个用例报 Permission denied。CI 用的是 Rust 1.99.1，推送前用它跑 clippy。
- **不要 `cargo fmt --all`**：会重排 `vendor/`；按 CI 的做法逐个包 `-p` 格式化。
- 本机 `curl` 必须写死 `--noproxy '127.0.0.1,localhost'` 并加引号。曾因 `*` 被 shell 展开，把 owner 令牌经 `HTTP_PROXY` 发到外部域名。
- 看日志**别对整行 `grep error`**：URL 和设备名里都有 owner 名 `derrors`。判 CI 任务用 `gh pr checks N --json name,bucket`。
- `git fetch origin pull/N/head:refs/pr/N` **不加 `+` 时，非快进更新会被静默拒绝**。对端 force-push 后必须用 `+refs/pull/N/head:refs/pr/N`，并和 `gh pr view N --json headRefOid` 对一遍，否则会评审到旧 head。
- 两个 fork 的 PR 要带 `-R Derrors/idevice` / `-R Derrors/jktcp`，否则 `gh` 会去上游仓库解析编号。
- 本机不装发布版，用 `ictl-deploy.sh` 部署 `origin/main`，每次合并后都跑。手机锁着时重启守护进程建不起隧道：先预编译、再经 MCP 按 Home 解锁、再部署。
