# 性能提升深度分析与实测验证报告（2026-12-27，终审定稿 v3）

> **归档说明（2026-12-29）**：Batch 1–4 全部合入 `main` 并随 v0.6.0 发布，Batch 5（`P1-4`）未过门槛、已放弃。本文只作历史记录，不再更新。
>
> 最后补做的 iPad 复测（iPad11,1，iPadOS 26.7.4，WDA，USB，`main @ b232ac9`）：
> - `#482`：Infuse 冷启动 28 次，中位 `3.42 s`、最长 `4.58 s`（`main @ e055761` 为 `4.04 s`、`5.98 s`），没有出现 7–10 s 长尾；启动后立即点击 0 次丢失。
> - `#484`：「设置 → 通用」里滚动查找并点开 3 次，全部成功。`scroll` 在屏幕正中滑动，iPad 分栏界面只滚右侧详情栏，左侧栏屏幕外的条目找不到；v0.5.5 也是如此。

> **状态说明**：
> - **评审状态**：已完成两轮独立对抗式交叉复审（首轮与二轮复查均由对端会话独立核对 `main @ 523b4aa` 源码并在本机 Radeon 780M 补测横屏帧缓冲、不可硬解 HEVC 回退与 `usbmuxd` 往返延迟），**方向与批次已达成一致，全部 8 项必改与 5 项收紧已逐行核验并吸收至本版（v3）**。
> - **用户审批与开工（2026-12-27）**：用户已亲口批准按终审方案依次推进实施，拍板要点：(1) 批准按 Batch 1 → Batch 5 依次执行；(2) `P0-4` 采用推荐的**选项 A**（保留 `launch_app` 前台预检，冷缓存由 User 优先懒加载提速、`open_url` 与启动后轮询走 `launched_pid` 短路）；(3) 沿用双会话分工（本会话负责开发自测与开 PR，对端会话 `iphone-control-42` 负责独立复审、合并与真机回归）。
> - **代码基线**：`main @ 523b4aa`（`v0.5.5` + 2026-12-25 架构改造阶段 0→8 全部合入 + `#438`/`#439`/`#440`）。
> - **已排除既定完成 / 历史证伪项（不再重复立项）**：
>   - 已落地：`PR-6B / P-2`（视频消息源头预组 `Bytes`）、`PR-6C / P-4a+4b`（`ictl-ax` 内层 `encode_request` 定长模板 + `node::text` ASCII 快路径）、`PR-6D / P-3+P-6b`（`jktcp` 游标化、`idevice` 握手合并 flush、`notify`/`omnisette` 复用 `reqwest::Client`）、`PR-4D-4`（前端零拷贝 `video-framer.js` 与按需秒表定时器）、`PR-2B`（`doctor` 非控 Wi-Fi 探测移出锁、`resolve_app` 负缓存）。
>   - 历史已证伪或有意保留：`PR-6A / P-1`、`P-6a`、`4D-3a`、`4D-3d`、控制面 Unix Socket 长连接复用、`ictl-device/src/kept.rs` `1s/1s` 预算。
> - **验证环境**：Linux 6.18 / AMD Ryzen 7 7840H（16 线程）/ Radeon 780M（`/dev/dri/renderD128` AMD Mesa VAAPI）/ FFmpeg 8.1.1 / Docker `ictl-rust:bookworm`（Rust 1.89 `--release` + 自定义 `GlobalAlloc`）；未操作真机，未验证 Intel VAAPI / NVENC / QSV 硬件。
> - **证据分级**：`[基准实测]`（本地可复现基准数据）、`[日志实测]`（本机守护进程真实运行日志）、`[源码核实]`（双会话对照 `523b4aa` 逐行确认）、`[源码推断]`（基于源码调用链推断）、`[需真机验证]`（落地前须真机实测裁定）。

---

## 一、终审收敛总览

| 编号 | 级别 | 模块 / 路径 | 终审定稿结论 | 证据等级与核实收益 | 风险 / 改动体量 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **P0-1** | **P0** | `ictl-viewer` 视频推流 | **可采纳**：启 `TCP_NODELAY` + `Conn` 透传 `poll_write_vectored`（明文 `writev` 零拷贝、TLS 少一次 `hyper` `Flatten` 拷贝） | `[基准实测]` 强制 Delayed-ACK 上界 P99 **47.87 → 0.26 ms**（单写 **30.31 → 0.44 ms**），消除停帧/小帧尾延迟尖刺 | 极低 / ~15 行 |
| **P0-3** | **P0** | 原生自动解锁 | **分步推进（先计时、守红线）**：先加分段计时；做 **A**（确认 locked 后复用 `els`）与 **B**（`strict=true` 不关 HID + 仅在 `enter_rest` 末次读加短重试并复查 `native_locked()`）；**C**（单对象只确认 `got == n` 成功，其余一律全树复核）与 **D** 各自先真机实验 | `[日志实测][源码核实]` iPhone 原生实测 **12.7–13.1 s**；A 约省 **0.1–0.2 s**，B 省一次误关流及解锁后首击冷开 HID（精确收益待分段计时实测） | 中（涉及解锁防误停用/防重复输错红线） |
| **P0-2** | **P1** | `ictl-video` HEVC→H.264 转码 | **零前端改动，仅限 AMD Mesa VAAPI 全分辨率且 `!old`**：`-hwaccel_output_format vaapi` + `crop=<现有表达式>,scale_vaapi=w=<裁后宽>:h=<裁后高>:format=nv12`，并加 `Encoders` 硬解失败冷却记忆；弱网与 Intel VAAPI / NVENC / QSV 待真机验证后再定 | `[基准实测]` 1320×2868 输出字节一致（17,585 KiB），1290×2796 字节与 SSIM（0.996447）完全一致，横屏 2266×1488 字节一致（3,991,114 B）；CPU **0.81 → 0.21 s（3.86×）**，60fps 实时 **~0.32 → 0.08 核** | 低 / 小中（须补硬解失败退出回退测试） |
| **P0-4** | **P1** | 原生冷缓存 App 启动与解析 | **可采纳（明确适用范围）**：透传 `Tunnel::launch_foreground` 的 `launched_pid` 直接比对前台并写 `dev.bundles`；User 优先懒加载；`native_terminate` 按 User 表是否含 `bundle_id` 判定。注：`launch_app` 仍先走“已在前台”预检（见正文说明两种取舍） | `[源码核实]` `open_url` 冷缓存全程免拉表；用户 App 解析与终止免拉昂贵 System 表 | 极低 / 小 |
| **P1-1** | **P1** | `ictl-wda` `/screenshot` | **可采纳（仅影响 WDA 设备）**：零拷贝切片 + 借用 JSON + `spawn_blocking` Base64 解码；先核实真机 WDA 是否 chunked 再决定是否加 `validate_chunked`；保留 `value.error`、404→`WdaError::Remote` 与 `unanswered` 契约 | `[基准实测]` CL **28.09 → 5.45 ms (5.16×)**、内存 **-53.3%**；Chunked **29.08 → 5.62 ms (5.18×)**、累计分配 **-68.2%**；单线程 `LocalSet` 阻塞 **→ 0 ms** | 低 / 中 |
| **P1-2** | **P1** | `ictl-ax` 400 节点读树 | **仅做轻量版**：TX 一体化定长模板（配全边界逐字节等价单测）+ 零拷贝 `selector`/`Aux` + 按值消费消除 `resultData.cloned()`；**放弃**完整 `Bplist` 直解器 | `[基准实测]` TX **0.733 → 0.005 ms (146×)**、分配 **17,600 → 1**；RX 去 `selector` plist（0.506 ms / 9,600 allocs）+ `Aux` 二次拷贝 + `resultData` 深拷贝 | 低 / 小中 |
| **P1-3** | **P1** | 高频交互工具冗余往返 | **6 条中 1 条放弃（#6）、5 条按终审收敛**：#1 独立参数禁前台重测尺寸；#2 `settle_launched` 升中风险须多 App 冷启验 #13；#3 `alert_checked` 仅限原生/短路且**弹窗查询成功+overlay 完整**；#4 滚动结尾必补 `with_overlays_or` 且核对 label+frame；#5 保留 800ms，改 `sleep(left)` 省中间 5–6 次 RPC 并去 `before.clone()`，醒后重读再点 | `[源码核实]` WDA 截图省 **20–150 ms（静置 60s 省 +950 ms）**；原生启动省重复 `AlertCheck`；8 页滚动省中间页 overlays；粘贴省中间 5–6 次无用 RPC 与整树克隆 | 低–中（#2/#4 需真机回归） |
| **P1-5** | **P1** | 控制台前端与推流隔离 | **部分采纳**：`alpha: false`；rAF 合并（`V.got`/`refreshFrame` 留解码回调，待绘帧自带宽高/旋转，`stopVideo` 关闭待绘帧，`decodeQueueSize` 背压用暂停读流不丢 delta）；`pointerdown`/滚轮重测 rect、悬停和同手势 move 复用缓存；`tasks.js` 合批增量；`GET /` 改存 `Bytes`（ETag 可选不做）；`screen_stream` 移出 `LocalSet` 延后至 `P1-1` 后实测再定 | `[源码核实]` 消除悬停/同手势拖拽高频强制回流与任务 SSE 重放 **150–400 ms** 主线程卡顿；避免后台标签页 rAF 停转误降级与侧栏滑动误点 | 低中 / 中（需浏览器回归） |
| **P1-6** | **P1** | WDA 启动/接管与 DDI | **可采纳（补顺序约束）**：仅确认接管时跳过 `open_log`，需要启动时**必须先完成 `open_log` 再 `launch_in_background`**（不可并发）；合并 DVT 连接；`attach_for_pid` 退避；DDI `valid_manifest` offload | `[源码核实]` 接管省 **200–450 ms**（Wi-Fi）；冷启省双 DVT 与 500ms 粗轮询；消除冷挂载 `LocalSet` 卡顿 | 低 / 中 |
| **P1-4** | **P1（独立实验，已证伪归档）** | 原生整屏截图（HID 已开） | **真机评估未过硬门槛 ③，不开 PR、已删实验分支**：操作后刚变画面有效（18/18 走 HEVC，滑后等 1.5 s 的 6 次整体 `127–148 ms`、滑后立即截 12 次多数 `126–263 ms` 另两次 `576/598 ms`，对比 PNG 约 `360 ms`），但静止画面 iOS 很快不再回应 PLI 导致 50/60 次撞 800 ms 超时回退 PNG（中位反慢 ~3×：`1161–1679 vs 358–880 ms`），且照片页肉眼偏青、横屏 270° 带灵动岛黑块 | `[真机实测]` iPhone16,2 iOS 27.3 USB（`exp/p1-4 @ 2c8b828`）：静屏 5 组中位反慢 ~3×；滑后 18/18 命中（关键帧 19–55 ms）；亮度 SSIM `0.962–0.996` 但照片页 RGB 均差 `-11.4/+3.1/+0.5`（P99=45） | 已归档第三节，待解决 80ms 短等待、偏色与未测边界后再议 |
| **P0-5** | **P2** | `ictl-daemon` 10s 巡检 | **仅留 WDA 两小项**：`unanswered() == 0` 且近 10s 有真实 XCTest 应答（`/status` 不算）时跳 `activeAppInfo`；后台 HTTP 探测对前台让路（仅取消探测不取消整轮 tick，取消不计 `unanswered` 且不把“没采到”传给 `record_display_sample`） | `[基准实测][源码核实]` usbmuxd `ListDevices` 仅 **0.048 ms**；移出锁有 `attach` 竞态故放弃；原生 `tick` 仅 ~7 ms 旋转查询且 5 分钟活体已有 `acting_now` 门控 | 低 / 小 |
| **P2-1** | **P2** | `doctor` 原生模式 | **仅跳过 `refresh_device_profile` 及依赖它的设备描述文件/证书归属行**：保留 Apple ID 登录、Anisette、`own_cert` 与上次重签参考信息（`fails` 原本已由 L627 还原） | `[源码核实]` 原生 `doctor` 省 **0.3–1.0 s**（异常省 10s）且不丢失参考项、不误报跨设备过期 | 极低 / 极小 |

