# 更新日志

[English](CHANGELOG.md) | **简体中文**

每个版本改了什么，一行一条。版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)；0.x 期间次版本号也可能有不兼容的变化，升级前先看「升级注意事项」。和 [CHANGELOG.md](CHANGELOG.md) 一一对应，发布说明从这两个文件里取。

## [Unreleased]

### 安全

- 新增不透明密钥句柄输入工具 `iphone_fill_secret`（`1C`，零新增第三方依赖，`size_of::<Response>()` 零增长，核心 MCP 工具由 21 个增至 22 个、`BATCH_TOOLS` 由 16 增至 17）：通过 `IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1` 显式开启（默认关闭、非法值告警并失败关闭），仅接受精确小写前缀与大写白名单变量名格式 `env://ICTL_SECRET_<NAME>`；密钥仅由守护进程在本地读入退出即 volatile 清零的 `ZeroizingString` 缓冲，明文与字符长度全程不进入模型上下文、MCP 返回、任务 JSONL、`task replay`、离线 HTML 报告与 `diagnose` 诊断包（`ICTL_SECRET_*` 脱敏为 `<set (secret handle)>`，`task run` 与 Web 控制台启动的 Agent 子进程自动剥离本开关与所有 `ICTL_SECRET_*` 变量）。输入前硬校验实时获焦且启用的真实 `SecureTextField`（普通 `TextField` 即使标着「密码」也硬拒，绝不走盲贴或受 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` 绕过），AI 任务内强制经无 `allow_clean` 的 `PendingSecretFill` 发起零明文人工确认并在重锁后复核前台/焦点/控制模式防 TOCTOU，iOS 27+ 原生粘贴（`Tunnel::paste_secret` / `scrub_pasteboard`）在成功与失败路径均立即强制清理设备剪贴板与内存、绝不读回明文（`field_verified: Some(false)`）且对底层错误消息做明文擦除，并支持零触控 `DryRun` 蓝色虚线预演标注。
- 默认开启隐私守卫（`IPHONE_CONTROL_PRIVACY_GUARD`，支持 `IPHONE_CONTROL_PROTECTED_APPS` 精确/`.*` 前缀增补与精确匹配的 `IPHONE_CONTROL_UNPROTECT_APPS` 豁免且拒绝 `*`）：保护 Apple 钱包/密码、主流密码管理器、2FA 验证器及银行/支付 App（不含微信），普通独立 MCP 预检硬拒绝（保留控制台人类观看/操作、`Takeover` 与 `PressButton`/`TerminateApp`/`Touch(Up)`/`Status`/`ForegroundApp` 逃生通道），AI 任务挂起人工确认且仅本次任务内存有效、绝不落盘（与 `--app` 合并单次弹窗）；同步新增截图 RGB8 通知横幅/多任务卡片中性灰遮罩（严格早于 `mark_last_tap`）、全量受约束 UI/日志/崩溃输出及查找入口的上下文验证码脱敏（`[OTP_REDACTED]`，先脱敏再过滤/匹配堵死枚举侧信道且不影响锁屏解锁）、`SecureTextField`/验证码框零明文输入门禁与错误原文压制，以及共享截图缓存 `CachedShot` 防跨主体泄露隔离。
- 所有调用通道打开链接时默认在预检阶段硬拒绝危险与混淆 URL 协议（`javascript`、`data`、`file`、`blob`、`vbscript`、`shortcuts`、`workflow`、`itms-services` 及冒号前含控制字符、空白或非 RFC 3986 格式的协议），不解锁手机也不弹窗（App Store 的 `itms-apps` / `itms-appss` 正常放行）；AI 任务内无论是否限定 `--app`，打开 `tel`、`telprompt`、`sms`、`facetime`、`facetime-audio`、`mailto`、`prefs`、`app-prefs` 一律要求单次人工确认且不扩充白名单。
- AI 任务人工确认默认启用 120 秒 fail-closed 超时自动拒绝（`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`，正整数夹紧 `15..=3600`，设 `0` 恢复无限等待）：用户接管期间暂停倒计时，超时仅自动拒绝该步并恢复任务继续运行，不终止整个任务。

### 改进

- 新增纯计算稀疏无障碍树自动检测（`3B-1`，零新增第三方依赖，`Data`/`Response` 体积 0 字节增长）：`ictl-ui` 基于完整未过滤元素树执行精确二维矩形面积并集扫描线与细粒度交互控件计数（`Tree::coverage` / `Tree::is_sparse`，自动剔除占屏 > 40% 的单块巨幅地图/画布节点以免漏判，同时硬排除 `incomplete` 未读全树、转圈加载中（`loading` / `ActivityIndicator`）页面、锁屏/密码键盘、极简原生登录页/主屏图标页以及可见弹窗/表单/软键盘）；`iphone_list_elements` 与动作/批量的 `then: "elements"` 在稀疏界面返回 `structuredContent.sparse_tree: true`（非稀疏时省略）并附带双语提示，引导改用 `iphone_screenshot(grid=true)` 按坐标操作。
- 新增渐进式安全控制模式（`drive` / `dry_run` / `guide` / `read_only`）与控制台实时屏幕标注（`2E`，零新增第三方依赖，`size_of::<Response>() < 128` 零增长）：
  - **单调不可提权控制模式格（`Drive < DryRun < Guide < ReadOnly`）与失败关闭线缆/HTTP 封装**：支持 `iphone-control mcp --mode`、`iphone-control task run --mode` 与 `IPHONE_CONTROL_MODE`，以及仅限人工调用的动态切模式（`iphone-control task mode <mode> [id]` 与 Web 控制台任务条切换；由非 `drive` 切回 `drive` 自动置 `recheck = true` 要求先重读屏幕；非 `drive` 运行期间允许人类在控制台/CLI 直接点按，但继续锁定 `SelectDevice` 切设备）。非 `drive` 请求与 `TaskOpen` 最高优先级经 `op: "mode_guarded"` 编码（旧守护进程解析期硬拒）；`mcp --url --mode` 透传 `X-Ictl-Mode`，遇到未声明 `x-iphone-control-mode-guard: 1` 的旧控制台预检硬拒，绝不静默降级为 `drive`。
  - **零副作用 `DryRun` 预演（`DryRunPermit`）**：通过专用 `Daemon::handle_dry_run` 结构化隔离，绝不进入任何写设备执行路径、不递增 `screen_gen`、不清空 `g.cache.elements`，仍严格执行危险 URL 拦截、`1A` 隐私隔离（且不写 `protected_approved`）、来电保护与仅阻断版顶部横幅守卫（即使配置 `BannerGuardMode::Dismiss` 也绝不滑动）；同时向控制台推送蓝色虚线预览叠加层并返回 `[DRY-RUN]` 与 `Outcome { dry_run: true }`（`delivery: "not_sent"`），MCP 自动跳过 `Settle`/`AlertCheck`、`expect_*` 标为 `expectation.skipped: "dry_run"`、`iphone_batch` 记为 `status: "dry_run"` 并继续预演后续步骤。
  - **实时屏幕标注（`iphone_annotate`，核心 MCP 工具由 20 个增至 21 个，`BATCH_TOOLS` 15 → 16）**：守护进程 `AnnotationHub`（标签经 `redact_diagnostics` 脱敏、上限 8 条、TTL 夹紧 `500..=30000 ms`、切设备/断连自动清空）经 `Request::AnnotationEvents` → 控制台 `StateHub`（0 观看者或离线立即中止零开销）→ `event: annotate` SSE → 穿透点击（`pointer-events: none`）、纯 `textContent` 防 XSS 的 SVG 叠加层（`guide` 琥珀色虚线、`dry_run` 蓝色虚线），并完整接入任务 JSONL 落盘、`task replay` 与零脚本 HTML 审计报告。
- 新增三项原生/双栈硬能力（`2D`，零新增第三方依赖，`size_of::<Response>() < 128` 零增长）：
  - **双指缩放/旋转手势（`iphone_pinch`，核心 MCP 工具由 19 个增至 20 个）**：`ictl-types` 共用自适应安全半径几何（`PinchPlan`，中心过贴边或空捏合预检拒绝返回 `Delivery::NotSent`）；iOS 27+ 原生路线走 CoreDevice 多点触控 HID（`build_multitouch_report`）并扩展双触点 `InputRecovery` 与 `close()`/`finish_contacts` 双指释放恢复（覆盖四向旋转）；iOS 17–26 WDA 路线走节拍对齐 W3C `/actions`（`finger1`/`finger2`）；全量接入 `scope_check` / `privacy_check` / `sensitive_check` / `call_guard` / 全轨迹顶部 30% `banner_guard`，并接入 `iphone_batch`（与 `one_gesture: true` 互斥）。
  - **无障碍原生动作 `ax_press`（`iphone_tap_element(method: "auto" | "hid" | "ax")`）**：非默认 `method` 一律经失败关闭线缆信封 `tap_method` 编码（旧守护进程解析期硬拒，即使与 `within`/`expect_screen_gen` 同传亦不退化）；`ictl-ax` → `ictl-ui::{Node, Element}` 1:1 透传 `ax_object` 句柄；新增 `AXPTranslatorRequest`（`requestType = 7`、`actionType = 5`），设备返回非 0 `AxActionFailed` 映射为 `Delivery::NotSent` 且不拆健康 `remoteAXService` 会话；WDA 路线显式传 `method="ax"` 在预检期明确拒绝；`Daemon::native_ax_press` 按值消费 `SensitivePermit`（D31 编译期见证）确保高危按钮人工确认零旁路。
  - **受控 AFC 文件收发（`IPHONE_CONTROL_DEV_TOOLS=1` 新增 `iphone_pull` / `iphone_push`，开发者工具由 6 个增至 8 个；CLI 新增 `iphone-control pull` / `iphone-control push` 与补全）**：守护进程宿主读写无条件锁定在 `<data_dir>/files/` 沙箱内（`0700`/`0600`、`O_NOFOLLOW`、同目录 `.tmp-afc-*` 原子落盘、拒绝目录穿越与符号链接逃逸，零越界分支）；远端路径规范化且 `push` 仅允许写入白名单目录（`/Downloads/`、`/PublicStaging/`、`/DCIM/`、`/Books/`、`/Documents/`、`/Recordings/`）；USB + Wi-Fi 双栈（`com.apple.afc.shim.remote` / Lockdown `com.apple.afc`）256 KiB 分块流式传输、256 MiB 上限与边传边算 SHA-256（`Data::AfcTransfer`）；走 `Lane::Apart` 独立 `afc_lock` 不阻塞实时看屏；AI 任务内全部 `AfcPush` 与 `/DCIM`/`/PhotoData` `AfcPull` 一律要求人工确认（其余路径在限定范围任务内确认）；CLI 经 `<data_dir>/files/.cli-staging/` 暂存中转并由 RAII 守卫确保清理。
- 升级 `iphone_batch` 支持增强型结构化流控与运行时变量插值（`3A-1`），并新增零轮询守护进程纯观察原语 `Request::QueryElement`（复用 `Data::Element` 并新增可选 `absence_unverified` 标志保持零增长 `Response`、绝不递增 `screen_gen`、温热 `g.cache.elements` 供紧接 `reuse_elements: true` 点击免二次走树、执行 `1A` 前台隐私门禁与 OTP 脱敏防枚举、无条件清空 `SecureTextField` 文本值，且有意排除出 `ictl_tasks::observes()` 以防止批量局部探测绕过人工接管交回后的 `must_look_first`）：
  - 新增三种批量专用原语（`assert`、`when`、`read_field`）与严格预检硬配额（`BATCH_MAX_STEPS = 20` 按展开后总节点计费、`BATCH_MAX_DEPTH = 3`、`BATCH_MAX_VARS = 16`、`BATCH_MAX_VAR_CHARS = 1024`、变量名 `^[A-Za-z_][A-Za-z0-9_]{0,31}$`、无循环，且与 `one_gesture: true` 严格互斥）。
  - `assert` 支持 `present`/`absent` 与 `timeout`（`0` 即时走 `QueryElement`，`0..=10` 秒走 `WaitFor`/`WaitForDisappearance`），在残缺树/空树/模糊平面作用域返回 `absence_unverified` 时对 `absent` 失败关闭，全程透传 `expect_app` 并将 `expect_screen_gen` 跨全部步骤持续传播，失败中止记 `assertion_failed`；`when` 即时查树分流至 `then_steps` / 可选 `else_steps`（`absent` 遇 `absence_unverified` 时失败关闭中止）并将未走分支精确计入 `skipped_steps`；`read_field` 支持提取 11 种文本与几何字段写入 `structuredContent.batch.vars`，命中 `SecureTextField` 读取 `value`/`value_or_label` 硬拒中止（`secret_field_redacted`），值超 1024 字符硬拒中止（`var_too_long`）；纯只读批处理带 `then` 时跳过冗余 `Request::Settle`。
  - 新增单趟 `{{var}}` 变量插值：预检校验占位符语法、词法前置 `read_field` 声明与数值参数精确单占位符约束，运行期对未走分支变量报 `unbound_var`、非法数值/参数报 `invalid_var_value`，替换后完整重跑 `check_args` + `to_request` + `check_required_text` 并穿过守护进程执行点门禁（含 `1B` URL 协议硬拒），同步在 AI 任务日志中递归脱敏嵌套 `when` 分支内的 `secret: true` 输入。
- 新增零 `ffmpeg` 纯 Rust 原生 HEVC 录屏（`iphone-control record [-o 文件] [-d 秒]` 与 `iphone-control task run --record [--record-out 文件]`）及可选 `audio_only` CoreDevice HID 保活模式（`IPHONE_CONTROL_MEDIA_MODE=full|audio_only`）：
  - `ictl-video::fmp4` 直接将 iOS 27+ Annex-B HEVC 帧封装为标准 ISO/IEC 14496-12 + 14496-15（`hvc1` + `hvcC`）分片 MP4（`ftyp` + `moov` + 每秒渐进 `moof`/`mdat` 分片），完整解析 H.265 SPS 子层 PTL 与 conformance window 裁剪，写入顺时针 `tkhd` 旋转矩阵，支持单帧收尾与中途 SPS/分辨率变化时无损刷盘。
  - `iphone-control record` 仅在收到首个合法关键帧后以 `0600`（Unix `O_NOFOLLOW`）延迟建文件，单帧 16 MiB 上限且采用取消安全增量帧读器，冷启动首帧后最多缓冲 100 ms 等待 `ScreenMsg::Info` 旋转角（零丢帧），并持有共享维护锁防更新打断；`task run --record` / `--record-out` 支持本机任务后台录屏至 `<data_dir>/tasks/<id>.mp4`（或自定义路径）、前置拒绝 `--url` 远端并在 `std::process::exit` 前显式刷盘收尾（失败仅告警不改退出码）。
  - `IPHONE_CONTROL_MEDIA_MODE=audio_only`（默认 `full`）在无人看画面/录屏时仅开音频保活流免去手机端 60fps HEVC 编码，接入控制台或 `record` 时自动升级 `full`，全部退出并经 250 ms 防抖（防 ABA 重连与按住手指打断）后关流，折叠屏非主屏自动回退 `full`，崩溃残留灵动岛清理 `clear_left_viewed` 保持显式 `full`。
- 新增真实设备环境守卫与人机协作认证交接（`IPHONE_CONTROL_CALL_GUARD`、`IPHONE_CONTROL_BANNER_GUARD` 与 `iphone_wait_auth`）：
  - 来电 / 通话自动保护（`IPHONE_CONTROL_CALL_GUARD`，默认开启）：前台为 `com.apple.InCallService` 或顶部浮层出现成对来电应答控件时，在预检与作用域确认之前即阻断设备操作（`delivery: "not_sent"`），幂等暂停活跃 AI 任务（同步写入 `state: "paused"`、`control(by: "call_guard")` 并置 `recheck`），推送去 PII 的 `call-paused` 通知（60 秒冷却），同时豁免控制台人工操作、`Takeover` 与 `Touch(Up)`。
  - 顶部推送横幅防误触（`IPHONE_CONTROL_BANNER_GUARD`，默认 `block`，可选 `dismiss` / `off`）：仅在落点位于旋后屏幕顶部 30% 热区时触发（`Swipe` 仅校起点，屏幕中下部零额外开销；显式排除系统 `Alert`/`Sheet` 弹窗与导航/状态栏），支持无泄露阻断或自动快速上滑收起并复检浮层/前台与更新 `screen_gen` 后继续。
  - 新增 `iphone_wait_auth` 工具（核心 MCP 工具增至 19 个）：不长持设备锁的人工认证等待通道，无人看画面时先释放空闲原生 HID 会话以便弹出软键盘与 Face ID，发送脱敏截断的 `auth-required` 通知，等待期间容忍 `Takeover`/`Paused`、对 `stop`/`say`/断连零延迟唤醒，严格隔离未批准受保护 App，并在完成后更新 `screen_gen` 与 `Task::observed()`。
- 新增单调递增的观测代次 `screen_gen`（透传于观测与动作类工具的 `structuredContent`）与乐观并发守卫 `expect_screen_gen`（经 `screen_guarded` 线缆信封封装，旧守护进程安全拒绝）：若执行前或人工审批等待期间屏幕已发生变化，预检阶段即拒绝发送并返回 `delivery: "not_sent"`、`stage: "preflight"`、`stale_screen: true` 与当前 `screen_gen`。
- 动作类工具与 `iphone_batch` 新增内置后置断言 `expect_text` / `expect_disappeared` 及共享 `expect_timeout`（默认 `3.0` 秒），安全复用新鲜元素树缓存，断言失败时在 `structuredContent.expectation` 写明原因并标记 `stage: "readback"`，同时严格保留真实 `delivery` 状态避免误重试。
- `iphone_batch` 全面对齐统一 `Delivery` 契约（所有返回含预检报错与 `one_gesture` 均输出 `structuredContent.delivery` 与 `structuredContent.batch` 逐步汇总），任意步骤出现 `Delivery::Unknown` 时强制硬停不再执行后续步骤。
- AI 任务日志（`tasks/<id>.jsonl`）现为每步结束事件记录 6 阶段耗时拆分 `timings_ms`（`admit`、可选 `human_wait`、`lock_wait`、`observe`、`dispatch`、`settle`、`total`，精细拆分 `TapElement` 观察与点击执行并去除嵌套确认双计），并在 `done` 事件附带 `ended` 时间戳。
- 新增 `iphone-control task replay <id> [--json]` 回放已完成任务的执行轨迹与 6 阶段 P50/P90/Max 分位统计（剥离人工等待的纯自动化耗时与最慢 Top-3 步骤，支持本机在线、离线 JSONL 及 `--url` 远端）。
- 新增 `iphone-control task export <id> [-o FILE] [--raw]` 与控制台 `GET /api/agent/tasks/<id>/export`（同步在控制台已结束真实任务卡片提供只读可用的「导出报告」按钮，并在步骤旁展示耗时与 6 阶段悬浮明细），生成零 `<script>`、零外链、严格 CSP 的单文件离线 HTML 审计报告（默认/控制台强制执行二次脱敏）。
- `iphone-control doctor --json` 现可输出结构化 JSON 诊断报告（含 `summary.ok`、各分组检查项、修复建议与设备元信息；默认已脱敏，加 `--raw` 输出原文），与文本输出共用单一 `DoctorReport` 数据源（`Data::Doctor`）。
- 新增 `iphone-control diagnose [-o FILE]` 一键收集严格白名单、始终强制脱敏的 `.tar.gz` 排障诊断包（含 `doctor` 报告、状态快照、脱敏配置与状态、剥离正文的极简任务统计及按 UTF-8 字符边界截尾的守护进程日志，绝不含截图、密码、凭据或任务正文），守护进程不可达时自动离线降级采集。
- `iphone_app_logs` 新增单调 `after_seq` 增量游标正序分页（传 `after_seq` 且省略 `since` 时自动不按 60 秒截断），同步返回结构化 `cursor` / `more` / `dropped` / `cursor_reset` / `started_now` 字段，并在开启隐私守卫时彻底阻断受保护进程日志的游标与淘汰计数侧信道。
- Mac 上手机从 Wi-Fi 断开、解锁后仍连不上时，`doctor` 和常见问题会说明怎么不插线恢复（#500）。
- 因为没找到键盘而拒绝输入时，报错会提到跳过这项检查的设置，供键盘其实开着时使用（iOS 27 及以上）（#503）。

### 修复

- 由另一个进程显示的弹窗（如 App Store 的「撰写评论」）里可以输入了：之前键盘明明开着，却报「屏幕上没有键盘」并拒绝输入（iOS 27 及以上）（#502、#503）。
- 守护进程收到停止信号（SIGTERM、`iphone-control service stop`）时，若请求仍在观察屏幕（操作后等待画面稳定、`iphone_wait_for`、等待启动的应用到前台），现在会立即结束等待，手机的屏幕媒体流随即停止，而不是延后 0.5 到 1 秒（`iphone_launch_app` 后最长 2.8 秒）。该媒体流存在期间 iOS 会把相机画面涂黑。操作本身不会被中断（#510）。

## [0.6.1] - 2026-12-29

修复 iOS 17–26 上 WebDriverAgent 用几分钟就卡死的问题。

### 修复

- iOS 17–26 上连续使用几分钟后，WebDriverAgent 不再卡死；以前会有近一分钟不能用，还常要在设备上再输一次密码。更新前就在运行的 WebDriverAgent，等它下次重启时换成新的启动方式（#497）。

## [0.6.0] - 2026-12-29

在浏览器里直接用电脑键盘向手机打字，自动解锁更快，AI 任务执行网页脚本前必须由人确认，并再次修复 Apple ID 登录。

### 升级注意事项

- 控制台开放到局域网（`viewer --lan`）时，改用本机长期有效的根证书。浏览器和使用 `--ca` 的客户端需要重新信任一次新的 `viewer-tls/cert.pem`；之后换 IP 不用重启，也不用再次信任（#448）。
- AI 任务里每次用 `iphone_web_eval` 执行脚本都要由人确认，不论任务有没有限定 App（#444）。
- 自建 anisette 服务器的证书现在必须能通过校验。用自签或私有证书的，要把 `ICTL_ANISETTE_CA` 指向它的 CA 证书，否则登录和重签会失败（#442）。

### 新功能

- `iphone_screenshot` 新增可选参数 `grid` 和 `mark_last_tap`（默认均关闭），可在截图画幅内部叠加点坐标网格与边缘刻度，以及用空心红十字标出最近一次点击或长按的落点，不改变图像像素尺寸与坐标换算公式。使用前请先更新守护进程（#478）。
- `iphone_batch` 新增可选参数 `stop_on_app_change`（默认关闭），步骤间若检测到前台 App 意外切换会立刻中止剩余步骤并按 `then` 返回当前界面；步骤中主动切换 App 后会以新的前台 App 为准继续。使用前请先更新守护进程（#478）。
- `iphone-control install-app <路径>` 可以把已签名的 `.ipa` 或 `.app` 装到手机上，不用登录 Apple ID，也不用开启开发者工具（#485）。
- `iphone-control element-at <x> <y>` 可以查出屏幕上某个点是哪个元素（#488）。
- 可选开关 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` 支持在自绘输入弹窗或外接键盘隐藏软键盘时直接粘贴与替换文本（iOS 27 及以上）（#492）。
- `iphone_tap_element` 和 `iphone_wait_for` 可用 `within` 和 `within_kind` 把目标限定在某一行、弹窗或其他容器内。使用前请先更新守护进程（#476）。
- 在窗口里显示手机画面的程序现在可以通过控制接口新增的 `keys` 请求，把你在键盘上按的键（包括快捷键）逐个传给手机（iOS 27 及以上）（#433）。
- 在控制台点一下画面（或下方键盘状态按钮），就能直接用电脑键盘向手机输入——支持常用快捷键（非 Mac 上 Ctrl 自动映射为 Command）、AltGr/欧式死键/ISO 布局，以及 Ctrl/Cmd+V 粘贴电脑剪贴板（iOS 27 及以上）（#440、#462）。

