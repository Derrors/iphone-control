# iOS 27 上不用 WDA（原生控制）

状态：0.2.7 起，iOS 27 及以上的手机默认走原生控制（#123）；设 `ICTL_IOS_BACKEND=wda` 可切回 WDA，iOS 26 及以下照旧使用 WDA。核心代码在 `crates/ictl-ax`、`crates/ictl-device/src/ax.rs` 和 `crates/ictl-daemon/src/tools/native/`（`ax.rs`、`hid.rs`、`app.rs`、`unlock.rs`），整体架构见[架构](../architecture.md)。早期探索背景见 [WDA 依赖调研](archive/wda-dependency-research.md)。

## 1. 技术原理总览

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="../images/ios27-native-pipeline-dark.svg">
    <img src="../images/ios27-native-pipeline-light.svg" alt="iOS 27+ 原生控制通道与读树原理图：通过 CoreDeviceProxy 用户态隧道调用 remoteAXService、dtuhidd、screencaptureservice、CoreDevice AppService 以及 Lockdown，手机免安装且复用统一元素树与自动解锁" width="100%">
  </picture>
</p>

为什么可以不装 WDA：

- 主机按 Xcode 方式响应 `remoteAXService` 的 DTX 握手（`hostAPIVersion = 7`）后，无需 WDA 也能读取完整元素树（真机验证于 iPhone 15 Pro Max，iOS 27.2.1；早期调研中「无 WDA 读不到」是因为探针未应答握手）。
- 点击、滑动、长按、按键走 CoreDevice HID（iOS 27 的 `dtuhidd`），截图走 `screencaptureservice`，中文输入走剪贴板粘贴 + 自动点「允许粘贴」（#118、#122），App 启停与链接走 `CoreDevice AppService`。读界面打通后，全部工具链路即完整闭环。

**省掉的运维负担**：Apple ID 登录、免费描述文件 7 天重签、证书被吊销、「UI 自动化」重启后手输密码（`NeedsAutomationPin`）、WDA 启动慢（10～60 秒）及 XCTest 卡死。**仍需的前置条件**：USB 配对、开启开发者模式、挂载开发者镜像（DDI）。

## 2. 范围与边界

- **支持范围**：iOS 27 及以上的 iPhone / iPad，**全部 18 + 6 个 MCP 工具**在不装 WDA 的情况下完整可用，输出格式与 Agent 体验保持一致；随时可通过 `ICTL_IOS_BACKEND=wda` 切回 WDA。
- **不涵盖**：iOS 26 及以下（无 `dtuhidd`，继续走 WDA）；不删除 WDA 代码（低版本及切回 WDA 仍完整维护）。当前控制设备走原生时，自动重签与 Apple ID 会话检查均跳过。

## 3. 各能力实现对照（WDA vs 原生）