---

## 二、逐项终审技术规格

### P0-1：`ictl-viewer` TCP 启用 `TCP_NODELAY` 与 `Conn::poll_write_vectored` 透传 `[P0 · 可采纳]`

- **代码位置** `[源码核实]`：
  - `crates/ictl-viewer/src/lib.rs:577-586`（`accept` 后仅调用 `enable_tcp_keepalive(&client)`，未设 `set_nodelay(true)`）
  - `crates/ictl-viewer/src/tls.rs:720-741`（`impl AsyncWrite for Conn` 漏透传 `poll_write_vectored` / `is_write_vectored`）
  - 对照：`crates/ictl-viewer/src/io.rs:78-94, 227-237`（外层 `Timed`、`Tapped` 均已透传 vectored write）
- **机制核实**：
  - `tokio-rustls 0.26.6` 服务端 `TlsStream::is_write_vectored()` 恒为 `true`，`poll_write_vectored` 走 `rustls` `write_vectored`。`hyper 1.13.1` 构造连接时按 `io.is_write_vectored()` 选择 `WriteStrategy::Queue`（vectored）或 `WriteStrategy::Flatten`（展平 `memcpy`）。
  - 透传后两种连接均受益：**明文 `TcpStream` 实现真正 `writev` 零拷贝拼接；TLS 连接省去 `hyper` 层一次 `Flatten` 展平拷贝（TLS 加密记录构建本身仍需拷贝）**。
- **基准实测数据** `[基准实测]`（Linux 6.18 loopback TCP，120 帧 @ 60fps，200 B / 2800 B 混合帧，接收端强制开启 Delayed ACK 测延迟上界）：
  ```text
  NODELAY=0 split=1 (Delayed-ACK 上界) | P50= 25.61 ms | P95= 44.74 ms | P99= 47.87 ms | Max= 47.98 ms | >20ms=80/120
  NODELAY=1 split=1 (Delayed-ACK 上界) | P50=  0.13 ms | P95=  0.22 ms | P99=  0.26 ms | Max=  0.28 ms | >20ms=0/120
  NODELAY=0 split=0 (Delayed-ACK 上界) | P50=  9.05 ms | P95= 28.64 ms | P99= 30.31 ms | Max= 31.14 ms | >20ms=40/120
  NODELAY=1 split=0 (Delayed-ACK 上界) | P50=  0.15 ms | P95=  0.23 ms | P99=  0.44 ms | Max=  0.60 ms | >20ms=0/120
  ```
  注：`47.87 ms` / `30.31 ms` 为强制 Delayed ACK 触发时的尾延迟上界，而非所有本地场景的常驻延迟；主要消除 LAN/Wi-Fi、macOS/Windows 浏览器及静屏尾帧进入 Delayed ACK 后的 40–200 ms 延迟尖刺。
- **实施与验收**：`lib.rs:586` 增加 `let _ = client.set_nodelay(true);`；`tls.rs:720-741` 为 `Conn` 补齐 `poll_write_vectored` / `is_write_vectored`。单测验证 `Timed<Tapped<Conn>>` 的 `is_write_vectored() == true`（覆盖 Plain 与 TLS）及 `TCP_NODELAY` 已启用。

---

### P0-3：原生自动解锁耗时削减与安全边界收口 `[P0 · 分步+实测驱动]`

- **代码位置** `[源码核实][日志实测]`：
  - 本机实测日志：iPhone iOS 27.3 原生自动解锁实录 **12.7 s、13.1 s**（更早的 15.6–15.7 s 为 iPad WDA，不混算）。
  - `crates/ictl-unlock/src/lib.rs:343-371`（`reads_cheaply` 循环）与 `493-548`（`enter_rest` 第 2 位起逐位及末位确认）
  - `crates/ictl-daemon/src/tools/native/unlock.rs:149-157, 209-252, 268-279, 328-332`
  - `crates/ictl-daemon/src/core.rs:826`（`HID_REOPEN_GAP = 450ms`）与 `crates/ictl-device/src/hid.rs:426-440`
- **前置步骤（必须先做）**：
  - 在 `tools/native/unlock.rs` 与 `ictl-unlock` 补齐 `tracing::debug!` 分段计时（唤醒上滑、首次读键、每位 `open_hid` / `tap` / `TOUCH_LANDS` / `close_hid` / `passcode_field`、末位确认），先在真机拿到精确分段占比，不凭推算报总收益。
- **分项规格与安全红线**：
  1. **子项 A（可采纳，预估 ~0.1–0.2 s）**：`ictl-unlock/src/lib.rs:343-357` 在 `reads_cheaply()` 循环中保留最后一次读到的 `els`；仍须先确认 `locked`（未锁直接返回 `Unlocked`），确认锁着且 `els` 已含完整键盘+密码栏时直接复用，免去二次 `read_keys()` 与二次刷新 `closed_at`。
  2. **子项 B（可采纳，短重试仅放 `enter_rest` 末次读）**：
     - `NativeScreen::check_lock`（`unlock.rs:268-279`）在 `strict == true` 时仅查 `native_locked()`（~7 ms 热 lockdown），不调用 `read_keys()`、不关 HID，返回 `LockCheck { locked, uncertain: false, tree: None, view: None }`。解锁成功后保持 HID 开启进入 `UNLOCK_SETTLE`，既省去末位等待期的误关流，又让解锁后首击避开冷会话丢键与重新冷开 HID。
     - **严禁把短重试放进共享 `passcode_field()`**（`tap_key` 与 `read_passcode_field` 共用它，放进去会让每位最多多等 3s 并打乱 `key_confirm` 1.5s 判定）。**正确做法**：仅在 `enter_rest:544` 末次判定（刚关 HID 首次读到 `None`）时进行有界短重试直到读到密码栏或超时，**且重试期间顺带复查一次 `check_lock(None, true)` / `native_locked()`**：若此时已解开直接返回 `Verdict::Unlocked`，避免把晚到的成功误判为 `Wrong`。配齐防误停用与晚到解锁单测。
  3. **子项 C（严格防重复输错红线 + 真机实验前置）**：
     - **安全不变量（覆盖第 `2..=len` 全部位）**：在 `enter_rest:503-511` 中，第 `2..len-1` 位只要返回 `got == n - 1` 也会得出 `Verdict::Swallowed(n)` 并撤掉停用记录重试（例：6 位密码按第 5 位被记成两下已凑满提交，若缓存 `ObjectRef` 仍读到旧值 `4`，就会撤掉停用记录把错误密码再输一遍！）。
     - **铁律**：单对象 `ax_element(passcode_ref)` 读（经同一套密码栏类型与数值校验）**只允许用于确认成功（`got == n`）**；**其他任何结果（`got != n`、`None`、读取或解析失败）都必须先走完整全树读复核**，才能得出 `Swallowed` / `NotSubmitted` / 已提交结论；`enter_rest:544` 末次判定始终强制全树读。实施前须先在 iOS 27 真机验证 `ObjectRef` `(pid, id)` 跨 HID 关/开是否稳定。
  4. **子项 D（独立真机实验）**：
     - `hid.rs:433-436` 原顺序 `media::start → 300ms → connect_rsd` 旨在给 `backboardd` 对上媒体流与 HID 设备；提前建连改变了绑定时序。若做懒连 `IndigoHidClient`，须严格保持 `#323` 的「首连经应答确认到达 + 等 `INDIGO_SETTLE` 200 ms」不变量。两项均须真机多轮连测验证后再决定是否合入。