### 改进

- iOS 27 及以上，自动解锁快了约三分之一。想恢复逐位核对，设 `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS=0`（#474）。
- iOS 27 及以上，`iphone_tap_element` 带 `scroll` 时，能更快找到并点中列表下方的内容（#484）。
- 截图时电脑占用的内存和 CPU 更少（#477、#480）。
- iOS 27 及以上，读取界面时给前台 App 带来的负担更小（#487）。
- 控制台的画面卡顿更少，在画面上拖动更顺（#467、#486）。
- 控制台标签页切到后台时暂停视频，切回来自动恢复（#449）。
- 在使用 AMD 显卡的 Linux 上，为不支持 HEVC 的浏览器转换视频时，CPU 占用大幅降低（#475）。
- 在 Windows 上，控制台可以用 NVIDIA 和 Intel 显卡转换视频；还没有在这类电脑上实测（#463）。
- `iphone-control doctor` 经 Wi-Fi 检查其他手机时，不再耽误别的操作（#446）。

### 修复

- 控制台现在能把 iPad mini 6 的画面摆正并可以触控（#438）。
- iPadOS 询问是否允许粘贴时，在 iPad 上输入文字不再失败（#439）。
- 苹果 2026 年 12 月的改动之后，Apple ID 登录不再报 SRP `-29004` 或 `-20970`（#466）。
- 按键过程中连接断开时，手机上的键不会再一直处于按下状态（#443）。
- 设了 `IPHONE_CONTROL_TAP_KNOWN=1` 时，展开的折叠屏 iPhone 也能点中内屏上的内容（#445）。
- 手机锁着导致 WDA 起不来时，会直接说明是锁屏，不再让你去信任开发者（#445）。

