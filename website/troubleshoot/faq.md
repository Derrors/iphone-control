---
description: "iphone-control 常见问题与排查方法：使用 status 与 doctor 逐层定位 USB/Wi-Fi、开发者模式、WDA 签名、iOS 27 原生控制与锁屏问题。"
---

# 常见问题

先运行这两个命令，大多数问题都能看出来：

```bash
iphone-control status    # 守护进程和设备的状态、最近日志
iphone-control doctor    # 逐层检查，每项失败都给出修复办法（加 --json 输出结构化 JSON）
iphone-control diagnose  # 一键生成脱敏诊断包（.tar.gz），守护进程离线也可用
```

## 状态说明

提示文字默认跟随系统语言（`zh*` 为简体中文，其余为英文），设了 `IPHONE_CONTROL_LANG=zh|en` 时按设置显示。守护进程每 10 秒自动重试一次，原因排除后会自行恢复。

| `status` 显示 | 含义 | 怎么办 |
|---|---|---|
| 手机未连接 | usbmuxd 看不到手机 | 检查数据线、解锁手机；Linux 上确认装了系统的 usbmuxd（`sudo apt install usbmuxd`）。接着多台时，选定的那台没接也显示这个：看 `status` 的「选设备」行，或运行 `select auto`，见[多台设备](../guide/multi-device) |
| 未配对 | 没有配对记录 | 运行 `setup --reconfigure` 选「手机」，手机上点「信任」 |
| 开发者模式未打开 | — | 在手机的 设置 → 隐私与安全性 → 开发者模式 打开。手机被开发者工具连接过才会出现这个开关，运行 `setup --reconfigure` 选「手机」会处理 |
| 手机锁屏，隧道建不起来 | 重启后还没解锁过 | 手动解锁一次；解锁前状态一直是这个，守护进程会定期重试 |
| 正在准备手机（挂载开发者镜像、连接无障碍服务） | 原生控制（iOS 27 及以上）正在准备 | 等一下，通常几秒到半分钟；保持手机解锁 |
| 准备手机失败，稍后重试：… | 原生控制没准备好 | 看冒号后的错误，运行 `doctor`，见[原生控制准备不好](#native-control) |
| WDA 还没签名安装 | — | 运行 `sign` 或 `setup` |
| 正在启动 WDA | 最长约 2 分钟 | 等一下。iOS 27 起期间点击、滑动、截图走 HID 后备，仍可用，每次触摸前优先经 Lockdown `SpringBoardServices` 实时查询四向方向（仅在 SpringBoard 未返回时才回退截图核对并需 30 秒内拿到过一致方向，否则拒绝触摸）；屏幕尺寸未知时报错，见[工具一览](../guide/tools#wda-不可用时-hid-后备)。更早的 iOS 要等 WDA 起来 |
| WDA 卡在手机上的「Enable UI Automation」密码框 | 手机在等「为 XCTest 输入 iPhone 密码」 | 在手机上输入锁屏密码。手机重启后会出现，连续重启守护进程几次后有时也会。守护进程每 5 秒重试一次，每次启动等约 25 秒，只通知一次 |
| WDA 启动失败，稍后重试：… | 其他原因 | 看冒号后的错误，运行 `doctor`。重试会退避，最长间隔 5 分钟 |
| 就绪 | 一切正常 | — |
| 这台设备由实例 X 控制 | 另一个实例（[多实例](../guide/instances)）拿着这台设备的租约 | 让那个实例放开它（`--instance X select` 另一台，或 `instance remove X`），本实例会自动接手；或者给本实例选另一台 |
| 有命名实例时默认实例只控制选定的那台，还没选 | 有命名实例时默认实例不自动选设备 | `iphone-control select <UDID>` 给它选一台（别的实例的设备除外） |

## 手机连不上

- **Linux 上没有 usbmuxd：** 守护进程用系统的 usbmuxd，不会自己启动。`sudo apt install usbmuxd`（deb 包会自动装）。以前为 Docker 部署做过 `sudo systemctl mask usbmuxd` 的，先 `sudo systemctl unmask usbmuxd`。
- **守护进程没在运行：** `iphone-control service status` 看看，`iphone-control service start` 启动。直接运行 `iphone-control` 也会在服务没运行时启动它。
- **别的工具占着手机：** 同时运行 go-ios、pymobiledevice3 等会冲突。
- **数据线：** 有的线只能充电。`lsusb` 里看不到 Apple 设备（`05ac`）时换根线或换个口。
- **拔插后：** USB 热插拔由 `usbmuxd Listen` 立即唤醒巡检，原生控制（iOS 27+）和接管后台 WDA 通常几秒恢复，WDA 需重新冷启动时约 10～60 秒。
- **充电时大约每分钟断开一次：** 手机开着「设置 → 电池 → 充电 → 80% 上限」时，在 80% 附近反复开始、停止充电，每次 USB-C 重新协商供电都会让 USB 断开 3～5 秒。用来做自动化的手机把上限改成 100%。
- **Mac 上：** usbmuxd 是系统自带的，`doctor` 报连不上时运行 `sudo launchctl kickstart -k system/com.apple.usbmuxd`。见 [macOS](../deploy/macos)。

## Wi-Fi 无线控制排障 {#wifi}

- **拔线后设备消失或搜不到：** 手机与主机必须在同一局域网子网内，且路由器未开启客户端 / AP 隔离；Linux 上在容器里运行时需用 `--network host`。Linux 默认由守护进程自行发现无线设备，macOS 默认经系统 usbmuxd 发现（由 `ICTL_WIFI_DISCOVERY` 控制，见[配置](../guide/configuration)）。macOS 上拔线后消失时，请先用 USB 接回，在 Finder 打开该 iPhone 的「通用」，勾选「接入 Wi-Fi 时显示此 iPhone」并点击「应用」。
- **收到「Wi-Fi 离线」通知（`offline`）：** iPhone/iPad 锁屏休眠后可能关闭或暂停 Wi-Fi 监听（Wi-Fi 离线与 USB 离线共用 `offline` 通知，仅文案不同）。点亮/唤醒手机屏幕或插回数据线后通常会自动恢复；Mac 上唤醒后仍不恢复，见下一条。
- **Mac 上解锁手机后仍连不上：** 手机从 Wi-Fi 断开后，macOS 系统自带的 usbmuxd 有时很久不再列出它，守护进程也就找不到手机。先确认手机已解锁、和 Mac 在同一 Wi-Fi，等约 30 秒；`doctor` 仍提示「usbmuxd 没列出 Wi-Fi 端点」时，在 `~/.config/iphone-control/env` 里加一行 `ICTL_WIFI_DISCOVERY=self`，再运行 `iphone-control service restart`，改由守护进程自己找手机，不用插线。想改回来就删掉这一行，再重启一次。
- **收到「Wi-Fi 连接已停用」安全告警（`wifi-identity`）：** 无线 TLS 握手时对端证书公钥与 `wifi on` 时记录的设备公钥不匹配（可能遇到中间人攻击、IP 被别台设备复用或手机重配）。守护进程会立刻阻断该设备的无线连接；请先用 USB 接回核对，确认无误后重新配对并运行 `iphone-control wifi on`。
- **iOS 17–26 在 USB 与 Wi-Fi 间切换时短暂失败：** 换线后 WDA 需重新启动（约 10–60 秒），期间操作会失败；WDA 只绑定在认证隧道内，局域网其他主机无法直连。
- **进一步诊断：** 运行 `iphone-control wifi` 查看已授权的无线设备，运行 `iphone-control doctor` 逐层检查网络发现、配对记录与连接状态。

## 原生控制准备不好 {#native-control}

iOS 27 及以上默认原生控制，只要配对、开发者模式、开发者镜像和无障碍服务。`status` 一直是「准备手机失败」时：

- **开发者镜像下载失败：** 要能访问 GitHub，配好代理（`iphone-control setup --reconfigure` 选「代理」）。
- **手机锁着：** 准备时手机要保持解锁。
- **还是不行：** 运行 `doctor` 看卡在哪一层，[提 issue](https://github.com/Derrors/iphone-control/issues/new/choose)。临时可以在 `~/.config/iphone-control/env` 里设 `ICTL_IOS_BACKEND=wda` 改回 WDA，再 `iphone-control service restart`（要 Apple ID，见下一节）。

## WDA 起不来

只对用 WDA 的设备：iOS 26 及以下，或设了 `ICTL_IOS_BACKEND=wda` 的。

- **「不受信任的开发者」：** 首次安装后在 设置 → 通用 → VPN 与设备管理 里信任你的 Apple ID（手机要联网）。
- <a id="cert"></a>**签名证书被吊销了：**`status` 报 `unexpected response`，描述文件却还有效；在设备上点 WebDriverAgentRunner 图标提示「无法验证 App」。
  - 原因：每个安装（每台机器、每个数据目录）有自己的签名私钥和证书，免费 Apple ID 同时最多两张证书。在新地方第一次签名（换机器、从 Docker 换成本机安装、删了数据目录），或在 AltStore、SideStore 等侧载工具里用同一个 Apple ID 签名，都会新建证书；满了就吊销一张旧的，用它签的 App 在每台设备上都起不来。
  - 守护进程会自己处理：设备拒绝启动 WDA 时，如果设备上的 WDA 不是本机证书签的，或本机的证书已不在 Apple ID 的团队里，就自动重签这台（同一台 6 小时内最多一次），并发通知。`doctor` 会显示这两项检查。
  - 手动处理：`iphone-control sign` 重签正在控制的设备；控制台里 WDA 启动失败时也有「重新签名并安装 WDA」按钮。
  - 别让两处同时用同一个 Apple ID 签名：不用的旧部署停掉，或给它们用不同的 Apple ID。
- **签名过期：** 免费签名 7 天有效，会自动重签。`status` 能看到还剩多久，`resign --force` 立即重签。
- **Apple ID 会话失效：** 会收到通知。运行 `iphone-control setup --reconfigure` 选「Apple ID」，重新登录并重签 WDA。
- **开发者镜像失败：** `status` 第一行显示「WDA 启动失败，稍后重试：开发者镜像：…」，详情在 `logs/daemon.log`；`doctor` 没有单独的镜像检查。下载需要能访问 GitHub，配好代理（`iphone-control setup --reconfigure` 选「代理」），或用 `ICTL_DDI_DIR` 指向从 Xcode 提取的目录，见[配置](../guide/configuration#高级)。

## 登录

- **输不了验证码：** `login`、`setup` 和第一次运行的 `iphone-control` 都要在终端里交互运行，不能放进脚本或管道。
- **anisette 报错：** 默认公共 anisette 服务偶发抖动或超时时，程序会自动退避重试（最多 3 次），日常会话检查也不会因此误报「会话已失效」（而是 1 小时后复查）。若长期不可用，稍后重试或自建后设 `ICTL_ANISETTE_URL`。

## AI 客户端

- **MCP 工具不见了：** 运行 `iphone-control setup --reconfigure` 选「注册 MCP」，或运行 `iphone-control mcp-config` 打印注册命令，然后开一个新会话。
- **「守护进程正忙…已放弃执行」：** 一个操作排队超过 30 秒，为免点到已经变了的屏幕而放弃。截图看看再重试。
- **操作报错说 WDA 连接中途断开：** 请求已经发出，动作可能已经做了，为免点两次、输两遍不会重做。先截图确认。
- **点了没反应：** 可能有系统弹窗挡着，工具结果里会提示「屏幕上有系统弹窗…」，先点掉它。
- **输入的字不全：** `iphone_type_text` 会读回核对并补上；仍提示对不上时，说明 App 在输入过程中改写了输入框，分几段输入。
- **控制台里用 Codex / Claude Code 跑任务报错或不读 `~/.codex/config.toml`：** 控制台启动的内置 Agent 均运行在隔离模式下（仅允许手机 MCP 工具，不开放本机文件/shell）。Codex 需升级到 `>= 0.160.0`，且控制台会忽略 `~/.codex/config.toml`、仅通过 `IPHONE_CONTROL_CODEX_*` 环境变量配置模型/提供商（见[配置](../guide/configuration)）；Claude Code 屏蔽内置工具、hooks、自动记忆和 Chrome 扩展，但沿用本机登录态与提供商配置。

## 打开控制台要登录、提示「令牌不对」

所有经 HTTP 的访问都要登录，本机也一样。在接着手机的机器上运行 `iphone-control viewer token`，点开它打印的链接（或者在登录页粘贴令牌）。之前登录过、现在又回到登录页，可能是令牌被换掉或删掉了（`viewer token show <名字> --new`、`remove`），或是升级后旧版 `v1`/`v2` cookie 已停用（重新登录一次获取 30 天 `v3` cookie 即可）。一分钟里输错 20 次后，这一分钟内错的令牌一律被拒（提示稍后再试），正确的令牌照样能登录，别人乱试挡不住你。只读令牌能看不能操作，页面上会显示「只读」。见[控制台与远程使用](../guide/remote)。

## 局域网打开控制台时提示证书不受信任

`--lan` 时用的是本机生成的自签证书，第一次打开浏览器会警告。在警告页的证书详情里核对 SHA-256 指纹，和 `iphone-control service status`（或控制台启动时）显示的一致就继续访问。机器换了 IP 会重新生成证书，要再核对一次。不想看到警告，用 `--tls-cert`/`--tls-key` 换成自己的证书（mkcert、`tailscale cert`）。

## 从别的机器连不上控制台、`/mcp` 或 `task --url`

- 401：没带登录令牌或令牌不对。命令行和 `mcp --url` 读 `IPHONE_CONTROL_VIEWER_TOKEN`；MCP 客户端要带请求头 `Authorization: Bearer <令牌>`；Agent 只带任务口令时，任务结束后也会是 401。
- 证书错误：自签证书要信任它。iphone-control 的命令加 `--ca cert.pem`（`IPHONE_CONTROL_CA`），Node 写的客户端用 `NODE_EXTRA_CA_CERTS=cert.pem`；证书在接着手机的那台机器的 `~/.local/share/iphone-control/viewer-tls/cert.pem`。
- 连接被拒绝或超时：控制台要开 `--lan`；只接受局域网地址（含 Tailscale 的 100.64/10）来的连接。这台电脑配了代理时，把那台机器的 IP 加进 `NO_PROXY`。
- 403：只读令牌不能操作，或者 `Host` 不是那台机器的名字或地址（用 `--lan-host` 加名字）。

## 控制台切换设备后没有画面

画面区域会写明原因：没连上、还要配对或打开开发者模式（运行 `iphone-control setup --reconfigure` 选「手机」）、WDA 正在启动（通常 10–60 秒）、要先解锁。新设备上还没装 WDA 时，已登录 Apple ID 的可以点「签名并安装 WDA」，大约 1–2 分钟，期间保持手机解锁；没登录的运行 `iphone-control setup --reconfigure` 选「Apple ID」。AI 任务执行中，或设了 `IPHONE_UDID` 时，不能切换设备。见[多台设备](../guide/multi-device)。

## 控制台画面卡、流量大

看画面下方写的编码方式。iOS 27 及以上、浏览器能解 HEVC 时是「HEVC iPhone」，约每秒 60 帧；浏览器解不了时换 Mac 上的 Chrome 或 Safari。是 MJPEG 的话，装上 ffmpeg 再重启 `iphone-control viewer`，画面改用 H.264，流量约为原来的 1/15；启动时终端里会写用的是哪个编码器，`doctor` 会检查 ffmpeg 和显卡能不能用。链路很慢时，画面帧率会下降，但不会越来越滞后；可以在控制台「设置」里打开「弱网模式」，流量约减一半（HEVC 和 H.264 都有效），H.264 还可以把 `IPHONE_CONTROL_VIEWER_QP` 调大一些（比如 `24`）。见[控制台的画面](../guide/cli#viewer-picture)。

## 控制台开着时 WDA 每隔几分钟重启一次

0.2.2 及以前的版本会这样：画面来自 WDA 截图时（iOS 27 以下，或浏览器解不了 HEVC、改用 H.264/MJPEG），WDA 要把每一帧缩小、重新编码，CPU 超过 iOS 给一个进程的限额（一分钟平均 80%），被 iOS 杀掉。守护进程记「WDA 不可用」，约 10 秒后重新拉起，期间操作会失败。之后的版本画面改用原尺寸，WDA 直接转发手机用硬件编好的截图，不再超限。旧版本上不看的时候关掉控制台页面就能避开；iOS 27 及以上、浏览器能解 HEVC 时用手机自己的视频，本来就没有这个问题。

新版本上还这样的话，在手机的 设置 → 隐私与安全性 → 分析与改进 → 分析数据 里找 `WebDriverAgentRunner-Runner.cpu_resource_fatal` 开头的报告（开着开发者工具时也可以用 `iphone_crash_reports` 读），连同手机型号、iOS 版本、画面下方写的编码方式一起[提 issue](https://github.com/Derrors/iphone-control/issues)。

## 灵动岛一直显示「配对的电脑」、手机不自动锁屏

HID 后备路线使用时，iOS 27 及以上原生控制下的点击、滑动和按键（它们也经 HID），以及控制台在显示手机自己的视频（iOS 27 及以上）时，会开一个屏幕镜像会话；不再使用（关掉控制台页面）后默认 120 秒自动关闭（可通过 `IPHONE_CONTROL_HID_IDLE_SECS` 调整）。图标一直不消失时，重启一下守护进程（`iphone-control service restart`）。

## 收到「守护进程异常重启」告警（`daemon`）

守护进程在 `run-state.json` 中记录运行标记，正常退出、`service restart` 或升级时会自动清除。若进程崩溃、被 `SIGKILL` 杀死或因设备调用卡死 10 分钟触发看门狗退出，被 launchd / systemd / Windows 任务计划程序重新拉起后新进程会记录事件并发送 `daemon` 告警（崩溃循环时 30 分钟冷却防刷屏）。请查看 `iphone-control status`、`~/.local/share/iphone-control/logs/daemon.log` 以及系统服务日志（Linux 用 `journalctl --user -u iphone-control`，macOS 看 `~/Library/Logs/iphone-control/daemon.log`，Windows 看 `%USERPROFILE%\.config\iphone-control\service\iphone-control.log`）。

## `doctor` 提示「已移除的配置项」

若 `~/.config/iphone-control/env` 或环境中仍留有旧版已移除配置项的非空值（如早期版本的实验开关或已废弃变量），守护进程启动日志和 `iphone-control doctor` 会输出温和的 `⚠️` 提示，但不会报错或影响正常使用。从 `~/.config/iphone-control/env` 中删掉对应行后运行 `iphone-control service restart` 即可消除提示。

## 报告问题

[提 issue](https://github.com/Derrors/iphone-control/issues/new/choose) 时请附上机型、iOS 版本、安装方式（一行命令 / `install.ps1`、Homebrew、deb 或源码），以及 `iphone-control doctor` 输出或 `iphone-control diagnose` 生成的脱敏 `.tar.gz` 诊断包。`doctor` 默认已隐去设备 ID 和网络地址（本机排查需要看原文时加 `--raw`），`diagnose` 始终强制脱敏且绝不包含截图、锁屏密码、Apple ID 凭据、令牌或任务正文；如另行粘贴其他日志仍请先移除隐私信息。