- **结构性大头与新增子项 E（用户 2026-12-27 追加需求：原生解锁合并确认前几位密码，待方案复核与用户确认，排在 Batch 2 分段计时与 A/B 之后单独开 PR `Batch 2b`，确认前不写实现代码）**：
  - **背景**：12.7–13.1 s 的主要耗时来自原生路线每次核对都必须执行完整 HID 启停循环（`TOUCH_LANDS 350ms + close_hid + 锁屏恢复/读树 + HID_REOPEN_GAP 450ms + open_hid(media::start + 300ms + connect)`，6 位密码现行共 5 次中途启停循环）。仅对原生路线（`NativeScreen`）适用；**WDA 路线不启用合并**（WDA 无需启停 HID 媒体流，且历史实测复合手势会漏键，保持逐位确认）。
  - **(a) 合并几位与末位处理**：
    - **末位（`d_len`）永远单独确认**：前 `len - 1` 位始终停留在「未提交」安全区内，任何漏键都能在触发 iOS 密码校验前被拦截；末位单独在确认 `got == len - 1` 后按下，并直接复用 Batch 2 B 的 `check_lock(strict=true)` 不关 HID 确认解锁。
    - **合并位数方案对比（支持任意 `len >= 4`）**：
      - **方案 E-1（推荐）：`d1` 独立探针 + `d2..d(len-1)` 合并 1 段 + `d_len` 末位单独**。
        - 6 位密码：`(d1) → 核对 1 → 写停用记录 → (d2, d3, d4, d5) 同一 HID 会话内连按 → 核对 5 → (d6) 单独按并解锁`（中途 HID 启停从 **5 次降为 2 次**，砍掉 3 次）；
        - 4 位密码：`(d1) → 核对 1 → 写停用记录 → (d2, d3) 连按 → 核对 3 → (d4)`（中途启停从 **3 次降为 2 次**，砍掉 1 次）。
        - 优势：完整保留 `d1` 零风险探针与 `FIRST_DIGIT_ROUNDS = 3` 免费重试语义（`d1` 失败不触碰 `DisableStore`），并在连发前已实证「锁屏键盘已就绪、旋转坐标未偏、本轮 HID 通道可正常送达触摸」。
      - **方案 E-2（激进备选）：`d1..d(len-1)` 全部合并 1 段 + `d_len` 末位单独**。
        - 6 位密码中途启停从 **5 次降为 1 次**（比 E-1 再省 1 次），但必须放弃 `d1` 无损探针，在按第 1 位前就写 `DisableStore` 停用记录，且刚唤醒动画未完时丢键会留下半截残留、立即触发清残留与退回逐位。
      - **结论**：建议采纳 **方案 E-1**（兼顾大头收益与 `d1` 探针防线）。
  - **(b) 「一位被吞 + 另一位记两下」（位数巧合为 `len - 1`、内容错）的降概率措施与兜底**：
    - **触发场景与遗留风险说明**：合并段是在读完 `d1` 密码栏（关 HID）之后重新打开 HID 会话的，因此**段内第 1 键（`d2`）依然面临重开 HID 后丢键的风险**；而同一热 HID 会话内紧随其后的 `d3..d(len-1)` 不再经历关流/重开切换（具体丢键率以 Batch 2 真机统计为准，不凭臆测估算比例）。
    - **连发期降概率措施**：
      1. 绝不合并为复合手势：每位仍发独立完整 `HidSession::tap`（`CONTACT → 50ms → RELEASE`），发完后显式 `touch_arrived()`（`wait_arrived()` 确认 iOS 收到并处理该包）；
      2. **每键均走现有 `live_rotation() + pin.for_tap(now)`**（绝不在连发前只查一次）：防止合并连发期间屏幕旋转导致点到相邻错键（位数对、内容错）；`live_rotation()` 实际耗时先由 Batch 2 分段计时量出；
      3. 保守键间间隔：相邻不同数字间插入 `MERGED_KEY_GAP = 150 ms`，**相邻相同数字（如 `1-1`）放宽至 `220–250 ms`**，防止 iOS 密码键盘动画去抖或误并击；中途任一位写/传输报错立即中止连发，绝不继续发后续位；
      4. 末位连发键 `touch_arrived()` 后照常等满 `TOUCH_LANDS`（350 ms）再 `close_hid`。
    - **兜底红线**：若极端小概率仍撞上「吞一位 + 双记一位」导致位数巧合 `== len - 1`，按下末位 `d_len` 后 iOS 判定错码并清空密码栏至 `0`。`enter_rest` 在 `unlock_confirm` 后查 `check_lock(strict=true)` 仍锁着且末次全树 `passcode_field()` 读到 `0 != len - 1`，必然走 `Verdict::Wrong` → **保留 `DisableStore` 停用记录 + 推 `Event::UnlockDisabled` 通知**。硬上界：最多消耗 **1 次** iOS 错码计数，**绝不二次提交**。
  - **(c) 停用记录（`DisableStore`）处理（严格数学防线：防反复输错 & 明确误停用代价）**：
    - **写盘时机不变**：方案 E-1 在 `d1` 确认 `== 1` 后、发合并段 `d2..d(len-1)` 之前先 `cfg.disabled.disable(...)` 持久化落盘；任何崩溃、断电、网络断连均保留停用标记。
    - **撤盘充要条件（数学推导）**：
      - 按单键最多记两下的模型，合并 `m = len - 2` 键且 `before = 1`、目标 `expected_after = 1 + m = len - 1` 时：若中途触发了一次提交（消耗 `len - 1 = m + 1` 位并归零），整段最多只能产生 `2m` 次登记，提交后最多还能剩 `2m - (m + 1) = m - 1 = expected_after - 2` 位（例如 6 位密码 `before = 1, m = 4, expected_after = 5`：`d2`、`d3` 各记两下，`d4` 凑满 6 位提交归零，`d5` 再记 1 位 → 最终读到 `got == 1`，且全程无需任何一键变慢）。
      - 因此，**仅有 `got == expected_after - 1`（正好少一位，即 `len - 2`，6 位时为 `4`、4 位时为 `2`）能 100% 证明未提交**（触发一次提交并再剩 `len - 2` 位需要至少 `(len - 1) + (len - 2) = 2m + 1` 次登记，在每键最多记两下时不可能发生）。
      - 撤盘规则收紧为：
        1. `Verdict::Unlocked`（`check_lock(strict=true)` 确认已解锁）→ 撤掉；
        2. **合并段明确少一位**：密码栏在 `key_confirm`（1.5 s）轮询内读到 `Some((_, got))` 且**严格满足 `got == expected_after - 1`** → 确定未提交，撤掉停用记录并进入下条 (d) 退回全程逐位确认；
        3. **其他所有异常结果一律按「可能已提交」处理**：包括 **`got <= expected_after - 2`（含少两位、整段未送达 `got == 1`、`got == 0`）、`got >= len`、或轮询超时仍读不到密码栏（且复查 `check_lock(strict=true)` 仍锁着）**，均不按末位，直接进入 `unlock_confirm` 确认；仍锁着则判 `Verdict::Wrong` **保留 `DisableStore` 停用记录**，绝不重试。
    - **防瞬态 `None` 误停用**：合并段后刚关 HID 读密码栏，通过 `key_confirm`（1.5 s）轮询等待锁屏元素恢复，超时仍读到 `None` 时顺带复查 `check_lock(strict=true)` 排除晚到解锁。
    - **明确产品代价（供用户取舍）**：若合并段遭遇整段未送达（`got == 1`）或丢 ≥2 键（`got <= expected_after - 2`），新规则为守住「绝不二次提交错码」红线会**停用自动解锁**（而现行逐位确认遇到丢键可清残留重试 1 次）。需在 **Batch 2 的真机 10 轮 USB + 10 轮 Wi-Fi 测试中统计实际丢键频次与分布**，连同本代价一并交用户拍板。
  - **(d) 位数对不上时退回逐位确认**：
    - **绝不直接补输剩余位**：合并段后若 `got == expected_after - 1`（例如 6 位密码期望 `5` 读到 `4`），无法确定具体哪一位被吞，禁止直接补按下一位。
    - **退回流程**：仅当 `got == expected_after - 1` 且成功撤掉 `DisableStore` 后（撤盘失败直接返回 `UnlockError::Incomplete`），标记本次重试 **`merge_prefix = false`（强制退回逐位确认）**，复用现行 `Attempt::Swallowed` 机制（总重试次数上限仍严格为 **1 次** `SWALLOWED_RETRIES = 1`）：下一轮 `unlock_once` 先用 `clear_residual` 逐位删除全部残留到 `0`，再从第 1 位起**全程按逐位确认完成输入**。若退回逐位后仍失败直接返回 `UnlockError::Incomplete`。
  - **(e) 预计省时、定量门禁与必测用例**：
    - 按单次中途 HID 启停循环理论下限 `1.15 s`、实耗约 `1.5–1.9 s` 估：6 位密码下 **方案 E-1** 砍掉 3 次启停并增加 `3 × 150 ms = 0.45 s` 键间间隔（以及各键 `live_rotation()` 耗时，由 Batch 2 实测），预计净省 **~4.0–5.2 s**（叠加 Batch 2 A/B 后总解锁耗时预计由 ~13 s 压至 **~5.5–7.5 s**）；方案 E-2 预计比 E-1 再省 ~1.3–1.7 s。
    - **定量门禁**：先合入 Batch 2 分段计时并在 iPhone iOS 27 真机（USB + Wi-Fi 各 10 轮）量出真实 `T_cycle`、`live_rotation()` 耗时、`T_total_b2` 与实际丢键率，由用户结合「整段/多键丢键会停用」代价拍板后再实施 Batch 2b，并以 USB 10 轮 + Wi-Fi 10 轮真机实测耗时、退回率与误停用情况验收。
    - **必测单测矩阵（Batch 2b 实施时必补）**：
      1. 段内两键双记提交归零后尾键再记 1 位（6 位密码读到 `got == 1`）→ 必须按可能已提交处理并保留停用记录，绝不撤盘重试；
      2. 少一位（`got == expected_after - 1`）→ 撤盘、清残留并退回全程逐位确认重试（含重试成功与再失败报 `Incomplete`）；
      3. 少两位（`got == expected_after - 2`）→ 按可能已提交处理并保留停用记录，不重试；
      4. 整段没送达（`got == 1`）→ 保留停用记录，不重试；
      5. 一吞一双记巧合凑齐 `len - 1` 后按末位提交错码 → 最多提交 1 次，判 `Wrong` 并保留停用记录，绝不二次提交；
      6. 连发中途报错（含中途旋转校验失败）→ 立即中止连发（不发后续键），保留停用记录并返回 `Uncertain`；
      7. **4 位与 6 位密码**全路径覆盖，且 WDA（不支持合并）保持原有逐位逻辑不变。