## [0.5.5] - 2026-12-24

### 新功能

- Windows 11（仍为实验性）：一行命令安装、后台服务、命名实例和 `iphone-control update` 都和别的系统一样可用，见 [Windows](https://derrors.github.io/iphone-control/deploy/windows)。
- AI 任务中在执行点击、长按、连点或滑动/拖拽起点前，会实时核对是否命中支付、删除、还原/抹掉或发送/发布等高风险按钮并挂起等待人工确认；默认开启，可通过 `IPHONE_CONTROL_GUARD_SENSITIVE` 开关控制（#430）。

### 改进

- 设置引导询问拔线后是否也用 Wi-Fi 控制手机时，默认选「是」。
- `iphone-control doctor` 默认脱敏 UDID、非回环 IP 地址、URL 凭据/查询参数/片段、邮箱和用户主目录路径（含 Windows 用户目录）；需要原始输出时可加 `--raw`（#430）。
- `iphone_launch_app` 与 `iphone_terminate_app` 支持常见 Apple 系统 App 的英/简/繁别名解析（如 `Photos`/`相册`、`Settings`/`设置`）（#430）。
- `iphone_launch_app` 目标 App 已在前台且无阻挡弹窗时直接返回，不再重复启动（#430）。

### 修复

- 修复 `iphone-control login` 在 anisette 身份使用被拒的 `macOS` 拼写或过旧 Mac OS X 版本时，被 `gsa.apple.com` 以 HTTP 503 / SRP `-29004` / 403 拒绝的问题：被拒身份统一替换为一套一致的当前 Mac client-info 与 User-Agent（#432）。

## [0.5.4] - 2026-12-23

新增实验性 Windows 11 源码编译运行支持，修复 `install.sh` 安装版升级 404、iOS 27+ 前台 App 短暂卡顿误重启及控制台任务控制失败状态错乱。

### 新功能

- 实验性支持在 Windows 11 上从源码编译运行（MSYS2 UCRT64）：守护进程、CLI、MCP 服务（stdio 与 HTTP）、浏览器控制台和 AI 任务可通过苹果设备服务（「Apple 设备」应用或 iTunes）经 USB 控制手机。目前暂不提供 Windows 预编译包、安装脚本、后台服务、自更新（`update` 仅支持 `check`）和命名实例；Windows 上的 Wi-Fi、iPad 以及 iOS 26 及更早版本（WDA 与签名）尚未实测（#428）。

### 修复

- 用 `install.sh` 安装的 `iphone-control update` 恢复可用：0.2.3 到 0.5.3 请求的签名清单文件名在发布里不存在，升级以 404 失败。以后的发布同时带上这个文件名，这些版本也能升级（#424）。
- iOS 27+：前台 App 主线程短暂卡顿几秒（例如冷启动渲染较重时），原生界面读取不再在 2 秒超时后直接杀掉手机上的 `axauditd`。无障碍单次请求默认超时提高到 4 秒（可通过 `IPHONE_CONTROL_AX_TIMEOUT_MS` 调整，范围 1000–60000 毫秒，遍历与握手预算会同步放宽），请求超时后会先重建会话确认重试一次，仍超时才重启 `axauditd`，同时保留真卡死时的自动恢复（#416）。
- 控制台在操作请求失败后仍会跟踪 AI 任务，收到任务状态后才显示已暂停、已接管或已停止。刚启动任务就点停止也能生效（#414）。

## [0.5.3] - 2026-12-20

全新机械蟹品牌形象。

### 变更

- 浏览器控制台与登录页改用机械蟹标识，标签页图标（favicon）同步更新（#410）。

## [0.5.2] - 2026-12-19

支持折叠屏 iPhone 与 iPhone 横拿锁屏自动解锁，新增 iOS 27+ 可选快速点击与按键输入、AI 任务确认超时提醒与脱敏输入，并修复 iOS 26 开发者镜像挂载兼容性。

### 新功能

- AI 任务等你确认、一段时间没人答复时，会经 Bark / Telegram 推送一条通知，说明是哪个任务、要做什么，不含详情；你暂停或接管了任务时不推（#400）。
- `iphone_type_text` 新增 `secret: true`，用于密码和验证码：手机照常输入原文，任务记录和控制台（包括只读令牌）里只显示 `••••••`（#400）。
- iOS 27+：`IPHONE_CONTROL_TAP_KNOWN=1`（默认关闭）时，`iphone_tap_element` 要点的目标在上次读到的界面里、单独问它和点击处最上层的元素都对得上，就不再重读屏幕直接点：每次约 0.1 秒，原来约 0.35 秒。这样点的结果里会注明（#397）。
- iOS 27+：设了 `IPHONE_CONTROL_TAP_KNOWN=1` 时，点 UIKit 自带的列表行和按钮（设置里的行、返回按钮）也不再重读屏幕：手机在那里答的是读取里没有的元素，单独问它，是目标的一部分才算（#402）。
- iOS 27+：`IPHONE_CONTROL_TYPE_KEYS=us` 或 `de`（默认不设：全部粘贴）时，每个字符在当前启用键盘的硬件布局里都有按键的文字（不含直引号，避免被智能标点改写）改走按键输入并读回核对：约 0.2～0.5 秒，粘贴约 3～5 秒。拼音等组字输入法自动退回粘贴；读回对不上或仍是组字态时逐个撤回按键（不删原有文字）再改为粘贴（#395）。

### 修复

- 折叠屏 iPhone 展开使用时，截图是内屏画面而不再全黑，点击也能点到内屏；连着时折叠或展开会自动切换（#392）。
- 折叠屏 iPhone 内屏横拿或倒拿时，iOS 27 原生控制像 iPad 一样按屏幕坐标读主屏幕：`iphone_tap_element` 能点中主屏幕图标，屏幕尺寸也随之转（#405）。
- iPhone 横拿时锁屏也能自动解锁；以前一位都不输，手机一直锁着（#393）。
- iOS 26：不认 cryptex 开发者镜像的手机上 WDA 一直起不来（iPhone 13，iOS 26.2：`HTTP/2 connection closed by peer`）。iOS 26 现在和 iOS 17–18 一样挂经典个性化镜像，挂不上才装 cryptex 镜像；已经挂着任一种镜像就直接用（#406）。

## [0.5.1] - 2026-12-12

Linux 上经 Wi-Fi 控制更快。

### 改进

- Linux 上经 Wi-Fi 控制手机时响应明显更快：查询设备状态、连接手机，以及 iOS 17–26（WDA）上的截图，不再在每次请求上多等一拍；macOS 本来就不受影响（#381）。

## [0.5.0] - 2026-12-12

重大稳定性、安全与性能升级：加强 AI 任务隔离与卸载确认，复用已认证设备会话加快多项服务响应，改进 Wi-Fi、视频串流与触控 ID 锁屏判定，精简签名依赖并清空漏洞豁免，同时完成会话与存储的单向清理。

### 改进

- 连续的设备查询与经 lockdown 启动的服务（App 列表、描述文件、开发者模式、网页检查器、崩溃报告、系统日志与隧道）现在复用保持中的已认证 lockdown 会话，不再每次新建并配对 lockdown 连接（#366、#372）。
- 控制台交给 Claude Code 执行的任务现在会传入任务级覆写参数以关闭本地 hooks、斜杠命令/skills、自动记忆与 Chrome 集成，设计上沿用 `~/.claude/settings.json` 中的账号、模型与自定义服务商设置（#332）。
- AI 任务中执行卸载 App 时，无论任务是否限定了 App 范围，控制台现在一律弹出确认后再执行（#332）。
- 浏览器同时打开中文和英文控制台标签页时，实时状态推送现在各自保持对应语言，且不重复查询守护进程（#330）。
- `iphone_list_apps` 改为只读取所需字段，并将隐藏系统服务排除在 App 列表与按名查找之外，同时在前台识别时仍能准确识别其身份（#328）。
- 使用 WDA 后端的 iOS 27+ 设备在 WDA 不可用时，HID 后备路径改为先尝试经 SpringBoardServices 查询界面方向，未取到时再回退截图（#328）。
- 降低 iOS 27+ 无障碍读取的后台 CPU/内存开销，并优化控制台视频分帧与闲置演示秒表的浏览器资源占用（#356、#357）。
- 为内置 `apple-codesign` 裁剪未用模块（`cli`、`remote-signing`、`pfx`、`dmg`、`xar`、`stapling`、`verify`、`reader-inspect`、`os-keychain`、`ecdsa` 均改为 Cargo feature 门控），从 `Cargo.lock` 减少 77 个未用传递依赖并清空全部 `cargo-audit` 漏洞豁免（`RUSTSEC-2026-0620`、`RUSTSEC-2026-0387`）；对用户无感知（#353）。
- 升级底层依赖（`hyper` 1.13.1、`rcgen` 0.14.12、`console` 0.16.8、`getrandom` 0.4.4）（#368）。

### 修复

- 在默认 `umask 0002` 的 Linux 上，由 `iphone-control service install`（以及控制台和命名实例的服务安装）创建的后台服务不再被 `iphone-control update` 或 `install.sh` 判为不可信；之前已经装好的，再运行一次 `iphone-control service install` 即可（#325）。
- 加固守护进程持久化与签名异常处理：不可读的 `state.json` 启动时拒绝覆写，损坏的状态文件会备份为 `.corrupt`；网页检查器等待范围确认期间不再占住设备准入通道；Apple ID / Anisette 瞬时故障改为返回错误而不再崩溃（#327）。
- 检测到 iOS 27+ 的 CoreDevice 隧道已断开时自动重建，不再误重启无障碍服务，并改进 Wi-Fi WDA 连接的 TCP 半关闭处理（#328、#364）。
- 修复 HID 拖拽与键盘出错时的恢复行为：中断的拖拽按最后送达位置抬手，失败的组合键或快捷键始终释放修饰键；Linux Wi-Fi 发现探测失败期间收到新的 Bonjour 广播时会立即重试（#328）。
- 控制台 SSE 与 MJPEG 流在连接关闭或画面断流后现在能干净恢复重连，不再静默卡死（#330）。
- macOS 上 HEVC → H.264 的 VideoToolbox 转码新增启动失败后跨连接回退软件编码的机制，并将转屏导致的格式变更排除在编码器失败判定之外（#331）。
- 修复远程 MCP 桥接（`mcp --url`）处理大响应的问题；AI 任务结束时清理遗留子进程组；输入密码中途打断时恢复终端回显；修复命名实例下 `viewer token` 的 MCP 配置名与 `iphone_app_logs` 的 `since` 参数类型定义（#331）。
- Wi-Fi 切回 USB 排空期间不再阻断设备切换，期间发起新任务会立即返回「正在切换设备」提示而非干等最长 15 秒；列举设备偶发失败时也会退避重试而不再反复打断视频流（#345）。
- 低带宽 HEVC → H.264 串流不再在静止画面扣留最后一帧，转屏后正确上报编码尺寸；卡死的屏幕流客户端不再无限期占着 HID 会话或把其他观看端锁死在低码率（#354、#355）。
- 慢链路下的 WDA H.264 串流保持更贴近实时画面，修复编码器重启或转屏后残留待发标志导致重复编码同一帧的问题，并修复 `iphone-control viewer token` 接入 `head` 等管道时的异常退出（#371、#375）。
- 设备未开启 Safari「网页检查器」时，`iphone_web_targets` 现在会返回开启提示，不再报晦涩的 socket 错误或卡 10–20 秒超时；WDA 下往非空输入框输入校验不符时报错文案更清晰准确（#372）。
- 修复运行 WDA 的触控 ID 设备（如 iPadOS 26 的 iPad mini 5）在熄屏或锁屏有通知时被误报为未锁屏的问题，并在 iOS 27 以下设备的 `iphone_status` 中去掉不适用的 HID 剪贴板备用提示（#373）。

### 升级注意事项

- 不再支持降级回 0.3.x，从旧版本直接升级仍然安全。
- 控制台不再接受旧版无过期的 `v1`/`v2` 浏览器会话 cookie：升级前已经登录的老浏览器需要重新输入一次令牌登录，以签发服务端强制 30 天过期的 `v3` 会话 cookie（#347）。
- 升级后，旧版 `logs/UNLOCK-DISABLED` 影子文件在迁移完成后会被删除，自动解锁停用状态改由 `secrets/unlock-disabled/` 下各设备各自的记录保存，安全语义不变（#351）。
- `state.json` 不再写入旧版兼容字段（`screen`、`screen_udid`、`last_resign`、`detached_wda`、`detached_wdas`、`loopback_wdas`、`tunnel_wdas`）：升级启动时自动单向迁移（后台 WDA 记录迁入 `wda-adopt/<UDID>.json`），自动模式续用改读新字段 `last_udid`。降级到 0.4.x 后，自动模式不会续用上次的设备（#352）。
- 控制台交给 Claude Code 执行的任务现在会通过任务级参数与 `--settings` 覆写关闭个人或插件 hooks、斜杠命令/skills 与自动记忆，设计上继续沿用 `~/.claude/settings.json` 中的账号、模型与服务商设置（#332）。

## [0.4.1] - 2026-12-08

安全与可靠性修复：控制台交给 Codex 的任务只能使用手机工具；拔线后 Wi-Fi 控制恢复更快，按键和点击也更少丢失。

### 修复

- 控制台交给 Codex 的任务现在只有手机工具：Codex 的命令、文件、网页、浏览器、App、插件、hooks 和子代理都关掉，也不读你自己的 Codex 配置（#321）。
- 拔掉数据线后 Wi-Fi 那边一时连不通时，几秒内就会重试恢复，不再要等一分钟左右；等着切换的操作会继续等（#322）。
- iOS 27+ 上经 Wi-Fi 控制时，按键和点击丢失的情况大幅减少：手机闲置后锁屏不再因链路停顿而失败，自动解锁也很少需要重输密码（#323）。
- iOS 27+ 上手机没有应答无障碍服务的连接时，操作不再干等 8 秒：3 秒后就重建连接，并写进日志（#323）。

### 升级注意事项

- 控制台用 Codex 执行任务需要 Codex 0.160.0 或更新的版本，太旧会拒绝并提示升级。这些任务不再用 `~/.codex/config.toml` 里的模型和推理强度：改在设置文件里设 `IPHONE_CONTROL_CODEX_MODEL`、`IPHONE_CONTROL_CODEX_EFFORT`；要用自己的模型服务，设 `IPHONE_CONTROL_CODEX_BASE_URL` 和 `IPHONE_CONTROL_CODEX_API_KEY`（#321）。

## [0.4.0] - 2026-12-08

重大架构、性能与稳定性升级：iOS 27+ 原生控制与共享 GPU 视频转码进一步提速，加固 24×7 长期运行与远程 HTTP MCP 会话续连及跨设备防护，集中修复隧道/无障碍卡死与多种自动解锁场景问题。

### 改进

- iOS 27+ 原生读屏、截图、画面判稳以及 WDA 连续操作响应进一步提速，USB 与 Wi-Fi 下整体操作耗时更低（#275）。
- 浏览器多标签页经 HEVC → H.264 转码观看同一台 iOS 27+ 设备时，现在按设备和画质档位共享单个 GPU 加速转码进程；编码器探测结果会自动缓存以加快启动，控制台状态变化也改为实时推送而不再定时轮询（#275）。
- 多实例模式下，控制台设备列表现会清晰标出归属其他实例的设备，并遵守固定或锁定场景下的切换限制（#275）。
- 远程 HTTP MCP 会话（`/mcp` 与 `mcp --url`）保活时间延长至 6 小时，控制台重启或会话过期时会自动重建会话恢复连接（#274）。
- 远程 HTTP MCP 会话（`/mcp` 与 `mcp --url`）在控制台重启或会话重建后现在会继续保留跨设备防误点保护，若期间守护进程已切到另一台设备，将在再次查看设备前拦截盲目操作（#288）。
- 多标签页观看 iOS 27+ 实时画面时，网络波动落后的标签页恢复更快，且不再拖慢其他标签页或打断共享编码器（#287、#294）。
- 经 WebDriverAgent 编码的控制台 H.264 画面在持续滚动或动画期间 CPU 占用更低（#287、#294）。
- Linux 上的 Wi-Fi 设备发现现支持双栈快速建连并提升了休眠与换址后的恢复稳定性；宿主机局域网 DHCP 换址后控制台也可自动刷新放行（#272、#275）。
- 升级 `mdns-sd`（0.22.1）、`rmcp`（3.12.1）及常规次版本与补丁依赖（#278、#279、#280）。

### 修复

- 在控制台切换界面语言后，发起的 AI 任务现在会按页面所选语言输出步骤说明和总结，不再受 `~/.claude/settings.json` 全局 `language` 设置或手机本身界面语言的影响（#269）。
- 守护进程在重启或升级期间正常退出时，不再将进行中的 AI 任务误记为失联放弃（`abandoned`）；`iphone-control update` 遇到服务重启失败时现在会明确报错而不再静默返回成功（#274）。
- 提升了高负载隧道连接稳定性，并修复了签名与设备连接底层依赖中涉及 RSA 与压缩组件的安全告警（#272）。
- 损坏的任务日志现改为隔离移入 `tasks/corrupt/` 而非静默丢弃；守护进程离线时控制台 SSE 流推送明确 `offline` 事件；修复 HEVC RTP 乱序分包重排；iOS 27+ 读树采用统一总预算时限，事件日志写盘移出主循环（#277）。
- 修复 iOS 27+ 控制台经 HEVC → H.264 转码观看（Firefox 及多数 Linux Chrome）时画面停止变化后最后一帧滞留不刷新的问题（#282）。
- 修复 Wi-Fi 设备静默掉线时拆除旧连接可能长时间卡住守护进程的问题（#282）。
- 修复本地控制接口上卡住的客户端可能长期占满连接槽位的问题（#290）。
- 修复后台 WebDriverAgent 重签异常中断后阻塞后续重签的问题（#290）。
- 修复经 WebDriverAgent 编码的控制台 H.264 画面在浏览器丢掉最后一条确认包时停在倒数第二帧的问题（#294）。
- 控制台登录会话现在会在服务端 30 天后自动过期（#296）。
- 结束或取消 AI 任务时现在会立即清理对应的 HTTP MCP 会话（#296）。
- 取消执行中的 AI 任务步骤时，控制台页面现在仍会正确记录该步骤已结束，不再停留在未完成状态（#296）。
- 修复 iOS 27+ 在屏幕媒体流关闭或刚解锁时（USB 与 Wi-Fi）频繁出现无障碍超时与隧道卡死的问题（#304）。
- 修复 `HOME` 环境变量为空时数据目录与维护锁路径误按当前工作目录解析的问题（#306）。
- iOS 27+：连接卡住时改为重建隧道，不再误重启手机上的无障碍服务（#307）。
- 修复升级或 `instance remove` 偶发因短暂子进程继承锁描述符而误报正忙的问题（#309）。
- iOS 27+：缓解按 Home 或切换 App 后偶尔卡住十几秒的问题（#312）。
- iOS 27+：SpringBoard 重启后立即自动恢复系统覆盖层与粘贴确认弹窗读取，并在输入框与系统覆盖层均未能读全时避免 `iphone_type_text` 误报成功或误按回车（#313）。
- iOS 27+：有 Home 键的 iPhone（iPhone SE）在锁屏有通知时现在也能调出密码键盘完成自动解锁（#311）。
- iOS 27+：修复 HID 会话关闭状态下锁屏丢键却误报「已锁屏」的问题（冷会话首次按键前短暂等待通道就绪，并核对锁屏状态，未锁上时如实报错）；自动解锁在确认某位数字被吞且未提交时会自动清空残留并在本次调用内重试一次作为兜底（#317）。

## [0.3.8] - 2026-12-05

iOS 27 原生控制与 HEVC 画面判稳大幅提速，新增离线设备预选与 MCP 跨设备防误点保护，并修复 iPad 横屏坐标。

### 新功能

- `iphone-control select <UDID>` 与 `iphone_select_device` 现支持按 UDID 预选已配对或历史已知的离线设备（如休眠中的 Wi-Fi iPhone），设备一上线即自动接管（#264）。

### 改进

- 游戏、地图等按画面判稳的界面带 `then=screenshot` 时，现在直接复用判稳结束那一帧，不再多拉一次整屏截图（#264）。
- iOS 27 及以上在游戏、地图等几乎没有无障碍元素的界面里连续点击、滑动时，界面判稳明显变快：不再每步重连无障碍服务并重复遍历空树（#264）。
- iOS 27 及以上在安装 `ffmpeg` 时，游戏、地图和动画界面的画面判稳明显提速：直接复用已打开的屏幕视频流判稳，不再反复拉取整屏 PNG 截图（未安装 `ffmpeg` 时自动回退）（#265）。
- iOS 27 及以上在启动 App、按 Home、滑动、输入以及 `then=screenshot` 复用缓存帧时响应更快，连续操作与较长思考间隙的额外连接开销更低（#265）。
- 原生控制下 HID 与无障碍会话的默认空闲关闭时间延长至 120 秒和 180 秒，减少 AI 思考间隙反复重建屏幕媒体流；可通过 `IPHONE_CONTROL_HID_IDLE_SECS`（10～3600）按需调整 HID 空闲时间（#264）。
- 每次切换设备及 `select auto` 现在都会在守护进程事件日志里记录发起方（`cli`、`mcp`、`viewer`）和进程号，便于排查设备被谁切走（#264）。
- MCP 会话现在会记住上一次操作的设备：当守护进程在外部被切到另一台设备时，会在发往手机前拦截盲目点击、滑动等操作并提示先查看新设备或显式调用 `iphone_select_device`，避免跨设备误点（#264）。

### 修复

- iPad 横放或倒过来放时，iOS 27 原生控制现在按屏幕坐标读主屏、锁屏和触控 ID 弹窗：自动解锁恢复可用，`iphone_tap_element` 也点得中主屏上的图标（#259）。

## [0.3.7] - 2026-12-04

默认语言改为跟随系统语言，附带的 Agent Skill 现可作为 Claude Code 插件一键安装。

### 升级注意事项

- 未设置 `IPHONE_CONTROL_LANG` 时，输出语言现在改为跟随系统语言（`zh*` 为简体中文，其余为英文），不再固定默认中文。走过首次引导的环境已在 `~/.config/iphone-control/env` 里保存了 `IPHONE_CONTROL_LANG`，不受影响；若在非中文系统上未走引导且希望保持中文，请设置 `IPHONE_CONTROL_LANG=zh`（#257）。

### 新功能

- 可在 Claude Code 中通过 `/plugin install iphone-control --marketplace Derrors/iphone-control` 直接安装官方附带的 Agent Skill（#256）。

### 改进

- 未设置 `IPHONE_CONTROL_LANG` 时，命令行、MCP 工具说明与结果、日志以及控制台会自动按系统语言（`LC_ALL`、`LC_MESSAGES`、`LANG`、`LANGUAGE`）选择中文或英文；`mcp-config` 与首次引导注册 MCP 时现在会始终写入当前 `IPHONE_CONTROL_LANG`，避免不继承终端语言环境的客户端发生语言漂移（#257）。

## [0.3.6] - 2026-12-04

控制更快了，经 Wi-Fi 时尤其明显。

### 改进

- iOS 17–26 的设备在 App 里按 Home 更快了：不再先查有没有系统弹窗；在主屏幕上、以及按了没回到主屏幕时照旧会查（#251）。
- iOS 17–26 的设备连续操作更快了，尤其是经 Wi-Fi 时，不再每次请求都重新连接 WebDriverAgent（#252）。
- iOS 27 及以上，经 Wi-Fi 时控制台上的触摸以及点击、滑动等操作反应快得多，不再要先等半秒以上才到手机（#254）。

## [0.3.5] - 2026-12-03

Linux 上也能经 Wi-Fi 控制；iOS 17–26 的 iPhone 和 iPad 也能经 Wi-Fi 控制。

### 升级注意事项

- Linux 上守护进程现在自己发现经 Wi-Fi 的手机。如果你把 `USBMUXD_SOCKET_ADDRESS` 指向了能列出网络设备的 usbmuxd（比如 netmuxd），请二选一，免得两边同时和同一台手机保持连接：要继续用它，设 `ICTL_WIFI_DISCOVERY=usbmuxd`；要交给守护进程，去掉 `USBMUXD_SOCKET_ADDRESS` 并停掉它（#247）。

### 新功能

- Linux 上可以经 Wi-Fi 控制：守护进程在同一子网里找到打开了 Wi-Fi 控制的手机，拔掉最后一台手机、usbmuxd 退出后仍保持连接。`ICTL_WIFI_DISCOVERY` 选择由谁发现手机；macOS 默认仍用系统的 usbmuxd（#247）。
- iOS 17–26 的 iPhone 和 iPad 也能经 Wi-Fi 控制：`wifi on` 和 `setup` 里的 Wi-Fi 选项现在都支持这些设备（仍要先经 USB 开启）。自带的 WebDriverAgent 只监听手机经认证隧道里的地址，局域网访问不到。经 Wi-Fi 时也支持自动和手动重签（尚未经真机实测）。在 USB 和 Wi-Fi 之间切换时 WebDriverAgent 要重新启动，设备会有几秒到一分钟不可用（#249）。

## [0.3.4] - 2026-12-02

经 Wi-Fi 控制已配对的 iPhone；AI 任务进行中可以补充一句话，不用停掉重开。

### 新功能

- iOS 27 及以上使用原生后端时，已配对的 iPhone 通过 USB 启用无线控制（`iphone-control wifi on`）后，拔线可在同一 MCP 会话中继续操作，几秒内经 Wi-Fi 就绪，插回后自动切回 USB；`wifi off` 立即撤销（#238、#244）。
- 无线安装期间插回 USB，安装和实时画面可以继续。设备恢复就绪后，控制台会重试 H.264 画面，换线后也会刷新已打开的 App 列表（#238）。
- 给进行中的 AI 任务补一句话（「用第二个账号」「跳过领券页」），不用停掉重开：在控制台、`iphone-control task say <id> <话>` 或 `POST /api/agent/tasks/<id>/say` 发送，AI 随下一次工具结果看到，工具还在执行时说的也一样（#242、#243）。

## [0.3.3] - 2026-11-29

同时控制多台设备：每台设备一个实例，两个 agent 可以各控制一台手机，互不影响。

### 升级注意事项

- 有命名实例时不要降级到 0.3.2 或更早的版本：先用 `iphone-control instance remove <名字>` 移除所有命名实例（#232）。
- iOS 17–26 的设备上，0.3.2 在后台留下的 WebDriverAgent 会在 0.3.3 第一次控制它时重新启动，设备可能会要你输一次锁屏密码（「Enable UI Automation」）；之后重启时，手机能确认是记录里的那个进程才直接接上，否则重新启动（#232）。
- 旧版本停用过自动解锁的，升级后每台设备都保持停用，用 `iphone-control unlock-reset --device <UDID>` 逐台恢复（#231）。

### 新功能

- `iphone-control instance add <名字> --device <UDID>` 给另一台设备一个自己的守护进程、控制接口、控制台端口和服务；`instance list`（或 `status --all`）列出所有实例，`instance remove` 移除一个。设备相关的命令（`status`、`devices`、`doctor`、`mcp` 等）加 `--instance <名字>`（或设 `IPHONE_CONTROL_INSTANCE`）就作用于那个实例；`update` 一次处理所有实例，命名实例的服务由 `instance add`、`instance remove` 管，不用 `service`；`--instance <名字> mcp-config` 打印注册 MCP 服务的命令，注册后只控制那台设备（#232）。
- 实例之间共用 Apple ID、签名证书、锁屏密码和控制台登录；一台设备同一时间只归一个实例，别的实例会标出它由哪个实例控制。有命名实例时，默认实例固定在给它选定的那台（#232、#233）。
- `iphone-control update` 一起升级所有实例：任何一个实例有任务在进行时拒绝，升级后各实例按原来的状态启动；升级中途被打断时用 `iphone-control update recover` 收尾（#232）。
- `iphone-control login --reprovision-anisette`（或 `--confirm-anisette-origin`）记下 Anisette 状态的来源；旧版本登录过的，第一次 `instance add` 会提示先做这一步（#232）。

### 改进

- 一台设备自动解锁失败时只停用这一台，其他设备照常自动解锁；`iphone-control unlock-reset` 恢复正在控制的那台，`--device <UDID>` 指定别的设备（#231）。

## [0.3.2] - 2026-11-28

### 新功能

- `iphone_tap_element` 和 `iphone_wait_for`（以及 `iphone_batch` 步骤和控制台）现在支持可选的 `kind`、`id` 和 `match`（`auto`、`exact`、`contains`）复合选择器，可以精准区分同名控件；提供了 `kind` 或 `id` 时允许留空或省略 `text`（#229）。
- `iphone_screenshot` 以及带 `then: "screenshot"` 的操作现在会随截图返回结构化几何信息（`width`、`height`、`point_width`、`point_height`、`region`、`coordinate_scale`），MCP 客户端无需解析文字即可把放大截图中的像素换算回屏幕坐标（#229）。
- 新增官方分层 Agent Skill（`skills/iphone-control/`），提供核心操作闭环、选择器指南、输入与视觉技巧以及排错参考（#229）。

### 改进

- iOS 27 起：无障碍界面树因元素上限、超时、深度上限或系统浮层未读全而提前截断时，列元素和找元素工具现在会明确标出界面未读全及原因，不再静默漏掉元素（#229）。
- `iphone_tap_element` 在真正点击前会复核目标仍在屏幕范围内、屏幕方向未变化，且（iOS 27 起）前台 App 未切换；界面刚变时会中止点击，避免误点到新页面（#229）。
- 控制台打开多个标签页时现在共用一路按需推送的状态流，连接期间暂停冗余轮询并在无人观看或切到后台时休眠，降低守护进程后台开销（#229）。
- macOS：内置 VideoToolbox H.264 编码器现已显式标注 sRGB/BT.709 色彩信息，避免浏览器按 Rec.601 解码导致实时画面偏色（#229）。

## [0.3.1] - 2026-11-28

### 改进

- `~/.config/iphone-control/env` 或守护进程环境中留有已移除的配置项（如 `ICTL_WDA_DETACHED`、`ICTL_AGENT_GATE`）时，守护进程启动日志和 `iphone-control doctor` 现在会给出非致命提示，不再静默忽略（#223）。

### 修复

- 公网 Anisette 服务或苹果开发者接口偶发抖动或超时时，不再导致崩溃或立刻误报「Apple ID 会话已失效」通知；请求会自动重试，例行会话检查也会延后复查（#224）。

## [0.3.0] - 2026-11-26

全面架构、安全、稳定性与性能升级：控制台切换 hyper、iOS 27 无障碍树直读、usbmuxd 实时 USB 热插拔、异常重启告警以及数十项可靠性与性能修复。

### 新功能

- 守护进程重启时会检测上一次是否异常退出（崩溃、`SIGKILL`、断电或看门狗重启），写入日志并通过新增的 `daemon` 通知事件（`iphone-control notify-test daemon`）告警，崩溃循环下自动合并抑制（#219）。

### 改进

- 经 usbmuxd 的 `Listen` 事件流实时感知 USB 插拔，不再最多等 10 秒才开始准备或更新离线状态，同时保留每 10 秒一次的定期巡检兜底（#221）。
- macOS 上向本机控制台 HTTP 接口发出的控制请求现在也能识别调用方进程（经 `libproc`），本机上的 agent 不能再借控制台 HTTP 接口暂停、继续或批准自己的任务（#215）。
- iOS 27 上读界面不再绕一道 WebDriverAgent 样式的 XML：无障碍树直接变成元素树，和 WDA 读到的是同一种。这类手机上自动解锁出错时，提示里不再说「WDA 不可用」（#211）。
- 不需要手机的慢操作不再挡住点击和读界面：`doctor` 先查本机（usbmuxd、Apple ID、ffmpeg）再占用手机，崩溃报告和卸载 App 完全不占用，接着的第二台设备的信息改在后台读（#207）。
- 控制台的服务端改用 hyper（程序里的 HTTP 客户端和 MCP 本来就带着它），换掉手写的 HTTP/1.1。登录、每个请求的检查、局域网走 HTTPS、画面和任务的流都和以前一样；流改成分块发送，不再靠关连接表示结束（#209）。
- 几处更快了：边滑边找（`iphone_scroll_collect`、带 `scroll` 的 `iphone_tap_element`）每滑一次不再重新读界面（每次约省 0.3 秒）；往密码框或网页输入框粘贴，点完「允许粘贴」就返回，不再等满 5 秒；控制台页面压缩后再发（约 290 KB 降到 90 KB）；一台手机的画面打开得慢，不再挡住别的手机的页面；开发者镜像边下载边写盘（#206）。
- 用 WebDriverAgent 的手机开着多个控制台页面时，共用手机上的一路画面，不再每个页面各开一路（多开时可能让 WebDriverAgent 超出 CPU 上限被 iOS 结束）（#188）。
- iOS 17–26 上控制台的画面改经守护进程取；除了 `wda-bridge`，现在只有守护进程和手机打交道（#192）。
- 手机自动解锁或码率切换时，控制台里的手机原生画面只是暂停，不再断开重连（#190）。
- 控制台没人观看时，手机的屏幕视频占用的 CPU 更少（#187）。
- 控制台页面的轮询更少，在后台标签页时不再轮询（#193）。

### 修复

- 长时间运行的 AI 任务不再无限撑大单任务事件日志（上限 16,384 条 / 16 MiB，始终保留开始和结束记录），订阅或重追历史事件也不再阻塞守护进程的其他操作（#218）。
- iOS 27 起：往网页输入框（Safari）输入文字可以用了：「允许粘贴」的提示不用读网页就能找到并点掉，网页在提示回答之前读不出来。以前在这里输入会失败，或者字进去了却报没输进去（#213）。
- iOS 27 起：系统是任何语言都会点「允许粘贴」：按钮文字认不出时，点提示框两个按钮里的前一个（#213）。
- 带 `scroll` 的 `iphone_tap_element` 不再在列表还在慢慢停下时就点：那样点下去只让列表停住，却照样报「已点击」。现在等找到的元素停在原处（最多 2 秒）再点（#213）。
- iOS 27 起、Mac 上没装 ffmpeg 时：浏览器解不了手机 HEVC 时用的 H.264 那一路，控制台直接回绝，不再回一个空的流让页面反复重试；`doctor` 也不再说「不需要 ffmpeg」，而是说明这种画面要装 ffmpeg（`brew install ffmpeg`）（#213）。
- 客户端和守护进程用的语言不同时，守护进程的日志不再中英混杂：什么超时了、WDA 为什么不可用或起不来，都同时存着两种语言，显示时按看的人的语言（#208）。
- `iphone-control update` 说清楚升级前到底要停掉什么（AI 任务、手动开着的 viewer 和 `wda-bridge`；后台的控制台服务和空闲的 MCP 客户端会自动处理），`notify-test --help` 列出 `cert`。README、网站和架构说明重新和代码一致：工具表补上 `iphone_scroll_collect`，通知标题是带设备名的，重启守护进程不会断开 MCP 客户端，画面的几条路径按现在的做法描述（#205）。
- iOS 27 起：原生控制就绪的手机，没人用的时候每 5 分钟检查一次。开发者镜像不在了或隧道不应答时会重新准备，不再一直显示「就绪」，等下一个操作失败才发现；重新挂上镜像后，会重启之前留下的无障碍服务，否则它读不出界面（#204）。
- iOS 27 起：手机上某个进程是什么（前台 App、网页进程），10 分钟后会重新查；SpringBoard 的进程过 1 分钟、或读不出来时也会重新找。否则守护进程连续运行几周后，可能按一个已被别的 App 占用的进程号判断，或在 SpringBoard 重启后漏掉弹窗（#204）。
- 守护进程不再把最近 50 个任务的事件都放在内存里：页面或 `task events` 回放时，从任务的日志文件读（#204）。
- 控制台的 H.264 画面在第一帧之前断开（服务重启、连接断了）时，会过一阵再试，不再永久放弃；只有明确走不通的（没有编码器、浏览器解不了这种编码）才不再试。切换设备前留下的重试，也不会再过后把画面重连一次（#204）。
- AI 任务：某一步在等你确认时，可以先接管（看看或改一下）；问题会一直留着，接管时或交还后都能回答（#201）。
- 任务的事件流被彻底关掉时，控制台不再一直停在「执行中」：任务还在就重新跟上，不在了就标成已停止。重连或刷新页面时也不会再把以前的手势标记重画一遍（#201）。
- 跟着一个忙碌任务的页面或 `task events` 跟不上时，不再错过任务结束而一直挂着；任务结束时把还在进行的步骤都停下（要越出任务范围的一步和它的提问是两步），不会再有一直转圈的步骤；结束后也不会再记任何事件（#201）。
- `task run` 退出前会等命令启动的进程都停下（不理 SIGTERM 的会被强制结束）；停进程组时不再在几秒后对可能已被复用的组号补发 SIGKILL（#201）。
- 用 WebDriverAgent 控制的手机，切换到别的设备后，原来的画面流会结束，不再一直显示旧设备（#201）。
- 手机原生视频转成 H.264 时，ffmpeg 崩溃算作失败，换下一个编码器，不再无休止地重启（#201）。
- `task run --url` 在控制台不应答时，按 Ctrl-C 后 10 秒内也能停下；事件流长时间没动静或发来没有结尾的事件时会放弃（#201）。
- 一个 socket 只会有一个守护进程在跑，两个同时启动也一样；socket 从创建那一刻起就只有自己能访问；根本拿不到锁时如实报错，不再说成已有守护进程（#201）。
- 控制台和登录页只运行它们自己的脚本（带脚本哈希的 Content-Security-Policy），也不会向外部站点发送 Referer（反向代理剥离 `Origin` 时登录表单同样可用）；客户端不读数据时不会一直占着连接（#202、#220）。
- 开着 HTTPS 时，控制台只接受以它实际提供的方式打开的页面发来的操作（HTTPS，或本机的明文 HTTP）（#202）。
- 控制台在生成证书的中途被停掉，下次启动会重新生成，不再因为私钥和证书对不上而起不来（#202）。
- 用 `viewer token remove` 删掉的令牌，即使在同一秒内也会立刻失效；同时运行的几个 `viewer token` 命令不会再互相覆盖改动（#202）。
- `~/.config/iphone-control/env` 里同一个设置写了两次时，以最后一次为准，和后台服务的读法一致（#202）。
- 程序路径里有空格也能装服务；带有 systemd 或 shell 会特殊处理的字符时拒绝安装；升级时暂停过的控制台服务恢复时，不再把它的开机自启打开；配置自动更新任务失败时，连不上服务管理器也不会留下它的文件（#202）。
- 设置文件里写了 `IPHONE_CONTROL_URL` 时，控制台上的 AI 任务也能正常工作（#202）。
- 只读登录时，在画面上按下不再把触摸发给手机（之前每次都会弹一个错误），也不显示指针（#202）。
- iOS 27 起：显示时间或分数（如「6:00」「2/4」）的普通输入框，不再被当成锁屏的密码栏（之前会因此把手机判成锁着）（#203）。
- iOS 27 起：手机列出的某个元素标记和它自己的不一致时，不再把它连同下面的所有内容一起漏掉（#203）。
- 手机发来格式异常的应答时直接拒绝，不再一直读下去或崩溃。包括：无障碍服务的消息分片没完没了或过大、Web Inspector 的拆分消息超过上限、WebDriverAgent 的应答头没有结尾或分块异常。WebDriverAgent 的应答带 trailer 时也不再等到超时（#203）。
- `iphone_web_eval`：页面已经不在时立刻报错，不用等到超时；连接错位后，下一次调用会重新打开连接（#203）。
- macOS：页面取画面慢时，内置视频编码器不再越积越多（#203）。
- 按 Home 时发现有系统弹窗挡着，守护进程的应答现在也会在结构化结果里标出（`alert_reported`），和启动 App、打开链接一样；之前只读结果字段、不看文字的程序会漏掉（#200）。
- 长按和点击一样，连不上 WebDriverAgent 时改用 HID（#200）。
- 执行不了的请求（点击次数为 0、空的点击序列、不认识的按键、坐标不是有效数字）立刻拒绝，不再先排队等手机，也不会清掉缓存的界面（#200）。
- 控制台准备触摸不再算作操作：AI 任务进行中不会被拒，你接管时也不会让 agent 之后重新看一遍（#200）。
- 新版客户端发来带额外字段的列表滚动收集请求，旧版守护进程不再拒绝（#200）。
- 自动解锁不再接受不足 4 位的已存密码，和 `passcode set` 一致；`state.json` 写不出来时不会被换成空文件；通知密钥不会出现在调试输出里（#200）。
- 界面语言不是中文或英文的 Touch ID iPad：上滑后的「触控 ID」提示也认作锁屏，自动解锁会点上面的「使用密码」；之前会把锁着的 iPad 当成已解锁，之后再也不查（#198）。
- 手机（iOS 27 起）发来格式异常的无障碍应答，不会再让守护进程一直忙下去；坐标或时长不是有效数字的触摸会被拒绝，不再崩溃或点到左上角（#198）。
- 手机日志只读从现在起产生的：之前守护进程会把旧日志当成新的（比如以前出现过的「Enable UI Automation」密码框），`iphone_app_logs` 也会把它们当成刚记下的（#198）。
- 重签时，Apple ID 会话和新的签名私钥一写出就收紧权限；超时也不留下临时目录；不会留下写了一半的安装包（#198）。
- macOS：内置视频编码器解 JPEG 时的一个内存安全问题已修复（#198）。
- iOS 27 起：控制台在后台检查手机时来了操作，检查中途让路后无障碍连接不再停在半条消息上；这类检查也不再重启手机的无障碍服务，要不要重启只由操作决定（#197）。
- 任务暂停很久时，控制台的后台检查不再一直跑不了（#197）。
- 切回一台在后台准备好的手机时，即使守护进程当时正忙也马上生效，之前可能要等 10 秒；守护进程同时最多服务 256 个客户端，更多的排队等候（#197）。
- 限定了 App 范围的 AI 任务：操作拿到手机后再查一次前台 App，以防期间换了别的 App；`iphone_web_eval` 按显示页面的 App 检查（#197）。
- `iphone_tap_element` 的边滑边找和 `iphone_wait_for` 在任务暂停、被接管或调用方离开时立刻停下，不再占着手机等到超时；守护进程也把边滑边找限制在 15 次以内（#197）。
- 控制台服务拒绝格式不对的请求，精心构造的链接不能再把浏览器从控制台跳到别的网站；也不再为没登录的人等请求体（#196）。
- 控制台上的 AI 任务：以 `--` 开头的任务描述不再被 agent 当成选项；agent 的命令行里不再有任务口令，环境里也没有通知密钥（#196）。
- 页面发来格式不对的视频回执时，画面不再卡住（#196）。
- iOS 17–18：开发者镜像按这些版本需要的方式挂载，WebDriverAgent 又能在上面启动了（#186）。
- `status`、`doctor` 和事件日志里的时间改为本地时间并标明时区，之前显示的是 UTC 却没有说明（#184）。
- `iphone-control update`、`service` 和控制台更新面板里的报错跟随界面语言，之前总是英文（#184）。
- 空闲的 `iphone-control mcp`（Claude Desktop、Cursor、Claude Code 等一直开着）不再挡住更新安装，升级后下一次调用自动连上新的守护进程（#190）。
- 原生控制的手机（iOS 27 起）不再因为别的设备用过 WebDriverAgent 而触发 WebDriverAgent 重签和每天一次的 Apple ID 会话检查（以及「会话失效」提醒）（#187）。
- 重签完成后马上启动新的 WebDriverAgent（#187）。
- 按住再拖（`iphone_swipe` 带 `hold`）中途失败或超时时会抬起手指，不再留着按下的状态（#187）。
- 手机那边的数据流出错时，程序不会再无限占用内存（#187）。
- 原生控制时截图说明写「经 CoreDevice」，不再写「经 HID」（#187）。
- 守护进程开着屏幕媒体流就退出（卡死被重启、崩溃或被结束）后，手机不再一直显示「正在被查看」、一直不自动锁屏（#193）。
- HTTP 上的 MCP（`/mcp`）接受分块（chunked）发送的请求体（有的客户端和反向代理这样发），流式的回答也明确结束，代理能分清正常结束和连接中断（#189）。
- 控制台服务能接更多连接，满了时回 503，不再悄悄断开新连接（#189）。
- 浏览器解不了 HEVC、要把手机原生视频转成 H.264 的控制台页面同时最多 4 个，再多的等有页面关掉后重试（#193）。
- 停止控制台（`systemctl stop`、升级、Ctrl-C）时一并结束从页面启动的 AI 任务的 agent，之前它们会自己继续运行（#189）。

## [0.2.14] - 2026-11-24

### 新功能

- Intel 芯片的 Mac（macOS 11 及以上）可以用一行命令或 Homebrew 安装，也能用 `iphone-control update` 升级；这些版本还没在真正的 Intel Mac 上测过，遇到问题欢迎反馈（#182）。

### 修复

- 同一 Wi-Fi 里的其他设备不能再访问手机上的 WebDriverAgent；旧版本启动的 WebDriverAgent 在升级后会重启一次（#180）。

## [0.2.13] - 2026-11-24

### 修复

- 系统语言为英语、法语、德语、西班牙语等非中文的 iPhone 也能自动解锁，之前会一位密码都没输入就放弃（#174）。

## [0.2.12] - 2026-11-24

### 新功能

- Agent 可以跨屏收集列表内容，找到目标行后停留在当前页面（#170）。
- 点击、滑动和输入文字会区分已发送、未发送和结果未知，方便 Agent 判断是否先读屏再重试（#170）。

## [0.2.11] - 2026-11-23

### 修复

- `iphone-control login` 和设置向导不再在核对密码之前就收到苹果的 HTTP 403。发给苹果的 `X-MMe-Client-Info` 头被转成了小写（`mac os x`），苹果现在会拒绝这样的请求（#171）。

## [0.2.10] - 2026-11-22

### 升级注意事项

- MCP 工具收到不认识的参数时改为报错、什么都不做，不再忽略。以前参数名拼错、或者用了新版本才有的参数，调用会按默认行为执行并报成功：`iphone_wait_for` 带 `state: "disappeared"` 时直接回答文字已出现（#158）。报错里会列出这个工具接受的参数。没有声明 `then` 的工具传 `then`、`iphone_batch` 的单个步骤里传 `then` 也会报错（批量的 `then` 写在批量本身）。

### 新功能

- `iphone_type_text` 支持 `replace: true`（文字为空时清空输入框），核对替换后的输入框全文后才按回车。原生控制下替换失败时会取消全选，原文保留；经 WDA（iOS 26 及以前，或 `ICTL_IOS_BACKEND=wda`）时先清空再输入，失败时会说明原文已删掉（#162）。
- `iphone_list_elements` 的结构化结果会说明匹配数量和是否被 `limit` 截断（#159）。
- `iphone_wait_for` 支持等待文字消失；读屏不完整时不会误报成功（#159）。

## [0.2.9] - 2026-11-18

### 修复

- 原生控制（iOS 27）下，手机上的无障碍服务不再应答时，读界面不会再一直失败到重新插线为止；会自动把它重启（#152）。
- 原生控制（iOS 27）下，自动解锁不会再在密码键盘已经出来时报「调不出锁屏密码键盘」（#154）。
- 原生控制（iOS 27）下，按 Home 后马上启动的 App 不会再被送回主屏幕，守护进程刚启动后的头几个操作以前常常这样（#155）。
- 原生控制（iOS 27）下，手机上的无障碍服务把每个 App 都读成空的时，读界面不会再一直失败；这时也会自动把它重启（#156）。

## [0.2.8] - 2026-11-18

### 新功能

- `iphone_tap` 新增 `count`：在同一点一次连点几下，双击和要短时间内连点几下的入口都能点到（#141）。
- `iphone_batch` 新增 `one_gesture`：一串坐标点击（比如键盘上的键）放进一个手势里点完，快一倍左右（#143）。
- `iphone_swipe` 新增 `hold`：先按住再移动，主屏幕图标等要先长按才拿得起来的东西也能拖动了（#144）。
- `iphone_tap_element` 新增 `scroll`（`down` / `up`）和 `max_scrolls`：屏幕上没有时边滑边找，找到就点（#147）。

### 改进

- 同一个操作原样重做、界面还是没变时，结果里说明已经连续几次，并提示换个做法（#145）。
- 操作前先自动解锁了的话，结果里会说明，并写明用了多久（#135）。

### 修复

- App 内浏览器里的元素位置不再整体偏下一个导航栏的高度，按文字点击能点中（#139）。
- 第一次启动系统 App 时，不再被隐私说明页卡住一分钟、还让 WDA 重启；马上说明被说明页挡着（#148）。
- 原生控制（iOS 27）下，设置页底部悬浮搜索栏下面的行不再隔着搜索栏去点、打开搜索（#150）。
- `iphone_tap_element` 什么都没点到时，带 `then` 不再说「操作可能没生效」，返回也更快（#149）。
- 几个慢的 WDA 请求不再累计成一次不必要的 WDA 重启（#140）。

## [0.2.7] - 2026-11-15

### 升级注意事项

- iOS 27 及以上的手机改用原生控制。想继续用 WebDriverAgent，在 `~/.config/iphone-control/env` 里设 `ICTL_IOS_BACKEND=wda`（#123）。
- 从源码编译需要 Rust 1.89（#119）。
- 去掉了 `ICTL_WDA_DETACHED`：WDA 现在总在后台启动，设置文件里留着这一项也不起作用（#125）。

### 新功能

- iOS 27 及以上不再需要 WebDriverAgent：不用 Apple ID、不用签名，几秒就绪。iOS 26 及以下不变（#123）。
- WebDriverAgent 不可用时也能输入中文等非 ASCII 文字，手机询问时点「允许粘贴」（#118）。
- 带 `then` 的操作会说明界面变没变，Agent 能看出点击没生效（#121）。

### 改进

- WDA 在锁屏时也能启动，守护进程重启、升级时它不跟着断（#125）。
- 依赖升级（#119）。

### 修复

- 机器很忙时，引导菜单里在半个按键之后按的 Ctrl+C 不再被忽略（#131）。
- 原生控制的手机上，`iphone-control status` 显示「原生」，不再提示去装 WDA（#127）。
- `service stop`、`service uninstall` 也会结束后台启动的 WDA，每台手机各用各的（#124）。
- 粘贴到手机上的文字不再经「通用剪贴板」传到 Mac（#122）。
- 弹着通知横幅时，读到的是 App 的元素，不再是横幅的（#121）。
- 机器很忙时，引导菜单里的方向键不再变成字母（#120）。
- WDA 没及时应答的点击、按键，不会过一阵又落到屏幕上（#118）。
- 元素特别多的界面读得更快，列表被截短时会说明（#118）。
- 停一会儿后的第一次点按不再等重新读屏幕尺寸（#110）。
- 控制台的 H.264 或手机视频启动慢时会再试，不再一直停在 MJPEG（#109）。
- 控制台上的滑动返回更快（#108）。
- 守护进程重启后，部分设备第一次按 Home 不再慢（#107）。

## [0.2.6] - 2026-11-14

### 新功能

- 控制台画面的弱网模式，在「设置」里打开，流量约减一半（#104、#105）。

### 改进

- 控制台复用连接，Wi-Fi 下点按和查询的响应快了好几倍（#103）。

### 修复

- 控制台上手机自己的视频在 Wi-Fi 下不再卡顿（#100）。
- 控制台的点按和 Home 不再排在页面的后台查询后面（#101）。
- 控制台上按 Home 的响应时间约减一半（#102）。
- 手机重开屏幕媒体流后，控制台会重新接上画面（#104）。

## [0.2.5] - 2026-11-14

### 升级注意事项

- `--url` 指向另一台机器时必须用 `https://`（自签证书加 `--ca`），本机的 `http://127.0.0.1` 照旧（#89）。
- 只读令牌不再让手机自动解锁（#89）。

### 改进

- 登录页和控制台风格一致，有自己的明暗和语言切换（#97）。
- 守护进程或 WDA 重启后约快 10 秒就绪（#90）。
- 等「Enable UI Automation」密码时，手机上大部分时间都有密码框可输（#90）。
- WDA 卡死后约 35 秒重启，原来要 90 秒（#90）。
- 守护进程重启时，命令、MCP 调用和控制台会等它回来，不再直接失败（#90）。
- 输错令牌太多次不再连正确的令牌也拒绝（#89）。

### 修复

- 没有 WDA 时，iOS 27 以下的设备点按、滑动会马上说明需要 WDA（#98）。
- 确认不再冲掉你的暂停或接管，同时出现两个确认时依次问（#88）。
- 你暂停、接管或交还前 Agent 刚发出的一步，不会在之后才执行（#88）。
- 交还控制后，Agent 要先看过屏幕才能操作（#88）。
- 删除或更换登录令牌后，用它打开的连接 5 秒内全部断开（#89）。
- 控制台启动的 Agent 改在私有目录里工作，不再用 `/tmp`（#89）。
- 控制台出错后照常接受连接，并断开卡住的连接（#88）。
- 断电时写了一半的任务记录会被清理（#88）。

## [0.2.4] - 2026-11-14

### 升级注意事项

- 控制台和它的 `/mcp` 要登录了。运行 `iphone-control viewer token`，打开它打印的链接；经 HTTP 接入的 MCP 客户端带 `Authorization: Bearer <令牌>`。命令行和 stdio 方式的 MCP 不受影响（#79）。
- 开了 `--lan` 时，局域网里走 HTTPS，第一次打开时核对 `service status` 显示的证书指纹（#76）。
- `ICTL_AGENT_GATE`、`ICTL_AGENT_TOKEN` 改成 `IPHONE_CONTROL_TASK_TOKEN`（#64）。

### 新功能

- 任何 Agent 都能用 AI 任务：`iphone-control task run -- <命令>`，用 `task list`、`events`、`pause`、`resume`、`takeover`、`handback`、`stop`、`approve`、`reject` 控制（#64）。
- 任务可以限定 App：`task run --app`，或控制台上的 App 按钮。到了别的 App，每一步都先等你确认（#69、#70）。
- Agent 不能暂停、批准或以其他方式控制自己的任务（#75）。
- 页面刷新后，控制台会接上正在进行的任务，包括在别处开的（#64）。
- `viewer --lan` 把控制台经 HTTPS 开放到局域网（#72、#76）。
- 控制台同一端口提供 MCP over HTTP（`/mcp`）（#77）。
- 有名字的登录令牌，可以是只读的：`viewer token add <名字> [--read-only]`（#80）。
- 操作另一台机器上的手机：`mcp --url` 转到它的 `/mcp`，`task … --url` 在那里开任务、控制任务（#80、#82）。
- `service viewer install` 把控制台装成后台服务（#74）。
- 设置菜单可以用方向键选择；`iphone-control completions <shell>` 生成补全脚本（#71）。

### 改进

- 任务由守护进程管理：任务进行中，其他客户端只能看、不能操作（#64）。
- 画面只能用上方的 − / + 缩放，不再响应捏合（#68）。

### 修复

- 部分 iPhone 锁屏从约 10 秒降到约 2 秒，iOS 27 以下的 iPad 也能锁屏了（#59、#63）。
- WDA 还应答 `/status`、其他请求都不应答时，约 30 秒内会被重启（#60、#62）。
- 锁屏失败时如实说明两种锁屏办法各自的结果，不再报「WDA 刚掉线」（#61）。
- iOS 27 上，手机视频里看不到的系统弹窗会画在画面上，可以直接点（#67）。
- 控制台上的任务总结按格式显示，不再是 Markdown 原文（#66）。
- 接着多台设备时，每台的屏幕尺寸都记住，不再只记最后一台（#86）。
- 通知标题写设备自己的名字，不再一律写「iPhone」（#85）。
- 升级不再偶尔因「Text file busy」失败（#81）。
- `task finish` 之后，`task run` 保留命令自己的退出码（#78）。
- 在设置菜单里长按方向键不再回显按键序列（#73）。

## [0.2.3] - 2026-11-13

### 升级注意事项

- 从 0.2.2 升级要手动一次：脚本安装运行 `iphone-control update apply`，Homebrew 运行 `brew upgrade iphone-control`，Debian / Ubuntu 运行 `sudo apt install ./<文件名>.deb`。之后直接用 `iphone-control update`（#51）。
- 去掉了 `update rollback`。新版本起不来时仍会自动换回旧版本（#52）。

### 新功能

- `iphone-control update` 检查并安装新稳定版，支持脚本安装的服务、Homebrew 和 `.deb`。安装前会先问，`--yes` 跳过（#51、#52）。
- Debian 软件包有签名，安装前会验证（#52）。

### 修复

- 控制台显示 H.264 或 MJPEG 时，WDA 不再每 1～2 分钟被 iOS 杀掉（#55）。
- 控制台的触控恢复灵敏（#54）。
- `iphone-control status | head -1` 这类用法不再报「Broken pipe」崩溃（#53）。

## [0.2.2] - 2026-11-12

### 升级注意事项

- 新装用签名 GitHub Release 里的 `install.sh`，需要 Python 3 和 OpenSSL 3。旧版脚本安装要先用原脚本卸载，设置和设备数据会保留（#44）。

### 新功能

- 检查更新：`iphone-control update check`，或控制台的「关于与更新」（#44）。
- 脚本安装用 `update apply` 升级，`update policy auto-patch` 可开启自动安装签名补丁（#44）。
- 控制台改版，适配宽窄窗口，显示设备名称和外框（#45）。

### 修复

- 换机、转屏或断流后，点按和触控会被拒绝，不再点到旧位置（#45）。
- 关闭或冻结的标签页会释放画面连接（#45）。

## [0.2.1] - 2026-11-12

### 新功能

- iOS 27 及以上，控制台直接显示手机自己的视频：HEVC，约 60 帧，原生分辨率（#42）。
- 其他情况用 H.264，流量约为原来的 1/15，能用硬件编码就用（#42）。
- 实验开关 `ICTL_WDA_DETACHED=1`：在后台启动 WDA，锁屏时也能启动（#41）。

### 修复

- iOS 27 及以上，开着控制台时 WDA 不再每隔几分钟被 iOS 杀掉（#42）。

## [0.2.0] - 2026-11-11

### 升级注意事项

- 不再发布 Docker 镜像。先停掉容器（`docker compose down`），改用 `install.sh`、Homebrew 或 `.deb`。
- 想保留 Apple ID 会话、签好的 WDA 和解锁密码，先把容器的 `./data` 复制到 `~/.local/share/iphone-control`（[做法](https://derrors.github.io/iphone-control/deploy/backup)）。手机可能会再问一次是否信任这台电脑。
- 设置从 `.env` 搬到 `~/.config/iphone-control/env`。
- 守护进程不再自己运行 usbmuxd。Linux 上装系统的（`sudo apt install usbmuxd`），之前为容器屏蔽过的要解除屏蔽。
- 重新注册 MCP 服务：首次引导会做，或运行 `iphone-control mcp-config` 打印的命令。

### 新功能

- 一行安装：macOS（Apple Silicon）和 Linux 用 `install.sh`，还有 Homebrew 和 Debian 12+ / Ubuntu 22.04+ 的 `.deb`，都带后台服务。
- 首次引导：装好后运行 `iphone-control`；`setup --reconfigure` 可以重做任意一部分。
- `iphone-control service install|uninstall|start|stop|restart|status`。
- 控制台上的 AI 任务：输入任务，Claude Code 或 Codex 在手机上完成。随时可以暂停、接管或停止，付款、删除、发送前会先问你。
- 签名证书被吊销时会自动发现并重新签名。
- 控制台跟着切换的设备走，说明没有画面的原因，还能签名并安装 WDA。

### 改进

- 新的控制台：AI 助手、可缩放的实时画面、带 App 和元素的设备面板，中英文都有。
- iOS 27 及以上，画面像触屏一样操作：一次点按约 20 毫秒，原来约 530 毫秒。
- 画面约每秒 50 帧。

### 修复

- iOS 27 以下，控制台的鼠标滚轮恢复可用。
- 新款 iPhone 上 `lock`、`home` 快了很多，界面有动画时点按不再要 26 秒。
- iPad 上 App 切换动画中按的 Home 会再补按一次。
- 重启后，守护进程沿用上次就绪的设备。
- 守护进程还没选好设备时，`iphone-control viewer` 也能启动。
- WDA 报 `unexpected response`、没开 Web Inspector、连不上守护进程时，提示更清楚。
- `iphone_app_logs` 不再返回 Info 级别的日志。

## [0.1.5] - 2026-11-10

### 新功能

- 英文：`IPHONE_CONTROL_LANG=en` 切换工具、命令行、日志和通知的语言。
- `iphone-control viewer`：在浏览器里看着手机操作。
- 开发者工具（`IPHONE_CONTROL_DEV_TOOLS=1`）：App 日志、崩溃报告、安装和卸载 App、Safari 的 Web Inspector。

### 修复

- 所有系统语言下，元素列表都去掉滚动条。
- `iphone_uninstall_app` 拒绝不完整或有歧义的名字。
- 安装 App 和重新签名不再同时上传。
- 守护进程卡死时自己退出，由服务重启。
- 用 HID 后备时内存不再增长，`usbmuxd.log` 会轮转。

## [0.1.4] - 2026-11-07

### 改进

- 不再往 `ICTL_DDI_DIR` 里写东西；只有默认缓存在挂载失败三次后重新下载。
- `debug` 子命令要用 `--features debug-cmds` 编译。

### 修复

- 安全：`zip` 升级到 9.4.1，修复 GHSA-m665-v7pm-7grj 等问题，实际影响很小。
- 连接断开的操作不再经 HID 重做一遍。
- 访问手机、usbmuxd 和苹果服务器都有时限，守护进程不会卡死在这些调用上。
- 重新连接或切换设备后，一分钟内检查是否要重新签名。
- 取消 MCP 调用会真的停下，包括 `iphone_batch` 剩下的步骤；设备变了，批量操作也会停。
- 超时的 HID 会话不再让手机的屏幕流一直开着。
- 旧的 WDA 不会被误判为已就绪，WDA 刚掉线时会如实报告。
- iPad：锁屏时启动 WDA 后自动解锁照常工作，侧栏的行又能按名字点了。
- `doctor` 不再把苹果键盘当成手机。

## [0.1.3] - 2026-11-07

### 升级注意事项

- 自动解锁密码改为按设备保存。升级前只接着存过密码的那台设备，或先清掉密码，再用 `passcode set --device <UDID>` 逐台设置。
- 所有客户端共用设备选择，`select` 的选择在重启后保留。
- 没有 WDA 时，横屏状态下不要把设备转到另一侧横屏。

### 新功能

- 选择要控制的设备：`iphone_list_devices`、`iphone_select_device`，或命令 `devices`、`select`。
- 自动解锁密码按设备保存。

### 修复

- 屏幕尺寸跟着转屏变：截图不再被拉伸、元素不再丢失，iPad 横屏坐标正确。
- HID 后备的点按和滑动在横屏下正确，方向不明时会拒绝。
- Touch ID 设备自动解锁时先点「使用密码」，并核对数字键盘。
- usbmuxd 列表顺序变化时，不再跳到另一台设备。
- `doctor`、`status` 和重新签名读当前设备自己的 WDA 描述文件。
- `setup` 等到设备就绪再签名，`open_url` 等 App 打开后再返回。
- 切换设备后不再沿用上一台的 App 列表和屏幕尺寸。
- `IPHONE_UDID` 指向的设备不在时，不再每 30 秒重启 usbmuxd；容器里能认出第二台设备。

## [0.1.2] - 2026-11-04

### 新功能

- 预编译的 macOS 二进制（Apple Silicon，macOS 11+）。没有公证，见 macOS 指南。

## [0.1.1] - 2026-11-04

### 新功能

- 支持 macOS（Apple Silicon），不需要 Xcode。

### 改进

- 工具说明写清楚每个工具什么时候用、返回什么。
- 发布文件改名为 `iphone-control-vX.Y.Z-linux-<arch>.tar.gz`。

### 修复

- iPhone 12 mini 等手机上 `home`、`lock` 和自动解锁时的唤醒恢复可用。
- 用系统 usbmuxd 时，短暂断开后能自己重连。
- `doctor` 在 macOS 上可用。

## [0.1.0] - 2026-11-02

首个公开版本。

### 新功能

- 守护进程管理手机：配对、开发者模式、开发者镜像、隧道和 WebDriverAgent，拔线、重启后自动恢复。
- MCP 服务，15 个工具：截图、元素、点按、滑动、输入（支持中文）、按键、App、链接、等待和批量操作。
- WDA 不可用时的 HID 后备。
- 用免费 Apple ID 签名 WDA，过期前自动重签。
- Bark、Telegram 通知，可选的自动解锁。
- `setup`、`doctor`、`status`、`mcp-config`。
- Docker 镜像和预编译的 Linux 二进制。

[Unreleased]: https://github.com/Derrors/iphone-control/compare/v0.6.1...HEAD
[0.6.1]: https://github.com/Derrors/iphone-control/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/Derrors/iphone-control/compare/v0.5.5...v0.6.0
[0.5.5]: https://github.com/Derrors/iphone-control/compare/v0.5.4...v0.5.5
[0.5.4]: https://github.com/Derrors/iphone-control/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/Derrors/iphone-control/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/Derrors/iphone-control/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/Derrors/iphone-control/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/Derrors/iphone-control/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/Derrors/iphone-control/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/Derrors/iphone-control/compare/v0.3.8...v0.4.0
[0.3.8]: https://github.com/Derrors/iphone-control/compare/v0.3.7...v0.3.8
[0.3.7]: https://github.com/Derrors/iphone-control/compare/v0.3.6...v0.3.7
[0.3.6]: https://github.com/Derrors/iphone-control/compare/v0.3.5...v0.3.6
[0.3.5]: https://github.com/Derrors/iphone-control/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/Derrors/iphone-control/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/Derrors/iphone-control/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/Derrors/iphone-control/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/Derrors/iphone-control/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/Derrors/iphone-control/compare/v0.2.14...v0.3.0
[0.2.14]: https://github.com/Derrors/iphone-control/compare/v0.2.13...v0.2.14
[0.2.13]: https://github.com/Derrors/iphone-control/compare/v0.2.12...v0.2.13
[0.2.12]: https://github.com/Derrors/iphone-control/compare/v0.2.11...v0.2.12
[0.2.11]: https://github.com/Derrors/iphone-control/compare/v0.2.10...v0.2.11
[0.2.10]: https://github.com/Derrors/iphone-control/compare/v0.2.9...v0.2.10
[0.2.9]: https://github.com/Derrors/iphone-control/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/Derrors/iphone-control/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/Derrors/iphone-control/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/Derrors/iphone-control/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/Derrors/iphone-control/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/Derrors/iphone-control/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/Derrors/iphone-control/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/Derrors/iphone-control/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Derrors/iphone-control/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Derrors/iphone-control/compare/v0.1.5...v0.2.0
[0.1.5]: https://github.com/Derrors/iphone-control/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/Derrors/iphone-control/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/Derrors/iphone-control/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/Derrors/iphone-control/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/Derrors/iphone-control/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/Derrors/iphone-control/releases/tag/v0.1.0
