---
description: "iphone-control 环境变量与 ~/.config/iphone-control/env 配置参考：语言、代理、iOS 后端、Wi-Fi 发现、HID 空闲超时与开发者工具。"
---

# 配置

全部通过环境变量配置，都可以不填。

## 设置文件 {#settings-file}

设置写在 `~/.config/iphone-control/env`，一行一个 `KEY=value`，权限 0600（里面有通知密钥，不要提交、不要分享）。首次运行 `iphone-control` 的引导和 `iphone-control setup --reconfigure` 会替你写好；也可以照模板手改。模板是仓库的 `packaging/env.example`，安装时也放了一份：

- 一行命令安装：`~/.config/iphone-control/env.example`（Windows 上是 `%USERPROFILE%\.config\iphone-control\env.example`）
- Homebrew：`$(brew --prefix)/opt/iphone-control/share/iphone-control/env.example`
- deb 包：`/usr/share/doc/iphone-control/env.example`

守护进程启动时读这个文件，其他命令（`login`、`notify-test`、`mcp-config`，以及 AI 客户端拉起的 `mcp`）启动时也读，不用先在 shell 里加载。环境里已经有的变量优先，所以命令行上临时设的值会盖过文件里的。

手改后重启守护进程才生效：

```bash
iphone-control service restart
```

## 常用

### 基础与 MCP