---

### P0-2：HEVC → H.264 硬件转码全显存闭环（AMD Mesa VAAPI 全分辨率先行） `[P1 · 已双端验证]`

- **代码位置** `[源码核实]`：`crates/ictl-video/src/ffmpeg.rs:349-413, 497-505, 527-544`（`hevc_args_with`、`gpu_vendor`、`Encoders::stand_in_failed_at`）与 `crates/ictl-video/src/transcode.rs:34, 508-550`（`TRIES`、`next_encoder`）
- **方案（零前端改动）**：
  - 彻底放弃修改前端 `V.crop`。利用 FFmpeg `crop` 滤镜对 VAAPI 硬件帧仅写裁剪元数据、`scale_vaapi` 遵守裁剪框但需显式输出裁后尺寸的特性：
    ```text
    -hwaccel_output_format vaapi
    -vf "crop=w='<W_EXPR>':h='<H_EXPR>':x=0:y=0,scale_vaapi=w='<W_EXPR>':h='<H_EXPR>':format=nv12"
    ```
    （`points == None` 时使用 `-vf "scale_vaapi=format=nv12"`）。
- **本机 AMD Radeon 780M 实测验证** `[基准实测]`：
  - **竖屏全分辨率 1328×2896 → 1320×2868（动态表达式实测）**：输出精确 `1320,2868`，体积 **17,585 KiB vs 17,585 KiB** 一致，CPU **0.81 s → 0.21 s（3.86×）**（60fps 实时约 **0.32 核 → 0.08 核**）；
  - **竖屏 1328×2896 → 1290×2796（洋红补边检裁偏）**：输出字节 **14,247,463 B** 与 SSIM **0.996447** 与现状完全一致，CPU **0.73–0.80 s → 0.19 s**；
  - **横屏帧缓冲 2272×1488 → 2266×1488（iPad 场景）**：新旧做法输出尺寸与字节数（**3,991,114 B**）完全一致；
  - **弱网 590×1280（`downscale=true`）**：CPU 降为 **~0.15 s**（实时 ~1.0 → 0.07 核），但同 QP 26 下体积 **1.05 → 1.78 MB（+69%）**（另一组 1,102 → 2,030 KiB），`mode=hq/fast` 无效，QP 30 可对齐体积但 SSIM 0.9925 → 0.9871，**故弱网暂不改，待真实界面录像评估文字清晰度后再定**；
  - **不可硬解流回退验证（4:2:2 10-bit HEVC）**：现状进程内退回软解 `rc=0`；新做法滤镜显式报错 `rc=218`、零输出，可被 `transcode.rs` 的 `next_encoder` 精确接住。
- **终审补充约束**：
  1. **厂商与版本门控**：仅在 `Kind::Vaapi { node, .. }` 且 `gpu_vendor(node) == Some("0x1002")`（AMD Mesa）、`hw_decode && !downscale && !old` 时启用；Intel VAAPI（若驱动忽略 crop 元数据会静默把补边压进画面且不报错）、旧版 ffmpeg、NVENC 与 QSV 在各自真机验证前保持现状。
  2. **硬解失败冷却记忆**：当前 `next_encoder` 降级到 `hw_decode = false` 只改单个 hub 的 `cmd`，未记入 `Encoders`，导致不支持 HEVC 硬解的机器每次新开 hub 都要重撞 `TRIES = 3` 次失败。需仿照 `Encoders::stand_in_failed_at`（`ffmpeg.rs:541`）增加 `hw_decode_failed_at` 与冷却期，并补齐硬解失败回退重启单测。

---

### P0-4：原生冷缓存 App 启动 `launched_pid` 比对与 User 优先懒加载 `[P1 · 明确范围与取舍]`

- **代码位置** `[源码核实]`：
  - `crates/ictl-device/src/tunnel.rs:543`（`Tunnel::launch_foreground` 已返回 `Result<u64>`）
  - `crates/ictl-daemon/src/tools/launch.rs:17-33, 60-63, 111-120`（`launch_app` 先走 `run_launch_app` → `NativeLaunchOps::frontmost()` → `native_foreground` → `bundle_of_pid`）
  - `crates/ictl-daemon/src/tools/native/app.rs:42-57, 100-110, 133-138, 162-167`
  - `crates/ictl-daemon/src/tools/native/ax.rs:1171-1178`（`resolve_bundle_for_exe`）
- **准确作用范围与方案**：
  1. **透传 `launched_pid` 短路**：保留 `Tunnel::launch_foreground` 返回的 `launched_pid` 至 `run_native_launch`。轮询前台时先走单 RTT `native_frontmost_pid()`，若 `front_pid == launched_pid as i64`，直接判定目标 App 已到前台并写入 `g.dev.bundles.insert(front_pid, bundle_id.to_owned())`；`front_pid != launched_pid`（如隐私说明页、URL 跳转至另一 App）时再走 `bundle_of_pid`。
     - **准确收益口径**：对 **`open_url`**（不走 `run_launch_app` 预检），冷缓存启动全程免拉 App 列表与进程表；对 **`launch_app`**，因 `launch.rs:21-22` 在启动前先执行“已在前台”预检（`native_foreground -> bundle_of_pid`），冷缓存下此处仍会拉进程表与 App 表（按名字启动时 `resolve_app` 也会拉 User 表）。
     - **关于 `launch_app` 预检的可选权衡（请用户在实施前二选一，默认推荐选项 A）**：
       - *选项 A（默认推荐，不增加已前台启动耗时）*：保持 `run_launch_app` 预检逻辑不变，受益于下文 User 优先懒加载（用户 App 在前台免拉 System 表、SpringBoard 在前台免拉任何表），同时 `open_url` 和启动后轮询受益于 `launched_pid` 比对；
       - *选项 B*：预检仅查 `front_pid` 在 `dev.bundles` 的缓存，未命中则直接启动，启动后若 `launched_pid == 启动前的 front_pid` 判为已在前台——冷缓存启动零拉表，但目标 App 恰已在前台时会多等一次 `LAUNCH_QUIET`（860 ms）。
  2. **零 RPC 快路径 + User 优先懒加载**：`native_app_for_url`（先 `app_for_url(url, &[])` 命中 `http`/`https`）与 `resolve_bundle_for_exe`（先 `bundle_of_process(exe, empty)` 命中 SpringBoard）均改为先查 User 表、未命中再懒拉 System 表，完整保留 `had_cached` 与 `REFRESH_COOLDOWN` 冷却语义。
  3. **`native_terminate` 按 User 表是否含 `bundle_id` 判定**：先查 User 表，若目标 `bundle_id` 属于 User 表（无论其当前是否正在运行）即不再拉 System 表，避免结束未运行的用户 App 时白拉 System 表；缓存内部改 `Arc<[AppInfo]>` 免每次命中整表 `.to_vec()` 深拷贝。
- **验收测试（必须在 `launch_app` 顶层测）**：单测覆盖 `Daemon::launch_app` / `run_launch_app` + `run_native_launch` 完整链路（而不仅测 `run_native_launch`），分别验证 `open_url`、SpringBoard 前台 `launch_app`、用户 App 前台 `launch_app` 与未运行用户 App `native_terminate` 的 `fetch_apps` / `processes` 精确调用次数；合入前须 iPhone iOS 27 真机回归。

---

### P1-1：`ictl-wda` 12 MiB `/screenshot` 响应零拷贝借用与 `spawn_blocking` 卸载 `[P1 · 可采纳]`