| 能力 | WDA 路线（iOS 17–26） | 原生路线（iOS 27+ 默认） |
|---|---|---|
| 截图 | `/screenshot`，约 0.4 秒 | CoreDevice `screencaptureservice`（仅接受 `"png"` 格式，实测 iOS 27.2.1 拒绝 `jpeg`/`heic`/`webp` 等），约 0.5 秒；使用流式 PNG 解码与快速整数盒滤缩放（`ictl-imaging`），判稳复用解码后的 RGB8 帧，省去二次 PNG 解码与重复缩略图 |
| 读元素（`list_elements`、`then=elements`、按名点击） | `/source` XML | `remoteAXService` **12 并发滑动窗口流水线**走树：类型 4 取前台 App，再以最多 12 个在途请求持续流水线拉取类型 5 批量属性（`CHILDREN`/`FRAME`/`IDENTIFIER`/`LABEL`/`PLACEHOLDER`/`RAW_VALUE`/`AUTOMATION_TYPE`/`TRAITS`，由 `TRAITS` 派生状态与标签栏选中值，仅在根/`REMOTE_HOST`/`WebView`/`Keyboard` 的 `CHILDREN` 为空时按需回退查 `NAVIGATION_ORDER`；默认单请求超时 4 秒，可经 `IPHONE_CONTROL_AX_TIMEOUT_MS` 调节；上限 400 元素 / 6 秒并随超时联动）。直接拼成 `ictl_ui::Source`（零 XML，#211）交给 `ictl_ui::Tree::of`，复用全部查找、遮挡、弹窗与密码栏逻辑 |
| 跨进程元素（小组件、网页） | `ictl_ui::Tree::of` 换算相对坐标 | traits 标出宿主视图并叠加宿主位置；WebKit WebContent 网页元素已为屏幕坐标，原样放置；另一个进程的弹窗没有宿主（如 App Store「撰写评论」），用命中测试量出偏移（`ictl-ax/src/offset.rs`，#523），量不准就不列 |
| 系统弹窗、通知横幅、权限请求 | `/alert/text`、SpringBoard 树 | 另读 SpringBoard 应用元素（类型 1，带其 PID）：除状态栏外即为遮盖层，上限 80 元素 / 2 秒（滚动收集与常规浮层合并过滤仅状态栏层，避免多余整树重读）；只需查系统弹窗时（`ax_system_alert`）前台为普通 App 则跳过 App 树遍历（App 自有 `UIAlertController` 仍由判稳后的完整树报告） |
| 点击、长按、滑动 | W3C actions | CoreDevice HID（0..65535 归一化坐标）；按名点击使用无障碍提供的点击点；每次触摸经 120 秒热连接向 SpringBoard 实时确认四向屏幕方向 |
| 等界面稳定、界面变化判定 | 轮询 `/source` | 同机制轮询（连续两次树一致且无加载圈）；操作后首次读取前等 **0.3 秒**（`REACT`，已知少元素 App 点击降为 0.1 秒、滑动复用已有读取）。进入画面判稳且 HID 媒体流已开、本机装有 `ffmpeg` 时，优先经**常驻热 `FeedDecoder`**（空闲 8 秒自动回收，帧带 epoch 标记消除冷启延迟）订阅 60 fps 硬件 HEVC 流（`ScreenFeed`，`flags=neighbor:out_range=pc` 对齐 PNG 路径阈值）做滑动窗口判稳，不可用时透明回退 CoreDevice PNG 轮询 |
| 输入文字 | `/wda/keys` | 默认经剪贴板粘贴（HID 按键受硬件键盘输入法影响，拼音模式会打成拼音）；隧道内复用读写分离的剪贴板 RemoteXPC 连接（先取后等、取消安全、120 秒空闲关闭），自动点「允许粘贴」，读回输入框核对后立即还原剪贴板。设了 `IPHONE_CONTROL_TYPE_KEYS`（`us` / `de`，匹配当前非组字硬件键盘布局）时，全部字符可映射为按键（直引号除外）的文字优先走 HID 逐键输入并读回核对，遇组字输入法或核对不符时自动回退改走剪贴板粘贴（同设备连续失配 3 次后本次会话停用直输）；MCP 侧支持 `secret: true` 在 AI 任务日志与控制台中脱敏为 `••••••` |
| 键盘存在检测 | 查找 `Keyboard` 元素 | 查找 `Keyboard` 元素；键盘键归属 App 时有 8 个以上 `Key` 亦判定键盘可见 |
| Home、电源、音量 | XCTest / IOHID | HID；Home 未回到主屏幕时自动改从屏幕底部上滑 |
| 启动 App、前台 App | `/wda/apps/launch`、`/wda/activeAppInfo` | CoreDevice AppService 启动；前台 App 经 `remoteAXService` 类型 4 查询 |
| 结束 App | `/wda/apps/terminate` | AppService 发 `SIGKILL` 并等待进程真正退出（上限 2 秒） |
| 打开链接 | `/url` | AppService 启动处理该链接的 App 并带 `payloadURL`（同 `devicectl --payload-url`） |
| 锁屏状态 | `/wda/locked` + 树核对 | Lockdown `PasswordProtected`（须先建会话） |
| 自动解锁 | `ictl-unlock` 经 WDA 读密码栏并逐位核对 | 复用同一套 `ictl-unlock`（`tools/native/unlock.rs` 实现 `Screen`）：无障碍读界面、HID 点击；默认开启 `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS`（第 1 位与末位仍单独核对，第 2 位至倒数第 2 位在同一 HID 会话内连按后统一核对，仅正好少 1 位时撤停用记录并退回逐位确认，设 `0`/`false`/`off` 可关回全程逐位确认） |
| 屏幕尺寸、方向 | `/wda/screen`、`/rotation` | 每次读界面记录尺寸；方向问 Lockdown `springboardservices` |
| 控制台实时画面 | WDA 9100 MJPEG → 本机 H.264 / MJPEG | 手机硬件 HEVC 媒体流（`ScreenStream`，~60fps；浏览器不支持 HEVC 时由 ffmpeg 转 H.264） |
| 开发者工具（日志、崩溃、安装、Web Inspector） | 不经 WDA | 完全一致 |

