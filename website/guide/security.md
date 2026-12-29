---
description: "iphone-control 安全与隐私说明：本地数据目录权限、Wi-Fi TLS 公钥钉扎校验、控制台令牌鉴权、人工确认门控与开发者工具风险。"
---

# 安全与隐私

iphone-control 本质上是一个手机遥控器：能访问它的人，就能在手机解锁时做机主能做的任何事。像对待手机本身一样对待运行它的主机。

这一页是要点。存了什么、谁能访问、每项风险的细节见完整的 [SECURITY.md](https://github.com/Derrors/iphone-control/blob/main/SECURITY.md)。

## 存了什么

- **数据目录**里有开发签名私钥和 Apple ID 会话（只有用 WDA 时），开启自动解锁时还有**明文**的锁屏密码，要像密码一样保管和备份。Apple ID 密码本身不保存。配对记录不在数据目录：由系统的 `usbmuxd` 或苹果设备服务保存在 `/var/lib/lockdown`（Linux）、`/var/db/lockdown`（macOS）或 `%ProgramData%\Apple\Lockdown`（Windows）。
- **控制接口**在 Linux / macOS 上是权限 0600 的 Unix socket，在 Windows 上是带受保护 ACL（仅当前用户、SYSTEM 与管理员）并校验管道属主的命名管道，能连上它就能操控手机。
- **通知密钥**在设置文件 `~/.config/iphone-control/env`（Windows 为 `%USERPROFILE%\.config\iphone-control\env`）里，权限 0600 / 受保护 ACL。

## 默认的保护

- **不开网络端口。** 守护进程经 usbmuxd 或已授权的加密 Wi-Fi 通道直连手机；WDA 在 USB 上只监听手机回环（`127.0.0.1`），经 Wi-Fi 时只监听认证隧道内的手机地址，局域网其他设备无法直连 8100 / 9100。`wda-bridge`（仅 USB）和实时画面 `viewer` 都要显式开启，默认只绑 127.0.0.1（`viewer --lan` 也对局域网开放，走 HTTPS，仅放行回环/私网/链路本地/Tailscale 地址），浏览器里的其他网页借不了它们操作手机。`wda-bridge` 没有登录，本机任何用户都能用，用完就停。
- **Wi-Fi TLS 公钥钉扎与按设备授权。** 无线控制必须先经 USB 显式逐台授权（`iphone-control wifi on`），离线也能随时 `wifi off <UDID>` 撤销。经 Wi-Fi 访问 lockdown 与各项服务时，守护进程会钉扎配对记录里的手机公钥并校验 TLS 握手签名，禁止未加密服务；若证书或公钥对不上，立即停用该设备的 Wi-Fi 控制并发送 `wifi-identity` 告警。Linux 上自发现（`ICTL_WIFI_DISCOVERY=self`）仅被动监听 Bonjour（不对外广播），只接受携带本机配对认证标签（`authTag`）的广播，连接仍由固定公钥 TLS 核验。
- **控制台与 HTTP MCP 全量鉴权。** `viewer` 和同端口的 MCP（`/mcp`）对所有 HTTP 访问（含本机，防反向代理伪装本地）都强制令牌登录；浏览器使用服务端校验 30 天有效期的 `HttpOnly` HMAC Cookie（v3，已移除历史无过期 v1/v2 Cookie）。令牌存在数据目录 `viewer-tokens.json`（0600），`viewer token` 显示、`--new` 换掉；可建只读令牌（`viewer token add <名字> --read-only`），只能看不能操作，也不能调 `/mcp` 或触发自动解锁。错令牌全局限速每分钟 20 次（不挡正确令牌）。跨主机任务中 agent 只拿任务口令，只能为本任务操作手机，不能暂停、恢复或确认自己的任务；本机还经进程树（`SO_PEERCRED`、`/proc` / `libproc`）拦住 agent 自控。
- **敏感 App 隐私守卫、截图遮罩、OTP 脱敏与密码框门禁（`IPHONE_CONTROL_PRIVACY_GUARD`，默认开启）。** 守护进程默认对 AI 任务与普通独立 MCP 启用隐私守卫（控制台人类页面与人工接管 `Takeover` 豁免；可用 `IPHONE_CONTROL_PROTECTED_APPS` 增补 Bundle ID 或 `.*` 前缀，用 `IPHONE_CONTROL_UNPROTECT_APPS` 精确豁免且拒绝 `*`）：① 默认保护 Apple 钱包/密码、主流密码管理器、2FA 验证器及银行/支付 App（不含微信），普通 MCP 硬拒绝（保留 `PressButton`/`TerminateApp`/`Touch(Up)`/`Status`/`ForegroundApp` 逃生通道），AI 任务挂起单次人工确认且仅本次任务内存有效、绝不落盘，受保护或未知前台画面绝不写入共享截图缓存；② 截图编码前在 RGB8 帧上对验证码通知横幅、受保护 App 通知横幅及多任务切换页卡片叠加中性灰遮罩（严格早于 `mark_last_tap` 绘制且保持坐标几何不变）；③ 全部受约束输出与查找入口（`list_elements`/`element_at`/`scroll_collect`/`wait_for`/`tap_element`/`alert_check`/`settle`/`app_logs`/`crash_reports`，含遮挡物名与先脱敏再过滤/匹配）执行上下文验证码脱敏（`[OTP_REDACTED]`），不影响锁屏解锁与内部树；④ 向 `SecureTextField` / 验证码框输入文字时，普通 MCP 直接拒，AI 任务发零明文确认并压制读回报错原文回显。边界说明：本机同 uid 进程直连 `0600` Unix socket 可自带 `watched: true` 绕过非任务守卫（强隔离请用 AI 任务 + 独立 uid/沙箱或跨主机 HTTP MCP）；开启 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK=1` 时跳过字段级密码框探测但仍拦受保护 App；MCP 传 `TaskStep` 早于焦点探测，主动输密码/验证码仍应传 `secret: true`。
- **危险 URL 协议硬拦截、人工确认门控与内建 Runner 工具隔离。** 所有调用通道（AI 任务、普通 MCP、命令行与控制台）打开链接时都会在预检阶段直接拒绝危险或混淆协议（`javascript`、`data`、`file`、`blob`、`vbscript`、`shortcuts`、`workflow`、`itms-services` 以及冒号前含控制字符/空白或非 RFC 3986 格式的混淆链接），不解锁手机也不弹窗（App Store 的 `itms-apps` / `itms-appss` 正常放行）。AI 任务在执行点有五道守护进程强制门控：① 可通过 `--app` 限制允许的 App，越界自动挂起等待人工确认；② 任务内执行不可逆的 `iphone_uninstall_app` 时，无论是否限定了 `--app`，一律先请求人工确认；③ 任务内执行任意网页脚本的 `iphone_web_eval` 时，无论是否限定了 `--app`，一律先定位唯一目标页面并在释放锁与准入凭证后发起单次人工确认（展示所属 App、越界提示、页面标题/URL 与表达式摘要，获批后复核页面身份（`app_id`、`id`、`host_bundle` 与 `url`）防漂移，且不将越界 App 加入白名单）；④ 任务内打开 `tel`、`telprompt`、`sms`、`facetime`、`facetime-audio`、`mailto`、`prefs`、`app-prefs` 等敏感系统/通信链接时，无论是否限定了 `--app`，一律发起单次人工确认且不扩充白名单；⑤ 默认开启 `IPHONE_CONTROL_GUARD_SENSITIVE`（设 `0`/`false`/`off` 可关闭），在点击、按名点击、长按、触摸按下、滑动/拖拽起点与连点序列命中疑似支付/购买、删除/清空、发送/发布等高危按钮（或无法读出元素树核验目标）时自动挂起等待人工确认。所有人工确认默认采用 120 秒 fail-closed 超时（`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`，接管期间暂停计时，设 `0` 恢复无限等待），超时自动拒绝该步并恢复任务继续运行。控制台内建 Runner 默认只暴露手机工具：Claude Code 禁用了内建工具、用户 MCP、用户/插件 hooks、斜杠命令/技能与自动记忆（保留用户登录与服务商配置）；Codex（要求 0.160.0 及以上）不读 `~/.codex/config.toml` 并关闭命令、文件、网页、浏览器、账号 App、插件、hooks、技能和子代理。
- **不用 root。** 守护进程以你的普通用户身份作为用户服务运行，安装脚本拒绝以 root 运行。
- **自动解锁默认关闭**，按设备独立存放密码与停用记录，输错一次即停用该设备。
- **开发者工具默认关闭**。
- 依赖锁定精确版本。发行包随附 Ed25519 签名的清单，安装脚本和 `iphone-control update` 核对签名、名字、大小和 sha256（Windows 的 `install.ps1` 只核对大小和 sha256）；下载的 WebDriverAgent 也核对 sha256。

## 需要知道的风险

- **anisette 服务（只有用 WDA 时）。** 登录 Apple ID 默认用公共的第三方服务（`mac-ani.jkcoxson.com`）。它拿不到你的密码，但能看到你什么时候登录。介意的话自建 [anisette-v3-server](https://github.com/Dadoum/anisette-v3-server)，设 `ICTL_ANISETTE_URL`。
- **用专门的 Apple ID（只有用 WDA 时）。** iOS 27 及以上的原生控制不用 Apple ID。主机被入侵时，专门的账号能把影响限制住。
- **agent 用你的手在操作。** 它能发消息、付款、改设置。在普通非任务调用下，服务端对敏感操作的提醒只是指示而非强制；在 AI 任务中，守护进程会在执行点强制拦截 App 越界、任务内卸载 App、任务内执行 `iphone_web_eval` 以及 `IPHONE_CONTROL_GUARD_SENSITIVE`（默认开启）识别到的支付/删除/发送高危按钮。但高危按钮识别属于基于控件文案的启发式分类，纯图形无文字按钮、非常规文案或修改账号/隐私设置等操作仍可能漏判，仍需依赖 agent 主动调用 `iphone_confirm` 补充把关。用户自己的全局指令文件（`~/.claude/CLAUDE.md`、`~/.codex/AGENTS.md`）仍可能被内建 Runner 读取。
- **开发者工具开着时风险更大。** `iphone_web_eval` 能在任意可检查的页面（含 Safari 标签页）执行 JavaScript，读 cookie 和 localStorage，以已登录身份发请求（在 AI 任务内无论是否限定 `--app` 均强制逐次人工确认；非任务调用仍直接执行）；`iphone_install_app` 接受运行守护进程的机器上的任意路径；`iphone_uninstall_app` 会删除 App 及其数据；系统日志和崩溃报告会进入 agent 的上下文，可能含隐私。开关 `IPHONE_CONTROL_DEV_TOOLS` 只决定 MCP 提不提供这些工具，不是权限边界。用完就关。

## 免责声明

本项目与 Apple Inc. 没有任何关联，也未获其认可或赞助。iPhone、iOS、Xcode 是 Apple Inc. 的商标。只在你自己拥有或获得授权的设备和账号上使用；自动操作第三方 App 可能违反其服务条款；苹果可能限制免费开发者账号。本软件按「原样」提供，不提供任何担保。

发现安全问题请[私下报告](https://github.com/Derrors/iphone-control/security/advisories/new)。