- **代码位置** `[源码核实]`：`crates/ictl-wda/src/http.rs:371-376, 456-464, 511-525`、`crates/ictl-wda/src/client/session.rs:103-139`、`crates/ictl-wda/src/client/screen.rs:206-221`
- **基准实测数据** `[基准实测]`（`--release` + `GlobalAlloc`，9.0 MiB PNG → 12.0 MiB JSON 响应）：
  ```text
  wda CL CURRENT:      drain + Value + retain + b64    |  28.093 ms/op |  8 allocs |  46,080.7 KiB/op
  wda CL PROTO:        slice + borrow &str + b64       |   5.449 ms/op |  2 allocs |  21,504.1 KiB/op  (5.16x 提速, -53.3% 内存)
  wda CHUNKED CURRENT: 3x dechunk + Value + b64        |  29.082 ms/op | 34 allocs | 131,904.6 KiB/op
  wda CHUNKED PROTO:   2x validate + 1x dechunk + b64  |   5.615 ms/op | 10 allocs |  41,920.0 KiB/op  (5.18x 提速, -68.2% 内存)
  ```
- **实施与契约约束**：
  1. 仅影响 WDA 设备（iOS 17–26 或切回 WDA）；动手前先查真机 WDA `/screenshot` 响应头为 `Content-Length` 还是 `chunked`，再决定是否加 `validate_chunked`。
  2. `http.rs` 新增返回 `(status, body_range, raw)` 切片接口避免 `raw.drain(..split)` 搬移 12 MB；`/screenshot` 专用路径把 JSON 借用反序列化与 Base64 解码整体移入 `spawn_blocking`（与后续 PNG 解码合并，单线程 `LocalSet` 阻塞归零）。
  3. **必保协议契约**（已对照 `session.rs:123-139` 核实）：`/screenshot` 走不带会话的 `get()`，专用路径必须完整保留 `value.error` 错误映射、无 `value.error` 的 `status >= 400`（如旧 runner 404）映射为 `WdaError::Remote { kind: "http", message: status }`，以及 `unanswered` 计数语义，并配齐单测。

---

### P1-2：`ictl-ax` 读树热路径轻量零拷贝优化 `[P1 · 仅做轻量版]`

- **代码位置** `[源码核实]`：`crates/ictl-ax/src/session.rs:129, 556, 618, 992-994, 1188-1191`、`crates/ictl-ax/src/archive.rs:98-119, 625-627`、`crates/ictl-ax/src/dtx.rs:135-155`
- **基准实测数据** `[基准实测]`（400 个逼真 iOS 27 元素节点）：
  ```text
  ax: 400x encode_request (PR-6C 已优化)           |  0.067 ms/op |    400 allocs |    317.6 KiB
  ax: 400x encode_data(&req) [现行漏网!]           |  0.759 ms/op | 17,200 allocs |  3,771.5 KiB
  ax-TX CURRENT: 400x encode_request + encode_data |  0.733 ms/op | 17,600 allocs |  4,089.1 KiB
  ax-TX PROTO:   400x 一体化模板原地写入            |  0.005 ms/op |      1 alloc  |    377.7 KiB  (146x 提速, -99.99% 分配)
  ax: 400x Frame::selector() [现行]                |  0.506 ms/op |  9,600 allocs |  2,657.0 KiB
  ax: idle 1 MiB push read_frame + selector()      |  1.168 ms/op |     46 allocs |  6,151.4 KiB
  ```
- **收敛方案（仅做轻量版，放弃完整 `Bplist` 直解器）**：
  1. **TX 一体化定长模板**：将 `encode_data(encode_request(...))` 缓存为单份外层 `bplist00` 模板，直接原地写入 `write_buf` 并打 `(pid, id, is_app)` 补丁；**必补逐字节等价单测**：断言新模板输出与旧 `encode_data(&encode_request_dynamic(...))` 逐字节相同，覆盖不同 `attrs` 列表（`WALK`/`OVERLAY`/`TYPING_FIELD`/`KEYBOARD_KEY`）及 `pid`/`id` 边界值（负数、`0`、`i64::MAX`、`i64::MAX + 1`、`u64::MAX`）。
  2. **RX 轻量三件套**：(a) `Frame::selector()` 优先用现有 `Bplist` 视图零拷贝读根字符串（失败回退 `plist::Value::from_reader`）；(b) `dtx.rs:136` 直接从 `&p[16..aux_end]` 解析 `AuxValue::Array` 免整块 `.to_vec()` 二次拷贝；(c) `Response::from_obj(o: Obj)` 按值消费彻底消除 `resultData.cloned()`。
  3. **已合入实测结论（PR `#469` / `main @ 071f601`）**：iPhone16,2 iOS 27.3 USB 真机在主屏、时钟、设置、Safari 四个界面各读 25 次，元素列表一致、`run.py` 51/51、`scenarios.py --url` 64/64、0 警告，但**端到端无可见提速**：中位耗时旧 `173 / 148 / 165 / 125 ms` vs 新 `178 / 149 / 165 / 128 ms`，守护进程单次读取 CPU 旧 `19–26 ms` vs 新 `18–26 ms`（处于波动范围内）。**结论**：微基准的 146× 提速在整条真机读屏链路中占比过小，未转化为可见端到端收益，**后续不再为 `ictl-ax` 编解码路径继续投入**。

---

### P1-3：高频交互工具链路的 5 处逻辑冗余（终审定稿） `[P1]`

1. **WDA 截图去冗余 `/orientation` 与前台 950ms `/wda/screen`**（`crates/ictl-daemon/src/tools/mod.rs:648-653, 684-699`、`crates/ictl-daemon/src/supervise.rs:249-269`、`crates/ictl-wda/src/client/screen.rs:28-50`）：
   - **严禁传 `gesture_start = true`**（会跳过 `record_display_sample` 30s 宽限导致清空 `display` 或关 HID）。改为给 `sample_display` 增加独立参数 `allow_size_refresh: bool`（截图路径传 `false` 禁前台 950ms `/wda/screen`），直接复用采样得到的尺寸，尺寸或方向缺失时回退 `self.screen(g)`；缓存命中路径（L648-653）直接复用缓存尺寸与方向，省 **20–150 ms（静置 60s 省 +950 ms）**。须 iPad WDA 真机回归。
2. **WDA `launch_app` 前台轮询加速与弹窗节流（`settle_launched` 关动画冷却已真机证伪撤回）**（`crates/ictl-wda/src/client/actions.rs:211-290`）：
   - **已真机证伪撤回**：`settle_launched` 启用 `begin_polling()`（`NO_COOL_OFF`，`animationCoolOffTimeout = 0`）+ 200ms 步进在 iPad11,1 iOS 26.7.4（USB）Infuse 冷启动实测中虽将中位数从 `4.04 s` 降至 `2.90 s`，但 34 次中有 **8 次出现 7.41–10.33 s 长尾**（含第二次 `/source` 撞上加载中耗时 `8.62 s` 后回 HTTP `404`），而 `main e055761` 28 次最长 `5.98 s`、36 次 `/source` 最长 `2.99 s` 且 0 次非 200。因此 `settle_launched` 恢复 `main` 行为，仅保留 `launch_app` 前 1 秒 `200 ms`（1 秒后 `500 ms`）前台轮询步进与 SpringBoard `alert_text()` 每秒限频。
3. **`LaunchApp` 新增 `alert_checked` 跳过重复 `AlertCheck`**（`crates/ictl-daemon/src/tools/native/app.rs:52-56, 111-113`、`crates/ictl-daemon/src/tools/native/ax.rs:977-984`、`crates/ictl-daemon/src/tools/launch.rs:24`、`crates/ictl-mcp/src/server.rs:903-909`）：
   - **双条件严控**：(a) 仅在**原生路径**与**「已在前台」短路分支**可置 `alert_checked: true`（WDA `launch_app` 到前台后未查弹窗，绝不可置 true）；(b) `DaemonNativeLaunchOps::alert()` 当前用 `.ok().and_then(...)` 吞掉了错误，必须改返回能区分错误的 `Result` 并检查 `screen.overlays_complete && !tree.incomplete`——**仅在查询成功且 overlay 读完整时才置 `alert_checked: true`**，读失败或残缺时置 `false` 交由 MCP 复查。`Outcome::alert_checked` 用 `#[serde(default)]` 保兼容。须 iPhone iOS 27 真机回归。
4. **`tap_element(scroll)` 中间页跳 overlays + 结尾必补 overlays + 单元素核对**（`crates/ictl-daemon/src/tools/input/search.rs:237-263, 493-504`）：
   - 中间滚动页对齐 `scroll.rs:103` 传 `overlays = false`；**强约束**：滚动结束命中目标后**必须补一次 `with_overlays_or`**（绝不能与单元素 `target_at_rest` 组合导致无 overlay 读取而点到系统弹窗底下）。
   - `target_at_rest` 单元素核对时，因列表单元格会复用，必须**同时校验 label/value 与 frame 未变化**，任一不符或读取失败立即回退完整 `self.tree(g, Duration::ZERO)`。`check_tap_target_context` 中隧道与 lockdown 查询 `tokio::join!` 并行。
5. **`native_paste` 粘贴弹窗轮询减冗余 RPC 与去整树克隆**（`crates/ictl-daemon/src/tools/native/hid.rs:1168-1185, 1418-1425`）：
   - 保留 `PROMPT_SHOWN = 800 ms` 实测下限（0.27s/0.76s 点了没反应）；
   - **最小安全改法**：将 L1423 `ops.sleep(Duration::from_millis(150).min(left)).await` 改为 `ops.sleep(left).await`，消掉等待期内 5–6 次无用 overlay RPC 与末尾步进超出，**醒来后 `continue` 回循环顶部重读一次弹窗再点**（防止 800ms 期间弹窗移动或被用户点掉）；同时在 L1172 同前台查 overlay 时去掉 `before.clone()` 整棵 App 树克隆，仅渲染 `overlays` 找粘贴按钮。
6. ~~`Request::Settle` 刷新 `UNLOCK_CACHE_TTL`~~：已放弃（归入第三节）。