## 4. 架构与模块分工

- **`crates/ictl-ax`**：`remoteAXService` 的 DTX 会话。握手流程：`_notifyOfPublishedCapabilities:` → 等待 `deviceAPIVersion` → `clientNeedsAccessibility: true`；应答 `hostAPIVersion = 7`；对手机要求回执的消息逐条回空回执。自研帧读取（避免上游 `RemoteServerClient` 遇未知消息直接退出；阶段 5B D3 确认保留并补齐严格帧头校验：拒绝 `< 16 B` 负载头、`total_length < aux_length`、`total_length` 越界、`fragment_count == 0`、`fragment_id >= fragment_count`，见 [stage-5b-protocol-comparison.md](archive/stage-5b-protocol-comparison.md)），无订阅者时通过顶层 bplist 快探测跳过未订阅推送的整树解码并预编码 `"processDataFromHost:"`（PR-4D-3）；两层 `NSKeyedArchive` 解码（含环检测与预算上限，仅解所需字段）；`tree::assemble` 按阅读顺序装配，`node::to_node` 直转 `ictl_ui::Source`。
- **会话归属与自愈**：无障碍会话与 HID 会话一样归 `Tunnel` 持有并常驻复用，默认空闲 180 秒关闭（`AX_IDLE`，且不短于 HID 空闲时间）；每次复用缓存隧道前，`Daemon::ensure_tunnel` 先经 `Tunnel::is_closed()`（底层 `jktcp::AdapterHandle::is_closed()`，阶段 5A）预检驱动是否已退出，死隧道直接清理重建；连接断开重建但不重放写操作。若手机端 `axauditd` 偶发卡死导致读屏持续超时，守护进程自动通过 AppService 结束 `axauditd` 后重试（#152）。
- **Lockdown 热会话复用（阶段 5B）**：`ictl-device/src/kept.rs` 保留 120 秒热认证 lockdown 会话（`Kept::lockdown`）与 `Kept::springboard`，除只读查询（`passcode_locked`、`wifi_connections`、Wi-Fi `info`，400 ms 热尝试上限）外，`CoreDeviceProxy`、`AMFI`、`Misagent`、`SpringBoardServices`、`InstallationProxy`、`os_trace_relay`、`crashreportmover`/`crashreportcopymobile`、`WebInspector` 等服务均经热 lockdown `StartService` RPC（1 s 热尝试上限，拿到 `(port, ssl)` 后立即归还热会话再建服务连接与服务 TLS，避免慢服务 TLS 误杀热 lockdown 或触发二次 `StartService`）复用同一认证会话，并按 `KeepAndFail`（健康设备态拒绝，留槽不重试）/ `DropAndFail`（安全、配对或断链错误，丢槽不重试）/ `DropAndRetry`（传输/过期/超时，丢旧重连一次）三类规则处理错误。USB 与纯 Wi-Fi 路径已在 iPhone（iOS 27.2.1）与 iPad（iPadOS 26.7.3，WDA）两台真机全量回归通过（2026-12-11/12）。
- **守护进程路由与子模块**：`ICTL_IOS_BACKEND`（`auto` / `native` / `wda`）决定 iOS 27+ 路线（iOS 26 及以下始终 WDA）；原生工具实现拆分为 `tools/native/{ax,hid,app,unlock}.rs`。
- **状态机与向导**：原生就绪 = 已配对 + 开发者模式 + DDI 完整挂载 + 隧道 + 无障碍首读成功，跳过 `NeedsSigning` / `WdaStarting` / `NeedsAutomationPin`；就绪后持续巡检 DDI 与无障碍活体。`setup` 自动跳过 Apple ID 与 WDA 签名，`status` / `doctor` / 控制台均标明「原生」。