| 变量 | 默认 | 含义 |
|---|---|---|
| `HTTP_PROXY` / `HTTPS_PROXY` | 直连 | 访问苹果、anisette、开发者镜像、推送通知用的代理 |
| `IPHONE_CONTROL_LANG` | 跟随系统 | 界面语言：`zh` 或 `en`。未设置时按系统语言自动判断（`LC_ALL`、`LC_MESSAGES`、`LANG`，以及 `LANG` 非 `C`/`POSIX` 时的 `LANGUAGE`：`zh*` 用简体中文，其余默认英文）。工具说明和结果、命令行输出、日志、通知都按它。MCP 和命令行各自按自己的设置请求，守护进程按请求的语言回答；日志和通知按守护进程自己的设置。见下方说明 |
| `IPHONE_CONTROL_DEV_TOOLS` | 关 | 设为 `1` 时 MCP 服务多出[开发者工具](./tools#开发者工具-显式开启)：日志、崩溃报告、安装和卸载 App、Web Inspector（在网页和 WebView 里执行 JavaScript）、受控 AFC 文件收发。风险见[安全与隐私](./security)。见下方说明 |
| `IPHONE_CONTROL_MODE` | `drive` | 渐进式安全控制模式（`mcp` 与 `task run` 的默认模式，命令行 `--mode` 优先）：`drive`（默认，完全操作）、`dry_run`（零副作用预演，仅在控制台画面叠加蓝色虚线预览，不发任何设备写操作）、`guide`（仅观察与 `iphone_annotate` 屏幕标注解说，拒绝改设备）、`read_only`（纯只读，拒绝改设备与标注）。AI 任务中始终取任务模式与请求模式中更严格的一方（单调不可提权），可随时在控制台或通过 `iphone-control task mode` 切换 |
| `IPHONE_CONTROL_INSTANCE` | 空 | 同 `--instance`：命令行和 MCP 服务用哪个命名实例（`instance add` 登记的，一台设备一个守护进程）；不设就是默认实例。`daemon`、`viewer` 不看它，只认命令行上的 `--instance`（默认实例的服务也会读到共用设置里的这一项） |

### 控制台与远程访问

| 变量 | 默认 | 含义 |
|---|---|---|
| `IPHONE_CONTROL_VIEWER_PORT` | `8200` | 控制台的端口，同 `viewer --port`（控制台服务也读它） |
| `IPHONE_CONTROL_VIEWER_LAN` | 关 | 设为 `1` 时控制台也对局域网开放，同 `viewer --lan`，局域网里用 HTTPS。和本机一样要令牌登录（`iphone-control viewer token`） |
| `IPHONE_CONTROL_VIEWER_LAN_HOSTS` | 空 | `--lan` 时还认可的主机名，逗号分隔，同 `--lan-host` |
| `IPHONE_CONTROL_VIEWER_TLS` | `auto` | 控制台的 HTTPS，同 `--tls`：`auto` 在对局域网开放或给了证书时开启，`on`、`off`。本机的 `http://127.0.0.1` 一直能用 |
| `IPHONE_CONTROL_VIEWER_TLS_CERT`、`IPHONE_CONTROL_VIEWER_TLS_KEY` | 空 | 控制台用自己的证书和私钥（PEM），同 `--tls-cert`、`--tls-key`；不设就用本机生成的自签证书 |
| `IPHONE_CONTROL_VIEWER_MCP` | `on` | 控制台同一个端口上的 MCP over HTTP（`/mcp`），同 `--mcp`；`off` 关掉 |
| `IPHONE_CONTROL_VIEWER_CODEC` | `auto` | 控制台画面的编码：`auto` 在 iOS 27 及以上用手机自己的视频（HEVC），其余用 H.264（macOS 上直接用 VideoToolbox；Linux / Windows 上要装 ffmpeg），先试显卡编码（Linux 探测 NVENC/VAAPI/QSV/V4L2，Windows 探测 NVENC/QSV）；`device` 只用手机自己的视频，用不了时是 MJPEG；`mjpeg` 只用 MJPEG；也可以指定 `nvenc`、`vaapi`、`qsv`、`v4l2m2m`、`videotoolbox`、`x264`。`iphone-control viewer` 启动时会显示用的是哪个，见[命令行](./cli#viewer-picture) |
| `IPHONE_CONTROL_VIEWER_QP` | `20` | H.264 的画质，1～51，越小越清晰、流量越大。`20` 正常使用看不出和原画的差别；`24` 约省三分之一流量，快速滚动时小字略糊 |
| `IPHONE_CONTROL_CODEX_MODEL`、`IPHONE_CONTROL_CODEX_EFFORT` | 空 | 控制台交给 Codex 的任务用哪个模型、推理强度（如 `high`）；不设就用 Codex 自己的默认值。这些任务不读 `~/.codex/config.toml`，所以在这里单独设 |
| `IPHONE_CONTROL_CODEX_BASE_URL`、`IPHONE_CONTROL_CODEX_API_KEY` | 空 | 这些任务改用自己的模型服务：地址（兼容 OpenAI Responses API，如 `http://127.0.0.1:8317/v1`）和它的密钥。设了地址就不用 Codex 的登录；密钥只和地址一起用 |
| `IPHONE_CONTROL_VIEWER_TOKEN` | 空 | 只在另一台机器上用：`mcp --url` 和 `task … --url`（`run`、`list`、`pause` 等所有子命令）登录那台机器的控制台用的令牌（那台机器上 `iphone-control viewer token` 显示的）。不会传给 `task run` 启动的命令 |
| `IPHONE_CONTROL_URL` | 空 | 同 `--url`：另一台机器的控制台地址（`mcp`、`task`）。`task run --url` 给它启动的命令设好这一项；指向另一台机器时只接受 `https://` |
| `IPHONE_CONTROL_CA` | 空 | 同 `--ca`：信任这张证书（另一台机器 `viewer-tls/cert.pem` 的自签证书） |

### 设备与维护

| 变量 | 默认 | 含义 |
|---|---|---|
| `IPHONE_UDID` | 自动选 | 固定控制哪台设备。不设时自动选：正在控制的那台一直用到它断开；运行中可以用 `select` 命令或 `iphone_select_device` 工具切换。设了就不能切换 |
| `RESIGN_MIN_DAYS` | `2` | 描述文件剩余不到几天时重签（仅 WDA 设备） |
| `RESIGN_CHECK_HOURS` | `6` | 每隔几小时检查一次；手机重新连上或切换设备后 1 分钟内也查一次（仅 WDA 设备） |
| `ICTL_WIFI_HANDOFF_SECS` | 30 | 拔线后等待同一台手机通过 Wi-Fi 出现的秒数。 |
| `ICTL_WIFI_DISCOVERY` | `auto` | 谁来发现经 Wi-Fi 的手机。`self`：守护进程自己在局域网里找（Bonjour）并保活，不需要 usbmuxd 支持网络设备；`usbmuxd`：用 usbmuxd 列出的网络设备。`auto` 在 Linux 上是 `self`，在 macOS 上是 `usbmuxd` |
| `OFFLINE_ALERT_MIN` | `10` | 手机离线超过几分钟推送提醒，`0` 不提醒 |
| `IPHONE_CONTROL_HID_IDLE_SECS` | `120` | 原生控制或 HID 后备路线在最后一次触摸后，空闲几秒关闭 HID 会话（停止屏幕媒体流、恢复手机自动锁屏）；范围 `10`～`3600`。调小可让手机更快锁屏，调大可减少 AI 思考间隙反复重建媒体流；原生控制下无障碍会话的空闲关闭时间（默认 180 秒）也会至少保持同样长 |
| `IPHONE_CONTROL_MEDIA_MODE` | `full` | 原生控制（iOS 27 及以上）CoreDevice HID 保活媒体流模式：`full`（默认，同时开启音视频流）或 `audio_only`（无控制台观看或 `record` 录屏时仅启动音频保活流，免去手机端 60fps HEVC 硬件编码以降低发热与带宽；有控制台页面或录屏接入时自动升级为 `full`，全部退出并经 250 ms 防抖后关闭视频流以便下次触摸以 `audio_only` 懒开启；折叠屏非主屏自动回退 `full`；非法值告警并回退 `full`） |
| `IPHONE_CONTROL_AX_TIMEOUT_MS` | `4000` | 原生控制（iOS 27 及以上）单次无障碍请求等待应答的时限（毫秒），范围 `1000`～`60000`。前台 App 主线程短暂卡顿（例如 Debug 版冷启动）会阻塞手机端 `axauditd` 应答；请求首次超时后会先重连试一次，确认仍无应答才重启 `axauditd`。调大此项可进一步放宽等待，整树遍历预算与握手等待也会按此值同步放大 |
| `IPHONE_CONTROL_GUARD_SENSITIVE` | 开启 | AI 任务中在执行点击、长按、连点或滑动/拖拽起点前，实时核对实际命中的支付、删除、还原/抹掉、发送等高危按钮（如「极速支付」「免密支付」「Agree and pay」「永久删除」「抹掉所有内容和设置」「还原所有设置」「Delete Photo」「Send (2)」），挂起等待人工确认；设 `0`、`false` 或 `off` 可关闭（键盘编辑键、输入框文本、否定/设置导航/说明文字与「发送验证码」不会误拦；通用「确认」「确定」「OK」「Confirm」按钮仅在其父容器带风险关键词时才会触发；不含 `TypeText`/`ReplaceText` 的 `submit: true`） |
| `IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS` | `120` | AI 任务等待人工确认的自动拒绝时限（秒，fail-closed）：超时无人回复时仅自动拒绝该步并恢复 `Running`（不终止整个任务，记录 `confirm_timeout` 事件）；第 30 秒仍按惯例推送一次未答提醒；用户点击「接管」期间暂停倒计时并在交还后继续。正整数范围 `15`～`3600`（越界告警并夹紧），设 `0` 关闭超时恢复无限等待 |
| `IPHONE_CONTROL_PRIVACY_GUARD` | 开启 | 敏感 App 与凭据隐私守卫（覆盖 AI 任务与普通独立 MCP；控制台人类页面操作/观看与人工接管 `Takeover` 豁免）：默认保护 Apple 钱包/密码、主流密码管理器、2FA 验证器及银行/支付 App（不含微信），普通 MCP 直接硬拒绝（`PressButton`/`TerminateApp`/`Touch(Up)`/`Status`/`ForegroundApp` 逃生通道保留），AI 任务需人工确认且仅本次任务内存有效、绝不落盘；同步开启截图 RGB8 通知/多任务卡片灰块遮罩、全量输出与查找路径的上下文验证码脱敏（`[OTP_REDACTED]`，防 `filter`/`wait_for`/`tap_element`/`scroll_collect`/`grep` 枚举侧信道），以及 `SecureTextField`/验证码输入框的零明文输入门禁（普通 MCP 硬拒、AI 任务零明文确认）；设 `0`、`false`、`no` 或 `off` 可关闭。注意：开启 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK=1` 时跳过粘贴前字段级密码框探测，但仍拦截受保护 App |
| `IPHONE_CONTROL_ALLOW_SECRET_HANDLES` | 关闭 | 启用 `iphone_fill_secret` 不透明密钥句柄输入（格式固定为 `env://ICTL_SECRET_<NAME>`，仅允许 `[A-Z0-9_]` 且总长 ≤ 128）：仅 `1`/`true`/`on`/`yes` 开启，非法值告警并失败关闭。密钥值仅保存在守护进程环境变量（`ICTL_SECRET_<NAME>`）中，`task run` 与控制台启动的 Agent 子进程会自动剥离本开关及全部 `ICTL_SECRET_*` 变量，`diagnose` 诊断包会将其脱敏为 `<set (secret handle)>`（不泄露明文与字符长度）；仅允许填入已获焦且启用的真实 `SecureTextField`，AI 任务内默认发起零明文人工确认并做 TOCTOU 二次校验，原生粘贴后立即强制清理设备剪贴板与内存缓冲 |
| `IPHONE_CONTROL_PROTECTED_APPS` | 空 | 隐私守卫额外保护的 App 列表：逗号分隔的精确 Bundle ID 或尾部 `.*` 前缀（例如 `com.mybank.*,com.corp.vault`），大小写不敏感 |
| `IPHONE_CONTROL_UNPROTECT_APPS` | 空 | 从隐私守卫中永久豁免的 App 列表：逗号分隔的**精确** Bundle ID（例如 `com.alipay.iphoneclient`），拒绝包含 `*` 的通配条目以防配置失误清空防线 |
| `IPHONE_CONTROL_CALL_GUARD` | 开启 | 来电 / 通话自动保护：检测到前台为 `com.apple.InCallService` 或顶部浮层同时出现成对来电应答控件（接听/拒绝）时，预检阻断设备操作（`delivery: "not_sent"`）、自动暂停活跃 AI 任务（同步写入 `state: "paused"` 与 `control` 事件）并推送去 PII 的 `call-paused` 通知（控制台人类操作、`Takeover`、`Touch(Up)` 及只读查询豁免）；设 `0`、`false`、`no` 或 `off` 关闭 |
| `IPHONE_CONTROL_BANNER_GUARD` | `block` | 顶部推送通知横幅防误触模式（仅在点击/长按/连点/滑动**起点**落入旋后屏幕顶部 30% 热区时触发，屏幕中下部零额外 RTT；显式排除系统弹窗 `Alert`/`Sheet` 与导航栏/状态栏）：`block`（默认，阻断点击防误触，不泄露横幅文字）、`dismiss`（快速上滑收起横幅并复检浮层与前台未跳走后继续，收起后更新 `screen_gen`）、`off`（关闭）；未知值告警并回退 `block` |
| `IPHONE_CONTROL_TAP_KNOWN` | 关闭 | `1`：原生控制下按名字点击，目标在上次读到的界面里时，先单独问它（种类、文字、位置没变），再问手机点击处最上层是哪个元素（是它或它里面的文字；UIKit 自带的列表行和按钮会答一个读取里没有的元素，单独问它，须是目标的一部分），都对得上就不再重读屏幕直接点（约 0.1 秒，原来约 0.35 秒），结果里会注明；对不上（变了、挪了、被键盘或弹窗盖住、上次读取超过 2 分钟）照旧读屏幕。点的是上次读到的那个：之后才出现的同名元素不在考虑之内 |
| `IPHONE_CONTROL_TYPE_KEYS` | 空 | 原生控制下按键输入：填手机硬件键盘的布局，`us` 或 `de`。每个字符在这个布局里都有按键的文字（不含直引号 `'`、`"`，避免被 iOS 智能标点改成弯引号）改走按键输入，单独读回输入框核对（约 0.2～0.5 秒，粘贴约 3～5 秒）。iOS 上硬件按键跟随手机当前启用的屏幕键盘：检测到拼音、日文、韩文等组字输入法时直接改走粘贴；若按键发出后读回对不上或仍停在未提交的组字态，会逐个撤回已到达的字符（只删本次输入的，原有文字不动）再粘贴。同一台设备累计 3 次对不上后该设备改回全部粘贴，直到重连、切换设备或重启守护进程。读不了的输入框（密码）和其他文字照旧粘贴；按回车只在读回核对无误之后。布局须与当前启用的非组字键盘一致，并在手机上关掉自动更正。不填：全部粘贴 |
| `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK` | 关闭 | `1` / `true` / `yes` / `on`：原生控制（iOS 27 及以上）全局盲贴模式，用于自绘输入框（如 Lynx / Flutter / 自定义弹窗）或外接键盘收起软键盘导致粘贴前无障碍遍历收起键盘或找不到键盘的场景。开启后，**所有**原生 `iphone_type_text`（含 `replace: true`）均无条件跳过粘贴前无障碍键盘/焦点检查、禁用 `IPHONE_CONTROL_TYPE_KEYS` 且不做输入框读回核对（`readback.field` 恒为 `unverified`；`replace: true` 会直接发 `Cmd+A` + 退格或粘贴），改由剪贴板 + HID `Cmd+V` 粘贴并限时轮询 SpringBoard「允许粘贴」弹窗；仅当确认点掉弹窗后才立刻还原剪贴板并按需回车，未确认时（含无障碍超时、或 App 已在系统设置里设为「允许从其他 App 粘贴」因而无弹窗）保留剪贴板 45 秒、不按回车，并在结构化结果中回报 `paste_prompt_unconfirmed: true` |
| `IPHONE_CONTROL_UNLOCK_MERGE_DIGITS` | 开启 | 原生控制（iOS 27 及以上）自动解锁时，第 1 位与末位仍单独确认，中间位（第 2 位至倒数第 2 位）在同一 HID 会话内连按后统一核对一次（每位均实时核对屏幕方向，中途转屏或发送失败立即中止）；写停用记录后仅当正好少 1 位时才撤盘、清残留并退回全程逐位确认，少 2 位及以上、整段未送达或读不到密码栏一律保留停用。设 `0`、`false`、`no` 或 `off` 可关闭并恢复全程逐位确认（WDA 路径始终逐位确认） |

MCP 服务由 AI 客户端拉起，注册时写进去的环境变量优先于设置文件。引导和 `iphone-control mcp-config` 会把当时的 `IPHONE_CONTROL_LANG`（`zh` 或 `en`）以及开启时的 `IPHONE_CONTROL_DEV_TOOLS=1` 写进注册命令，所以改了这两项以后要重新注册：运行 `iphone-control setup --reconfigure` 选「注册 MCP」，再开一个新的会话。

用 JSON 配置的客户端见[接入 AI 客户端](./mcp-clients#claude-desktop、cursor-等)。

通知相关的变量见[通知](./notifications)。

## 高级

| 变量 | 含义 |
|---|---|
| `ICTL_ANISETTE_URL` | 自建 anisette 服务地址（默认用公共的第三方服务，见[安全与隐私](./security)） |
| `ICTL_ANISETTE_CA` | 自建 HTTPS/WSS anisette 服务使用自签或私有 CA 证书时的自定义 CA PEM 文件路径（仅信任用于连接该 anisette 服务，不扩大苹果端点的 TLS 信任根） |
| `ICTL_DDI_URL` | 开发者镜像的下载地址，默认社区维护的镜像仓库。iOS 17–26 的经典个性化镜像从同级的 `Xcode_iOS_DDI_Personalized` 下载 |
| `ICTL_DDI_DIR` | 自己从 Xcode 提取的开发者镜像目录。设了就不下载，也不会删里面的文件；缺文件时报错说明缺哪个。iOS 17–26 要经典个性化镜像（`BuildManifest.plist`、`Image.dmg`、`Image.dmg.trustcache`），iOS 26 挂不上时再用 cryptex 镜像的五个文件。不设时用数据目录下的 `ddi/` 缓存（经典镜像在 `ddi/personalized/`），连续 3 次挂载失败后清掉重新下载 |
| `ICTL_IOS_BACKEND` | iOS 27 及以上的手机怎么控制。`auto`（默认）和 `native`：原生，不用 WDA，经 HID 点按、无障碍服务读界面、剪贴板输入；`wda`：仍用 WDA。iOS 26 及以下总是用 WDA |
| `IPHONE_CONTROL_DISPLAY` | 原生控制（iOS 27 及以上）截图和触摸用哪块屏。`auto`（默认）：正在用的那块，折叠屏 iPhone 折叠、展开时自动跟着切换；只有一块屏的手机不受影响。填 `displayId`（如 `2`）或唯一 ID（`xcrun devicectl device info displays` 列出的）可手动指定；对不上任何屏时记一条警告并用主屏 |
| `ICTL_WDA_UNSIGNED` | 未签名 WDA 的路径。默认是数据目录的 `wda/WDA-unsigned.ipa`，第一次签名前下载。自己指定的路径不会下载 |
| `SCREEN_W` / `SCREEN_H` | HID 后备路线换算坐标用的屏幕尺寸（点）：WDA 不可用、又没有这台设备的尺寸记录时才用，比如 WDA 从没连上过，或切到记录里没有尺寸的设备。不分设备，接多台时要小心 |
| `ICTL_LOG` | 日志级别，例如 `info,ictl_wda::http=debug` 记录每个 WDA 请求的耗时 |
| `ICTL_FFMPEG` | ffmpeg 的路径（控制台的 H.264 画面；macOS 上只是 VideoToolbox 的备用）。默认在 `PATH` 里找，macOS 上还会找 Homebrew 的位置 |

## 目录和控制接口

一般不用改。要改时写进[设置文件](#settings-file)，不能写成空值：守护进程、命令行和 MCP 都要用同样的值。MCP 的注册命令里带着 `--socket`，改了 `ICTL_SOCKET` 要重新注册（`setup --reconfigure` 选「注册 MCP」）。

| 变量 | 默认 | 含义 |
|---|---|---|
| `ICTL_DATA_DIR` | root：`/var/lib/iphone-control`<br>普通用户：`$XDG_DATA_HOME/iphone-control`，没设时 `~/.local/share/iphone-control` | 数据目录，同命令行的 `--data-dir` |
| `ICTL_SOCKET` | root：`/run/iphone-control/ctl.sock`<br>普通用户：`$XDG_RUNTIME_DIR/iphone-control/ctl.sock`，没有这个变量时（macOS）放在数据目录里 | 守护进程的控制接口，同命令行的 `--socket` |
| `XDG_DATA_HOME` / `XDG_RUNTIME_DIR` | 系统设置 | 不是本项目的变量，只影响普通用户时上面两项的默认位置 |