---

### P1-5：控制台前端渲染/交互去卡顿与 `GET /` 零拷贝存储 `[P1 · 部分采纳]`

- **代码位置** `[源码核实]`：`crates/ictl-viewer/web/js/{state.js:35, video.js:114-118,171-237, screen.js:22-35,215-240, tasks.js:158-166,494-503}`、`crates/ictl-viewer/src/routes.rs:23-32`、`crates/ictl-viewer/src/server.rs:66`
- **采纳项与安全/防回归约束**：
  1. **Canvas `alpha: false`**：`state.js:35` `cv.getContext('2d', { alpha: false })` 消除不透明视频画面的 alpha 合成（不附未实测百分比估算）。
  2. **WebCodecs rAF 绘制合并 + 暂停读流背压**：
     - `V.got`、`V.frameRotation`、重试计数清零与 `refreshFrame()` **必须留在 `VideoDecoder` 的 `onFrame` 回调中立即执行**（防后台标签页 rAF 停转导致 9s `firstFrameTimer` 误降级到 MJPEG）；
     - 待绘槽位保存 `{ frame, sw, sh, W, H, r }` 自带该帧的宽高与旋转快照，新帧覆盖旧待绘帧时立即调用旧帧 `.close()`，**`stopVideo()` 时同样立即 `.close()` 待绘帧**防 GPU 帧泄漏；
     - `decodeQueueSize` 背压通过**在 `rd.read()` 循环中暂停读取流**（超软上限时等 `V.dec` 消费排出）实现，**严禁丢弃 delta 帧**（会破坏参考帧链导致花屏）。
  3. **`pointermove` 缓存几何（严禁直接用于触摸起点）**：
     - 侧栏开合、外层滚动会让 `stage` 位移而尺寸不变（`ResizeObserver` 不触发），用旧 rect 会点错位置。
     - **铁律**：`pointerdown` 和 `wheel` 手势开始时**必须重新调用 `stage.getBoundingClientRect()` 测量**，同一手势内的后续 `pointermove` 可复用该次测量；悬停圆点（`hoverDot`）使用缓存 rect（由 `ResizeObserver` / `scroll` / `resize` / `pointerenter` 刷新），并用 rAF + CSS `transform` 移动。
  4. **任务 SSE 回放合批与增量更新**：`tasks.js:158-166, 494-503` 将密集 `step`/`note` 事件合并至单次 rAF 渲染，仅增量更新当前活动任务的 `<li>` 而非全量重写 `turnsEl.innerHTML`（消除 30 任务回放时的 150–400 ms 主线程阻塞与视频丢帧）。
  5. **静态页与静屏小项**：`routes.rs:23-32` `GET /` 静态页面（明文与 gzip）改存 `Bytes` 免每次 90 KB 堆克隆；`video.js:237` 静屏 `V.bytes === 0 && V.rate === 0` 时跳过每秒重写 `#feed-text`。（`GET /` ETag 因 `server.rs:66` 统一写 `Cache-Control: no-store` 须做替换逻辑、分明文/gzip ETag 且收益较小，降为可选不做。）
- **延后与放弃项**：`screen_stream` 移出 `LocalSet` 延后至 `P1-1` 落地后实测抖动再定（仅移热循环）；`mjpegTurn` 按帧重绘与 `screen_stream` `write_vectored` 已放弃（归入第三节）。

---

### P1-6：WDA 冷启动/接管冗余建连消除与 DDI 校验卸载 `[P1 · 补顺序约束]`

- **代码位置** `[源码核实]`：`crates/ictl-daemon/src/supervise/wda.rs:286-317, 461-486`、`crates/ictl-device/src/tunnel.rs:502-538`、`crates/ictl-wda/src/runner.rs:440-467`、`crates/ictl-device/src/ddi.rs:152-201`
- **实施与强约束**：
  1. **延迟 `open_log`（严禁与启动并发）**：先检查是否命中 `Detached::Adopted`，仅确认接管时跳过 `open_log`（Wi-Fi 接管省 200–450 ms）；一旦判定需要启动新 WDA，**必须先完成 `open_log(&device)` 再调用 `launch_in_background`**（不可并发，防止漏掉早期「Enable UI Automation」密码框日志）。
  2. `prepare_detached` 在 `known` 为 `None` 或地址不匹配时跳过无用 `t.processes()`；冷启动新 WDA 时在单条 DVT `RemoteServerClient` 连接上复用 `ProcessControlClient` + `DeviceInfoClient` 两个 channel，消除第二次 DVT RSD 握手。
  3. `attach_for_pid` 固定 500ms 步进改为前 3s 100→200→500ms 退避，就绪后 `online()` 跳过同秒重复 `/status`。
  4. `ddi.rs` `valid_manifest` 同步 `plist::Value::from_file` 移入 `spawn_blocking`，消除冷挂载阻塞 `LocalSet`；首次下载 5 个 DDI 文件可并发。

---

### P1-4（独立实验分支，已真机评估未过硬门槛并归档删分支）：HID 已开时原生整屏 `iphone_screenshot` 走 HEVC IDR 直出 `[P1 · 实验评估未过 · 搁置归档]`

- **本机基准** `[基准实测]`：现行 CoreDevice PNG（1290×2796 RGBA16）传输 300–2500 ms + 主机解码/缩放/JPEG **50.27 ms**；本机冷启 `ffmpeg -threads 1` 解 1296×2800 HEVC IDR → PPM RGB24 实测 **49.9 ms**（叠加 Rust 无中间拷贝裁边+缩放+旋转+JPEG 80 约 5 ms；`area+accurate_rnd+full_chroma_int` 缩放到点尺寸 44.2 ms）。
- **实验实现（`exp/p1-4-hevc-idr-screenshot @ 2c8b828`，已按规则删除分支、未开 PR）**：
  - 实现 5 条安全门控：并行 `Tunnel::ax_overlay_clear_within` 防系统弹窗漏显（回归 #112）、`ScreenFrame.pli_gen` + `request_fresh_keyframe()` 精确冷却唤醒防旧帧、单帧 `ffmpeg` 保留完整 HEVC 环路滤波/SAO 输出 `rgb24` PPM + 纯 Rust `0..=63 px` CTU 裁边/整数盒式平均/顺时针旋转、`IPHONE_CONTROL_HEVC_SCREENSHOT=0/1` A/B 开关；离线 752 项单测全过。
- **真机实测结果（2026-12-28，iPhone16,2，iOS 27.3，USB，HID 已开，无控制台观看者）**：
  1. **③ 耗时（硬门槛不通过 — 静止画面反而慢约 3×）**：
     - **静止画面**（每组 12 次、间隔约 0.6 s，开 / 关中位数 ms）：设置 `1168 / 363`、文字页 `1167 / 362`、照片页 `1679 / 880`、维基页 `1161 / 358`、点状态栏后立即截图（画面未变）`1165 / 360`。P95（开 / 关）：设置 `1584 / 797`、文字页 `1178 / 370`、照片页 `1728 / 882`、维基页 `1166 / 364`、点后截图 `1169 / 367`。开启后 60 次中仅 10 次命中 HEVC，50 次因 `no fresh HEVC IDR within 800 ms` 超时后回退 PNG。现象：画面静止后手机再给几个关键帧即停止响应后续 PLI（间隔 1、3、8 s 再要亦无回应；部分需等 350 ms 补发后约 380 ms 才到；未抓包，「手机未发」为推断）。
     - **操作后刚变画面有效**：滑动后立即截 12 次、滑动后等 1.5 s 截 6 次，**18/18 全部走 HEVC**，关键帧 **19–55 ms** 到达；等 1.5 s 的 6 次整体 **127–148 ms**（对比 CoreDevice PNG 约 360 ms），立即截的多数 **126–263 ms**（另有 2 次 576/598 ms 长尾，其中关键帧仅 35/38 ms，慢在别处未深查）。
  2. **① 画质（亮度 SSIM 过线，色彩与横屏细节有问题）**：
     - 亮度 SSIM（同屏去状态栏与底部横条）：设置 `0.9905`、文字页 `0.9870`、照片页 `0.9619`、维基页 `0.9961`；无裁剪错位，小字清晰。
     - **偏色问题**：照片页肉眼可见偏青，平均 RGB 差 `-11.4 / +3.1 / +0.5`，P99 达 `45`（纯亮度 SSIM 未能检出；`ffmpeg` 未指定 BT.601/709 矩阵或 Display P3 色域映射，未进一步验证）。
     - **横屏 270°**：尺寸与方向正确（`932×430`），但 HEVC 画面左侧带灵动岛黑块，CoreDevice PNG 无此黑块；90° 及横屏 SSIM 未测。
  3. **② 回退（测过的全对，部分边界未测）**：控制中心 3/3、通知中心 3/3、主屏 5/5、`region` 3/3 均正确走 PNG；未测真实系统弹窗（「允许粘贴」等）、弱网观看者、HID 未打开（自动解锁先开了 HID）；另缺「无已开全码率 HID 流」回退日志。
  4. **④ 并发**：因 ③ 已不通过未测；测完无残留 `ffmpeg` 进程。
- **裁定与后续重提前置条件**：按约定不开 PR，归档入第三节并删除实验分支。日后若需针对「操作后马上截图」场景重提，至少须先解决 3 点：(1) 将 IDR 等待从 `800 ms` 缩至约 `80 ms`（实测命中全在 55 ms 内，未命中推算仅多花 ~80 ms）或仅限刚变更画面触发；(2) 定位并修复照片页偏青（颜色矩阵 / Display P3 色域）与横屏灵动岛黑块问题；(3) 补齐真实系统弹窗、弱网观看者、HID 未开及控制台并发 20 次连截验证。

