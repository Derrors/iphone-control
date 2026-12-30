---
description: "iphone-control 全部 22 个核心 MCP 工具与 8 个可选开发者工具（日志、崩溃、安装 App、Web Inspector、受控 AFC 文件收发）参数与用法说明。"
---

# 工具一览

MCP 服务提供 22 个工具，开启[开发者工具](#开发者工具-显式开启)后 30 个。坐标单位是**点**，和整屏截图的像素一一对应（iPhone 15 Pro Max 是 430×932），agent 从截图上读到的位置可以直接点。坐标随屏幕方向变化：转屏后同一个位置的坐标不同，要重新截图。不同设备屏幕尺寸不同，iPad mini 5 竖放是 768×1024。

## 看屏幕

| 工具 | 作用 |
|---|---|
| `iphone_status` | 是否就绪、控制方式（原生或 WDA）、是否锁屏、前台 App、屏幕尺寸 |
| `iphone_screenshot` | 截图；给出 `x`、`y`、`width`、`height` 时只返回这块区域的放大图，看清小字和小图标。`grid` 叠加点坐标网格，`mark_last_tap` 用红十字标出上次点击或长按的位置 |
| `iphone_list_elements` | 列出屏幕上带文字的元素：类型、文字、中心点、尺寸；`filter` 可按文字或类型筛选。结构化输出含 `matched_count`（本次读到且匹配的元素数）和 `truncated`（是否受 `limit` 截断）；原生读树提前截断时还会返回 `incomplete: true` 与 `incomplete_reason`（`element_limit` / `timeout` / `depth_limit` / `unreadable` / `overlays_incomplete`）；若完整未过滤界面几乎没有细粒度无障碍控件（如游戏、地图、自绘画布），会返回 `sparse_tree: true` 并提示改用 `iphone_screenshot(grid=true)` 按坐标操作。操作和批量的 `then: "elements"` 也返回这些字段 |
| `iphone_wait_for` | 默认等文字出现，支持 `kind`（元素类型）、`id`（精确 accessibility identifier）、`match`（`auto` / `exact` / `contains`）以及 `within` / `within_kind`（限定在包含指定文字或类型的行/弹窗/容器内）；传入 `kind` 或 `id` 时 `text` 可为空字符串。`state: "disappeared"` 等当前界面不再匹配。输入框里正在编辑的字不计入匹配。`timeout` 默认 5 秒，最多 30 秒 |
| `iphone_wait_auth` | 暂停自动化并推送脱敏 `auth-required` 通知，等待人在手机上完成 Face ID / Touch ID / 密码 / 验证码 / 登录等人工认证（`reason` 必填 ≤ 200 字，`timeout` 默认 120 秒、范围 10～600 秒，可选 `expect_text` 命中即返回）；不长持设备锁、无人看画面时先释放空闲原生 HID 会话以便弹出软键盘与 Face ID，等待期间容忍 `Takeover`/`Paused`、对 `stop`/`say` 零延迟唤醒，完成后返回最新 `screen_gen` |
| `iphone_list_apps` | 已安装的 App；只读，没有 `then` |
| `iphone_annotate` | 仅在控制台实时画面上叠加点坐标非阻断标注（`box` / `point` / `arrow` / `clear`，默认样式 `guide` 琥珀色虚线，支持 `label` 脱敏标签与 `ttl_ms` 500～30000 ms，默认 4000 ms，最多保留 8 条），不触碰手机也不增加 `screen_gen`；在 `drive` / `dry_run` / `guide` 模式下可用，`read_only` 模式下拒绝；也可在 `iphone_batch` 中配合 `{{var}}` 使用 |

开启[自动解锁](./auto-unlock)时，手机锁着的话，`iphone_screenshot`、`iphone_list_elements`、`iphone_wait_for` 仅在默认的 `drive` 模式下会先自动解锁；在 `dry_run`、`guide`、`read_only` 模式下不会触碰或解锁锁屏手机，直接报错提示先手动解锁。这些工具标为「只读」，指的是不改界面内容。`iphone_status`、`iphone_wait_auth`、`iphone_list_apps` 始终不会解锁。

## 操作

| 工具 | 作用 |
|---|---|
| `iphone_tap` | 按坐标点击；`count` 在同一点连点（双击、要短时间内连点几下的入口） |
| `iphone_scroll_collect` | 逐屏滚动收集列表行，支持按文字过滤和看到目标就停止。默认在屏幕正中滑动；iPad 分栏界面（设置、邮件）用 `x` 指定滚动哪一栏，比如左栏。操作被暂停或接管时，仍连接的客户端会收到已读到的行和停止原因 `interrupted`。手机停留在最后一屏。 |
| `iphone_tap_element` | 按文字点击，支持 `kind`（元素类型）、`id`（精确 accessibility identifier）、`match`（`auto` / `exact` / `contains`；传入 `kind` 或 `id` 时 `text` 可为空字符串）、`within` / `within_kind`（把匹配限定在某一行、表格或弹窗容器内，例如只点 Alice 那一行的 Delete），以及可选 `method`（`auto` 默认 / `hid` 坐标点击 / `ax` iOS 27+ 原生无障碍 Press 动作；WDA 设备显式传 `ax` 预检拒绝，且同样穿过敏感按钮人工确认）；中心被悬浮栏、键盘挡住时改点露出来的部分，整个被挡住就不点。带 `scroll`（`down` / `up`）时，屏幕上没有就慢慢边滑边找，找到就点，滑到底或滑满 `max_scrolls`（默认 8）次为止 |
| `iphone_long_press` | 长按；`seconds` 默认 1，最多 10 |
| `iphone_swipe` | 滑动；列表停稳后才返回。`seconds` 默认 0.3，最多 10。`hold` 先在起点按住几秒再移动，用来拖动要先长按才拿得起来的东西（主屏幕图标、可排序的列表项），0.6 左右即可；`seconds + hold` 总计不超过 10 秒 |
| `iphone_pinch` | 以 `(x, y)` 为中心执行双指缩放/旋转：`scale`（`0.1..=10.0`，默认 `1.0`，`>1` 放大、`<1` 缩小）、`rotation_deg`（`-360..=360` 顺时针角度，默认 `0`）、`seconds`（`0.1..=10.0`，默认 `0.35`）。自动按屏幕边界计算安全旋转半径，过贴边或空手势在预检拒绝；iOS 27+ 走多点触控 HID（含双指释放恢复），iOS 17–26 走 WDA W3C 双指手势；也可在 `iphone_batch` 中配合 `{{var}}` 使用 |
| `iphone_type_text` | 在当前输入框输入文字（支持中文），输完读回核对，丢字会补上；`submit` 时按回车。输入密码、验证码等敏感内容时传 `secret: true`：手机端照常输入，但在 AI 任务日志和控制台里只显示 `••••••`。`replace: true` 替换当前普通输入框的全文（`text` 为空时清空），核对全文后才会按回车；原生控制下先选中原文再粘贴覆盖，失败时原文还在（开启 `IPHONE_CONTROL_TYPE_KEYS` 后若按键已发出才失败，原文可能已被改写）；经 WDA 时先清空输入框，清空后失败原文就没了 |
| `iphone_fill_secret` | 使用宿主机环境变量中的不透明密钥句柄（格式 `env://ICTL_SECRET_<NAME>`，需在守护进程显式配置 `IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1`）填入当前获焦的真实 `SecureTextField` 密码框（可选 `submit: true` 按回车），密钥明文全程不进入模型上下文、MCP 响应或任务日志；普通输入框即使标着「密码」也硬拒绝，绝不盲输（无视 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK`）；AI 任务内默认发起零明文人工确认并做 TOCTOU 二次校验；原生控制粘贴后立即强制清理设备剪贴板与内存缓冲；支持 `dry_run` 预演（零按键/零剪贴板）与 `iphone_batch` 静态句柄步骤（禁止 `{{var}}` 注入句柄名） |
| `iphone_press_button` | `home`、`volume_up`、`volume_down`、`lock` |
| `iphone_launch_app` / `iphone_terminate_app` | 启动 / 结束 App，可以用名字（如「设置」）或 Bundle ID。按名字查找时先精确匹配显示名，再匹配内置的 32 个常见系统 App 英/简/繁别名（如 `Settings`/`设置`/`設定`、`Photos`/`相册`、`Messages`/`信息`），最后不区分大小写子串匹配（自动忽略隐藏系统服务）。启动时若目标 App 已在前台（SpringBoard 除外），核查无阻塞弹窗后直接返回，不触发冗余重启 |
| `iphone_open_url` | 打开链接或 URL Scheme |
| `iphone_batch` | 一次执行结构化批量步骤（展开后总节点数最多 20 步，`when` 最大嵌套 3 层，无循环），出错就停。除动作与 `wait` 外，内置 `assert`（`timeout=0` 零轮询即时查树或 `timeout` 0–10 秒等待 `present`/`absent`，失败报 `assertion_failed`）、`when`（即时查树按 `present`/`absent` 走 `then_steps` / 可选 `else_steps`，未走分支计入 `skipped_steps`）、`read_field`（按选择器提取 `value_or_label`/`value`/`label`/`id`/`kind`/`x`/`y`/`width`/`height`/`center_x`/`center_y` 到变量 `into`，最多 16 变量、单值 ≤ 1024 字符，命中 `SecureTextField` 读 `value`/`value_or_label` 硬拒防泄密，`required=false` 支持 `default`）及 `{{var}}` 运行时插值（数值坐标仅允许精确单占位符 `"{{cx}}"`，替换后二次校验并走守护进程全部执行点门禁；结果输出至 `structuredContent.batch.vars`）。步骤全是顶层静态坐标点击时，`one_gesture` 把它们放进一个手势里依次点完（与结构化原语和 `{{var}}` 互斥）。`stop_on_app_change` 在前台 App 意外切换时停下。MCP 客户端取消调用或自动选台发生设备切换时也会立即停下报错 |

点击、长按、滑动、输入和 `iphone_batch` 都会在 `structuredContent.delivery` 中明确报告输入的发送状态（使用 `then` / `expect_*` 时，界面回读与断言结果另由 `readback` / `expectation` 报告；批量调用还会附带 `structuredContent.batch` 逐步状态，任何步骤出现 `unknown` 都会强制硬停不再执行后续步骤）。观测类与动作类工具同时透传单调递增的 `structuredContent.screen_gen`，配合动作上的 `expect_screen_gen` 可在屏幕已变化（含审批期间变动）时于预检阶段安全拒绝：

| `delivery` 状态 | 含义 | Agent 建议动作 |
|---|---|---|
| `sent` | 输入已成功发送给设备 | 继续下一步或看 `readback` 确认界面变化 |
| `not_sent` | 发送前即失败（如设备锁屏、超时未排队、参数拒绝），或处于 `dry_run` 预演模式（同时带 `dry_run: true`） | 动作确定未执行，可安全重试、切回 `drive` 或换策略 |
| `unknown` | 请求已发出但中途断连/超时 | **切勿盲目重试**，先截图或读元素确认是否已生效 |

在 `dry_run` 模式下，所有写设备动作只做预检并在控制台叠加蓝色虚线预览，不会发送给手机、不增加 `screen_gen`、不跑等待稳定/弹窗复检；结构化输出返回 `dry_run: true`、`delivery: "not_sent"`（带 `expect_*` 时附 `expectation.skipped: "dry_run"`），`iphone_batch` 按 `status: "dry_run"` 记账并继续预演后续步骤。在 `guide` 模式下，所有写设备动作预检拒绝而观察与 `iphone_annotate` 放行；在 `read_only` 模式下连 `iphone_annotate` 一并拒绝。

### 限定行或弹窗

要点 Alice 那一行的 Delete，可传 `{"text":"Delete","within":"Alice","match":"exact"}`。要点弹窗里的 Cancel，可传 `{"text":"Cancel","within_kind":"Alert"}`。两个作用域参数可组合，填非空字符串。仍须传 `text`，无文字的目标用 `""` 配合 `kind` 或 `id`。多行都满足条件时会合并结果，容器自身和用来定位的锚点不算目标；例外是控件自己就带着这个标题（例如原生设置页里整行就是一个开关「VPN」），而同行又没有别的匹配时，`{"text":"","kind":"Switch","within":"VPN"}` 会找到它。

两个工具都优先精确匹配作用域。未指定 `match: "exact"` 时，找不到 Alice 也可能匹配 Alice Chen。滚动查找会继续寻找精确匹配的作用域。带作用域的点击即使开启 `reuse_elements` 也会重读界面。扁平无障碍树可以根据同行相邻控件推断范围：按钮归最近的那个标题。分不清归谁时（一行有几组内容又没法按位置区分、宽屏缺少容器边界）不会点击，等消失也不算完成，并说明原因，这时请改用 `id` 或 `within_kind`。使用前请先更新守护进程。

## 接着多台设备

同一时间只控制一台，其他工具都作用在它上面。只接着一台时不用管这两个工具。

| 工具 | 作用 |
|---|---|
| `iphone_list_devices` | 列出经 USB 或 Wi-Fi 连接的 iPhone/iPad：名字、型号、iOS 版本、UDID，标出正在控制哪台、有没有设自动解锁密码；`links: true` 时附带各设备连接线路 |
| `iphone_select_device` | 改为控制另一台（UDID 或设备名；已配对或历史已知的离线设备也可按 UDID 预选，上线后自动接管），重启后还记得；`auto` 改回自动选。切过去后，原生控制几秒就绪，WDA 要 10~60 秒。设了 `IPHONE_UDID` 时不能切换 |

详见[多台设备](./multi-device)。

## 开发者工具（显式开启）

给 MCP 服务设 `IPHONE_CONTROL_DEV_TOOLS=1` 后多出八个工具。默认关闭，用不到的 agent 不必多读这些工具说明。

| 工具 | 作用 |
|---|---|
| `iphone_app_logs` | 读手机的系统日志（默认、Error、Fault 级别；Debug、Info 会拖慢手机，不记录），可按 App 或进程、文字、时间或增量游标 `after_seq` 正序翻页（返回 `cursor`/`more`/`dropped`/`cursor_reset` 等结构化字段，不漏行、不重行）。第一次调用才开始记录：先调一次，复现问题，再调一次。缓冲有上限，结果会说明覆盖多久 |
| `iphone_crash_reports` | 列出崩溃报告，或读取其中一份 |
| `iphone_install_app` | 安装签好名的 `.ipa` 或 `.app`（路径在运行守护进程的机器上） |
| `iphone_uninstall_app` | 卸载 App 及其数据。只接受 Bundle ID 或完整的显示名（不分大小写），对不上或同名的有多个时不卸载，并列出候选；不会卸载 WebDriverAgent |
| `iphone_web_targets` | 列出可检查的网页和 WebView（Safari 标签页、混合 App 的调试构建）；页面所在的 App 要在前台 |
| `iphone_web_eval` | 在页面里执行 JavaScript，以 JSON 返回结果：读网页内容比截图快、省 token、也更准 |
| `iphone_pull` | 经 AFC 从手机 `/var/mobile/Media` 拉取单个普通文件（≤ 256 MiB，流式校验 SHA-256，支持 USB 与 Wi-Fi）到本机沙箱 `<data_dir>/files/`（可选相对路径 `local_path`，默认 `pull/<文件名>`；禁止 `..` 与符号链接；AI 任务内拉取 `/DCIM` 或 `/PhotoData` 一律需人工确认） |
| `iphone_push` | 经 AFC 将 `<data_dir>/files/` 沙箱内的单个普通文件推送到手机白名单目录（`/Downloads/`、`/PublicStaging/`、`/DCIM/`、`/Books/`、`/Documents/`、`/Recordings/`；≤ 256 MiB，校验 SHA-256；AI 任务内一律需人工确认） |

这些工具都不会自动解锁手机。开启前先看[安全与隐私](./security)。

## 操作后顺带看界面：`then`

上面「操作」一节的工具（`iphone_scroll_collect` 除外，它本来就返回收集到的行和最后一屏）都可以带 `then`，等界面稳定后顺带返回操作后的样子，省一次往返：

| 参数 | 含义 |
|---|---|
| `then` | `elements`（元素列表）或 `screenshot`（截图） |
| `then_filter` | 只列包含这段文字（或这种类型）的元素 |
| `then_region` | 只返回截图里 `[x, y, width, height]` 这块的放大图，例如游戏棋盘 |
| `then_settle` | 最多等几秒让界面稳定，默认 1.5，最多 10 |
| `expect_screen_gen` | 期望执行前匹配的 `screen_gen`（正整数）；屏幕已变则预检拒绝并返回 `stale_screen: true` 与 `delivery: "not_sent"` |
| `expect_text` | 动作成功后断言屏幕出现该文字（不含输入框内刚输入的文本）；失败时返回 `stage: "readback"` 并保留真实 `delivery` |
| `expect_disappeared` | 动作成功后断言该文字从完整无遮挡的界面消失；与 `expect_text` 同传时先判消失再判出现，共享 `expect_timeout` |
| `expect_timeout` | 等待 `expect_text` / `expect_disappeared` 的上限秒数（0~30，默认 3；0 表示单次快照判定） |

结果里会说明等了多久、页面是否可能还在加载、有没有弹窗挡着。不带 `then` 时，如果有系统弹窗挡着也会提醒。

## 原生控制和 WDA 的差别

iOS 27 及以上默认原生控制，工具和返回格式保持一致，agent 通常无需区分。几处细节差别如下：

| 方面 | 原生控制（iOS 27+） | WebDriverAgent（iOS 17–26） |
|---|---|---|
| 屏幕外的列表行 | 不列出，须先滚动（可用 `iphone_scroll_collect` 或 `iphone_tap_element` + `scroll`） | 会列出但无法直接点击 |
| 文字输入 | 经剪贴板粘贴，守护进程自动点「允许粘贴」并在核对后还原剪贴板；`replace: true` 粘贴失败时保留原文。设了 `IPHONE_CONTROL_TYPE_KEYS` 且非组字键盘时先按键输入并读回核对（按键已发出后才失败时原文可能已被改写） | 经 WDA 输入；`replace: true` 先清空再输入，失败时原文已清空 |
| 元素粒度 | 常将列表整行合并为一个元素（如「Wi-Fi、Home-WiFi」），列表更精简，子串匹配照常可用 | 拆出内部文字、图标与箭头，列表较长 |

## WDA 不可用时：HID 后备

只对用 WDA 的设备。连不上 WDA 时，截图、点击、滑动、按键改走 CoreDevice HID。有这些限制：

- 要 iOS 27 及以上（也就是设了 `ICTL_IOS_BACKEND=wda` 的设备）。更早的 iOS 没有这条路线，WDA 重启期间操作会失败。
- **横屏**：每次触摸前优先经 Lockdown `SpringBoardServices` 热连接查询实时四向屏幕方向（约 7 ms，无需截图，横屏与转屏均可精准换算）；仅当 SpringBoard 未返回方向时，才回退截图核对横竖并要求 30 秒内拿到过一致方向，否则拒绝触摸、不会盲点。截图和按键不受影响。
- **屏幕尺寸**：WDA 不可用、又没有这台设备的尺寸记录时，点击和滑动报错。等 WDA 起来一次，或设 [`SCREEN_W`/`SCREEN_H`](./configuration#高级)。
- **不会重做**：请求已经发给 WDA、连接才断开或响应不完整时，不退到 HID，因为动作可能已经做了，重做会点两次、输两遍。工具会报错，agent 要先截图确认再决定。

## AI 任务里：`iphone_confirm`

agent 在 [AI 任务](./remote#给-agent-平台用-ai-任务)里时（控制台交给它的任务，或 `task run` 启动的），工具列表里多一个 `iphone_confirm`：付款、删除、发消息、改账号或隐私设置之前，它用这个工具请你确认，等你在控制台上或用 `iphone-control task approve`/`reject` 回答；拒绝时它停下，不做这一步。任务限定了 App 时，到了别的 App 也会停下来问你；卸载 App（`iphone_uninstall_app`）在任务内无论是否限定范围，守护进程一律先暂停等待人工确认。任务进行中，别的客户端只能看，操作手机会被拒绝。

完整参数见仓库里的 [docs/tools.md](https://github.com/Derrors/iphone-control/blob/main/docs/tools.md)（英文）。