## 5. 对 Agent 可见的细微差别

- **元素粒度更粗**：无障碍服务常把列表一整行合并为单个元素（如「Wi-Fi、Home-WiFi」），输出比 WDA 更精简；按子串查找照常命中。
- **屏幕外的行不列出**：长列表须先滚动（或使用 `iphone_scroll_collect` / `iphone_tap_element` + `scroll`）再点击。
- **粘贴输入**：输入框原本就是同一段文字（如 Spotlight 残留上次搜索词）时，结果会提示截图确认（#133）。

## 6. 风险与对策

| 风险 | 对策 |
|---|---|
| 私有协议与属性编号随 iOS 大版本变化 | 每个 iOS 大版本发布后运行全套真机回归；异常时 `status` 报「准备手机失败」，可设 `ICTL_IOS_BACKEND=wda` 切回 WDA（不静默降级） |
| 推送事件漏发或延迟 | 不依赖推送，每次读界面主动流水线走树并设元素数与时间上限 |
| 长期挂无障碍会话影响手机 | 默认空闲 180 秒自动关闭会话（且不短于 HID 空闲时间），仅操作期间保持 |
| 锁屏后 `axauditd` 偶发卡死 | 读屏超时自动终止手机端 `axauditd` 后重试恢复（#152） |
| 自动解锁输错锁屏密码 | 与 WDA 共享 `ictl-unlock` 全局停用标记与逐位核对，绝不二次盲试 |

## 附：真机协议实测笔记（iPhone 15 Pro Max，iOS 27.2.1）

- **推送局限**：手机仅在前台 App 切换或刚连上时主动推送树，App 内跳页不推送；主动请求整棵树（类型 11，无参）会触发手机断连，故固定按层走树。
- **滑动窗口流水线与批量属性加速**：逐个串行请求约 40ms/元素（57 元素需 2.5s）；改按层批量并发发出后整屏降至 0.45～1.2 秒；升级为滑动窗口流水线（#275，子元素到达即刻补发不等待整层对齐）并配合 `associatedTranslationObject` 配对；进一步精简为批量纯属性（`WALK`/`OVERLAY` 改取 `RAW_VALUE` 与 `TRAITS` 派生、仅对空容器按需回退 `NAVIGATION_ORDER`）并将并发窗口收敛至 **12**（#487）后，常规与重型界面读树耗时再降约 20%～70%。
- **HID 媒体流遮蔽锁屏无障碍**：HID 屏幕媒体流开启时，锁屏界面在无障碍树中为空。读锁屏前须先关闭 HID 会话（约 0.1～0.7s 后恢复可读），点击时再重开（约 0.5s）；解锁完成后等待 0.7s 避免锁屏滑开动画吞掉首个点击。
- **密码栏与系统弹窗归一化**：锁屏密码栏原始类型为 `TextField`（值「共6位数，已输入0位」），`node::to_node` 归一化为 `SecureTextField`；SpringBoard 权限问询（如「允许粘贴」）不含 `Alert` 节点，符合「前台为 SpringBoard、元素少、≥2 按钮、无图标/键盘/密码栏/单元格」特征时自动包裹为 `Alert`。
- **锁屏状态与解锁耗时**：Lockdown 读取 `PasswordProtected` 须先建立会话（否则报 `this request was prohibited`）；常驻查询连接（`kept`）保活至 120 秒（与 HID 默认空闲时限一致），避免 AI 思考间隙重建 Lockdown/SpringBoard 连接。原生 6 位密码自动解锁全程约 **8～10 秒**（关 HID 等锁屏 1.5s + 每位点击核对 ~0.7s）。
- **CoreDevice 截图格式探测**：实测 iOS 27.2.1 与 iPadOS 26.7.3 上 `com.apple.coredevice.feature.capturescreenshot` 的 `ScreenshotImageFormat` 仅接受 `"png"`，其余格式（`jpeg`/`heic`/`webp`/`tiff`/`bmp` 等）均报 `NSCocoaErrorDomain 4864`；因此高频画面判稳改走已建立的 HID 60 fps HEVC 媒体流，最终返回给 Agent 的截图仍走无损 PNG。