---

### P0-5：10 秒巡检 `tick()` WDA 探测瘦身与前台让路 `[P2 · 仅留 WDA 两小项]`

- **代码位置** `[源码核实]`：`crates/ictl-daemon/src/supervise.rs:249-269, 451-466`、`crates/ictl-wda/src/client/session.rs:75-101`
- **裁定依据**：本机实测 `usbmuxd` `ListDevices` 50 次中位仅 **0.048 ms**（max 0.19 ms），`list_endpoints()` 移出锁反而引入 `attach` 旧 `device_id` 拆会话竞态，故放弃移出锁与跳过 `paired()`；原生设备正常每轮仅 ~7 ms 方向查询且 5 分钟活体检查已有 `acting_now(LIVENESS_QUIET)` 门控。
- **保留的 WDA 专项改进与严格约束**：
  1. `WdaClient` 记录最近一次**经 XCTest 成功的请求**单调时间戳（**`/status` 响应绝不更新该时间戳**）：仅当 `w.unanswered() == 0` 且近 10s 内已有真实 XCTest 应答时，跳过本轮 `GET /wda/activeAppInfo`。
  2. 后台 WDA HTTP 探测在前台有排队请求（`self.waiting > 0`）时让路取消：**仅取消 HTTP 探测本身（不取消整个 `tick`）**；被让路取消的探测**绝不计入 `unanswered` 计数**，且**绝不把“没采到”的空结果传给 `record_display_sample`**（防止误清空 `g.dev.display`）。

---

### P2-1：`doctor` 原生模式跳过 `misagent` 与设备侧 WDA 描述文件查询 `[P2 · 精准收口]`

- **代码位置** `[源码核实]`：`crates/ictl-daemon/src/doctor.rs:470-628`
- **准确改法**：`doctor.rs` 原生分支有意保留「Apple ID 与签名（原生控制用不到，仅供参考）」供双机/切回 WDA 用户参考（含 Apple ID 登录、Anisette 状态、`own_cert` 与 `last_resign_text()`），且 L627 已用 `fails = fails_before_signing` 还原计数。因此**不要整段跳过**，改为在 `native == true` 时**仅跳过 `self.refresh_device_profile(g)`（L522–524）以及依赖它的「这台手机上的描述文件 / WDA 证书归属」输出段（L525–592）**——既省去持 `inner` 锁 0.3–1.0 s（异常 10s）的 `misagent` TLS 往返、避免退回旧记录误报跨设备过期，又完整保留登录、Anisette、本机证书与上次重签参考信息。

---

## 三、证伪、放弃与降级项完整留档（避免后续重复提议）

| 候选项 | 代码位置 | 实测 / 源码核实依据 | 裁定 |
| :--- | :--- | :--- | :--- |
| **1. `x264 veryfast → superfast`** | `ictl-video/src/ffmpeg.rs:265` | 180 帧实测 CPU 仅降 **-6.2%**（5.14 → 4.82 s），码率暴涨 **+26.4%**（`ultrafast` **+202.5%**） | **证伪放弃**（弱网负优化） |
| **2. `P0-2` 弱网下发前端 `crop: true` & 弱网 `scale_vaapi` 先行** | `video.js:176-183`、`ffmpeg.rs:364-395` | `crop: true` 存在非整数 `k` 裁偏且破坏横屏 iPad 方向源；弱网 `scale_vaapi` 同 QP 26 体积 **+69%**，提 QP 30 致 SSIM 0.9925 → 0.9871 | **前端 `crop: true` 放弃；弱网 `scale_vaapi` 延后待真机 UI 清晰度评估** |
| **3. `P0-5` `list_endpoints()` 移出锁 & 跳 USB `paired()`** | `ictl-daemon/src/supervise.rs:126,384` | 本机实测 `usbmuxd` `ListDevices` 50 次中位 **0.048 ms**（max 0.19 ms）；移出锁引入 `attach` 旧 `device_id` 拆会话竞态 | **放弃** |
| **4. `P1-2` 完整 `Bplist` 直接解析 `Element`** | `ictl-ax/src/archive.rs` | 400 节点仅再省 ~3 ms（占整次走树 1%–3%），维护第二套等价解析器得不偿失 | **放弃**（仅留轻量版） |
| **5. `P1-3` #6 `Settle` 刷新 `UNLOCK_CACHE_TTL`** | `ictl-daemon/src/tools/mod.rs:39` | 原生仅省 ~7 ms，且需另建“确认未锁屏”依据 | **放弃** |
| **6. `P1-5` `mjpegTurn` 按帧重绘 & `screen_stream` `write_vectored`** | `video.js:65-77`、`screen.rs:667` | multipart `<img>` 无可靠逐帧事件；600 帧拷贝仅 0.145 ms，不值得折腾 `write_vectored` | **放弃** |
| **7. `P2-1` `Persisted::save_async` 改后台队列** | `ictl-daemon/src/core.rs:1338` | `record_screen` 仅在屏幕尺寸变化时写盘，收益近零却增加停机排空复杂度 | **放弃** |
| **8. `ictl-ui` XML 解析 / `Tree::of`** | `ictl-ui/src/{node,parse}.rs` | 最大真实 fixture（79.9 KiB）实测仅 **0.272 ms**（`close_to` 0.003 ms / 0 allocs） | **降级 P3**（顺手清理即可） |
| **9. `ictl-video` `flv::Parser` + `Flow::allowance()`** | `ictl-video/src/{flv,lib}.rs` | 10 秒 60fps（600 帧总量）仅 **0.145 ms** + **0.480 ms**（CPU `< 0.01%`） | **降级 P3** |
| **10. `RequestEnvelope` 双向 `Value` & MCP `CallToolResult::to_value`** | `ictl-protocol/src/envelope.rs`、`ictl-mcp/src/server.rs:776` | 1000 次 Touch 仅 **0.703 ms**；100 次 300 KB 截图 `to_value` 仅 **0.536 ms** | **降级 P3**（`summarize` 直读可顺手修） |
| **11. `ictl-imaging` 边解边 3× 下采样** | `ictl-imaging/src/lib.rs:209-245` | 1290×2796 RGBA16 PNG 仅省 **2.44 ms（4.8%）**，但峰值内存降 **-82.5%**（12.8 → 2.2 MiB） | **降级 P2 内存项** |
| **12. `P1-3` #2 `settle_launched` 启用 `begin_polling()`（`NO_COOL_OFF`）** | `ictl-wda/src/client/actions.rs:264-290` | iPad11,1 iOS 26.7.4 USB 实测 Infuse 冷启动：`main e055761` 28 次中位 `4.04 s`、最长 `5.98 s`（36 次 `/source` 最长 `2.99 s`、0 非 200）；`8924e87` 34 次中 8 次出现 **7.41–10.33 s** 长尾（18 次 `launch_tail.py` 中位 `2.90 s` 但 6 次 `7.41–10.33 s`，抓到第二次 `/source` 在加载期卡 `8.62 s` 后回 `404`） | **真机证伪撤回**（恢复 `main` 的 `settle_launched`，仅保留 `launch_app` 前台轮询退避与弹窗节流） |
| **13. `P1-4` 原生全屏截图走 HEVC IDR 直出（实验分支 `2c8b828`）** | `ictl-device/src/{media,ax}.rs`、`ictl-imaging/src/lib.rs`、`ictl-daemon/src/tools/hevc_shot.rs` | iPhone16,2 iOS 27.3 USB（HID 已开、无观看者）实测：操作后刚变画面有效（滑后立即 12 次 + 等 1.5 s 6 次共 **18/18** 走 HEVC，关键帧 19–55 ms；等 1.5 s 的 6 次整体 `127–148 ms`，立即截 12 次 `126–598 ms`、多数 `126–263 ms` 另有 `576/598 ms` 两次，对比 PNG ~360 ms）；但**静止画面硬门槛 ③ 失败**：5 组×12 次仅 10/60 命中、50/60 撞 `800 ms` 超时回退 PNG，中位反慢 ~3×（设置 `1168/363`、文字 `1167/362`、照片 `1679/880`、维基 `1161/358`、点状态栏未变 `1165/360 ms`），画面静止后手机再给几个关键帧即不再回应 PLI；另亮度 SSIM `0.9619–0.9961` 但照片页肉眼偏青（RGB 均差 `-11.4/+3.1/+0.5`，P99=45），横屏 270° 左侧带灵动岛黑块（PNG 无）；控制中心/通知中心/主屏/`region` 回退全对，真实系统弹窗/弱网/HID 未开/并发观流未测 | **真机评估未过，不开 PR、已删分支归档**（日后若针对「操作后马上截图」重提，须先将等待缩至 ~80 ms、修偏色与灵动岛黑块、补全未测边界） |

---

## 四、终审定稿的落地批次与 PR 拆分（用户 2026-12-27 已批准推进）

> **合并纪律（用户 2026-12-27 确认）**：评审通过且必过项（`rust`、`msrv`、`secrets`、`packages`）全绿即合并，不等 `macos` 等非必过项；合入后若 `macos` 失败另开 PR 修复。

