# 架构

## 1. 总览

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/arch-system-dark.svg">
    <img src="images/arch-system-light.svg" alt="系统进程模型与通信架构：AI 客户端、控制台、task run 与命令行经 Unix Socket 汇入独占设备的守护进程，再经系统 usbmuxd 与 CoreDeviceProxy 用户态隧道连接 iPhone/iPad" width="100%">
  </picture>
</p>

和早期脚本工具集（`iphone-control-toolkit`）的根本区别：toolkit 每条 HID 命令都要重新建一次隧道（3～5 秒），WDA 端口转发需要单独进程，各工具各建各的隧道。本项目采用**守护进程独占设备**架构：隧道、HID 会话（含显示媒体流）、无障碍会话与 WDA 会话均由守护进程常驻复用；MCP 与命令行只是薄客户端。

## 2. 进程模型

| 进程 | 生命周期 | 职责 |
|---|---|---|
| `iphone-control daemon` | 常驻，作为用户服务运行（macOS 为 launchd，Linux 为 systemd 用户服务，Windows 11 实验性支持为任务计划程序经隐藏 `service run` 包装 + Job Object 守护，见 [D29](decisions.md#d29实验性支持-windows平台差异收在-ictl-fs-和-ictl-protocolipc-两处2026-12-20)；由 `install.sh`、`install.ps1`、`service install`、`brew services` 或 `.deb` 装好），也可前台运行 | 唯一与设备通信的进程。维护设备状态机，独占隧道与设备会话，提供本地控制接口 |
| `iphone-control mcp` | 每个 agent 会话一个 | MCP stdio 服务，将工具调用转为守护进程请求；`--url` 时转为把 stdio 桥接到另一台机器控制台的 `/mcp`（`mcp_bridge.rs`，遇 HTTP 404 会话过期自动单飞重建会话并重放） |
| `iphone-control viewer` | 显式开启，可装为独立后台服务（`service viewer install`） | 基于 `ictl-viewer`（`hyper` HTTP/1.1）的控制台网页、`/api/events` SSE 实时状态推送与同端口 HTTP MCP（`/mcp`，6 小时会话保活）；强制令牌登录（浏览器仅签发并接受服务端校验 30 天有效期的 `v3` Cookie，历史无过期 `v1`/`v2` Cookie 已按 [D26](decisions.md#d26彻底删除-03x-降级写入兼容代码与无过期-v1v2-控制台-cookie同时保留升级单向安全迁移2026-12-09) 移除，Bearer 内部会话标识已解耦），`--lan` 时按首字节分流 HTTPS 并动态刷新本机网卡 IPv4；负责经 `ictl-video` 提供实时画面编码/共享转码、前端零拷贝游标分帧（`web/js/video-framer.js`）与内建 AI 任务编排 |
| `iphone-control task run` | 每个外部 AI 任务一个 | 开任务、以连接持有租约、在独立进程组里运行命令（`apps/iphone-control/src/task.rs` 复用 `ictl-fs/src/procgroup.rs`）；`--url` 时经远端控制台执行（`remote.rs`） |
| `usbmuxd` | 系统服务（Linux 发行版包由 udev 拉起，macOS 内置，Windows 为「Apple 设备」/ iTunes 服务 `127.0.0.1:27015`）；守护进程不启停它 | GPL-3.0 独立进程（Linux），不链接；提供 USB 设备列表、`Listen` 热插拔事件流与端口复用 |
| `iphone-control`（无子命令）、`setup`、`service`、`doctor`、`sign` 等 | 一次性 | 首次运行引导（`guide.rs`）、服务管理与运维命令。除 `completions` 外启动时自动加载 `~/.config/iphone-control/env`（Windows 为 `%USERPROFILE%\.config\iphone-control\env`，已有环境变量优先） |

### 多实例

一台设备一个守护进程（[D19](decisions.md#d19一台主机同时控制多台设备每台设备一个守护进程多实例2026-11-29)、[multi-instance-plan.md](dev/multi-instance-plan.md)）。命令行、服务、MCP 在读设置之前按 `--instance`/`IPHONE_CONTROL_INSTANCE` 找到实例（登记、解析与共享路径统一在 `ictl-protocol::instance`，守护进程侧通过 `ictl-daemon/src/registry.rs` 的 `Registry` 控制器以 `FreshScan` / `CachedScan` 类型区分「必须实时扫盘」与 racy-mtime 缓存读），命名实例的 socket、数据目录、设备、端口、ID 只取自登记。共用的东西在数据根（默认实例的数据目录）：账号目录（账号锁、凭据代次，`ictl-sign/src/account.rs`）、密码和停用记录、设备租约（`lease.rs`）、后台 WDA 的接管记录（`adopt.rs`）、控制台令牌和证书包。设备的租约由单锁控制器 `Claimer`（`claim.rs`）统一管理重试与句柄取消；不持设备锁做事的拿计数/令牌闸门准入凭据（`admission.rs` 的 `Gate`，含不可逆停机标记），`select` 换台经 RAII `SwitchGuard` 与 `SelectLock`/`SelectInnerGuard`（`core/locks.rs`）按 `switch.rs` 的 8 步走（交接排空期释放 `select_latch`，排空后复核 generation）；每日会话检查由领导实例做（`supervise/session.rs`）；有命名实例时升级经 `crates/ictl-update`（`fleet.rs`）一起处理所有实例，且严格校验每个服务的停止与拉起结果。控制台 `/api/daemon` 与 `/api/devices` 通过类型化 DTO（`DaemonSnapshot`）向页面暴露 `claimed_by`、`elsewhere`、`no_auto` 与 `no_switch`，多实例下自动标注占用实例并禁用冲突切换。

### 本地控制接口与网络边界

控制接口由 `ictl_protocol::ipc` 统一封装：Unix 上使用权限 `0600` 的 Unix socket（普通用户默认 `$XDG_RUNTIME_DIR/iphone-control/ctl.sock`，macOS 等无该变量时在数据目录下；root 为 `/run/iphone-control/ctl.sock`），Windows 上使用按路径 SHA-256 命名的命名管道，配置仅允许当前用户/SYSTEM/管理员访问的受保护 ACL（`ictl_fs::win_acl`）并在客户端连接后校验管道属主（[D29](decisions.md#d29实验性支持-windows平台差异收在-ictl-fs-和-ictl-protocolipc-两处2026-12-20)）。线上采用 JSON 行协议（`ictl_protocol::line::CappedLineReader` 限长防内存放大；流式画面与任务事件在同一连接上转为二进制帧或行流）。请求/响应类型与客户端在 `ictl-protocol`，供 MCP、CLI 与控制台共用：

- **默认零监听端口**：不对外开放 TCP 端口。WDA 启动时都带 `USE_IP`，8100/9100 不监听手机的局域网地址：经 USB 时是 `127.0.0.1`（`ictl_wda::runner::WDA_BIND_IP`），经 `idevice` provider 走 usbmuxd 直连；经 Wi-Fi 时是 CoreDevice 隧道里手机一侧的地址，经这条经认证的隧道连（D20）。手机连着 Wi-Fi 时局域网都访问不到它。
- **可选端口均显式开启并加固**：
  - `wda-bridge`：显式开启，仅绑 `127.0.0.1`，校验回环 `Host` 防 DNS rebinding（无认证，本机任意用户可连，用完即停）。
  - `viewer`：默认仅绑 `127.0.0.1`，所有 HTTP 访问（含本机，防反向代理伪装本地）均须登录令牌；校验 `Host`、`Origin`、JSON `Content-Type` 与 `Sec-Fetch-Site`，且动作附带页面所跟设备的 UDID；`--lan` 仅放行回环与私网/链路本地/Tailscale（`100.64/10`）来源并启用 HTTPS（详情见 [task-control.md](task-control.md#7-远程控制面与局域网访问) 与 [D3](decisions.md#d3wda-不在本机监听端口)）。

### 实时画面管线与流控

除 `wda-bridge` 外，只有守护进程直接连接手机；控制台的实时画面统一由守护进程转发，按设备系统与浏览器解码能力自动选路与回退：

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/arch-video-pipeline-dark.svg">
    <img src="images/arch-video-pipeline-light.svg" alt="控制台实时视频管线与自适应流控原理图：iOS 27+ 手机硬件 HEVC 直通或转码 H.264，iOS 17–26 WDA 单路 MJPEG 共享去重后由 VideoToolbox 或 ffmpeg 编为 H.264，辅以 100ms 端到端 ACK 流控" width="100%">
  </picture>
</p>

| 路线 | 适用场景 | 传输与编码细节 | 流控与弱网模式 |
|---|---|---|---|
| **手机硬件 HEVC 直通**（`/video?src=device`） | iOS 27+ 且浏览器支持 WebCodecs HEVC（macOS Chrome / Safari） | `ictl-device/media.rs` 用单层帧级 `VideoPipeline + Assembler`（已于阶段 5B 确认保留并补齐 RFC 7798 边界单测，见 [stage-5b-protocol-comparison.md](dev/archive/stage-5b-protocol-comparison.md)）还原 Annex-B、补全参数集（VPS/SPS/PPS）并回传 RTCP（帧确认 / 50ms RCTL / 1s RR / 按需 PLI+FIR）；`screen.rs` 通过 `ScreenStream`（写流加 30 秒无进展超时）广播给多页并由 `RotationWatcher` 共享每秒一次方向采样；前端经 `web/js/video-framer.js` 零拷贝游标分帧、裁掉 16px 对齐边并按方向转正 | 落后时丢非关键帧并按指数退避节流请求新关键帧（防单页持续落后打断共享编码器）；弱网模式与手机重协商上限（6 → 2 Mbit/s，同机共享） |
| **手机 HEVC → H.264 转码**（`/video`） | iOS 27+ 但浏览器不支持 HEVC（Firefox / 多数 Linux Chrome） | `ictl-video/transcode.rs`（`HevcHub`）按 `(UDID, 弱网档位)` 共享**单路**上游 `ScreenStream` 与单个 `ffmpeg` 转码进程（开启 GPU 硬件 HEVC 解码，异常时自动回退 CPU 解码后再放弃编码器，每帧追加 HEVC AUD 防静止末帧滞留）；新标签页加入或落后标签页追平时直接回放最近 GOP 快速出画；弱网与软编 `x264` 仅将长边缩至 1280px（不再用 `fps=30` 滤镜扣帧），配置消息按 `avcC` SPS 上报真实编码像素尺寸 | 每页独立 `Flow` / `Acks` 拥塞控制，落后时暂缓送帧，追平后优先回放缓存 GOP 并在必要时按需唤醒关键帧；弱网模式在同机弱网档位共享（QP 提高至 26） |
| **WDA MJPEG → 本机 H.264**（`/video`） | iOS 17–26，或显式指定 WDA / H.264 编码器 | 守护进程 `mjpeg.rs` 不持设备锁并在后台任务中经 USB 或 Wi-Fi 隧道透传 WDA 9100；`ictl-video/hub.rs`（`MjpegHub`）每机单路共享并丢弃静止重复帧（防 WDA 多路截图超 80% CPU 被 iOS 杀掉）。macOS 直调原生 VideoToolbox（`ictl-video/vt.rs`，硬件解 JPEG→NV12→avcC，免 ffmpeg）；Linux 经 ffmpeg 按序探测 NVENC → VAAPI → QSV → V4L2 → x264；Windows 经 ffmpeg 按序探测 NVENC → QSV → x264（结果按 ffmpeg 版本与显卡/平台候选指纹键持久化缓存于 `video-encoder.json`，启动异步探测期间 `/video` 等待或回 `503 Retry-After: 1`，就绪后由 `/api/events` SSE 通知前端自动从 MJPEG 升回 H.264；FLV 即时出帧 + 画面静止 50 ms 后延迟补帧（[D21](decisions.md#d21mjpeg-编码补帧改为静止-50-ms-后再触发以约一帧运动延迟换编码开销2026-12-06)）+ `sps.rs` 改写零重排避免 Chrome 扣帧） | 浏览器每 100ms 发 `POST /api/video/ack` 上报已读字节（`Flow::in_flight` 上限 512 项防失联客户端泄漏）；落后超 `RTT + 300ms + P90抖动` 或在途超带宽预算时停送新帧、追上只送最新帧（保帧链完整免重发关键帧，末帧确认丢失时超时后自动补刷）；弱网单页 QP 20 → 26 |
| **MJPEG 兜底**（`/stream`） | Linux / Windows 未装 ffmpeg、无可用编码器或旧浏览器不支持 WebCodecs | 复用 `MjpegHub` 去掉静止重复帧，只发最新一帧，帧尾补下一段分隔符与头（满足 Chrome 即时显示） | 链路慢时自动跳帧只发最新图 |

自动回退顺序：**手机 HEVC → 本机编码 H.264 → MJPEG**（服务端 404 或 `isConfigSupported` 为假则不再试该路；启动编码器探测未完成时返回 `503 Retry-After: 1` 而不早退 404，就绪后经 `/api/events` 自动升级；出画面前断开按 30 / 60 / 120 秒退避重试，出画面后重置计数）。

### AI 任务执行模型

任务由守护进程经零设备依赖的 `ictl-tasks` 状态机集中管理（完整设计见 [task-control.md](task-control.md)、[D17](decisions.md#d17任务和租约放进守护进程2026-11-12)）：

- **租约与准入**：`task_open` 的连接即租约，客户端意外断连立即转 `abandoned`；守护进程优雅停机时，`task_stream` 收到 `shutdown` 信号直接退出而不调用 `task.abandon()`（避免误记为 `abandoned`），未结束的任务由下次守护进程启动恢复（`ictl-tasks/src/store.rs:restore`）补写 `done` 并标为 `interrupted`。`ictl-tasks` 以编译期三道 Witness 凭证链收口全部门禁（移除可伪造的公开 `Admission` 枚举，见 [D31](decisions.md#d31ai-任务内-webeval-强制人工确认门禁与编译期-witness-收口2026-12-26)）：常规车道须经 `PendingAdmission` → `ScopeGate` 确认才签发 `TaskPermit`；任务内 `Request::WebEval` 走独立 `PendingPageEvalGate` → `ApprovedPageEval::verify` → `PageEvalPermit`（无论是否限定 `--app`，先选页再单次弹窗并在批准后复核页面身份防 TOCTOU）；触控动作须经穷尽式 `sensitive_check`（`ictl-tasks/src/sensitive.rs`，受默认开启的 `IPHONE_CONTROL_GUARD_SENSITIVE` 门控）→ `PendingSensitive` → `SensitivePermit` 后方可执行。`Daemon::handle` 在排队拿锁前先过 `Tasks::admit`，拿锁后再经 `TaskQueueCheck` 二次核对。任务绑定创建时的设备 UDID；非 `Running` 时任务动作挂起等待，其余客户端只读（人接管 `Takeover` 期间可操作，交还后要求 Agent 重新观察）；限定 App（`apps`）越界、任务内不可逆的 `UninstallApp`、`WebEval`、命中高危按钮与 `iphone_confirm` 复用同一套人工确认机制（`ictl-tasks/src/scope.rs`、`sensitive.rs`）；物理键盘直通 `Request::Keys` 仅对人工操作开放，任务内一律拒绝。
- **内建 Runner 与落盘**：控制台 `ictl-viewer/src/agent.rs` 在独立进程组（`ictl-fs::procgroup`）中拉起本地 Claude Code（`--tools ""`、`--strict-mcp-config`、`--disable-slash-commands`，并在 `--settings` 中禁用用户/插件 hooks、自动记忆与 Chrome 集成，同时保留用户的登录与服务商配置，见 [D27](decisions.md#d27控制台交给-claude-code-的任务禁用用户插件-hooks技能命令与自动记忆同时保留用户的登录与服务商配置2026-12-10)）或 Codex（0.160.0 及以上，不读用户的 Codex 配置，关掉命令、文件、网页、账号 App、插件、hooks、技能和子代理，见 [D23](decisions.md#d23控制台交给-codex-的任务只留手机工具不读用户的-codex-配置2026-12-08)；`default_tools_approval_mode="approve"`，由 `iphone_confirm` 把关）并注入 `IPHONE_CONTROL_TASK_TOKEN`；停止任务时等待整个进程组退出并限时排空 stderr（行长上限 1 MiB）。事件追加落盘到 `tasks/<id>.jsonl`（最多 50 个任务，单任务上限 16,384 条或 16 MiB，满额后仍保底写首条 `task` 与终态 `done`）；重放采用「持锁拍快照 + 放锁 `spawn_blocking` 读精确前缀」，不阻塞主循环。

### 并发模型与锁隔离

主循环全部运行在单线程 `tokio::task::LocalSet` 中（详见 `crates/ictl-daemon/src/core.rs` 顶注；`plume_core` 签名、图像缩放编码、锁屏密码文件读取、TLS/令牌加载等阻塞 I/O 与计算均已放入 `spawn_blocking`，事件日志 `EventLog` 采用内存环形缓冲 + 后台异步文件写入线程，避免慢磁盘阻塞主循环）。守护进程内部将高内聚并发边界拆分为独立控制器：`Registry`（`registry.rs`）、`Claimer`（`claim.rs`）、`RotationWatcher`（`screen.rs`）、计数/令牌闸门 `admission::Gate`（`admission.rs`）、统一停机管理 `BackgroundTasks`（`bg.rs`，以 `CancellationToken` + `JoinSet` 显式区分「停机立即 abort」「有界排空通知」与「有意分离重签」三类后台任务）。内部可变状态 `Inner`（`crates/ictl-daemon/src/core.rs`）按领域拆分为 `Persisted`、`PerDevice`、`ConnectionState`（`core/conn.rs` 用编译期证人方法封装 `device`/`lease`/`generation`/`revoke` 耦合转移）、`SessionState`（含 `HidState`）、`SessionCaches` 与 `UpkeepState`（子模块为 `core/{conn,locks,dispatch,persist,unlock}.rs`），配合 `SelectLock`/`SelectInnerGuard` 强制 `select_latch -> inner` 锁序、`SwitchGuard` RAII 与交接排空期释 `select_latch`（`drain_for_handoff`），以及 `state.json` 读错禁回写与损坏原子备份 `.corrupt`，保证状态切换与取消安全。2026-11 评估过迁移多线程 runtime，但 rustc 对跨 `await` 泛型高阶生命周期的 `Send` 推断存在局限，会连带波及 `ictl-ax` / `ictl-device`，且实测单线程并未拖慢实时视频转发，因此保持单线程 `LocalSet` 并通过精细车道隔离保证低延迟：

| 请求 / 任务类型（`core/dispatch.rs`） | 锁策略 | 保护与兜底机制 |
|---|---|---|
| `status`、`devices` 快照读取 | **无锁**（读取 `watch` 通道快照） | 长操作期间秒级响应 |
| 屏幕视频流（`ScreenStream` / `MjpegStream`）、任务事件流 | **不持设备锁** | 画面转发与事件回放不受慢操作阻塞 |
| `iphone_web_targets`、`iphone_web_eval` | **独立 Web Inspector 锁**（在交互式 `check_scope` 等待前先释放准入 `Pass`） | 慢网页 JS 与确认等待均不挡点击、截图与设备切换 |
| `iphone_install_app`、卸载、崩溃报告（`Lane::Apart`） | **不持设备锁**（通过 `Derrors/idevice` 唯一 `PublicStaging` 文件名支持并发安装，无全局互斥锁） | 耗时的 lockdown/AFC 传输不挡界面读写 |
| `doctor`（`Lane::Doctor`） | **先无锁查本机，再持设备锁查手机** | usbmuxd / Apple ID / ffmpeg 检查不占设备锁 |
| WDA 启动/原生准备、7 天重签、Apple ID 会话检查 | **后台异步 / 三段式**（持锁取参 → 无锁耗时 → 持锁回写） | 启动与重签期间 HID 后备与只读查询仍可用 |
| 10 秒定期巡检 | **`try_lock`** | 设备正忙直接跳过本轮，不排队抢锁 |
| 点击、滑动、输入、读树、截图等手机操作 | **串行设备锁** | 改变状态的请求排队超 30 秒直接放弃；调用方断连立即取消；停止信号 `biased` 优先回收 |
| 极端卡死兜底（`watchdog.rs`） | **独立 OS 线程（每 30 秒巡检）** | 约 600 秒无任何巡检或请求完成则主动退出交由服务管理器重启，并经 `run-state.json` 在下次启动自感知推送告警 |

## 3. 守护进程状态机

状态定义在 `crates/ictl-daemon/src/machine.rs`（`DeviceState`），推进在 `supervise.rs`。同一时间只控制一台设备（[D11](decisions.md#d11接多台设备时同一时间只控制一台)），优先级为 `IPHONE_UDID` > `select` 持久化选择 > 自动选；选定的设备离线时停在 `Absent`，绝不静默切换。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/arch-state-machine-dark.svg">
    <img src="images/arch-state-machine-light.svg" alt="守护进程设备状态机与双后端就绪流程图：usbmuxd Listen 即时唤醒与 10 秒巡检驱动连接、配对、开发者模式检查，按 iOS 版本分叉至原生准备流程或 WDA 后台启动流程" width="100%">
  </picture>
</p>

### 原生控制（iOS 27+）运行时细节

iOS 27 及以上默认走 `tools/native/`（详见 [ios27-native.md](dev/ios27-native.md)），不签名、不启动 WDA：

- **读界面**：每次向 `remoteAXService` 以 **64 并发滑动窗口流水线**走一遍前台 App 元素树（类型 4 取前台 → 滑动窗口持续发满在途的类型 5 属性请求并按返回对象配对，上限 400 元素 / 4 秒；`ictl-ax/src/archive.rs` 对热点属性请求复用定长 `bplist00` 模板缓存，`node::text` 具备单遍 ASCII 快路径），WebKit WebContent 元素原样保留屏幕坐标，再叠加读取 SpringBoard 弹窗层（上限 80 元素 / 2 秒，滚动收集时过滤仅状态栏浮层避免冗余重读），直接构造 `ictl_ui::Source`（零 XML 转换）交给 `ictl_ui::Tree::of`，与 WDA 共享查找、遮挡、弹窗与密码栏判定逻辑。`ictl-ax/src/dtx.rs` 在帧读取处严格校验 DTX 帧头（拒绝 `< 16 B` 负载头、`total_length < aux_length`、`total_length` 越界、`fragment_count == 0`、`fragment_id >= fragment_count`，见 [stage-5b-protocol-comparison.md](dev/archive/stage-5b-protocol-comparison.md)），无订阅者时经顶层 bplist 快探测跳过未订阅推送的整树解码并预编码 `"processDataFromHost:"`（PR-4D-3）。手机仅在前台 App 切换时推送树，因此不依赖推送。
- **操作与稳定**：等稳定与 WDA 同样轮询（连续两次树一致且无加载指示器），操作后首次读取前等待 **0.3 秒**（`tools/native/ax.rs` 的 `REACT`）。少元素界面（游戏、地图、动画）进入画面判稳且 HID 屏幕流已开、本机装有 `ffmpeg` 时，由常驻热 `FeedDecoder`（空闲 8 秒自动回收并由 reader 线程完整 reap，帧带 epoch 标记免冷启延迟）直接解码 HEVC 灰度缩略图判稳，不可用时透明回退流式 PNG 解码 + 整数盒滤缩放（`ictl-imaging`）。触控/按键走 HID（另提供 `Request::Keys` 供控制台网页聚焦式物理键盘直通）；输入默认走剪贴板粘贴并自动点「允许粘贴」后还原剪贴板，设了 `IPHONE_CONTROL_TYPE_KEYS`（`us` / `de`）且当前为非组字键盘时优先走 HID 按键直输并读回核对，不匹配时回退改走剪贴板粘贴；App 启停与 URL 走 CoreDevice AppService（目标 App 已在前台时检核弹窗后免重启短路）；锁屏状态问 lockdown（`PasswordProtected`，经热 lockdown 会话查询）；自动解锁经 `ictl_unlock::Screen` 复用同一套规则，读锁屏前先关 HID 会话（媒体流开着时锁屏对无障碍是空的）。无障碍会话归 `Tunnel`，默认空闲 180 秒关闭（且不短于 HID 空闲时间）；连接超时区分传输层异常与手机端无障碍服务卡死——传输层失联重建隧道，手机端 `axauditd` 卡死则重启该进程后重试（#152、#307）。

### 关键恢复与防坑机制

以下每条均来自真实设备长期运行经验：

- **毫秒级热插拔、Wi-Fi 发现与新链快速重试**：守护进程后台维护一条 `usbmuxd` `Listen` 长连接（`ictl-device/watch.rs` + `ictl-daemon/watch.rs`），收到 USB 或网络接入/断开事件立即唤醒巡检（`Daemon::wake`），发现延迟从最多 10 秒降至毫秒级；断连按 1s → 30s 指数退避（稳定存活满 10 秒重置）静默重连，停机时立即取消并释放 socket。Linux 上还为每个守护进程独立运行 Bonjour Wi-Fi 发现实例（`ictl-device/discovery.rs`），使用 RFC 8305 Happy Eyeballs（1.2 秒交错双栈拨号，快失败如 `ECONNREFUSED` 立即切下一候选，最多 4 并发），等待首个 Marco/Polo 心跳成功后再暴露端点；断连统一按 2s → 30s 指数退避并在收到新 mDNS 广播时立刻唤醒，同时通过 `LostReason` 做结构化诊断并在 `IdentityFailed` 时重读配对记录并清除旧可达状态。设备刚连上或刚完成 USB/Wi-Fi 换线时，若链路尚未就绪，先按 `LINK_RETRY`（`1s → 2s → 4s → 8s → 15s`）短间隔重试（期间保持过渡态、不提前报错），耗尽后再进入 `60s → 300s` 常规退避。同时保留 10 秒定时巡检兜底；列设备连续 3 轮失败才判离线。`doctor` 另核对 sysfs（Linux）或 IORegistry（macOS）的 Apple USB 设备（`05ac`），区分「线没接好」与「usbmuxd 异常」。
- **用户态隧道与关闭预检（无 root）**：基于 CoreDeviceProxy + `Derrors/jktcp`（`v0.1.8-3`，滑动窗口 + RFC 7323 Window Scale + 动态 RTT/RTO + NewReno 快速恢复 + 部分分片 ACK 推进 + 真实 TCP 半关闭 `FinWait1`/`FinWait2` + IPv4/TCP 头边界校验 + 公平轮询批量排空 + 有界 UDP 队列）用户态 TCP 栈，不创建 TUN 网卡。`Tunnel::is_closed()` 封装 `AdapterHandle::is_closed()`，`Daemon::ensure_tunnel()` 每次复用缓存隧道前先预检 `is_closed()`，发现底层驱动已退出即调用 `drop_tunnel` 丢弃并重建，不再让首个调用先撞死隧道超时。重启后首次解锁（BFU）前建隧道报 `PasswordProtected` → `NeedsUnlock`（每 20 秒重试）。WDA 掉线或 usbmuxd 重启时一并丢弃旧隧道，避免复用失效句柄白白退避。
- **Lockdown 热会话复用与三类错误处理（`ictl-device/src/kept.rs`）**：同一 `Device`（含其所有 clone）共享 `Kept::lockdown`（保存已认证 `KeptLockdown { client, legacy }`）与 `Kept::springboard`，默认保活 `KEEP_FOR = 120 s`（由 `close_idle_queries()` 回收；`disconnect_wifi()` 立即清空）。只读查询（`passcode_locked`、`wifi_connections`、Wi-Fi `info`，单次热尝试上限 `KEPT_TRY = 400 ms`）以及经热 lockdown `StartService` RPC 启动的服务（`SpringBoardServices`、`AMFI`、`Misagent`、`CoreDeviceProxy`、`InstallationProxy`、`crashreportmover`/`crashreportcopymobile`、`WebInspector`、`OsTraceRelay`，热 `StartService` RPC 上限 `KEPT_SERVICE_TRY = 1 s`，拿到 `(port, ssl)` 后立即归还健康 lockdown 会话，再在锁外执行服务端口 TCP 连接与服务 TLS 握手，避免慢服务 TLS 如 `webinspectord` 误杀热 lockdown 或触发二次 `StartService`）均复用同一条已认证 lockdown 会话，避免重复 TCP + `StartSession` + TLS 握手。`StartService` 对错误执行三类分类（`classify_kept_service_error`）：
  - **`KeepAndFail`**（`PasswordProtected`、`DeviceLocked`、`DeveloperModeNotEnabled`、`ServiceNotFound`、`InvalidService` 等健康同步设备态拒绝）：刷新时间戳保留热会话，立即报错不重试；
  - **`DropAndFail`**（`DeviceIdentityVerification`、`UnencryptedNetworkService`、`InvalidHostID`、`DeviceNotFound`、配对拒绝等安全/配对/断链错误；服务阶段出现此类错误时同样清空热槽）：立即丢弃热会话并报错，不重试；
  - **`DropAndRetry`**（socket/TLS EOF、`SessionInactive`、`GetProhibited`、超时等）：先丢弃旧会话，再新建一次已认证 lockdown 会话并重试一次。
  明确不进入热复用的路径：USB `info`（须支持未配对设备，绝不入槽）、`pair`、`set_wifi_connections`（写操作固定新建连接）、`heartbeat`（临时发现探测）、`install`（`idevice::utils::installation`）以及 iOS 17–18 经典 `ImageMounter`（`mount_legacy_ddi` 建连前先 `clear_kept_lockdown()`）。当前 USB 与纯 Wi-Fi 复用及 `jktcp v0.1.8-3` 半关闭已在 iPhone（iOS 27.2.1）与 iPad（iPadOS 26.7.3，WDA）两台真机全量回归通过（2026-12-11/12）。
- **HID 会话与残留清理**：HID 会话归 `Tunnel` 所有，默认空闲 120 秒关闭（可通过 `IPHONE_CONTROL_HID_IDLE_SECS` 调整），重开约 0.5 秒。关闭时必须先停媒体流再断隧道，否则手机灵动岛常驻「正在被查看」且不自动锁屏。若上次守护进程异常退出遗留 `hid-open/<UDID>` 标记，新进程就绪后自动开关一次 HID 清理手机状态（`hidmark.rs`）。
- **开发者镜像（DDI）**：每次就绪前先 `installed_ddi()`（已挂载约 1 秒），未挂载再执行个性化 + TSS 挂载；iOS 17–26 经 lockdown `mobile_image_mounter` 挂经典个性化镜像（`ddi/personalized/`）；iOS 26 已挂着任一种镜像就直接用，经典镜像挂不上再装 cryptex 镜像（#406）。默认缓存连续 3 次**挂载**失败才清缓存重下（隧道失败不计入）；设了 `ICTL_DDI_DIR` 则不下载也不删除用户目录。
- **后台 WDA 接管、懒恢复与卡死恢复（[D18](decisions.md#d18守护进程总在后台启动-wda去掉-ictl_wda_detached2026-11-15)）**：守护进程总在后台启动 WDA（CoreDevice appservice，不接 stdio；USB 设 `USE_IP=127.0.0.1`，Wi-Fi 设隧道内地址），不持有 XCTest 会话，并在 `wda-adopt/<UDID>.json` 记录各设备的后台 WDA PID 与监听地址（不再双写 `state.json`；升级时启动急切迁移旧 `state.json` 中的 `detached_*` 记录至 `wda-adopt/`）。守护进程重启或切换设备切回时优先 15 秒内接管原进程（秒级恢复）；`service stop` / `uninstall` 时主动结束它。连续轮询与动作间对 WDA 空闲等待设置采用 `DeferredRestore` 懒恢复（下一次需要默认语义或短暂空闲时才补发还原，遇瞬时失败保留脏标可重试），省去重复 `/appium/settings` 往返；运行时除检查 `/status`（连续 3 次失败算掉线）外，还会通过 `xctest_stalled` 探测 XCTest 卡死并自动重启。
- **UI 自动化密码框识别**：重启后首次启用 UI 自动化若弹出「为 XCTest 输入 iPhone 密码」，通过手机系统日志流（`idevice::os_trace_relay`）识别 `testmanagerd` 关键字进入 `NeedsAutomationPin` 并推送一次通知；之后每 5 秒重试一次（每次等 25 秒），恢复后推送 `WdaRecovered`。

## 4. 模块划分

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/arch-crate-deps-dark.svg">
    <img src="images/arch-crate-deps-light.svg" alt="Workspace 19 个 Crate 分层与依赖关系图" width="100%">
  </picture>
</p>

| Crate | 职责 | 关键内部依赖 |
|---|---|---|
| `ictl-types` | 跨 crate 共享纯值类型（零 I/O，仅依赖 `serde`）：`Link`、`DeviceInfo` 与设备型号表（`models.rs`）、唯一一份 `ScreenSize`、`DisplayGeometry`、`ImageRegion`、`ImageGeometry` | 无 |
| `ictl-fs` | 原子写入（写临时文件 + `fsync` + 改名 + 目录 `fsync`）、Unix `0600`/`0700` 权限目录与无符号链接跟随辅助（`unixfs`）及 Windows 受保护 ACL（`win_acl`，仅当前用户/SYSTEM/管理员）、跨进程文件锁（Unix `flock` / Windows `LockFileEx` 锁文件尾外单字节）与进程树回收（POSIX `procgroup` / Windows `procgroup_win` `taskkill /T`），见 [D29](decisions.md#d29实验性支持-windows平台差异收在-ictl-fs-和-ictl-protocolipc-两处2026-12-20) | 无 |
| `ictl-l10n` | 界面与日志双语基础层：`tr!` / `trf!` / `log_tr!` / `log_trf!` 宏，及同时保留中英双语、渲染时按读取方语言选择的 `Text`（`text!` / `textf!`，见 [D12](decisions.md#d12代码内嵌中英双语文字默认跟随系统语言)） | 无 |
| `ictl-webinspector` | Web Inspector 服务（`com.apple.webinspector`）客户端：支持复用已开流（`open_stream`）、列出可调试网页与 WebView、执行 JS（支持 `Target` 域与旧版直发，Promise 走 `Runtime.awaitPromise`） | 无 |
| `ictl-ui` | 统一界面元素树（`Source` / `Tree`，原生与 WDA 共用）、按文本查找、遮挡检测、系统弹窗与密码栏判定；四向旋转（`Rotation`）与坐标换算（复用 `ictl-types::ScreenSize`） | `ictl-l10n`、`ictl-types` |
| `ictl-imaging` | 截图逐行流式 PNG 解码（含 16-bit RGBA `STRIP_16`）、整数 2×/3×/4× 快速盒滤缩放、局部放大与几何计算、JPEG 编码、画面变化 48×104 灰度缩略图；隔离重编译依赖 `image` / `png`，向外部仅暴露不透明 `DecodedImage` | `ictl-l10n`、`ictl-types` |
| `ictl-protocol` | 控制接口 `Request`（含 `Request::Keys` / `KeyChord`）/ `Response` / `Outcome` / `Data` / `ScreenMsg`、强类型扁平 IPC 请求信封（`envelope.rs`）、类型化快照 DTO（`DaemonSnapshot`、`PersistedView`）、跨平台本地传输层（`ipc.rs`：Unix socket + Windows SHA-256 命名管道与属主校验，D29）、限长行读取器（`line.rs` `CappedLineReader`）、客户端与任务流（`client.rs`）、多实例共享路径与登记类型（`instance.rs`）、维护锁（`maintenance.rs`）、默认路径与可注入解析（`paths.rs` / `PathEnv`）、常量时间比较（`constant_time_eq`）、环境变量总表（含 `TYPE_KEYS` 等）与文档对账单测（`env.rs`） | `ictl-fs`、`ictl-l10n`、`ictl-types` |
| `ictl-tasks` | 零设备依赖的 AI 任务状态机与编译期 Witness 安全边界（[D31](decisions.md#d31ai-任务内-webeval-强制人工确认门禁与编译期-witness-收口2026-12-26)）：`Tasks`/`Task` 租约与三道 Witness 准入链（`PendingAdmission`/`TaskPermit`、`PendingPageEvalGate`/`PageEvalPermit`、`PendingSensitive`/`SensitivePermit`）、动作范围与任务内无条件 `UninstallApp`/`WebEval` 确认（`scope.rs`）、高危按钮启发式守卫（`sensitive.rs`）、防自批父进程树校验（私有 `procs.rs`）、有界有序 JSONL 落盘与重启恢复（`store.rs`）、独立错误类型 `TaskError` | `ictl-l10n`、`ictl-protocol` |
| `ictl-ax` | iOS 27+ `remoteAXService` DTX 会话：握手、严格 DTX 帧头校验（5B）、未订阅推送顶层 bplist 快跳过与预编码 `processDataFromHost:`、热点定长 `bplist00` 请求模板缓存（`archive.rs`）、64 并发滑动窗口流水线走树，直接输出 `ictl_ui::Source`（`node.rs`，零 XML + `node::text` 快路径） | `ictl-ui` |
| `ictl-sign` | Apple ID 登录（含 2FA）、会话与账号锁（`account.rs`）、设备注册、App ID 与描述文件、`.app`/`.ipa` 签名（含 `.xctest` 修复）、签后自检、Anisette / 苹果服务瞬断分类与退避重试、远端 Anisette 严格 TLS 校验与独立可选 `ICTL_ANISETTE_CA`（不放宽苹果官方端点，基于 `vendor/` 下的 `plume_core`/`plume_store`/`omnisette` 及按 D25 特性裁剪后的 `apple-codesign`） | `ictl-fs`、`ictl-l10n` |
| `ictl-unlock` | 锁屏密码键盘定位、逐位输入核对、第 2 位前原子落盘这台设备的停用记录（`disable.rs`：按设备、加锁、旧版标记一次性升级迁移，按 D26 不再双写旧版影子），纯 `Screen` trait 抽象（不依赖 `ictl-wda`，由 `ictl-wda` 与 `ictl-daemon` 分别实现） | `ictl-fs`、`ictl-l10n`、`ictl-ui` |
| `ictl-mcp` | MCP 服务（18 核心 + 6 可选开发者工具 + 任务内 `iphone_confirm`，支持 `then` 回读与 `secret: true` 任务日志脱敏），同时提供 stdio 与给控制台复用的 Streamable HTTP（`http_service` + `binding.rs`，6 小时会话保活、LRU 上限与跨重启设备防误点持久化 `PrincipalStore`）；完全不依赖设备与守护进程 crate | `ictl-fs`、`ictl-l10n`、`ictl-protocol` |
| `ictl-video` | 控制台实时视频管线与共用 ffmpeg 原语：`HevcHub`（按 `(UDID, low)` 共享单路 HEVC → H.264 转码 + GPU 解码 + GOP 回放 + SPS 真实尺寸上报）、`device.rs`（手机 HEVC 直通）、`MjpegHub`（单路去重）与 `mjpeg.rs`、原生 macOS VideoToolbox（`vt/`）、ffmpeg 探测与 `video-encoder.json` 驱动键缓存（`ffmpeg.rs`，含 Linux VAAPI/NVENC/QSV/V4L2 与 Windows NVENC/QSV/x264，50 ms 静止补帧）、共用管道子进程壳与限长 stderr 排空（`process.rs`）、裸 HEVC AUD 写帧（`hevc.rs`）、`sps.rs` 零重排改写、`flv.rs`、`Flow` / `Acks` 拥塞流控（`lib.rs`） | `ictl-fs`、`ictl-l10n`、`ictl-protocol` |
| `ictl-update` | 签名自更新（Ed25519 校验、事务日志替换、60 秒健康回退；Windows 改名替换与 `recovery.exe` 恢复）、多实例协同升级（`fleet.rs`）、Homebrew / `.deb` 托管渠道分发、Windows 任务计划程序与隐藏 `service run` 包装（`task_win`，D29）与服务严格重校验；`clap` 门控在可选 `cli` 特性下 | `ictl-fs`、`ictl-l10n`、`ictl-protocol` |
| `ictl-device` | usbmuxd 枚举与 `Listen` 热插拔流（`watch.rs`）、主机 USB 探测（`host_usb.rs`）、Linux Bonjour Wi-Fi 发现与 Happy Eyeballs 心跳保活（`discovery.rs`）、配对与固定公钥 TLS、120 秒热 `Kept::lockdown`（`start_service_stream` + 三类错误分类）与 `Kept::springboard`（`kept.rs`）、CoreDeviceProxy 隧道（`Derrors/idevice v0.1.69-1` + `Derrors/jktcp v0.1.8-4`，暴露 `Tunnel::is_closed()`）、DDI（`ddi.rs`）、屏幕几何（`display.rs`）、HID 与按键（`hid.rs`）、截图、单层帧级 HEVC 媒体流（`media.rs`）、App 管理（`apps.rs`，含 32 个系统 App 英/简/繁别名与 `hidden` 过滤）、`os_trace_relay` 日志（`logs.rs`）、崩溃报告 | `ictl-ax`、`ictl-l10n`、`ictl-types`、`ictl-ui`、`ictl-webinspector` |
| `ictl-wda` | 后台 WDA 启动/接管（USB 回环 / Wi-Fi 隧道）与密码框识别、WDA HTTP 客户端（区分写前/写后失败防误重放、`DeferredRestore` 懒恢复）、XML `/source` 解析为 `ictl_ui::Tree`、WDA 侧 `ictl_unlock::Screen` 实现（`unlock.rs`） | `ictl-device`、`ictl-l10n`、`ictl-ui`、`ictl-unlock` |
| `ictl-viewer` | 控制台服务端与前端（`hyper` HTTP/1.1、`server`/`head`/`io`/`routes`/`api`/`actions`（含 `POST /api/keys` 物理键盘直通与 `KeyChord`/`expect_udid` 校验）/`stream`/`pipe`/`auth`（仅 `v3` 30 天 Cookie，Bearer `AuthProof` 解耦）/`lan`/`tls`（本机持久根 CA `ca.pem`/`cert.pem` + 动态叶子 SAN 热重签 `bundle.pem`，[D32](decisions.md#d32控制台局域网-https-采用本机持久根-ca--动态叶子-san并清退旧版降级双写文件2026-12-26)）/`mcp`/`peer`/`events`/`agent`（Codex D23 + Claude Code D27 隔离）、`web/` 含零拷贝 `video-framer.js` 与 iOS 27+ 聚焦式物理键盘直通由 `build.rs` 构建期拼装）；`clap` 门控在可选 `cli` 特性下；提供 `/api/events` SSE 推送、动态 LAN IP 刷新、后台编码器预热与多实例设备视图 | `ictl-fs`、`ictl-l10n`、`ictl-mcp`、`ictl-protocol`、`ictl-update`、`ictl-video` |
| `ictl-daemon` | 常驻守护进程核心：`core.rs` 与 `core/{conn,locks,dispatch,persist,unlock}`（`Inner` 6 个领域结构体 + 证人状态转移 + `SelectLock` 锁序守卫 + 统一路由 `Daemon::route` + `ensure_tunnel` `is_closed()` 预检）、`registry`/`claim`/`bg`（`BackgroundTasks` + `CancellationToken`）/`admission`（计数令牌闸门）/`switch`（`SwitchGuard`）、`supervise/{native,wda,resign,session}`、`watch`、`watchdog`、`lease`、`adopt`、`eventlog`（异步写盘）、`tools/{observe,feed_settle,input/*,keys,launch,scroll,native/*}`、`screen`（`RotationWatcher` + 30 s 写超时）、`mjpeg`、`hidmark`、`devtools`、`web`、`devices`、`doctor`（含 `doctor/redact.rs` 默认脱敏）、`notify` | `ictl-ax`、`ictl-device`、`ictl-fs`、`ictl-imaging`、`ictl-l10n`、`ictl-protocol`、`ictl-sign`、`ictl-tasks`、`ictl-ui`、`ictl-unlock`、`ictl-video`、`ictl-wda`、`ictl-webinspector` |
| `apps/iphone-control` | 单一可执行 CLI 入口：`guide`、`setup`、`service`（含 Windows 隐藏 `service run` 包装）、`daemon`、`mcp` / `mcp_bridge`、`status`、`doctor`（默认脱敏，`--raw` 输出原文）、`account`、`bridge`、`task` / `remote`、`instance`、`viewer`、`update`、`completions` 及可选 `debug-cmds` 特性（仅 `debug-cmds` 启用 `ictl-ax` / `ictl-wda`） | `ictl-daemon`、`ictl-device`、`ictl-fs`、`ictl-l10n`、`ictl-mcp`、`ictl-protocol`、`ictl-sign`、`ictl-update`、`ictl-viewer`（可选 `ictl-ax`、`ictl-wda`） |

## 5. 截图与坐标

- **点坐标（pt）**：全链路统一使用逻辑点坐标（随屏幕方向变化），与整屏截图的像素一一对应。点尺寸在 WDA 路线取自 `/wda/screen`，原生路线取自读界面时前台 App 的元素框，并在就绪时按 UDID 持久化到 `state.json`。均不可得时依次回退到本机该设备记录 → 环境变量 `SCREEN_W`/`SCREEN_H` → 报错（绝不硬编码 430×932）。
- **HID 归一化换算**：先按当前方向转回竖放坐标（`Rotation::to_portrait`），再映射至 `0..65535`。每次 HID 触摸前核对方向：原生路线与 WDA 不可用时的 HID 后备路线（iOS 27+）均优先经 lockdown 热连接问 SpringBoard（约 7 ms，精准区分四向，免截图）；仅在 SpringBoard 未返回方向时回退截图校验横竖，并要求 30 秒内方向一致，否则拒绝盲点。
- **截图与局部放大**：WDA 路线优先 `/screenshot`（约 0.4s），原生与 HID 后备走 CoreDevice `screencaptureservice`（约 0.5s）。局部放大直接从原分辨率截图裁切，长边 `< 600` 放大至 600、`> 1200` 缩至 1200，并返回缩放倍数与坐标换算式（三位有效数字）。

## 6. 数据与秘密目录

全部数据存放在同一根目录（普通用户默认 `$XDG_DATA_HOME/iphone-control` 或 `~/.local/share/iphone-control`，Linux 与 macOS 一致；Windows 为 `%USERPROFILE%\.local\share\iphone-control`；root 为 `/var/lib/iphone-control`），根目录权限 `0700`（Windows 上为仅限当前用户、SYSTEM 与管理员的受保护 ACL，见 D29）：

| 路径 | 内容 | 权限 | 进 git / 发布包 |
|---|---|---|---|
| `account/` | Apple ID 会话令牌、开发签名私钥与证书（仅 WDA 路线） | 0700（私钥 0600） | 否 |
| `ddi/` | 开发者镜像缓存（iOS 17–26 的经典镜像为 `ddi/personalized/`）；设了 `ICTL_DDI_DIR` 时不用此处 | 默认 | **否，不得分发** |
| `wda/` | 签好名的 `WDA-signed.ipa` 与未签名包 `WDA-unsigned.ipa`（首次签名前从 Appium 官方 Release 下载并校验 sha256） | 默认 | 否 |
| `secrets/passcodes/<UDID>` | 各设备独立存放的锁屏密码（仅开启自动解锁时，原子写入；旧版单文件 `secrets/passcode` 在仅连一台设备时认领：先改名为只属于这台的 `.legacy-for-<UDID>`，再硬链接发布，中断后只由这台做完；`secrets/passcodes.lock` 让认领和 `passcode clear --all` 串行） | 0600 | 否 |
| `logs/` | 事件日志 `daemon.log`（超 5 MB 轮转 `.1`）；不再写入旧版 `UNLOCK-DISABLED` 影子文件（仅在从旧版本升级时做一次性迁移并删除） | 默认 | 否 |
| `secrets/unlock-disabled/` | 按设备的自动解锁停用记录 `<UDID>`；`LEGACY` 是旧版本留下、不知道是哪台的停用（每台都停用，`<UDID>.legacy-released` 表示这台已解除；存了锁屏密码的设备都解除、也没有归属不明的旧密码时自动撤掉） | 0700（在 `secrets/` 里） | 否 |
| `state.json` | 最近签名信息（Team ID / Bundle ID / 到期时间）、选定设备、最近就绪设备（`last_udid`）、每台设备竖放屏幕尺寸（`screens`）、上次重签结果（`resign_result`）、Wi-Fi 设备记忆与禁用列表（`wifi_udids` / `wifi_blocked`）、按键策略缓存（`button_ways`）；不再写入旧版 `screen` / `screen_udid` / `last_resign` / `detached_*` 键（升级时加载期单向迁移；后台 WDA 统一存 `wda-adopt/<UDID>.json`） | 0600 | 否 |
| `run-state.json` | 守护进程运行标记（正常退出时清除）、看门狗退出记录及异常重启告警持久化冷却状态（`watchdog.rs`），独立于 `state.json` 与设备锁 | 默认 | 否 |
| `viewer-tokens.json` | 控制台命名登录令牌（名称、权限 `operate`/`view`、令牌） | 0600 | 否 |
| `viewer-tls/` | 控制台局域网 HTTPS 本机持久根 CA（`ca.pem` 与导出的 `cert.pem`）及动态叶子证书链（`bundle.pem`）；运行期网卡新增局域网 IP 时自动热重签叶子 SAN，不再写旧版 `key.pem` / `names.json`（升级时单向迁移后删除） | 0700（`ca.pem`/`bundle.pem` 0600，`cert.pem` 0644） | 否 |
| `mcp-devices.json` | HTTP MCP 令牌指纹最近观察到的设备 UDID（每个实例独立，供控制台重启或会话重建后继续启用跨设备防误点保护） | 0600 | 否 |
| `video-encoder.json` | H.264 硬件编码器探测缓存（按 ffmpeg 路径/版本与显卡驱动键校验，失效或切换编码器时自动重建） | 默认 | 否 |
| `tasks/` | 最近 50 个 AI 任务的 JSONL 事件记录（`<id>.jsonl`）；损坏的任务日志隔离移入 `tasks/corrupt/` 而非静默丢弃 | 默认 | 否 |
| `cli-staging.lock` | 命令行 `push` / `pull` 使用暂存目录 `files/.cli-staging/` 时持有的共享锁（空文件）；能拿到独占锁说明没有传输在进行，才清理残留 | 0600 | 否 |
| `hid-open/<UDID>` | HID 会话开启标记空文件：异常退出遗留时，下次启动自动开关一次 HID 清除「正在被查看」状态 | 默认 | 否 |

配对记录由系统 `usbmuxd` 保管（Linux 在 `/var/lib/lockdown`，macOS 在 `/var/db/lockdown` 与 Finder 共用，Windows 在 `%ProgramData%\Apple\Lockdown` 由「Apple 设备」/ iTunes 维护），不在数据目录内（旧版容器遗留的 `lockdown/` 不再使用）。

**环境变量治理**：守护进程配置全部来自环境变量（`crates/ictl-daemon/src/config.rs`）。全项目所有环境变量集中登记在 `crates/ictl-protocol/src/env.rs`（含已移除配置项 `REMOVED` 表），单测自动对账代码、`website/guide/configuration.md` 与 `packaging/env.example` 三者一致。设置文件 `~/.config/iphone-control/env`（Windows 为 `%USERPROFILE%\.config\iphone-control\env`，`0600` / 受保护 ACL）由向导与 `setup --reconfigure` 维护，后台服务和命令行启动时均加载（已有进程环境变量优先）。残留的非空已移除项在守护进程启动日志与 `doctor` 中给出温和提示而不报错。

## 7. 重签、瞬断容错与通知

- **定时维护（仅 WDA 设备，`supervise::wda_upkeep`）**：每 `RESIGN_CHECK_HOURS`（默认 6 小时）检查一次当前控制设备的描述文件，剩余 `< RESIGN_MIN_DAYS`（默认 2 天）才重签；手机重连或切设备后 1 分钟内补查一次。另每 24 小时校验一次 Apple ID 会话。正在控制的设备走原生控制时两项均跳过；未连设备但装过 WDA 时照常校验会话。
- **Anisette / 苹果服务端瞬断容错（#224）**：`vendor/omnisette` 增加 15s 连接 / 30s 请求超时并消除服务端异常导致的 `panic!` 与 WebSocket 死循环；`ictl-sign` 以 `SignError::Transient` 区分网络/Anisette/408/429/5xx 瞬断与真实会话失效，对 `session()` 与 `login()` 初始拉取 Anisette 做最多 3 次退避重试（`2s → 5s`，单次上限 45s，不重放密码与 2FA）；例行 `check_session` 遇瞬断或总超时仅记日志并将复查缩短为 1 小时，**不误发 `Event::SessionExpired`**。
- **签名证书自愈**：免费团队最多 2 张开发证书，他处新建证书导致旧证书被吊销时，描述文件看似仍有效但 WDA 拒绝启动（`unexpected response`）。守护进程结合离线检查设备 WDA 公钥（`foreign_wda`）与联网检查本机证书在列情况（`own_cert`），任一异常即自动重签该设备（每台 6 小时最多一次）；新建或吊销证书均推送 `cert` 通知并在 `doctor` 展示。
- **通知与去重**：支持 Bark 与 Telegram。设备相关通知标题均带设备名（无名时回退为设备类型，离线取离线前记录）：
  - `resign` / `session`：20 小时内不重复；
  - `pin` / `offline`（含 USB `DeviceOffline` 与 Wi-Fi `WifiOffline` 共用 `offline` 键）：触发一次直至恢复（且仅这两类有恢复通知 `WdaRecovered` / `DeviceOnline`）；
  - `wifi-identity`：Wi-Fi TLS 配对公钥/签名校验失败时立即停用该设备无线控制并推送一次告警（直至 USB 重新配对/授权）；
  - `unlock`：每台设备停用时推一次（停用后这台不再尝试，直到 `unlock-reset`）；
  - `cert`：每次证书变更均推；
  - `task-waiting`：AI 任务的确认（`iphone_confirm`、越界、卸载/安装）30 秒（`ictl_tasks::UNANSWERED_AFTER`）仍没人答复时推一次，每个问题各推一次；期间用户暂停或接管（人在场）则不推。只带任务标题与要做的事，不带确认详情（可能引用要发出去的内容），由 `Tasks::unanswered` 交给守护进程推送；
  - `daemon`（异常退出 / 看门狗重启）：去重状态持久化于 `run-state.json`，30 分钟冷却防崩溃循环刷屏，冷却结束后汇总合并次数与近 1 小时总重启次数。若守护进程异常退出后未被服务管理器拉起或宿主机宕机，仍需宿主机侧外部监控。
