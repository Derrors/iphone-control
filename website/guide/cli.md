---
description: "iphone-control 命令行完整参考：setup、daemon、service、viewer、wifi、instance、task、update、doctor 等子命令用法。"
---

# 命令行

所有命令都是 `iphone-control <命令>`。`--help` 看帮助，`--version` 看版本。输出文字默认跟随系统语言（`zh*` 为简体中文，其余为英文）；设 `IPHONE_CONTROL_LANG=zh` 或 `en` 可覆盖（首次运行引导也会询问）。

不带命令只运行 `iphone-control`：第一次是[首次运行引导](./getting-started#first-run)，设置好以后显示状态（守护进程没在运行时先启动它）。

## 全局选项

写在命令前面，例如 `iphone-control --socket /path/ctl.sock mcp`。

| 选项 | 环境变量 | 含义 |
|---|---|---|
| `--data-dir <目录>` | `ICTL_DATA_DIR` | 数据目录，默认值见[配置](./configuration#目录和控制接口) |
| `--socket <路径>` | `ICTL_SOCKET` | 守护进程的控制接口，默认值同上 |
| `--instance <名字>` | `IPHONE_CONTROL_INSTANCE` | 对这个命名实例运行，见[多实例](./instances)；命令行上的 `--socket` 优先于环境和设置文件里的实例名 |

## 运行

| 命令 | 作用 |
|---|---|
| `daemon` | 常驻守护进程。一般由后台服务启动，也可以在终端里手动运行 |
| `mcp [--mode <drive\|dry_run\|guide\|read_only>] [--url <控制台> [--ca <PEM>]]` | MCP stdio 服务，由 AI 客户端拉起。`--mode`（默认读 `IPHONE_CONTROL_MODE` 或 `drive`）限定渐进式安全控制模式（`dry_run` 零副作用预演、`guide` 仅观察与标注、`read_only` 纯只读）；加 `--url`（或设了 `IPHONE_CONTROL_URL`）时转接另一台机器控制台的 `/mcp`（非 `drive` 模式经 `X-Ictl-Mode` 头透传，若远端控制台版本过旧未声明支持则预检拒绝、绝不降级为 `drive`）：手机接在那台机器上、客户端又只能填命令时用。有任务口令（`IPHONE_CONTROL_TASK_TOKEN`）就只带它，否则用 `IPHONE_CONTROL_VIEWER_TOKEN` 登录；`task run --url` 启动的命令已经设好这些，照常配置 `iphone-control mcp` 就行 |
| `mcp-config` | 打印把 MCP 注册到 Claude Code 的命令（`--socket <绝对路径> mcp --local`，命名实例的服务名是 `iphone-<名字>`）。程序路径用升级后不变的那个（Homebrew 用 `opt` 下的链接） |
| `mcp --local` | 只连 `--socket`：不管设置文件和环境里的 `IPHONE_CONTROL_URL`、`IPHONE_CONTROL_CA`、`IPHONE_CONTROL_INSTANCE` |

## Shell 补全

`iphone-control completions <bash|zsh|fish>` 将补全脚本写到标准输出，包含当前构建的子命令、选项和枚举值。它不读取设置文件、不申请设备维护锁，也不连接守护进程或手机。生成的帮助文字默认跟随系统语言；需要显式指定时，在命令前设置 `IPHONE_CONTROL_LANG=zh` 或 `en`。

```bash
# Bash：当前会话启用
mkdir -p ~/.config/iphone-control
iphone-control completions bash > ~/.config/iphone-control/completion.bash
source ~/.config/iphone-control/completion.bash

# Zsh：保存到自定义补全目录
mkdir -p ~/.zsh/completions
iphone-control completions zsh > ~/.zsh/completions/_iphone-control

# Fish：自动加载目录
mkdir -p ~/.config/fish/completions
iphone-control completions fish > ~/.config/fish/completions/iphone-control.fish
```

Zsh 在 `~/.zshrc` 的 `compinit` 之前添加 `fpath=(~/.zsh/completions $fpath)`，并确保有 `autoload -Uz compinit; compinit`。Bash 若要每次启动生效，可将上面的 `source` 行放进 `~/.bashrc`。升级程序后，重新生成所用 shell 的补全文件。自定义 Fish 配置目录时使用对应的 `completions` 子目录。

## 主机软件更新

运行 `iphone-control update` 检查发布者的最新稳定版。已是最新时，命令会显示结果并退出。有新版时，它先说明要做什么（从哪个版本升到哪个版本、会不会重启后台服务），问你是否继续，再按当前程序的安装方式升级。脚本里或没有终端时加 `-y` / `--yes`，不询问直接升级。

| 安装方式 | 运行 `iphone-control update` 后 |
| --- | --- |
| 签名安装脚本部署的受管用户服务 | 验证发布者签名后安装，重启服务并检查健康状态；新版本 60 秒内起不来就自动换回旧版本。先等 AI 任务做完，关掉在终端里手动开的 `viewer`、`wda-bridge` 等直连设备的客户端；作为后台服务运行的 Viewer 会在升级时自动停下、升级后再启动；MCP 服务只在工具调用期间占用，空闲时不用关，升级后下一次调用自动连上新的守护进程。通过 `--version` 固定版本的安装，须先显式运行 `iphone-control update unpin` 才能升级。 |
| Homebrew | 通过该安装绑定的 tap 运行 Homebrew 升级，以 tap 提供的版本为准。`brew services` 在运行的话，升级后重启它。 |
| Debian / Ubuntu 软件包 | 下载同一发布者提供的、匹配目标版本和主机架构的 `.deb`，验证发布者对它的签名后，用 `sudo` 交给 apt 安装（会询问密码）。deb 带的 systemd 用户服务在运行的话，升级后重启它。用 `apt-mark hold` 锁定了的不会升级，先 `sudo apt-mark unhold iphone-control`。 |
| 源码安装、没有受管服务的脚本安装或无法识别的安装 | 显示适用的手动升级指引。未绑定发布者的开发构建在本地给出说明。 |

重启后台服务会中断正在执行的 AI 任务和控制台画面。Homebrew 和 apt 升级后，命令会确认后台服务已经在运行新版本；没能确认时，它会写出要手动运行的重启命令。重新打开 Viewer、重连 MCP 客户端后，这些进程也会使用新版。

只想查看版本可运行 `iphone-control update check`，脚本可用 `iphone-control update check --json` 读取结果。该检查与 Viewer「关于与更新」共用本地缓存，网络失败时保留上次成功的记录。Viewer 在「设置」旁的 ⓘ 上用红点提示新版本。打开面板可查看发行说明，并复制针对当前程序路径的更新命令，在本机终端执行。

Viewer 要用令牌登录（见下面的 `viewer`）。持有令牌的人（只读令牌也一样）能查看安装信息、触发版本检查；安装和更改策略只能在本机终端里执行。

受管服务默认只做后台检查。`update apply` 不询问直接安装（受管服务），替换意外中断后用 `update recover`。没有回退到上一版的命令：要换回旧版本，先用发行页的安装脚本加 `--uninstall` 卸载（设置和设备数据保留），再加 `--version vX.Y.Z` 安装那个版本。卸载会一并移除控制台服务（装好后用 `iphone-control service viewer install` 重新设置）；还有命名实例时不能卸载，先用 `iphone-control instance remove <名字>` 移除。如果正在使用 0.2.2 的 CLI，先运行 `iphone-control update check` 并按该版本显示的命令升级。新版 CLI 才支持直接运行 `iphone-control update`。

主动运行 `iphone-control update policy auto-patch` 后，服务只在空闲时自动安装兼容补丁。有 AI 任务在进行时（暂停的也算）不升级，手动开着的 `viewer`、`wda-bridge` 等直连设备的客户端也要先退出；作为后台服务运行的 Viewer 会被自动停下、升级后再启动；空闲的 MCP 服务不挡升级，正在执行的工具调用结束后才会升级。新 daemon 健康检查失败会恢复旧程序，失败版本须手动重试。`update policy notify` 改回仅检查，`update policy manual` 移除定时任务。

如果新程序无法启动，直接用安装目录中的备份：`<prefix>/bin/.iphone-control-update/recovery update recover`（[Windows 上](../deploy/windows#update-and-uninstall)目录不同）。自定义 socket 时，在 `update` 之前加 `--socket <路径>`。

## 后台服务

守护进程装成用户服务：macOS 是 launchd，Linux 是 systemd 用户服务。登录后自动启动，崩溃后自动重启。不用 root。

| 命令 | 作用 |
|---|---|
| `service install` | 装成后台服务并启动；已经有服务时直接启动 |
| `service uninstall` | 停止并移除本程序装的服务，数据保留。Homebrew 或 deb 包带的服务不删，只停用或提示怎么停 |
| `service start` / `stop` | 启动、停止 |
| `service restart` | 重启，改过 `~/.config/iphone-control/env` 后用 |
| `service status` | 装的是哪个服务、守护进程在不在运行，控制台服务装了没有、在不在运行 |
| `service viewer install` | 把控制台（`viewer`）也装成登录后自动启动的服务并启动。端口、是否对局域网开放读设置文件里的 `IPHONE_CONTROL_VIEWER_PORT`、`IPHONE_CONTROL_VIEWER_LAN`、`IPHONE_CONTROL_VIEWER_LAN_HOSTS`。会记下当前终端的 `PATH`，好让控制台找到 `claude` 和 `codex`；PATH 变了再装一次。Windows 上用的是你的用户 `PATH` |
| `service viewer uninstall` / `start` / `stop` / `restart` | 移除、启动、停止控制台服务；改过上面几项设置后 `restart`。升级时它会先停下，升级完再启动（有 AI 任务在跑时自动升级会推迟） |

这些命令认得一行命令安装、`iphone-control service install`、`brew services` 和 deb 包装的服务，哪个在就作用于哪个。

## 设置与签名 {#setup}

| 命令 | 作用 |
|---|---|
| `setup` | 把引导完整走一遍：语言、代理、后台服务、配对、开发者模式、Apple ID、签名安装 WDA、自动解锁、通知、注册 MCP、可选 Wi-Fi 无线控制。做过的步骤跳过；iOS 27 及以上（原生控制）跳过 Apple ID 和签名安装 WDA。手机部分只作用于正在控制的那台 |
| `setup --reconfigure` | 重新设置其中一项，从菜单里选：全部重新走一遍、语言、代理、后台服务、Apple ID（重新登录并重签 WDA）、手机（配对、开发者模式、安装 WDA，完成后可选启用 Wi-Fi）、自动解锁密码、通知、注册 MCP（Claude Code、Codex） |
| `pair [--device <UDID 或设备名>]` | 只做 USB 配对，不用交互终端，适合脚本和 Agent。电脑上已有这台手机的配对记录就直接成功；否则让手机弹出「要信任此电脑吗？」，还没点「信任」时以非零状态退出。不给 `--device` 时依次按 `IPHONE_UDID`、正在控制的设备、唯一接着的设备选择 |
| `pair --wait [--timeout <秒>]` | 同上，并等到在手机上点了「信任」为止，默认最多 300 秒。等待时遇到临时错误会重试；手机拒绝配对或没有用 USB 连接时立即退出 |
| `login [邮箱]` | 登录 Apple ID（只有用 WDA 的设备需要）。密码和验证码只在这里输入；不给邮箱就交互输入。另提供不登录的维护选项：`--reprovision-anisette`（丢弃旧的 anisette 状态并按当前配置的地址重新生成）与 `--confirm-anisette-origin`（确知现有状态由当前配置地址生成时补记来源；多实例下见[多实例](./instances)） |
| `sign` | 立即签名并安装 WDA（只有用 WDA 的设备需要），同 `resign --force`。会把设备注册到 Apple ID |
| `resign [--force]` | 描述文件剩余不到 `RESIGN_MIN_DAYS` 天才重签；`--force` 立即重签。不带 `--force` 时不会替没装过 WDA 的设备注册 |

设置菜单中用 ↑/↓ 移动、Enter 确认，也可以输入编号再回车；确认提示支持 ←/→ 选择。Esc 取消并退出向导。Ctrl+C 中断向导，退出码为 130。两者都会保留已保存的步骤。菜单始终用 `>` 标记选中项，不依赖颜色。窗口缩放后按键会按新宽度重绘。

`TERM=dumb`、输出重定向或启动菜单时终端过小，菜单使用原来的编号/文字输入。交互菜单打开后再缩小窗口，会保留当前输入并暂停确认，放大窗口后继续，也可取消。设置向导仍要求标准输入连接终端，不能用管道无人值守执行。这里的快捷键只作用于菜单，密码继续隐藏。

取消不会回滚已保存的设置；尚未保存的修改会丢弃。完整向导中的语言和代理设置会一起保存，因此在代理步骤取消时，刚选的语言也尚未保存。

## 查看状态

| 命令 | 作用 |
|---|---|
| `status` | 状态、手机、选设备方式、描述文件还剩多久、自动解锁、通知、最近日志 |
| `status --all` | 所有实例，各一行 |
| `doctor [--json] [--raw]` | 逐层诊断，每项失败都给出修复办法；默认隐去设备 ID、网络地址等隐私信息以便粘贴排障，加 `--json` 输出结构化 JSON（含 `summary.ok`），加 `--raw` 输出未脱敏原文 |
| `diagnose [-o <文件>]` | 一键收集严格白名单、始终脱敏的排障诊断包（`.tar.gz`，含 `doctor`、状态快照、脱敏配置与状态、极简任务统计及守护进程日志尾部，绝不含截图、密码、凭据或任务正文）；守护进程不可达时自动离线降级采集 |

## 多台设备

见[多台设备](./multi-device)。

| 命令 | 作用 |
|---|---|
| `devices` | 列出 USB 和已授权的 Wi-Fi 设备，显示当前线路和自动解锁状态 |
| `wifi` | 列出已启用 Wi-Fi 控制的设备，包括离线设备 |
| `wifi on [UDID]` | 首次启用时用 USB 接好已配对、已开开发者模式的设备（iOS 17 及以上）。授权保存在本实例，以后可直接通过 Wi-Fi 连接 |
| `wifi off [UDID]` | 撤销此设备的无线授权。离线时可用 UDID 指定 |
| `select <UDID\|设备名\|auto>` | 改为控制另一台，重启后还记得；`auto` 改回自动选（有命名实例时不能用） |
| `instance add <名字> --device <UDID>` | 添加命名实例，见[多实例](./instances)；`--port`、`--force`、`-y` / `--yes`、`--resume` |
| `instance list` | 列出实例 |
| `instance remove <名字> [--purge]` | 停掉并移除命名实例 |

命名实例可使用 `iphone-control --instance ipad wifi on` 为它的设备启用无线控制。用 `iphone-control --instance ipad wifi` 查看该实例的授权。

iOS 27 及以上经 Wi-Fi 时用原生控制。iOS 17～26（或强制 WDA）经 Wi-Fi 时，WDA 只监听手机经认证隧道里的地址，局域网连不到它；在 USB 和 Wi-Fi 之间换线时 WDA 要重新启动，约 10～60 秒，这段时间读屏、点击会失败。

Linux 上守护进程自己在局域网里找打开了 Wi-Fi 控制的手机并保活，不需要 usbmuxd 支持网络设备；拔掉最后一台手机后 usbmuxd 退出也不影响。手机和电脑要在同一子网；在容器里运行要用 `--network host`。macOS 上用系统 usbmuxd 发现的网络设备（`ICTL_WIFI_DISCOVERY`，见[配置](./configuration)）。

在 macOS 上如果拔线后设备消失，用 USB 接回，在 Finder 中打开这台 iPhone 的「通用」，勾选「接入 Wi-Fi 时显示此 iPhone」，然后点「应用」。即使 `doctor` 已读到手机上的 `EnableWifiConnections=true`，也请核对 Finder 里的选项。企业或访客 Wi-Fi 可能把同一网络名称下的设备分配到不同子网。可用允许设备互访的同一子网复测。

## 自动解锁

见[自动解锁](./auto-unlock)。`--device` 接 UDID 或设备名，设备要接着；不给就是正在控制的那台。

| 命令 | 作用 |
|---|---|
| `passcode set [--device <设备>]` | 保存这台设备的锁屏密码，开启自动解锁 |
| `passcode clear [--device <设备>]` | 删除这台设备的密码 |
| `passcode clear --all` | 删除所有设备的密码 |
| `unlock-reset [--device <UDID>]` | 这台设备的自动解锁被停用后恢复（只停用出错的那台）。它不核对密码，先自己确认密码没错 |

## 其他

| 命令 | 作用 |
|---|---|
| `notify-test [事件]` | 发测试通知：每类事件各一条，或只发一类（`resign`、`session`、`pin`、`pin-recovered`、`unlock`、`offline`、`online`、`cert`、`daemon`、`task-waiting`） |
| `element-at <x> <y> [--json]` | 查询屏幕指定坐标 `(x, y)`（点）最上层的界面元素；iOS 27 及以上原生模式走单次 `HIT_TEST`（无需遍历整棵元素树），iOS 17–26 回退到当前 WDA 树查找；加 `--json` 输出结构化元数据 |
| `install-app <路径>` | 安装已签名的 `.ipa` 文件或 `.app` 目录到当前控制的设备（仅安装、不负责签名，无需登录 Apple ID；相对路径按当前终端目录解析，路径须位于运行守护进程的机器上） |
| `pull <远端路径> [本地路径]` | 经 AFC 从当前控制设备的 `/var/mobile/Media` 拉取单个普通文件（≤ 256 MiB，流式校验 SHA-256，支持 USB 与 Wi-Fi）；省略本地路径时保存到当前目录同名文件。守护进程本身始终无条件锁定在 `<data_dir>/files/` 沙箱内，CLI 经 `<data_dir>/files/.cli-staging/` 自动中转，结束或按 Ctrl-C 中断后都会清理暂存文件（命令被强杀时留下的，由之后没有其他传输同时进行的 `pull` 或 `push` 清理），拒绝覆盖符号链接 |
| `push <本地文件> <远端路径>` | 经 AFC 将本机单个普通文件（≤ 256 MiB，拒绝符号链接）推送到当前控制设备的白名单目录（`/Downloads/`、`/PublicStaging/`、`/DCIM/`、`/Books/`、`/Documents/`、`/Recordings/`），流式校验 SHA-256 并经 `<data_dir>/files/.cli-staging/` 中转，清理方式同 `pull` |
| `wda-bridge [--port <端口>]` | 把 WDA 桥接到 `127.0.0.1`（只有用 WDA 的设备），端口默认 8100，给别的工具用。WDA 没有认证，本机任何用户都能连上，用完就停 |
| `record [-o <文件>] [-d <秒>]` | 零 `ffmpeg` 依赖直接录制手机原生 HEVC 画面为标准 fMP4（`hvc1`/`hvcC`，仅支持本机守护进程与 iOS 27+ 原生流，文件权限 `0600`、`O_NOFOLLOW` 防符号链接覆盖；默认输出 `./iphone-record-<时间>.mp4`）。按 Ctrl-C 或到达 `--duration` 时干净刷盘收尾；首关键帧后等待最多 100 ms 以写入正确 `tkhd` 旋转矩阵，中途码率/分辨率切换时先完整刷出已录帧并干净结束 |
| `viewer [--port <端口>] [--lan] [--lan-host <名字>…] [--tls auto\|on\|off] [--tls-cert <PEM> --tls-key <PEM>] [--mcp on\|off]` | 浏览器里的控制台，**要先登录**：所有经 HTTP 的访问（本机也一样，经 frp 等反向代理转发进来的访问看起来就是本机）都要令牌，`viewer token` 显示令牌和点开就能登录的链接；浏览器登录一次后记住 30 天，程序和 MCP 客户端用 `Authorization: Bearer <令牌>`。同一个端口的 `/mcp` 还提供 MCP over HTTP（见[接入 AI 客户端](./mcp-clients#通过-url-接入-http)，`--mcp off` 关掉），地址 `http://127.0.0.1:8200/`（默认端口）；加 `--lan` 时局域网里也能用 `https://<这台机器的 IP>:8200/` 打开（同一个端口；局域网来的 `http://` 会跳到 `https://`）。证书默认是本机生成的自签证书（存在数据目录的 `viewer-tls/`，一直沿用），浏览器第一次打开会提示不受信任：核对启动时或 `service status` 显示的 SHA-256 指纹一致后继续。用 `--tls-cert`/`--tls-key` 换成自己的证书（mkcert、`tailscale cert` 等）就没有这个提示。`--tls off` 时局域网里是 HTTP，画面退回 MJPEG（浏览器只在 localhost 或 HTTPS 上提供 WebCodecs）。页面有中英文两种（默认跟着 `IPHONE_CONTROL_LANG`，页面上可切换）。**画面：** 实时画面像触摸屏一样用：点一下是点击，拖动是滑动，按住是长按，滚动鼠标滚轮或触控板也能滚动页面，另有输入框和硬件键。iOS 27 起手指跟着鼠标实时移动（经 CoreDevice HID，最后一次触摸后默认 120 秒内手机保持亮屏，可用 `IPHONE_CONTROL_HID_IDLE_SECS` 调整）；更低的版本在松开后发整段手势。操作都和 MCP 调用一样经守护进程，和 agent 的操作排队，并先自动解锁。iOS 27 及以上画面直接用手机自己的视频；其余来自 WDA（WDA 没就绪时没有画面），是 H.264 或 MJPEG，见下面的[画面编码](#viewer-picture)。画面与设备实测的尺寸、方向一致时可以点按。转屏或换机后，请在新画面上重新操作。侧栏底部的「设置」可调整主题和字号，画面缩放用画面上方的加减号调整（双指捏合不缩放，免得拖动时误触）。**设备面板：** 状态和就绪检查、已安装的 App、屏幕上的元素。页面跟着守护进程控制的设备走，在页面上或别处切换设备，画面和面板都会跟过去，见[多台设备](./multi-device#control-page)。**AI 任务：** 写下任务，交给本机的 agent 执行（PATH 里有的 Claude Code 或 Codex `>= 0.160.0`，在页面上选；两者均已隔离，仅能调用手机 MCP 工具，不开放本机文件或 shell）。开任务前可以用 Agent 旁边的 App 按钮限定范围，到了别的 App 每一步都先等你确认；任务内卸载 App（`iphone_uninstall_app`）无论是否限定范围一律先等你确认。可以暂停、接管后交还、停止；付款、删除、发消息之前它会在页面上请你确认。令牌就是钥匙，别外传。详见[控制台与远程使用](./remote) |
| `viewer token [--new]` | 显示控制台的 `owner` 登录令牌、本机和局域网的登录链接，以及接入 HTTP MCP 的命令；`--new` 换一个新的，用旧令牌登录的浏览器和 MCP 客户端都要用新的。令牌存在数据目录的 `viewer-tokens.json`（0600），改动马上生效，不用重启控制台 |
| `viewer token add <名字> [--read-only]`、`list`、`show <名字> [--new]`、`remove <名字>` | 有名字的令牌，比如每人一个、每台设备一个；控制台的任务记录里记下是哪个令牌暂停、接管、确认的。`--read-only` 的令牌只能看画面、设备状态和任务，所有操作都被拒绝，页面上也不显示操作入口。`list` 不显示令牌本身；最后一个能操作的令牌不能删 |
| `task run [--title <标题>] [--owner <名字>] [--app <App>…] [--mode <drive\|dry_run\|guide\|read_only>] [--record] [--record-out <文件>] -- <命令>` | 给别的 agent 平台用的 AI 任务：在当前控制的设备上开一个任务，再运行这条命令。命令启动的 `iphone-control mcp` 自动加入任务（经环境变量 `IPHONE_CONTROL_TASK_TOKEN`），控制台上能看到每一步，可以暂停、接管、停止，付款、发消息之前会等你确认。命令结束，任务就结束，结果取命令的退出码；命令想自己写总结，就在里面运行 `task finish [--failed] <总结>`。任务在别处被停止，命令也会被停止；按 Ctrl-C 等于停止任务。`--owner` 是控制台上显示的执行方（默认 `external`）。`--mode`（默认读 `IPHONE_CONTROL_MODE` 或 `drive`）指定任务初始控制模式（`drive` / `dry_run` / `guide` / `read_only`；非 `drive` 模式下人在控制台或 CLI 可直接操作手机，仅切设备仍锁定）。`--app`（可写多次，App 名或 Bundle ID）把任务限定在这些 App 里：到了别的 App、或者要打开网页以外的链接，每一步都先等你确认。`--record`（仅限本机守护进程、iOS 27+ 原生流，不支持 `--url`）在任务运行期间后台录制 fMP4 至 `<data_dir>/tasks/<id>.mp4`（可用 `--record-out <文件>` 指定路径并隐含 `--record`），命令退出前自动刷盘保存且录屏失败不影响任务退出码。**手机接在另一台机器上**时加 `--url https://<那台机器>:8200`（自签证书再加 `--ca cert.pem`），登录令牌放在环境变量 `IPHONE_CONTROL_VIEWER_TOKEN` 里：任务经那台机器的控制台开，命令拿到的是任务口令和 `IPHONE_CONTROL_MCP_URL`，它的 agent 用 HTTP 方式的 MCP 接入（见[接入 AI 客户端](./mcp-clients#通过-url-接入-http)）。登录令牌不会传给命令，所以 agent 不能暂停、确认或切换自己的任务模式；命令里的 `task finish` 照样能用 |
| `task mode <drive\|dry_run\|guide\|read_only> [id]` | 动态切换进行中 AI 任务的控制模式（省略 `id` 时默认当前活跃任务；支持 `--url`）。只能由人调用，任务内的 Agent 调用会被拒绝；从非 `drive` 切回 `drive` 时会强制 Agent 先重新观察屏幕再执行操作 |
| `task say <id> <话>` | 给进行中的任务补一句话（「用第二个账号」「跳过领券页」），不用停掉重开：AI 下一次调用工具时看到；它正要做的那一步会先停下、不执行。暂停、接管时发的，恢复后送到。和控制一样只能由人来做 |
| `task list` / `task events <id>` | 最近的任务（`--json` 给程序读）；跟着一个任务的事件，每行一个 JSON |
| `task replay <id\|文件.jsonl> [--json]` | 回放已完成任务的步骤轨迹、6 阶段耗时拆分（剥离人工等待与纯自动化耗时）及 P50/P90/Max 分位；守护进程未运行时自动离线读取 `<data_dir>/tasks/<id>.jsonl`，也支持 `--url` |
| `task export <id\|文件.jsonl> [-o <文件>] [--raw]` | 导出已完成任务的单文件离线 HTML 审计报告（默认 `./task-<id>-report.html`，`0600` 原子写入，零脚本零外链 + 严格 CSP，默认二次脱敏 UDID/IP/邮箱/路径/令牌/验证码，加 `--raw` 跳过二次脱敏并显示警告横幅）；也支持 `--url` 或直接从 Web 控制台点击「导出报告」 |
| `task pause\|resume\|takeover\|handback\|stop <id>`、`task approve\|reject <id> [--step <n>]` | 在命令行里控制任务，和控制台上的按钮一样；`--step` 只回答这一步的确认。只能由人来做：在任务里面（Agent 的环境或它启动的进程）执行会被拒绝，`stop` 除外。`task` 的所有子命令（`list`、`events` 也是）都可以加 `--url <控制台> [--ca <PEM>]`（或设 `IPHONE_CONTROL_URL`），经另一台机器的控制台操作那里的手机，登录令牌放在 `IPHONE_CONTROL_VIEWER_TOKEN`；`task run --url` 启动的命令没有登录令牌，所以 Agent 在里面执行这些也会被拒绝 |

调试用的 `debug` 子命令默认不编译，见[贡献指南](https://github.com/Derrors/iphone-control/blob/main/CONTRIBUTING.md#testing-on-a-real-phone)。

## 使用说明

- **要守护进程在运行的：** `setup` 的手机部分、`status`、`doctor`、`sign`、`resign`、`devices`、`wifi`、`select`、`element-at`、`install-app`、`pull`、`push`、`unlock-reset`、`wda-bridge`、`record`、`viewer`、`task`，以及 MCP 工具调用。
- **要在终端里交互运行的：** 不带命令的 `iphone-control`（首次运行时）、`setup`、`login`、`passcode set`。
- **设置：** 除 `completions` 外，每个命令启动时都会读 `~/.config/iphone-control/env`，环境里已经有的变量优先，见[配置](./configuration#settings-file)。

## 控制台的画面 {#viewer-picture}

![控制台实时画面自动选路与降级决策：iOS 27+ 优先手机硬件 HEVC 或按需转码 H.264，iOS 17–26 由 macOS VideoToolbox 或 Linux ffmpeg 编为 H.264，无编码器时回退去重 MJPEG](/diagrams/viewer-video-zh-light.svg){.light-only}
![控制台实时画面自动选路与降级决策：iOS 27+ 优先手机硬件 HEVC 或按需转码 H.264，iOS 17–26 由 macOS VideoToolbox 或 Linux ffmpeg 编为 H.264，无编码器时回退去重 MJPEG](/diagrams/viewer-video-zh-dark.svg){.dark-only}

| 画面方案 | 适用条件 | 帧率与带宽 | 本机 CPU | 弱网模式 |
|---|---|---|---|---|
| **HEVC iPhone**（手机硬件直出） | iOS 27+ 且浏览器支持 WebCodecs HEVC（macOS Chrome / Safari） | ~60 fps 原生分辨率；滚动约 150–600 KB/s，静止约 15–250 KB/s | 几乎为零 | 手机码率上限 6 → 2 Mbit/s（同机所有页面共享，切换时短暂断流约 0.5 秒） |
| **HEVC → H.264 转码** | iOS 27+ 但浏览器不支持 HEVC（Firefox / 多数 Linux Chrome）且装了 ffmpeg | 流畅低延迟；按设备和画质档位共享单个 GPU 加速转码进程，新标签页回放最近 GOP 秒开画面（`v0.4.0` 起；`v0.3.8` 及更早版本为每页独立转码） | 优先 GPU 解码与编码；软编 x264 仅按长边限缩 1280px（不再强制 30fps 锁帧，并上报 SPS 真实编码尺寸） | 同设备弱网档位共享（QP 提高至 26，长边限缩 1280px） |
| **本机编码 H.264** | iOS 17–26（WDA），或手动指定编码器；macOS 直调 VideoToolbox（免 ffmpeg），Linux / Windows 需 ffmpeg | 约为 MJPEG 的 1/15（静止近零，滚动约 300–450 KB/s）；延迟与 MJPEG 相差不到一帧 | 显卡编码极低；x264 较高 | 仅影响当前页（QP 20 → 26） |
| **MJPEG 兜底**（`/stream`） | Linux / Windows 未装 ffmpeg、无可用编码器或旧浏览器不支持 WebCodecs | 滚动约 4–10 MB/s；静止不重复发图，慢链只发最新一帧 | 极低 | 不适用 |

- **编码器探测顺序（H.264）：** `viewer` 启动时在后台按序自动探测并在终端打印当前编码器：macOS 直调原生 VideoToolbox（硬件解 JPEG，装了 ffmpeg 时作备用）；Linux 依次探测 NVENC（NVIDIA）、VAAPI（AMD / Intel，JPEG 与 HEVC 均优先交显卡解码）、QSV（Intel）、V4L2（ARM 板）；Windows 依次探测 NVENC（NVIDIA，先试 GPU 解 JPEG 再试 CPU 解 JPEG）与 QSV（Intel）；均不可用时退回 x264。探测结果按 ffmpeg 版本与显卡/平台候选指纹缓存到数据目录的 `video-encoder.json`，后续重启秒级复用（`v0.4.0` 起）；冷启动探测完成前打开页面会先等待或临时展示 MJPEG，就绪后自动升回 H.264。Linux 用显卡硬编须将用户加入 `render` 组，`doctor` 会检查。
- **链路慢时不滞后：** 页面每 100 毫秒上报已读字节，链路跟不上时自动降帧而非堆积缓冲（例如 200 KB/s 链路在滚动停下约 0.6 秒内追平）。
- **查看当前编码与说明：** 画面下方实时标注，如 `实时画面 · 原生 · HEVC iPhone 312 KB/s` 或 `实时画面 · WDA · H.264 VAAPI 254 KB/s`。使用手机原生 HEVC 时，看画面期间手机不自动锁屏、灵动岛显示「正在被查看」，关掉页面后默认 120 秒自动恢复（可通过 `IPHONE_CONTROL_HID_IDLE_SECS` 调整）。屏幕旋转约 1～2 秒内同步更新。
- **配置项：** `IPHONE_CONTROL_VIEWER_CODEC`（`auto` / `device` / `mjpeg` 或具体编码器）、`IPHONE_CONTROL_VIEWER_QP`、`ICTL_FFMPEG`，见[配置](./configuration)。Linux 推荐安装 ffmpeg：`sudo apt install ffmpeg`（deb 包已推荐）；Windows 可用 `winget install Gyan.FFmpeg`；macOS 无需安装。