| 批次 | 建议拆分的独立 PR | 包含条目 | 验收与真机回归硬门槛 |
| :--- | :--- | :--- | :--- |
| **Batch 1**（低风险快赢，✅ 全部合入部署） | **PR-1a**（`ictl-viewer`，✅ 已合 `#467` / `cbe7082`）<br>**PR-1b**（原生启动/App 解析，✅ 已合 `#468` / `74e3a74`）<br>**PR-1c**（`ictl-ax` 轻量版，✅ 已合 `#469` / `071f601`）<br>**PR-1d**（其余小项 + 补齐 `#468`/`#469` 5 组测试缺口，✅ 已合 `#470` / `37e8673`） | - **1a**：`P0-1`（`TCP_NODELAY` + `Conn` vectored write）<br>- **1b**：`P0-4`（选项 A：`launched_pid` 比对 + User 优先懒加载 + `native_terminate` 按 User 表判定）+ `P1-3` #3（仅原生/短路且查询成功+overlay 完整置 `alert_checked`）<br>- **1c**：`P1-2` 轻量版（TX 一体化定长模板 + 零拷贝 `selector`/`Aux` + 去 `resultData.cloned()`；真机已验证无可见端到端提速，不再续投）<br>- **1d**：`P1-3` #1（iPad WDA 间隔 4s 连截旧 996ms 尖刺降至最高 275ms，双方向/缓存全过）、#5（iPhone 24/24 正确，中位持平 `2.92/2.61s`）+ `P2-1`（`doctor` `0.48 → 0.40s`）+ `#468`/`#469` 5 组测试缺口（`#470` 另余 5 处测试缺口顺带并入 PR-2 补齐） | 全部 4 个 PR 已通过代码复审、CI 与 iPhone iOS 27.3 / iPad WDA iOS 26.7.4 真机回归并部署上线 |
| **Batch 2**（原生自动解锁基础 PR，✅ 已合 `#472` / `1705c25`） | **PR-2**（原生自动解锁分段计时 + A/B + 补齐 `#470` 5 处测试缺口） | iPhone16,2 iOS 27.3 USB/Wi-Fi 各 10 轮 100% 成功（0 丢键、0 重试、解锁后 HID 保持开启）：总耗时（含 700ms 收尾）USB `10.8 → 10.6 s`、Wi-Fi `11.9 → 11.7 s`；分段中位数（USB/Wi-Fi ms）：`wake_swipe 868/891`、`first_keys 482/507`（21/21 复用成功）、中间每位 `1444/1563`（`open_hid 918/970` + `send 51/51` + `touch_lands 350` + `close_hid 44/51` + `ax 77/112`）、末位 `press 982/1038` + `confirm 302/307`、`live_rotation 0/7`（max `11/18`，0 失败）；`run.py` 51/51、`scenarios --url` 64/64、iPad WDA 解锁 4/4 | 已合入部署；`#472` 存活的 3 处安全/测试缺口并入 PR-2b 一并补齐 |
| **Batch 2b**（原生自动解锁合并前几位，✅ 已合 `#474` / `4361448` 并部署） | **PR-2b**（独立 PR `#474`，不与 Batch 3 混合） | `P0-3` **子项 E**：仅原生路线（WDA 不启用），默认开启并提供 `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS=0` 关闭开关；**方案 E-1**（`d1` 独立探针 + `d2..d(len-1)` 同一 HID 会话连按、每键走 `live_rotation + pin.for_tap`、键间 `150ms`/同数字 `240ms` + 统一核对 `len - 1` + `d_len` 末位单独确认），严格仅 `got == expected_after - 1` 撤盘退回全程逐位确认；并补齐 `#472` 存活测试缺口 | 已合入部署（25/25 变异全抓、全平台 CI 绿）；iPhone16,2 iOS 27.3 USB/Wi-Fi 各 10 轮 20/20 通过（0 退回、0 停用、0 警告）：USB 中位 `10.6 → 7.1 s`（省 3.5 s），Wi-Fi `11.7 → 7.8 s`（省 3.9 s）；开关 `=0` 实测 `10.6/10.7 s`；`run.py` 51/51 |
| **Batch 3**（视频与 WDA 专项，✅ 全部合入部署） | **PR-3a**（VAAPI 全显存，✅ `#475` / `c27fac7`）<br>**PR-3b**（WDA `/screenshot`，✅ `#477` / `b1e00e4`）<br>**PR-3c**（WDA 启动 & DDI，✅ `#479` / `e055761`；另 `#481` / `f01a63a` 修 Windows 单测抖动） | - **3a**：`P0-2`（AMD 780M 实测实时 ffmpeg CPU `34.5–39.4% → 5.4–5.5%`、2207 帧真机录像输出逐字节一致、CPU `9.89 → 1.61 s`）<br>- **3b**：`P1-1`（iPad11,1 USB 实测守护进程 CPU 省 `0.7–8.1 ms/张`，横竖屏 4 次转屏全过）<br>- **3c**：`P1-6`（iPad11,1 USB 接管 10 次 `2.03 → 1.92 s`，单 DVT 启动+读时间 10/10 准确、`1024 → 1001 ms`；冷启动首次触发并准确识别/恢复「Enable UI Automation」密码框，后续 3 次冷启动中位 `2.79 s`（无旧版对照，不作提速口径）；冷启动可能弹框，直接接管不受影响） | 全部 3 个 PR 已通过代码复审、全平台 CI 与本机 780M / iPad WDA 真机回归并部署上线 |
| **Batch 4**（✅ 全部合入部署：PR-4a `#482` / `d62c5f9`；PR-4b `#484` / `861a597`；PR-4c `#486` / `a24f52d` + 变异收尾 `#491` / `de3067c`） | **PR-4a**（✅ 已合 `#482` / `d62c5f9`，iPad 复测已于 2026-12-29 补做）<br>**PR-4b**（✅ 已合 `#484` / `861a597` 并部署，iPad WDA 冒烟已于 2026-12-29 补做）<br>**PR-4c**（✅ 已合 `#486` / `a24f52d` + `#491` / `de3067c` 并部署） | - **4a**：`P1-3` #2（`settle_launched` 关动画冷却在 iPad11,1 Infuse 实测 8/34 触发 7–10s 长尾与 8.62s `/source` 404，已于 `91e324e` 证伪撤回并恢复 `main` 行为；保留 `launch_app` 前 1s 200ms / 1s 后 500ms 前台轮询 + 1s `alert_text` 节流）+ `P0-5` WDA 部分（`unanswered()==0` 且近 10s XCTest 活跃跳 `activeAppInfo` + 前台让路不计 `unanswered`、不传空采样给 `record_display_sample`）+ `fast_stream_applied` 取消重试 + Linux 递归深度 `109→94`<br>- **4b**：`P1-3` #4（iPhone16,2 iOS 27.3 USB「设置」各 10 次中位：下找「隐私与安全」`7.46→6.87 s`、下找「开发者」`9.71→9.07 s`、上找「通用」`7.27→7.03 s`、不滚动直点 `0.21→0.21 s`，日志 0 WARN/ERROR；另记录 main 既有现象：条目停在底部搜索栏边 y=818 时改点 (215,807) 偶发未进页面，后续单排期）+ `#482` 后续 `ictl-wda` `tokio test-util` dev-dep 与 `settle_launched` 匹配树变异单测<br>- **4c**：`P1-5` 前端（`alpha: false`、WebCodecs rAF 合并带帧宽高/旋转且首帧/尺寸变化及 `V.got` 留解码回调、`stopVideo` close 帧、块内 `decodeQueueSize` 背压、静屏跳过 `#feed-text` 重写、`pointerdown`/`wheel` 起点重测 rect + 悬停缓存与 rAF/CSS `transform`、`tasks.js` rAF 合批与单任务 `<li>` 增量替换、`GET /` 改存 `Bytes`）+ `#484` 后续两项（`SingleProbe::Changed` vs `Unreadable` + `ScrollSettleOutcome` 枚举拒绝点旧坐标/无 overlay 树，及 `Tunnel::attach_test_ax` 真实接线变异单测）+ `#491` 收尾删 2 处冗余调用并补 3 组变异单测；无头 Chrome + iPhone16,2 实测：50 次悬停 `getBoundingClientRect 50–53→1`、Chrome 布局事件 `51–53→10–11`、40 步任务同步渲染 `200ms→<1ms`、静屏 `#feed-text` 重写 `9→3–4`、侧栏收展点击 `0px` 偏移（注：单帧绘制耗时 `5.8 vs 6.1ms` 持平，不作帧绘制提速口径） | 全部 4 个 PR（`#482`/`#484`/`#486`/`#491`）已通过独立复审、全平台 CI 与 iPhone16,2 真机 + 无头 Chrome 回归并部署上线；不碰 iPad/WDA（`#482`/`#484` iPad 复测已于 2026-12-29 补做，见文首）；另留意 Windows CI 冒烟偶发 `Timed out waiting for scope selection to update trigger button`（`#486` 后 4 次中失败 2 次，待补诊断） |
| **Batch 5**（独立实验分支，❌ 未过硬门槛已归档） | **实验分支 `exp/p1-4-hevc-idr-screenshot`（`2c8b828`）**<br>（未开 PR，本地/远端分支与 worktree 均已清理） | `P1-4`（HID 已开时 HEVC IDR 直出原生整屏截图）：iPhone16,2 iOS 27.3 USB 实测滑后刚变画面 18/18 命中（关键帧 19–55 ms；等 1.5 s 的 6 次 `127–148 ms`，立即截 12 次 `126–598 ms`、多数 `126–263 ms` 另两次 `576/598 ms`，对比 PNG ~360 ms），但静止画面 50/60 撞 800 ms 超时回退 PNG（中位反慢 ~3×：`1161–1679 vs 358–880 ms`），且照片页偏青、横屏 270° 带灵动岛黑块 | **未过硬门槛 ③，按约定不开 PR、归档入第三节 #13 并删分支**（重提须先缩等待至 ~80 ms、修偏色与横屏黑块、补齐未测边界） |
