# 关键决策记录

格式：背景 → 决定 → 理由 → 代价/何时重新评估。

## D1：基于 idevice，而不是从协议层自己写

- **决定**：设备通讯全部基于 `idevice`。版本用 `[patch.crates-io]` 指向我们维护的 fork [Derrors/idevice](https://github.com/Derrors/idevice) 的 tag（现为 `v0.1.68-9`）以及用户态 TCP 栈 fork [Derrors/jktcp](https://github.com/Derrors/jktcp)（现为 `v0.1.8-3`）：上游之上加我们自己的修复与性能加固，按 `v<上游版本>-<N>` 打 tag，Cargo.lock 锁住提交。2026-11-30 之前锁的是上游 master 的 `89702099`（0.1.68 发版代码的 cryptexd install 会挂住，修复在 master、未发版），fork 包含它。
- **理由**：它已覆盖我们需要的全部能力：usbmuxd、lockdown、CoreDeviceProxy 用户态隧道、RSD、cryptexd 个性化镜像安装、universalhidservice/indigo HID、screencaptureservice、XCTest 启动 WDA、WDA 客户端；MIT；StikDebug、CrossCode 等在生产中使用；Impactor 也依赖它，和签名部分同源。
- **代价**：0.2.0 之前每个小版本都可能有破坏性变更；主要一人维护；fork 要自己跟上游同步；`tss` 自述部分支持、TCP 栈自述 "naive"。
- **重新评估**：spike 第 4、5 项不过时（已全部通过，见 [spike-results](dev/archive/spike-results.md)）。

## D2：守护进程独占设备，MCP 是薄客户端

- **决定**：`daemon` 常驻持有隧道、HID 会话、XCTest 会话；`mcp` 通过 Unix socket 调用。
- **理由**：MCP 进程每个会话一个、短命、可能并发；HID 事件要求显示媒体流同时存在；WDA 只能有一个 runner。toolkit 每条 HID 命令重建隧道要 3～5 秒。
- **代价**：多一层协议。

## D3：WDA 不在本机监听端口

- **决定**：用 idevice 的 provider 直连设备端口访问 WDA；外部工具需要时显式开 bridge，只绑 127.0.0.1。
- **理由**：WDA 没有认证；toolkit 早期用 `ios forward` 监听了所有网卡，局域网内任何人都能控制手机。
- **补充**：`iphone-control viewer` 用同样的保护模型（显式开启、只绑 127.0.0.1、检查 `Host`），另加操作的 `Origin` 和 JSON 内容类型检查、读接口的 `Sec-Fetch-Site` 检查，并只作用于页面跟着的那台设备。它的 AI 任务不开新端口：agent 的 MCP 服务经控制接口旁边的 Unix socket（0600，每个任务一个口令）回报 viewer（后来任务放进了守护进程，改经控制接口回报，见 D17）。
- **补充（2026-11-13，已被下一条取代）**：`viewer --lan` 让控制台也对局域网开放：同一个端口，仍是 HTTP，**还没有登录**（用户决定先这样，登录以后再加，见 task-control.md 7.2）。没有登录时能做的防护都做了：显式开启、只接受回环和局域网地址（私有网段、链路本地、100.64/10）来的连接、`Host` 只认本机的名字和地址、操作的 `Origin` 必须是页面自己。代价是局域网里能连上这台机器的人都能操作手机、用本机的 Claude Code / Codex 开任务；从局域网地址打开时浏览器不提供 WebCodecs，画面退回 MJPEG。默认仍只绑 127.0.0.1。
- **补充（2026-11-13，后来）**：上一条的两个代价都去掉了。`--lan` 时同一个端口也讲 HTTPS（按连接的第一个字节分辨，默认自签证书、显示指纹，task-control.md 7.3）；所有 HTTP 访问都要登录令牌，**本机也一样**，因为本机上的反向代理（frp、cloudflared 等）会让外来的访问看起来就是 `127.0.0.1`（7.5）。令牌有名字，可以只读（7.6）。默认仍只绑 127.0.0.1，局域网仍要显式开启。
- **补充（2026-11-24）**：手机一侧也一样。WDA 不设 `USE_IP` 时在手机的所有网卡上监听，手机连着 Wi-Fi 时，局域网里谁都能经 8100 操作手机、经 9100 看画面（HTTP 明文、没有认证）。后台启动 WDA 原来不带环境变量，正是这样。现在启动时都带 `USE_IP=127.0.0.1`（`ictl_wda::runner::WDA_BIND_IP`，WDA 16.15.3 把它同时用在 HTTP 服务和 MJPEG 上）；旧版本启动、还在运行的后台 WDA 不再接上，重新启动一次（`state.json` 的 `loopback_wdas`）。

## D4：WDA 仍然是 Objective-C，在 macOS CI 上编译

- **决定**：不重写 WDA；fork appium/WebDriverAgent，在 GitHub Actions macOS runner 上不签名编译，发布未签名 IPA + sha256。
- **理由**：WDA 是 XCTest bundle，只能用 Xcode 编译，依赖苹果私有/测试框架；Rust 无法替代。
- **代价**：发布流程依赖 macOS runner。
- **现状**：自己编译还没做；暂时在第一次签名前于本机下载 Appium 官方 Release 的未签名真机包（v16.15.3，校验 sha256）。

## D5：使用系统的 usbmuxd

- **决定**：不内置 USB 协议栈。Linux 上用发行版的 `usbmuxd` 包（.deb 依赖它），macOS 用系统自带的；守护进程不启动也不重启它。
- **理由**：idevice 只有 usbmuxd 客户端；自己实现 USB 多路复用收益很小；usbmuxd 是 GPL-3.0，作为独立进程运行不影响本项目许可证。
- **代价**：Linux 上要用户自己装 usbmuxd（install.sh 会提示，.deb 自动装上）。
- **变更（2026-11-10）**：以前在容器里把 usbmuxd 作为子进程看护（`ICTL_MANAGE_USBMUXD`、`ICTL_USBMUXD_BIN`），还要处理容器没有 udev 的热插拔（数 sysfs，台数对不上就重启它）。去掉 Docker 后这部分删了，见 D14。

## D6：签名组件 vendor 而不是 git 依赖

- **决定**：把 Impactor 的 `plume_core`、`plume_store`、`omnisette` 和打过补丁的 apple-codesign vendor 进本仓库。`plume_utils` 不 vendor：需要的 bundle 逻辑改写进 `crates/ictl-sign/src/bundle.rs`（含 `.xctest` 修复）。
- **理由**：Impactor 用 `[patch.crates-io]` 把 apple-codesign 指向本地打过补丁的副本；作为 git 依赖引用时，**依赖方 workspace 的 patch 不会生效**，会拿到未打补丁的 apple-codesign。另外需要修 `.xctest` 漏签，还要去掉许可证有问题的可选依赖（见 THIRD_PARTY.md）。
- **代价**：要定期同步上游；MPL-2.0 文件改动需单独标注。修复同时提 PR 回上游，争取将来改回普通依赖。

## D7：开发者镜像下载由我们负责

- **决定**：`ictl-device` 提供 DDI 下载与缓存（来源可配置，默认与 pymobiledevice3 相同），`install_ddi` 只接收本地目录。
- **理由**：idevice 的 `Cryptex1Assets::load` 只读本地解包目录，不负责下载；苹果文件不能随项目分发。
- **重新评估**：idevice 若加入下载功能。

## D8：自动解锁默认关闭

- **决定**：需要显式开启并配置密码文件。
- **理由**：存储锁屏密码意味着能访问主机的人就能解锁手机；输错累计还可能触发设备抹除。保护规则见 `crates/ictl-unlock/src/lib.rs` 顶部注释。

## D9：所有依赖锁定精确版本

- **决定**：`Cargo.toml` 用 `=x.y.z`，`Cargo.lock` 入库，CI 和发布用的 Rust 工具链、cargo-about 也锁版本。
- **理由**：toolkit 两次被版本漂移坑过（mcp 2.x 改名；go-ios main 分支命令变化）。idevice 官方也要求锁定。

## D10：与 toolkit 工具接口一致

- **决定**：现在共 18 个 MCP 工具，其中来自 toolkit 的 13 个，工具名、参数、返回文本格式保持与 toolkit 一致。
- **理由**：切换时 agent 侧零改动；toolkit 的回归脚本可直接用于验收。
- **补充（2026-11-01）**：只做向后兼容的扩展，不改已有工具的名字、参数和默认返回。为减少 agent 往返（每次往返是一轮模型推理，
  真机观察约 8～13 秒，远大于工具本身的 0.3～1.5 秒），操作类工具加可选参数 `then`（`elements` / `screenshot`：等界面稳定后
  顺带返回界面），并新增 `iphone_wait_for`（等某段文字出现）和 `iphone_batch`（一次执行最多 20 步，出错即停）。多设备的 `iphone_list_devices`、`iphone_select_device` 见 D11。
- **补充**：另有 6 个可选的开发者工具（`IPHONE_CONTROL_DEV_TOOLS=1`，见 D13），不在这里的兼容承诺内。

## D11：接多台设备时，同一时间只控制一台

- **决定**：一个守护进程可以接多台 iPhone/iPad，但只控制一台（一个 WDA 会话、一把设备锁）。优先级：`IPHONE_UDID` 固定 > 运行中选定的（`select`、`iphone_select_device`，持久化到 `state.json`）> 自动选（正在控制的那台一直用到它断开）。选定的那台没接时就是离线，不静默换到另一台。锁屏密码按设备存；自动解锁的停用标记在 0.3.2 及以前是全局的，之后按设备（见下面的补充）。
- **理由**：操作或密码落到另一台手机上后果严重，所以宁可离线也不换台，密码也绝不跨设备使用。同时控制多台要多套会话，每个工具还要加设备参数，和 D10 的接口兼容冲突。停用标记全局是偏保守的选择：一台失败后先让人看一眼。
- **代价**：选定的设备没接时可能触发离线通知；切换后 WDA 要 10～60 秒才起来；自动重签只管正在控制的那台，闲置设备的描述文件会过期，切回后才重签。
- **补充（2026-11-29）**：自动解锁的停用标记改成按设备（`ictl-unlock/src/disable.rs`）：一台输错或中途出错只停用这一台，`unlock-reset` 只恢复一台（`--device` 指定别的设备）。原来全局停用的理由（一台失败先让人看一眼）不足以抵消代价：一台的偶发失败让别的设备也要人工解锁，多实例下更说不通（docs/dev/multi-instance-plan.md 4.3）。保守性不变：旧版本的全局标记升级后变成「来源不明」，每台都停用直到逐台恢复；全局标记文件作为影子继续写，降级回旧版本时所有设备照旧停用；任何写入、删除都按「中途断掉只会多停用」的顺序落盘。
- **补充**：设备相关通知（离线/恢复、重签失败、需要输入自动化密码、WDA 恢复、自动解锁停用）标题现已带上设备名（无名称时回退为设备类型，离线时使用离线前记下的名称，见 `crates/ictl-daemon/src/notify.rs`），不再存在早期「通知文字不带设备名」的限制。
- **重新评估**：出现同时驱动多台的需求时。
- **补充（2026-11-29）**：同时驱动多台的需求来了，做法是每台设备一个守护进程（[D19](#d19一台主机同时控制多台设备每台设备一个守护进程多实例2026-11-29)），一个守护进程只控制一台仍然成立。有命名实例时默认实例不再自动选，必须固定一台。

## D12：代码内嵌中英双语文字，默认跟随系统语言

- **决定**：`IPHONE_CONTROL_LANG=en|zh` 选择人和 agent 看到的文字的语言（工具说明、工具结果、命令行输出、日志、通知）；未设置或无法识别时按系统 locale 自动判断（`zh*` 为简体中文，其余默认英文，详见下方 2026-12-04 补充；历史初始版本曾固定默认简体中文）。每条文字在代码里原地写成中英一对（`ictl-l10n` 的 `tr!` / `trf!`），不另建翻译目录。从手机界面读到的文字（例如「滚动条」）不翻译。
- **结果的语言由客户端决定**：MCP 和命令行在每个请求里带上自己的语言（`lang` 键），守护进程按它回答；不带 `lang` 的请求（旧版本客户端）照旧得到中文，因为它们按中文的固定开头认结果。守护进程自己的设置管它主动写的文字（事件日志、日志行、通知），处理请求时写的也一样（`ictl-l10n` 的 `log_tr!` / `log_trf!`），所以日志和通知始终是同一种语言。上次重签的结果存成时间和成败，显示时再按看的人的语言拼句子。MCP 和守护进程启动时都读设置文件 `~/.config/iphone-control/env`，自然一致（注册 MCP 时用 `-e` 设的值优先）。
- **客户端要据以行动的结果用字段表示**：文字结果带 `outcome`（`tapped_nothing`：按名字没点到；`alert_reported`：结果里已经报过系统弹窗），客户端只看字段，不再从文字里认（0.1.5 起所有守护进程都带 `outcome`，0.3.0 起已移除兼容 0.1.4 及以前版本的中文前缀回退）。旧版本客户端不认识这个字段，会忽略它。
- **理由**：D10 承诺已有工具的默认返回不变，所以英文只能是可选项，不设就和以前完全一样。两种语言并排写在原处，改文字时另一种就在旁边，审查时也能逐条对照。
- **代价**：每条新文字都要写两种语言；取语言是一次原子读，开销可以忽略。
- **重新评估**：多数用户改用英文时，再讨论默认值。
- **补充（2026-12-04）**：未设置 `IPHONE_CONTROL_LANG`（或值无法识别）时，不再固定回退中文，改为按系统 locale（`LC_ALL` → `LC_MESSAGES` → `LANG`，以及 `LANG` 非 `C`/`POSIX` 时的 `LANGUAGE`）自动判断：`zh*` 用简体中文，其余（含未设、`C`/`POSIX`）默认英文。走过首次引导的用户已在 `~/.config/iphone-control/env` 里显式写入 `IPHONE_CONTROL_LANG=zh|en`，升级不受影响；未带 `lang` 字段的旧版协议请求仍回答中文以保持线缆兼容；`mcp-config` 与引导注册始终写入当前 `-e IPHONE_CONTROL_LANG=zh|en`，避免不继承 `LANG` 的 MCP 客户端语言漂移。

## D13：开发者工具显式开启，开关不是权限边界

- **决定**：日志、崩溃报告、安装、卸载和 Web Inspector 的 6 个工具由 `IPHONE_CONTROL_DEV_TOOLS` 控制，默认关闭。开关只在 MCP 层决定提不提供，守护进程始终接受这些请求。日志只要默认、Error、Fault 级别，不开 Debug、Info。Web Inspector 保留一条连接复用，只有连接层的错误才重开。卸载只接受 Bundle ID 或完整显示名（不分大小写），不像启动、结束 App 那样模糊匹配，并拒绝卸载 WDA。
- **理由**：
  - 默认关闭：不改变默认的工具列表（D10），用不到的 agent 不必多读工具说明。能连上控制接口（权限 0600）的人本来就能操控手机，在守护进程再加一道开关隔离不了什么。
  - 日志：idevice 默认的 `StreamFlags` 带 Debug，手机上每个进程都开始产生 Debug 消息。真机上约 650 行/秒，不开时约 80 行/秒；开着时手势变慢、失败（现由 `crates/ictl-device/src/lib.rs` 经 `Derrors/idevice` 的 `os_trace_relay` 与 `stream_flags::LIVE` 仅订阅 Default/Error/Fault）。
  - Web Inspector：刚关闭后新开一条连接约 8 秒，几轮连接、断开后手机不再向新连接报告 Safari，要重启 Safari；保留的连接上列表和执行只要几毫秒（iPhone 15 Pro Max，iOS 27.0.1，`crates/ictl-daemon/src/web.rs`）。
  - 卸载连同数据一起删掉，猜错名字的代价比启动错 App 大得多。
- **代价**：开关挡不住能连上控制接口的本机进程，真正的边界是 socket 权限；开关要对 MCP 进程生效：写在设置文件里，或注册 MCP 时用 `-e` 设（首次运行引导和 `mcp-config` 会带上）；看不到 Debug、Info 级别的日志；保留的连接要 5 分钟没有请求才关。
- **重新评估**：出现需要在守护进程上按调用方限权的场景时；iOS 能在手机端按进程过滤日志时。

## D14：去掉 Docker，只做原生安装（2026-11-10）

- **背景**：以前 Linux 上推荐用 Docker（`compose.yaml`、ghcr 上的镜像），macOS 和从源码运行是另一套步骤。控制台（`iphone-control viewer`）加了 AI 任务以后，任务要交给本机的 Claude Code 或 Codex 执行。
- **决定**：从下一个版本起不再发布 Docker 镜像，删掉 `compose.yaml`、`docker/Dockerfile`、`.dockerignore` 和 `deploy/iphone-control.service`。安装只有原生方式：一行命令的 `install.sh`（macOS Apple Silicon、Linux x86_64/aarch64）、Homebrew（`derrors/tap`）、Debian/Ubuntu 的 `.deb`，以及从源码编译（Intel Mac、开发）。守护进程以普通用户运行，装成用户服务（macOS 是 launchd，Linux 是 systemd 用户服务），由 `install.sh`、`iphone-control service install`、`brew services` 或 .deb 的 unit 管理。usbmuxd 用系统的（D5）。装好后运行 `iphone-control`，首次运行引导一步步完成设置，写 `~/.config/iphone-control/env`。
- **理由**：
  - 容器里的守护进程够不到宿主机上的 Claude Code / Codex（它们的登录、配置都在用户的家目录里），控制台的 AI 任务用不了。
  - 原生安装更简单：不用 root、不用 Docker、不用 USB 直通，macOS 和 Linux 是同一套步骤；Mac 上本来就不能用 Docker（Docker Desktop 不支持 USB 直通）。
  - 少一套要维护的东西：自管 usbmuxd、容器没有 udev 的热插拔兜底、镜像构建和 SBOM、`docker exec` 形式的注册命令都不要了。
- **代价**：Docker 用户要迁移（数据目录拷到 `~/.local/share/iphone-control`，`.env` 改成 `~/.config/iphone-control/env`，手机可能要重新信任，见更新日志的升级注意事项）；Linux 上要自己装 usbmuxd；不能再用容器把它和宿主机隔离开，守护进程的权限就是登录用户的权限；Intel Mac 没有预编译版本，要从源码编译。
- **补充（2026-11-24）**：Intel Mac 有了预编译包（`macos-x86_64`，#181），install.sh、Homebrew、`iphone-control update` 都支持。在 Apple Silicon 的 runner 上交叉编译，不用越来越少的 Intel runner；Rosetta 下跑一遍 `--version`。最低系统和 Apple Silicon 一样是 macOS 11，写在 `.cargo/config.toml`：Rust 对 x86_64 的默认是 10.12，这时链接 CoreMedia 会带进一个经 `@rpath` 找的 Swift 库，程序起不来。代价：没有 Intel Mac 做真机验证，只在 Rosetta 下跑过全部单测；VideoToolbox 在 Intel 上用的是另一套硬件编码器，画质参数没测过。
- **重新评估**：有人需要在无人值守的服务器上隔离运行、又不用控制台的 AI 任务时。

## D15：控制台画面用 H.264，调用外部 ffmpeg，显卡编码优先（2026-11-11）

- **背景**：控制台（`iphone-control viewer`）的画面是 WDA 的 MJPEG 流，每秒 4～10 MB（画面静止时 WDA 也每秒重发约 25 张）。经 SSH 隧道在外网看时卡，而且系统和隧道的缓冲会把积压藏起来，画面越来越滞后。
- **决定**：装了 ffmpeg 时画面改用 H.264，页面用 WebCodecs 解码；没有 ffmpeg、没有能用的编码器、浏览器不支持时退回 MJPEG。编码交给外部的 ffmpeg 进程，按机器挑编码器，显卡优先：NVENC、VAAPI、QSV、V4L2 M2M、VideoToolbox，最后是 x264。默认画质 qp 20，可以用 `IPHONE_CONTROL_VIEWER_QP` 调。页面回报收到多少，链路跟不上时少编几帧。
- **理由**：
  - 实测（AMD 780M，VAAPI，在设置里来回滚动）：MJPEG 约 4.5 MB/s，H.264 约 250～430 KB/s，静止时为零，逐帧 SSIM 中位 0.999；收到新画面的时间和 MJPEG 差 −2～+37 毫秒；CPU 约 2%（JPEG 也交给显卡解码），软件 x264 约 36% 单核。
  - 调用 ffmpeg 程序而不链接它：各发行版的 ffmpeg 已经带了各家显卡的编码器，不用自己适配；x264 是 GPL，不链接就不影响本项目的 MIT 许可证；不装也照常能用。
  - 帧格式选 FLV：每帧带长度，帧一编好就能发；裸 H.264 要等下一帧开头才知道这一帧结束，而下一帧正被 ffmpeg 扣着。
- **代价**：
  - 多一个可选依赖，Linux 上用显卡还要在 `render` 组里。
  - 4:2:0 色度采样，彩色小字的边缘比 JPEG 略软。
  - 依赖 ffmpeg 命令行的行为：它会扣住一帧，靠紧跟的副本挤出来，扣几帧在探测时测，换了 ffmpeg 版本可能变。
  - Intel、NVIDIA、树莓派的编码器参数只按文档定，还没在真机上验证。
- **补充（2026-11-11）**：macOS 上改为本程序直接调 VideoToolbox（JPEG 也交给 VideoToolbox 的硬件解码器），不再需要 ffmpeg；ffmpeg 的 VideoToolbox 留作备用。VideoToolbox 不扣帧，不用补帧；qp 能直接定住，画质设置和其他硬件编码器一致。只多了几个系统框架的链接，没有新依赖。实测（Apple 芯片，macOS 27）：从送进 JPEG 到出帧 3.5～6 毫秒；模拟列表滚动的测试画面（480×1040）每帧 5～9 KB，关键帧约 31 KB；每秒 20 KB 的链路上，画面停下后约 0.8 秒最后一帧到达。手机真实画面（iPhone 18 Pro Max，990×2151，76 秒：主屏翻页、设置里滚动、网页滚动，931 个不同的帧）：qp 20 时 H.264 是去重后 MJPEG 的 11.4%，平均 337 KB/s，最忙的一秒 1076 KB/s；逐帧 SSIM 中位 0.9976、最低 0.9927；从送进到出帧中位 17 毫秒。qp 16/18/24 的 SSIM 中位是 0.9986/0.9982/0.9964，流量是 qp 20 的 1.64/1.29/0.58 倍。SSIM 是本程序的量法（`measure_recording`：页面解出的画面对比编码器拿到的 NV12，ffmpeg `ssim` 的 8×8 窗口），和 Linux 上用 ffmpeg 量的 0.999 不是同一个工具、同一台手机，不能直接比。VideoToolbox 的 SPS 不带 VUI，Chrome 的硬件解码器会因此扣住 4 帧，所以发给页面前改写 SPS，写明不重排帧（见架构文档）。
- **重新评估**：浏览器普遍支持更省的编码（AV1）且本机有硬件编码时；或者 iOS 27 的 CoreDevice 屏幕媒体流（手机自己编的视频）能直接转给页面时，可以省掉本机编码。

## D16：iOS 27 及以上，控制台画面直接用手机自己编的视频（2026-11-12）

- **背景**：控制台的画面原来都来自 WDA 截图（MJPEG）。复杂页面上 WDA 每秒只出 7～16 帧，而且截图本身让 WDA 的 CPU 超过一个核：控制台开着时，iOS 按「一分钟平均超过 80%」每隔几分钟就把 WDA 杀掉（`cpu_resource_fatal`），WDA 重启期间操作失败。降帧率、改缩放和画质都没有明显改善。
- **决定**：iOS 27 及以上，页面优先用 CoreDevice 屏幕媒体流：手机硬件编码的 HEVC，守护进程解 RTP、组帧，经 viewer 原样转给页面，用 WebCodecs 解码。浏览器解不了 HEVC、设备低于 iOS 27、设了 `IPHONE_CONTROL_VIEWER_CODEC=mjpeg` 或指定某个编码器时，照旧用 D15 的 H.264 或 MJPEG。
- **理由**（iPhone 18 Pro Max，iOS 27.2.1，Mac 上的 Chrome）：
  - 滚动时页面每秒画出约 52 帧，原生分辨率 1320×2868；WDA 画面同样的操作是 9～16 帧、990×2151。
  - 主机不解 JPEG、不编码；WDA 的 CPU 从 110～120% 降到约 3%，不再被杀。
  - 延迟和 WDA 画面相当或更早；码流里写明不重排帧，Chrome 的硬件解码器不扣帧。
  - HID 会话本来就持有这条流，多的只是不再把数据丢掉。
- **代价**：
  - 只有 iOS 27 及以上；Chrome 只能用硬件解 HEVC，Firefox 和多数 Linux 上的 Chrome 解不了，要退回 D15。
  - 流量不比 H.264 省：滚动时每秒 150～600 KB，静止时也不为零（白底页约 15 KB/s，图多的页约 250 KB/s）；链路慢时只能丢帧等关键帧，不能少编几帧。
  - 看画面期间手机不自动锁屏、灵动岛显示正被查看（同 HID 后备路线）。
  - 视频总是竖的：界面方向要另外问 WDA（每秒一次），转屏后约 1～2 秒画面才转正；WDA 不可用时按最后知道的方向。
  - 依赖苹果没公开的协议：RTCP 反馈照上游对 Device Hub 的抓包；上游提醒不回 RCTL 时剧烈运动会花屏，回了之后的长时间表现还没测过。
- **重新评估**：长时间运行出现花屏或断流时；浏览器普遍能软解 HEVC 时，可以去掉对硬件解码的依赖。
- **补充（2026-11-13）**：背景里说“改缩放没有明显改善”，指的是缩小。WDA 的截图由 testmanagerd 用硬件编成 JPEG（质量 0.25）交给它；缩放不是 100% 时，WDA 要逐帧解码、用 CoreGraphics 缩放、再重新编码，这正是 CPU 超限的来源（`cpu_resource_fatal` 报告里 13 个采样有 11 个在这条调用栈上）。改成原尺寸后 WDA 直接转发那张 JPEG：iPhone 15 Pro Max（iOS 27.0.1）上帧率不变（约 34 fps），每帧更小（约 80 KB 对 104 KB）；拉本机编码的画面时，原来每 1.5～2.5 分钟被杀一次，改后竖屏连拉 15 分钟没再被杀。横屏同理：`mjpegFixOrientation` 让 WDA 逐帧旋转、重新编码，横屏 2 分钟就被杀（92%），所以也关掉，改由页面转正（MJPEG 的 img 由浏览器按 EXIF 方向转正）。所以 D15 那条路（浏览器解不了 HEVC、设备低于 iOS 27）不再需要“不看就关页面”。手机自己的视频仍是 iOS 27 上的首选：帧率更高，主机不用编码。

- **补充（2026-12-06）**：浏览器解不了 HEVC 时，iOS 27+ 转码路线（`ictl-video/src/transcode.rs`）已升级为按 `(UDID, 弱网档位)` 共享单路 `ScreenStream` 与单个 `ffmpeg` 转码进程的 `HevcHub`，开启 GPU 硬件 HEVC 解码（失败自动回退 CPU 解码），新标签页加入即回放最近 GOP 首帧出画，并按 ffmpeg 版本与显卡驱动缓存探测结果到 `video-encoder.json`（#275）。

## D17：任务和租约放进守护进程（2026-11-12）

- **背景**：控制台的 AI 任务（暂停、接管、确认、步骤记录）原来放在 viewer 进程里：viewer 启动 Agent，Agent 的 MCP 每次调用前经一个 Unix socket 来问 viewer。守护进程不知道有任务这回事。结果是：普通 MCP、命令行在任务进行中照样能操作手机；不开控制台就没有任务；外部 Agent 平台没有接入点（[#50](https://github.com/Derrors/iphone-control/issues/50)）。目标架构和差距见 [task-control.md](task-control.md)。
- **决定**：任务、租约和确认放进守护进程，在准入检查（`admit` 之前）时强制执行：有任务在进行时，只有带任务口令的请求能操作手机，人接管时人可以；任务不在 running 时，带口令的请求在守护进程里等着；请求固定发往任务绑定的设备。开任务的连接就是租约，连接断了任务就是 abandoned。任务按事件落盘，重启后没结束的记成 interrupted。控制台的内建 runner 和外部平台（`iphone-control task run`）用同一套请求；MCP 凭 `IPHONE_CONTROL_TASK_TOKEN` 接入任务，原来 viewer 的 gate socket 删掉。
- **理由**：
  - 监管只有放在执行点才拦得住所有调用方。守护进程本来就是唯一的排队点，准入检查也已经在这里（设备、排队时长、调用方是否已经走了），加上任务状态只是多一项检查。
  - 一套接口同时服务内建和外部：外部平台用的就是内建功能自己在用的那套，不会出现只有内建能用的捷径。
  - 用连接表示租约，比心跳简单，没有超时误判；守护进程本来就靠连接断开来判断调用方走了（`cancel_on_close`）。
- **对 D2、D13 的修改**：D2 里「MCP 是薄客户端」不变，但守护进程从此管任务这层语义，不再只是设备驱动。D13「socket 权限才是边界」不变：任务口令用来区分调用方、让出错的调用方停下来，不是权限控制。同一用户的进程能拿到口令，也能直接发控制请求。要真正隔离，需要让 Agent 换 uid 运行或进沙箱，并用 `SO_PEERCRED` 认调用方（task-control.md 阶段三、四）。
- **代价**：守护进程多了一个模块和几种请求。有任务时，不带口令的动作会被拒绝：这正是要的效果，但以前「任务进行中用命令行点一下」的做法不能用了，要先接管。任务日志写在数据目录（`tasks/`，最多 50 个）。
- **重新评估**：需要无人值守、Agent 跑在沙箱里时，再做口令分开和 `SO_PEERCRED`；需要跨主机时，再做带认证的 HTTP 控制面。
- **补充（2026-11-13，后来）**：这两条都已部分做了。同一台机器上不发控制口令，而是按口令和进程关系（`SO_PEERCRED`）拒绝 Agent 控制自己的任务（task-control.md 5.6）。跨主机时控制台就是 HTTP 控制面：平台用登录令牌开任务、控制任务，Agent 只拿任务口令，`/mcp` 认它，别的接口不认，所以跨主机时执行和控制是真正分开的（7.6、7.7）。
- **补充（2026-11-13）**：任务范围先做了（task-control.md 5.5）：开任务时限定 App，越界的操作停下来问人。和口令不同，它在同一个用户下也有用：防的是走错路的 Agent，不是有意绕过的程序。拒绝只拒这一步而不结束任务，是因为越界多半是 Agent 误点进了别的 App，让它退回来比整个任务作废更合用；看不出前台 App 时不操作，是和整个任务机制一样出错就停。

## D18：守护进程总在后台启动 WDA，去掉 `ICTL_WDA_DETACHED`（2026-11-15）

- **背景**：`ICTL_WDA_DETACHED` 从 0.2.1 起是实验开关（[WDA 依赖调研 8.3](dev/archive/wda-dependency-research.md)）：WDA 在后台启动，守护进程不持有 XCTest 会话。长测：iPhone 15 Pro Max（iOS 27.0.1）上 10 小时、4 小时、2 小时全部成功，重启守护进程接上原来的 WDA，2～4 秒就绪；iPad mini 5（iPadOS 26.7.3）2 小时 58/60 轮，重启 3 次都接上了，但 WDA 卡死 2 次（#103，约 30 秒内发现并重启）。停服务后 WDA 留在手机上、切换设备丢记录这两处在 #124 修好。
- **决定**：去掉开关，守护进程总在后台启动 WDA，不再用 XCTest 会话启动它。`WdaRunner::start` 只留给 `debug wda`、`debug e2e`。出了问题再修。
- **理由**：
  - 守护进程重启、升级、切换设备时 WDA 不中断（重新启动要 10～60 秒），手机锁着也能启动。
  - 已知的问题都能自动恢复：WDA 卡死约 30 秒内被发现并重启；接上的 WDA 不应答就忘掉它，重新后台启动。
  - 留着两条启动路径，另一条没人用、没人测，开关本身价值不大；iOS 27 及以上默认走原生控制，用不到 WDA。
- **代价、没验证的**：
  - iPad 上的卡死是不是后台启动造成的，没有和 XCTest 会话启动做过对照；iOS 17～26 的 iPhone、macOS 主机没长测过。出了只有 XCTest 会话启动才没有的问题，没有开关可退，只能发修复。
  - 绕过 `iphone-control service stop` 停服务（`systemctl --user stop`、`brew services stop`）时 WDA 留在手机上，直到守护进程下次准备这台手机。
  - 「UI 自动化」密码框靠手机系统日志识别；一直不输、等满 60 秒的那条路没在真机上看到过。
  - 设置文件里留着的 `ICTL_WDA_DETACHED` 不再起作用（包括 `=0`），也不报错；设了非空值时，守护进程启动日志和 `doctor` 会给出已移除的温和提示。
- **重新评估**：iPad 或 iOS 17～26 的设备上卡死、起不来的报告多于以前用 XCTest 会话启动时，恢复那条路（代码在 `WdaRunner::start`）。
- **补充（2026-11-16）**：iPad 上的对照做了。iPad mini 5（iPadOS 26.7.3），同一份程序，两种启动方式交替各 30 分钟 × 2，跑同一套回归脚本：后台启动 66 分钟卡死 0 次，XCTest 会话启动 67 分钟 2 次（算上之前的两轮：后台约 91 分钟 2 次，XCTest 约 82 分钟 2 次）。卡死时手机日志里 testmanagerd 突然没了输出（平时每 10 秒上千行），重启 WDA 后恢复。上面「没有和 XCTest 会话启动做过对照」这条不再成立。当时由此断定「卡在 testmanagerd」，是错的，见下一条。
- **补充（2026-12-29）**：查清了卡死的原因（iPad mini 5，iPadOS 26.7.4；卡住时附加调试器读线程栈）。DVT processcontrol 把 WDA 的 stdout、stderr 接到 DTServiceHub 建的具名管道（`/private/var/tmp/instruments_*/stdio.pipe`）；主机断开几分钟后 DTServiceHub 自己退出，管道没人读，而 WDA 是以读写方式打开它的，写不会报错。XCTest 每一步都往 stderr 写日志，写满后主线程永远停在 `write()`。testmanagerd 没有输出，只是因为 WDA 不再向它提请求。改为经 CoreDevice appservice 启动（平台选项 `__ActivateSuspended`，留在后台），不接 stdio，stdout、stderr 都是 `/dev/null`。卡死检测和自动重启保留，作兜底。XCTest 会话启动也卡过，多半同因，没有验证。

## D19：一台主机同时控制多台设备：每台设备一个守护进程（多实例，2026-11-29）

- **背景**：要让 agent1 控制手机 A、agent2 控制手机 B，互不影响。D11 的一个守护进程只控制一台不变；方案和四轮评审在 [multi-instance-plan.md](dev/multi-instance-plan.md)。
- **决定**：每台设备一个守护进程（「实例」），由 `instance add` 登记（`~/.config/iphone-control/instances/<名字>.env`），服务是 `iphone-control@<名字>`；原来的那一套是默认实例，行为不变。实例之间共用数据根里的账号、密码、停用记录、控制台令牌和证书；设备由租约（`devices/<UDID>.lock` 上的 `flock`）归一个实例。有命名实例时默认实例必须固定一台设备；每日会话检查由拿到 `account-check.lock` 的实例做。
- **理由**：单进程控制多台要把会话、锁、巡检、任务路由全部按设备拆开，等于重写守护进程；一个请求带错设备就是误操作；一台的 WDA 卡死、看门狗退出会拖累别的设备。分进程时一个实例在结构上碰不到别的设备，MCP 工具和参数不用变（D10）。
- **代价**：多了登记、租约、切换协议（准入凭据、选择门闩）、多服务升级的事务；共用目录的写入都要加锁、原子写；不支持改过的 `XDG_CONFIG_HOME`、`XDG_DATA_HOME`、`ICTL_DATA_DIR` 和命名实例一起用；有命名实例时不能降级到 0.3.2。
- **重新评估**：要在一个页面看所有设备、要设备池调度，或设备多到每台一个进程负担明显时。

## D20：iOS 17～26 的 WDA 也经 Wi-Fi 控制，信任和 USB 上的 WDA 相同（2026-12-03）

- **背景**：Wi-Fi 控制（#238）上线时只支持 iOS 27 的原生控制。无线 WDA 的原型已在真机跑通，但评审要求：无线启动或接上 WDA 之前，先确认手机上那个 runner 的代码确实来自校验过的制品，并且连接绑定到这个进程的监听端口。InstallationProxy 的版本、CoreDevice 给的进程号和路径、WDA 的 `/status` 都给不出这种证明，所以当时一律拒绝（`wifi_wda_unverified`）。
- **决定**：用户接受「无线 WDA 和 USB 上的 WDA 同等信任」（2026-12-03）。经 Wi-Fi 时：
  - WDA 只监听 CoreDevice 隧道里手机一侧的地址（`USE_IP=<隧道地址>`），守护进程经这条隧道的用户态 TCP 连它；
  - 隧道由配对记录认证，并校验固定公钥 TLS（wifi.md 4.1），局域网连不到 8100、9100 端口；
  - 后台 WDA 的记录带上它监听的地址，只有本次连接正好通往这个地址时才接回，换线、换了地址的新隧道都重新启动；
  - 自动重签在 Wi-Fi 上也做。
- **理由**：USB 上本来也没有加密手段证明监听 8100 的就是我们的 WDA，信任来自「我们签名、我们启动的 runner，经只有本机能走的通道连它」：USB 上是手机回环加 usbmuxd，Wi-Fi 上是手机隧道地址加经认证的隧道，两者等价。那条更严的要求在 USB 上同样做不到，只对 Wi-Fi 提出等于无线 WDA 永远做不成，而它对 iOS 17～26 的用户有实际价值。
- **代价**：换线时 WDA 要在新地址上重新启动，约 10～60 秒，期间低版本没有 HID 后备，读屏、点击都会失败；Wi-Fi 上要一直开着一条隧道。手机上另一个能抢先监听同一地址、同一端口的进程能冒充 WDA，这一点和 USB 上相同。
- **重新评估**：手机系统提供进程或代码身份的证明，或者 WDA 支持认证时。

## D21：MJPEG 编码补帧改为静止 50 ms 后再触发，以约一帧运动延迟换编码开销（2026-12-06）

- **背景**：WDA 走 MJPEG 路线时，ffmpeg 的 `mpjpeg` 输入和硬件/软件解码器会扣住最新一帧等下一帧顶出（`crates/ictl-video/src/ffmpeg.rs` 的 `kicks` 校准）。原来每写入一帧就立刻补写 `kicks` 份副本把它顶出来；WDA 连续刷新时约 25～34 fps（每帧间隔 29～40 ms），导致运动期每帧额外做 `kicks` 次完整 JPEG 解码与 H.264 编码。
- **方案对比**：
  - **方案 A（原方案，每帧立即补帧）**：写完帧 N 立即补写 `kicks` 份，观众在 `t_N` 就能看到帧 N（运动期无额外等待），但运动期主机编码/解码开销放大 `(1 + kicks)` 倍。
  - **方案 B（静止延迟补帧，`KICK_DELAY = 50 ms`）**：每帧先只写 1 次；如果 50 ms 内有新帧 N+1 到达，直接用 N+1 把 N 顶出 ffmpeg 并取消补帧；仅当画面静止超过 50 ms 仍无新帧时，再补写 `kicks` 份冲出最后一帧。
- **决定**：采用方案 B（`KICK_DELAY = 50 ms`）。
- **理由**：50 ms 刚好大于 WDA 25～34 fps 的正常帧间隔（29～40 ms），连续滚动/动画期间能完整省掉每帧 `kicks` 次多余的 JPEG 解码与 H.264 编码，画面停下时仍在 50 ms 内补齐最后一帧，不会丢尾帧。
- **代价**：运动期端到端延迟增加约 1 帧（29～40 ms）—— 帧 N 必须等帧 N+1 到达才被顶出管线，而不是由紧随其后的副本立刻顶出；且「延迟必须大于帧间隔」是避开运动期补帧的必要条件，低延迟与省开销不可兼得。
- **重新评估**：在 iPad（WDA/MJPEG 路线）真机上对比开启前后的主观跟手延迟与主机 CPU/GPU 占用；若额外一帧延迟对交互操作体感明显、而省下的编码开销收益不大，可把 `KICK_DELAY` 退回立即补帧或只在软件编码（x264）路径启用。

## D22：不单独拆分 `ictl-types` crate，共享协议与值类型继续留在 `ictl-protocol`（2026-12-07）

> **已被取代（2026-12-09）**：见下方 [D24](#d24新建纯值类型叶-crate-ictl-types从-ictl-daemon-拆出-ictl-tasks-与-ictl-imaging取代-d222026-12-09)。以下保留当时决策原文。

- **背景**：E1-a（#305）将守护进程内部持久化状态（`Persisted`、`DetachedWda`、`ButtonWays`）移出 `ictl-protocol`、E1-b 将路径解析收口到 `ictl-protocol::PathEnv` 之后，曾评估是否继续按 E1-c 拆出一个只放跨 crate 共享基础值类型（屏幕尺寸、请求/响应数据结构、只读视图等）的 `ictl-types` crate。
- **决定**：不拆分 `ictl-types`，继续由 `ictl-protocol` 承载跨进程协议与共享视图类型，将此作为显式架构决策记录下来。
- **理由**：
  - 经逐 crate 核对依赖关系：`ictl-video` 使用 `ictl-protocol` 的 `open_screen_stream`、`ScreenMsg`、`env` 与 `ffmpeg_paths`，即使拆出纯值类型 crate，`ictl-video` 仍须继续依赖 `ictl-protocol`；整个工作区里仅 `ictl-device` 只用到值类型与机型表（`Link`、`DeviceInfo`、`models`），单独建 crate 只有它一个消费方受益。
  - 经过 E1-a（#305）清理后，`ictl-protocol` 已不再暴露守护进程私有持久化状态，外部依赖仅剩 `serde`、`serde_json`、`subtle`、`tokio`、`libc`（及内部轻量 crate `ictl-fs`、`ictl-l10n`），无循环依赖。
  - 为单一内部消费方再增一个 crate，会额外引入一套 `Cargo.toml`、跨 crate re-export 与文档/发布维护面，收益与复杂度不匹配。
- **代价**：只需要单个值类型的内部 crate 仍要依赖 `ictl-protocol`（连带可见其 `paths`/`env`/`maintenance` 模块）；修改 `ictl-protocol` 中任意辅助模块时，依赖它的上层 crate 仍需增量重编。
- **重新评估**：当出现不愿引入 Unix socket / 环境变量 / 维护锁辅助的外部独立消费方（例如独立 SDK、WASM/浏览器侧或跨平台轻客户端），或者 `ictl-protocol` 因新增重依赖导致上层 crate 增量编译时间显著劣化时，再将纯数据结构拆出为 `ictl-types`。

## D23：控制台交给 Codex 的任务只留手机工具，不读用户的 Codex 配置（2026-12-08）

- **背景**：控制台的任务由本机的 agent 执行，提示词之外，agent 还会读到手机屏幕上任何人写的内容。Claude Code 用 `--tools ""` 去掉了全部内建工具；Codex 没有对应的单个选项，原来只靠 `--sandbox read-only` 加一句「只用手机工具」。只读沙箱挡得住写，挡不住读，用户的 MCP 服务、hooks、插件和 ChatGPT 账号里的 App 也都还在。
- **决定**（用户 2026-12-08 定）：
  - 只给手机工具：关掉命令、文件、看图、网页搜索、浏览器、电脑操作、账号 App、插件、hooks、技能和子代理（`agent.rs` 的 `CODEX_ISOLATION`、`CODEX_OFF`）；只读沙箱保留，作为第二层。
  - 不读 `~/.codex/config.toml`（`--ignore-user-config`），登录仍用用户的。模型、推理强度和自己的模型服务另用 `IPHONE_CONTROL_CODEX_*` 设置。
  - Codex 低于 0.160.0 或查不到版本时不开任务，提示升级。
- **依据**：用本机的假模型服务看 Codex 实际交给模型的工具，并让假模型去读一个探针文件。在 0.160.0、0.167.2、0.172.0、0.174.0 上，这组选项之后除 18 个手机工具外只剩 `apply_patch`（写被沙箱拒绝）、看时间、向用户提问和本程序 MCP 服务的资源列表（为空），探针文件读不到。
- **代价**：
  - 用户在 Codex 里设的模型、推理强度和服务层级对这些任务不再生效，要用就在设置文件里另设。
  - `apply_patch` 没有开关可关：它改不了文件，但补丁对不上时会报错，理论上能用来猜某个文件里有没有某一行。
  - `~/.codex/AGENTS.md` 仍会读入。那是用户自己写的说明，不带工具；要连它也去掉得换一个 `CODEX_HOME`，登录刷新就得同步两份，不值得。
  - Codex 以后新增、默认打开的工具不会自动关掉。选项名或配置键被 Codex 删掉时它会直接报错退出（`--strict-config`），不会悄悄少一层限制。
- **重新评估**：Codex 有了「只用指定工具」的选项时，换掉这张清单；Codex 大版本升级后，重新看一遍它交给模型的工具。

## D24：新建纯值类型叶 crate `ictl-types`，从 `ictl-daemon` 拆出 `ictl-tasks` 与 `ictl-imaging`（取代 D22，2026-12-09）

- **背景**：D22 当时以「仅 `ictl-device` 一方受益、维护面与收益不匹配」为由暂不拆 `ictl-types`。2026-12-09 第二轮全量评审发现两个新事实：（1）`ScreenSize` 在 `ictl-ui/src/lib.rs:83` 与 `ictl-protocol/src/snapshot.rs:32` 各定义了一份完全相同的结构，由于 `ictl-ui` 只依赖 `ictl-l10n`，没有公共叶 crate 就无法合并，因此 `ictl-types` 实际服务 `ictl-device`、`ictl-ui`、`ictl-protocol` 三个消费方；（2）`ictl-daemon` 已膨胀至约 35.4k LOC，其中 `tasks/` + `procs.rs`（约 4.6k LOC，零设备依赖的安全核心状态机）与 `imaging.rs`（约 0.9k LOC，引入重编译依赖 `image`/`png`）与设备状态机完全正交。用户明确要求本轮架构优化彻底清债、不留技术债（见 [review-and-refactor-plan-2026-12-v2.md](dev/archive/review-and-refactor-plan-2026-12-v2.md)）。
- **决定**（用户 2026-12-09 批准）：
  - 新建纯值类型叶 crate `ictl-types` 取代 D22。准入铁律：仅依赖 `serde`、零 I/O、至少被 2 个 crate 使用（承载 `Link`、`DeviceInfo`、`models`、唯一一份 `ScreenSize`、`DisplayGeometry`、`ImageRegion`/`ImageGeometry` 等），去掉 `ictl-device` 对 `ictl-protocol` 的不必要依赖。
  - 从 `ictl-daemon` 拆出正交的 `ictl-imaging`（编译隔离 `image`/`png`）与 `ictl-tasks`（独立错误类型，以公开 API 作为任务治理安全边界）。
  - 下沉 `ictl-viewer` 中的 `procgroup`；是否单独新建 `ictl-host` 按客观判据定（拆完至少让 1 个 crate 彻底不再依赖 `ictl-protocol` 才建，否则直接下沉进 `ictl-fs` / 可重命名 `ictl-sys`）。
  - 不为 200 行 `PipedFfmpeg` 建 `ictl-ffmpeg`（`ictl-video` 无 `hyper`、不反向依赖 `daemon`，避免过度碎片化），也不硬拆 `ictl-daemon` 内部强耦合的单设备状态机模块；库 crate 的 `clap` 改为可选 `cli` feature。
- **理由**：在不引入无意义碎片化的前提下，理清 workspace 无环分层、消除双份 `ScreenSize` 与 `ictl-device -> ictl-protocol` 耦合，并把安全最关键的 AI 任务状态机与重编译的图像处理从守护进程单体中解耦出来。
- **代价**：新增 3～4 个 workspace crate 的 `Cargo.toml` 维护与文档/依赖图更新；每步拆分以独立纯搬迁 PR 执行，严格验收 `cargo tree` 变化与测试数不变。
- **重新评估**：若后续 `ictl-types` 出现想引入 `tokio`/文件系统依赖的冲动，一律拒绝或迁往宿主基础设施 crate，守住纯值类型叶 crate 边界。

## D25：自维护 fork（`idevice`、`jktcp` 及按需 `apple-codesign`）服务本项目、不向上游提 PR，并裁剪 `vendor/apple-codesign`（2026-12-09）

- **背景**：项目已将 `idevice` 与 `jktcp` 迁至自维护仓库（`Derrors/idevice`、`Derrors/jktcp`，见 #239、#272），同时 `vendor/apple-codesign`（0.29.0）拉进了约 50 个重复大版本依赖，并因未使用的 `remote_signing` 模块引入 `spake2` / `curve25519-dalek` 而需在 `.cargo/audit.toml` 维护 `RUSTSEC-2026-0620` 豁免。
- **决定**（用户 2026-12-09 定）：
  - 自维护 fork（`Derrors/idevice`、`Derrors/jktcp`，以及如有必要将 `apple-codesign` 同样 fork 为自维护仓库）以服务本项目为目标，**不向上游提 PR**。
  - 在 `vendor/apple-codesign` 中优先以纯增量 `#[cfg(feature = "remote-signing")]` 门控未使用的 `remote_signing` 路径并由 `plume_core` 关闭（默认开启以保原语义），目标是从 `Cargo.lock` 真正移出 `spake2`/`curve25519-dalek`、删除 `.cargo/audit.toml` 豁免并通过 macOS CI；**若实作中发现必须修改语义（而不只是加 `cfg`）则先停下，向用户报告「维持现状」与「新建自维护 `apple-codesign` fork」两个选项由用户决定（新建 GitHub 仓库是对外操作，须用户批准）**。
  - 虽不向上游提 PR，仍坚持“控制不必要的分叉复杂度”的工程纪律：所有改动清晰登记在 `THIRD_PARTY.md`，方便后续按需从上游 cherry-pick 安全补丁；给自维护 fork 打 `v*` tag 前均须用户批准（`v*` tag 受 ruleset 保护，不可挪动或删除）。
- **理由**：减少等待上游合入与适配上游偏好的摩擦，让底层传输栈、协议与签名依赖直接服务本项目的稳定性、安全审计与性能目标，同时避免把无关私有逻辑无序堆进 fork。
- **代价**：上游发布新版本或安全修复时需自行对比合入；每次更新 `Derrors/idevice` / `Derrors/jktcp` tag 后需执行两台真机全量回归。
- **重新评估**：当上游发布完全覆盖我们全部需求且无回归的新大版本时，再评估是否切回上游或减少分叉。

## D26：彻底删除 0.3.x 降级写入兼容代码与无过期 `v1`/`v2` 控制台 cookie，同时保留升级单向安全迁移（2026-12-09）

- **背景**：为支持升级后无缝降级回 0.3.x，代码中长期保留了三处兼容双写/旧格式路径：（1）`ictl-viewer/src/auth.rs` 中将 Bearer 认证的内部会话标识（`Who::session` / `knows()`）与无过期静态 `v2` cookie 混用，同时继续接受静态 `v1`/`v2` cookie；（2）`ictl-daemon/src/core/persist.rs` 在 `state.json` 中同时双写旧版 `screen`/`screen_udid`、`last_resign` 以及 4 套重叠的 WDA 记录字段（`detached_wda`/`detached_wdas`/`loopback_wdas`/`tunnel_wdas`）；（3）`ictl-unlock` 维护供旧版本读取的 `logs/UNLOCK-DISABLED` 影子文件。注意 `logs/UNLOCK-DISABLED` 与 `state.json` 旧字段同时承担**降级写入**与**从旧版本直接升级时的单向读入迁移**两项职责——若连升级读入一并删掉，带着停用标记从旧版本直接升级的设备会悄悄恢复自动解锁并再次输入错误密码（违背 #25 安全不变量），旧版后台 WDA 进程也会变成孤儿。
- **决定**（用户 2026-12-09 定）：
  - 在本轮优化改造中**直接彻底删除所有 0.3.x 降级写入兼容与无过期 cookie**，不再保留过渡期 `compat` 模块，也不延后至后续大版本；**同时将旧格式读入保留为显式的一次性/加载期单向迁移**：
    - `auth.rs`：先将 Bearer 内部会话标识与浏览器 cookie 解耦，随后彻底删除无过期静态 `v1`/`v2` cookie 支持（仅签发并接受带服务端 30 天过期校验的 `v3` cookie）；
    - `ictl-unlock`：**只删降级写入**（不再写、不再维护 `logs/UNLOCK-DISABLED` 影子文件）。**保留升级读入为一次性迁移**：发现不带 `ictl-shadow v2` 标记的旧版影子文件时，转成 `LEGACY` 后再删掉（迁移失败仍按全部设备停用处理，守住 #25 不变量）；发现本程序写过的 `v2` 影子文件时，确认每设备停用记录齐全后直接删除，并重写 `settled()` 中“存在影子但无记录即判不可信”的逻辑，避免磁盘上残留的旧 `v2` 影子导致所有设备永久停用；
    - `persist.rs`：**只删旧字段的写入**（不再双写 `screen`/`screen_udid`、`last_resign`、`detached_wda`/`detached_wdas` 等旧格式，收敛单一事实源写入 schema）；**读取保留加载期单向迁移**（serde 读入旧字段后立即并入新字段，确保升级后后台 WDA 接管与既有状态不丢失）。
  - 随下一版本发版说明（`CHANGELOG` / 官网）明确说明：**不再支持降级回 0.3.x，从旧版本直接升级仍然安全**；老浏览器 cookie 需重新输入一次令牌登录。
- **理由**：在不损害任何旧版本用户安全升级路径的前提下，彻底清除长期背负的降级双写复杂性与无过期静态会话凭据风险，落实本轮“彻底改造、不留技术债”的目标。
- **代价**：升级后仍持 `v1`/`v2` cookie 的旧浏览器会话会退回登录页重登一次；升级后再降级到 0.3.x 时旧版本无法读取精简后的持久化格式；加载期仍保留极薄的单向反序列化迁移分支。
- **重新评估**：未来若引入新的磁盘/会话格式迁移，应显式区分「升级单向迁移」与「降级双写」，并为降级双写设定明确淘汰期限。

## D27：控制台交给 Claude Code 的任务禁用用户/插件 hooks、技能命令与自动记忆，同时保留用户的登录与服务商配置（2026-12-10）

- **背景**：与 D23（Codex 隔离）同样面临「提示词注入风险」——控制台任务里的 Claude Code 会读取手机屏幕上的第三方文本。此前 `agent.rs` 已通过 `--tools ""`、`--strict-mcp-config`、`--allowedTools mcp__iphone`、`--permission-mode dontAsk` 与 `--no-session-persistence` 去掉了内建工具和用户 MCP 服务，但未关闭用户/插件的 shell hooks、slash commands / skills 和自动记忆，本机假模型探针证实这些扩展仍会在每次手机任务与工具调用时触发。同时，Claude Code 的更强隔离参数（`--bare`、`--safe-mode`、`--restricted`、`--setting-sources ""`）会切断 OAuth 登录、屏蔽自定义服务商配置或连带禁用 `--mcp-config`，因此需要划清哪些参数可默认启用、哪些必须回避。
- **结论**（用户 2026-12-10 确认，随 PR-4 合入）：
  - **默认启用（安全且不破坏登录/自定义服务商）**：
    - 在已有的 `--settings` 合并 JSON 中新增 `"disableAllHooks": true`、`"autoMemoryEnabled": false`、`"claudeInChromeDefaultEnabled": false`；
    - 命令行追加 `--disable-slash-commands`，与已有的 `--strict-mcp-config`、`--tools ""`、`--allowedTools mcp__iphone`、`--permission-mode dontAsk`、`--no-session-persistence` 共同生效。
  - **明确不启用**：
    - 不启用 `--bare`（官方文档明确说明跳过 OAuth 与 keychain，会直接破坏订阅账号登录）；
    - 不启用 `--safe-mode`（实测会连带清空 `--mcp-config`，导致手机 MCP 工具完全不可用）；
    - 不启用 `--restricted` 与 `--setting-sources ""`（实测会忽略 `~/.claude/settings.json`，导致在其中配置自定义 `env` / `ANTHROPIC_BASE_URL` / `apiKeyHelper` / `model` 的用户直接报 `no_credential` 失败，且在不登录真实账号的约束下无法实证其对全部 OAuth 认证链路的影响）。
- **依据**（在 Claude Code `2.1.340` 上使用独立临时 `HOME` + 本机假模型 `ANTHROPIC_BASE_URL` + 合成 hook/插件/命令探针实测，全程未触碰真实账号与 `~/.claude` 凭据）：
  - **基线（改动前参数）**：`--tools ""` 与 `--strict-mcp-config` 已拦截全部内建工具、用户 `~/.claude.json` MCP 服务与插件 `.mcp.json` MCP 服务（模型可见工具仅剩 `mcp__iphone__*`）；**但** `~/.claude/settings.json` 中的 5 类用户 hooks（`SessionStart`/`UserPromptSubmit`/`PreToolUse`/`PostToolUse`/`Stop`）与合成插件的 hooks **全部实际触发执行**，同时加载了 47 个 slash commands、17 个 skills 与 `auto memory` 提示词。
  - **启用本决策参数后（`--settings` 合并 + `--disable-slash-commands`）**：
    - 用户 hooks 与插件 hooks 触发数降为 **0**；
    - `slash_commands` 与 `skills` 数量均降为 **0**；
    - 系统提示词不再注入 `auto memory`；
    - 模型可见工具保持仅有 `mcp__iphone__*`；
    - 写在合成 `~/.claude/settings.json` 里的 `model` 与 `env`（`ANTHROPIC_BASE_URL` / `ANTHROPIC_API_KEY`）**完整继承并正常完成请求**；
    - 向 `--settings` 传入未知字段时 Claude Code 正常启动且其余已知字段照常生效，向前/向后版本兼容安全。
  - **对照排除项实测**：
    - `--safe-mode`：`init` 事件返回 `mcp_servers: []`、`api_tools: []`，手机工具完全消失；
    - `--restricted` 与 `--setting-sources ""`：将自定义服务商与密钥放在 `~/.claude/settings.json` 的 `env` 中且不设进程环境变量时，两者均退出码 `1` 并报 `api_error: "no_credential"`（`Not logged in · Please run /login`），且丢弃了用户设置的 `model`。
- **对用户的影响**：
  - **无感保留**：用户的 Claude 订阅（OAuth）/ API 密钥、自定义代理或第三方服务商（`~/.claude/settings.json` 中的 `env`/`apiKeyHelper`/`model`）继续直接生效，无需像 Codex（D23）那样另配环境变量。
  - **被屏蔽的扩展**：控制台发起的手机任务不再触发用户在 `~/.claude/settings.json` 或已装插件里配置的 hooks（如通知、日志、格式化脚本），也不再展开 `/skill` 或自定义斜杠命令、不再读写自动记忆。若你依赖某个个人 hook 来记录控制台手机任务，它不会再触发。
  - **已知残余边界**：用户的全局 `~/.claude/CLAUDE.md` 与 `~/.claude/rules/*.md` 纯文本说明仍会随默认设置读入提示词（与 D23 保留 `~/.codex/AGENTS.md` 一致，不含工具也不执行命令）；若用户使用早于引入 `--disable-slash-commands` 的极老版本 Claude Code（低于 2.0.60），启动会报不认识该参数，升级 Claude Code 即可。
- **自测方法（用户在真机/真实账号下验证）**：
  1. **常规兼容性验证（OAuth / 自定义服务商）**：更新并重启控制台后，在控制台用 Claude Code 发一个简单只读任务（例如「看看现在前台是什么 App」），确认正常登录、模型符合个人设置、能调用 `iphone_*` 工具并正常结束；若你本地配了 Claude Code hooks，确认该次任务未触发 hook。
  2. **若未来想自行评估 `--restricted` 是否兼容你的真实 OAuth 登录**：可在空目录手动试跑（不修改本程序）：
     `claude -p --restricted --strict-mcp-config --mcp-config '{"mcpServers":{}}' --tools "" --disable-slash-commands --no-session-persistence -- "reply ok"`
     观察你的 OAuth 登录、自定义 `model` 或第三方服务商配置是否仍能正常返回。
- **重新评估**：若 Claude Code 未来提供「只读认证与模型设置、跳过 `CLAUDE.md`/`rules` 且保留 `--mcp-config`」的专用非交互隔离模式，或用户确认需要放弃 `~/.claude/settings.json` 继承以换取彻底屏蔽全局 `CLAUDE.md` 时，再评估进一步收紧。

## D28：不把隧道外 lockdown 服务统一迁入隧道；B 路接入时改用「服务双来源」（2026-12-12）

- **背景**：RemotePairing（B 路）调研和真机验证（[remote-pairing-research](dev/remote-pairing-research.md) 第五部分）证明，A 路（`CoreDeviceProxy`）建出的隧道和 B 路暴露完全相同的 RSD 服务；隧道外直接走 lockdown 的 11 项服务都能在隧道内跑通；Wi-Fi 隧道内约 50 ms 的延迟也已由 `Derrors/idevice` `v0.1.68-9` 的 `TCP_QUICKACK` 修复（macOS 本来就没有这个问题）。于是曾考虑把这 11 项服务统一搬进隧道，以降低将来 A/B 双栈的维护成本。
- **决定**（用户 2026-12-12 定）：**暂不实施**。A 路保持现有分工：隧道外热 lockdown 加 11 项服务，隧道内承载 CoreDevice 能力。将来 B 路启动时，只在 `ictl-device` 的服务入口加一层「服务来源」选择（A 路用热 lockdown，B 路用隧道内的 `*.shim.remote` 和 `lockdown.remote.trusted`），A 路不搬迁。
- **理由**：
  - idevice 的服务客户端同时实现了 `IdeviceService` 和 `RsdService`，两种方式连上后是同一个客户端类型，A/B 两路的上层代码本来就能共用，搬迁省不下多少维护成本；
  - 单独实施几乎没有收益：热路径反而稍慢（0.5–7 ms 变成 1–12 ms），锁屏下两条路表现一样，iPad 安装速度相当；
  - 有实际负面影响：开发者模式检查、日志流、崩溃报告这些诊断功能会失去独立于隧道的通道；大流量操作会和交互挤在同一条连接上，隧道一旦出 bug 影响全部功能；`kept.rs` 的错误分类要重写，回归面很大；而且 `kept.rs` 本身一行也删不掉。
- **代价**：A 路继续维护隧道外的 `StartService` 路径和 `kept.rs` 的三类错误处理；Web Inspector 继续多一次服务 TLS 握手。
- **重新评估**：苹果收紧或取消网络 lockdown 的 `StartService`；B 路成为主力路线、A 路只剩 USB 兜底；或者 Web Inspector 的连接耗时成为实际痛点（只单独评估这一项）。

## D29：实验性支持 Windows，平台差异收在 `ictl-fs` 和 `ictl-protocol::ipc` 两处（2026-12-20）

- **决定**：Windows 11 经 USB 使用，安装、后台服务和升级与 Linux、macOS 一致；发布 `windows-x86_64` 包，标为实验性。手机连接走苹果自己的设备服务（「Apple 设备」应用或 iTunes 带的 usbmuxd，`127.0.0.1:27015`），不内置 USB 协议栈（D5 不变）。
- **做法**：
  - 文件：`ictl_fs::unixfs` 在 Unix 上就是 `std::os::unix::fs`，在 Windows 上提供同名接口。权限位在 Windows 上没有意义，改为给私有目录设受保护的 ACL（只有本用户、SYSTEM、管理员，`ictl_fs::win_acl`），里面的文件继承它；属于别的用户的目录照样拒绝。
  - 控制接口：`ictl_protocol::ipc` 在 Unix 上就是 Unix socket，在 Windows 上是命名管道（名字是路径的 SHA-256），ACL 同上；客户端连上后核对管道的所有者，因为任何用户都能先建一个同名的管道。
  - 文件锁：Unix 上仍是 `flock`；Windows 上用 `LockFileEx` 锁文件末尾之外的一个字节，因为那里的锁是强制的，锁住内容别人就读不到是谁占着设备。
  - 进程组：Windows 没有，停止任务时按父进程用 `taskkill /T` 结束整棵进程树。父进程已退出的孙进程找不到，会留下来。
  - 后台服务：任务计划程序里每个服务一个登录时启动的任务（`ictl_update::task_win`），不用 Windows 服务，因为那要管理员权限，也进不了用户会话。任务计划程序不管重启、结束和日志，所以任务运行隐藏的 `service run`，由它启动程序、出错 10 秒后重启、用 Ctrl-C 结束、写日志；它自己被强行结束时，程序也跟着结束（Job Object）。
  - 升级：清单、签名、事务和回退与别的系统是同一套代码。正在运行的程序删不掉但能改名，所以替换时把它移到更新目录，下次再删。在两次改名之间被中断时程序文件不在原处，`recovery.exe update recover` 先把旧版放回去。
  - 安装：`install.ps1` 不能像 `install.sh` 那样校验 Ed25519（系统没有），改为每个版本各发一个，里面写死已签名压缩包的 SHA-256。安装目录、配置目录和安装记录要属于本用户、别人不能写，安装脚本和更新器都查（`win_acl::only_mine_to_write`）。
- **代价**：多一个要编译、要测的平台（CI 多一个 `windows` 任务）；新代码用到 `std::os::unix` 时要走上面两层。只对 Unix 有意义的测试（权限位、符号链接、systemd/launchd、socket 缓冲区）标了 `#[cfg(unix)]`。
- **重新评估**：iPad 和 iOS 26 及更早版本也验证过、用的人多了，去掉「实验性」；没人维护、又拖累别的平台时，去掉它。

## D31：AI 任务内 `WebEval` 强制人工确认门禁与编译期 Witness 收口（2026-12-26）

- **背景**：`Request::WebEval` 可在 Safari 标签页或可检查 WebView 中执行任意 JavaScript（读取非 `HttpOnly` Cookie、`localStorage`、提交表单、以已登录身份发请求）。此前 `scope_check(Request::WebEval)` 返回 `Check::Page` 且仅在限定 `--app` 范围的任务（`task.scoped()`）且目标页宿主越界时才弹窗，导致未限定 `--app` 的任务或命中白名单内页面的任务可以直接静默执行任意脚本，也不经过坐标敏感按钮门禁；同时任务内多套确认/范围逻辑此前依赖调用方自觉调用，缺少类型层面的门禁约束。
- **决定**（用户 2026-12-25 拍板 Q4-A，分两个独立 PR 落地）：
  - **PR-1C（已落地）**：在任务内（`Admission::Actor`），**无论任务是否设置 `--app` 范围**，调用 `Request::WebEval` 一律强制经人工确认：
    1. **先选页再弹窗（零盲弹窗、单次弹窗）**：先经 `web_pages` + `pick` 定位唯一目标页面并解析宿主 `host_bundle`（目标不存在或歧义直接以 `Delivery::NotSent` + `FailureStage::Preflight` 报错，不白弹窗）；随后释放 `self.web` 锁、`self.inner` 锁与准入 `Pass`，以 `Target::Always` 发起**单次**确认，提示清晰展示目标页面所属 App、页面标题/URL/ID 与表达式摘要；若任务设了 `--app` 且该页面所属 App 越界（含不明宿主），在同一确认中一并说明越界与任务范围，绝不弹两次窗，且批准仅放行本次执行、**绝不**将越界 App 加入任务白名单；
    2. **拒绝语义与防 TOCTOU 复核**：人工拒绝、调用方取消或等待期间任务收到 `say` / 终止时绝不调用 `WebInspector::evaluate`，返回 `Delivery::NotSent` + `FailureStage::Preflight`；人工批准后重拿锁、复跑 `preflight_task_check`、重新 `web_pages` + `pick` 并核对 `PageIdentity { app_id, id, host_bundle, url }` 未漂移后再执行（绑定 `url` 以拦截同 `WKWebView`/同标签页的跨 URL 与 hash 路由导航，同时排除易闪烁的 `title` 以防未读角标误拒），任一字段变化或页面消失即直接拒绝不重问；
    3. 非任务调用（`Admission::Free`）与人工接管（`Admission::Supervisor`）继续直接执行，不额外拦截。
  - **PR-2F（已落地）**：在 `ictl-tasks` 建立三条编译期 Witness 链路并移除可伪造的公开 `Admission` 枚举，从类型系统上杜绝未来新增请求或新车道绕过任一门禁：
    1. **常规车道 Witness**：`Tasks::admit` 返回 `#[must_use]` 的 `PendingAdmission`，必须经 `PendingAdmission::next_gate() -> GateStep` 在 `ictl-tasks` 内完成 `ScopeGate`（`Always`、`AlwaysWhenScoped`、`Url`、`Launch`、`Foreground`）确认后才签发私有构造的 `TaskPermit`（同时将 `Task::check_scope` 收紧为 `pub(crate)` 并内置 `unknown_foreground_approved`）；所有常规执行入口强制要求 `&TaskPermit`，排队复检改走由 `TaskPermit` / `PendingPageEvalGate` 借出的 `TaskQueueCheck`；
    2. **`WebEval` 防 TOCTOU Witness**：AI 任务的 `Check::Page` 请求停留在 `PendingPageEvalGate`（绝不铸造 `TaskPermit`，无法误入任何常规车道），非任务/人工接管通过 `TaskPermit::direct_page_eval()` 获取 `PageEvalPermit`（对 `Actor` 恒返回 `None`），任务执行者必须经 `PendingPageEvalGate::confirm<Id>()` 拿到 `ApprovedPageEval<Id>` 并在第二轮重选页后经 `ApprovedPageEval::verify(&current)` 校验身份一致才签发单次消费的 `PageEvalPermit`，供 `Daemon::web_eval` / `evaluate_on_conn` 按值消费；
    3. **高危按钮 Witness**：新增穷尽式 `sensitive_check`（无 `_` 通配）与 `TaskPermit::sensitive_gate` -> `PendingSensitive` / `ApprovedSensitive<Id>::verify` -> 单次消费 `SensitivePermit`，`Daemon::dispatch`、`Daemon::{tap, tap_sequence, long_press, swipe, touch}` 与 `Daemon::tap_at_with_rotation` 均按值消费 `SensitivePermit`（内部查找滚动收口为 `pub(in crate::tools) fn swipe_internal`）。
- **理由**：`iphone_web_eval` 的破坏面等价于在已登录浏览器中直接执行任意脚本，不能仅依赖 `--app` 范围或提示词约束；先选页再单次弹窗兼顾安全与体验；将运行时门禁收口（`PR-1C`）与编译期 Witness 类型加固（`PR-2F`）分 PR 落地，确保安全修复先独立合入、变更面最小可审。
- **代价**：AI 任务中合法使用 `iphone_web_eval` 读取 DOM 时每次需人点一次确认；`ictl-tasks` 门禁凭证类型增加了少量编译期状态流转样板代码，但把三道门禁与防 TOCTOU 复核全部交由 Rust 编译器静态守护。
- **重新评估**：若未来引入只读/沙箱化网页查询原语，可为其单独评估免确认白名单，通用任意脚本执行保持无条件人工确认。

## D32：控制台局域网 HTTPS 采用本机持久根 CA + 动态叶子 SAN，并清退旧版降级双写文件（2026-12-26）

- **背景**：此前 `ictl-viewer` 在 `viewer-tls/` 生成单张自签叶子证书并导出 `cert.pem`、`key.pem`、`names.json`（其中后两者系为 0.3.x 降级保留的双写文件）。当主机运行期间 DHCP 分配了新局域网 IPv4 时，虽然 `lan::Access` 会动态放行新 IP 的 `Host` 头，但 TLS 握手仍出示启动时的旧叶子证书导致主机名校验失败；同时单张叶子证书一旦因新增 SAN 重签，远端 `--ca cert.pem` 与浏览器就需要重新信任。
- **决定**（用户 2026-12-25 拍板 Q3-A + D26 收尾）：
  1. **本机持久根 CA（`viewer-tls/ca.pem`，`0600`）**：在 `viewer-tls.lock` 排他锁下首次生成本机自签根 CA（`CN = "iphone-control viewer Root CA"`、`BasicConstraints CA:TRUE, pathlen:0`、`KeyCertSign`/`CrlSign`、无 EKU、10 年有效期、128-bit 密码学随机正整数序列号），并将根 CA 公钥证书导出至 `viewer-tls/cert.pem`（`0644`）供远端 `--ca` / `NODE_EXTRA_CA_CERTS` 与浏览器长期信任；根 CA 一经生成持久复用，指纹不随 SAN 变化。
  2. **动态叶子证书链与热重签（`viewer-tls/bundle.pem`，`0600`）**：服务器叶子证书使用独立私钥、`BasicConstraints CA:FALSE`（`IsCa::ExplicitNoCa`）、`DigitalSignature` + `ServerAuth` EKU、128-bit 密码学随机正整数序列号（杜绝同秒重签触发 Firefox/NSS `sec_error_reused_issuer_and_serial`）、800 天有效期并记录 `ca_fingerprint`，通过 `rcgen::Issuer::from_params` 由本机根 CA 签发并以 `[leaf_cert, ca_cert]` 链形式持久化；`Tls` 持有 `lan::Access` 引用，在收到新 TLS 握手时若 `lan::Access` 刷新发现尚未覆盖的新本机 IPv4（含新接口地址首连立即触发的限流刷新），直接在 `spawn_blocking` + 进程内单飞锁与 `viewer-tls.lock` 下热重签 `bundle.pem` 扩展 SAN，无需重启 `viewer`，`cert.pem` 字节保持不变。
  3. **单向升级迁移与 D26 清理**：首次从旧版三文件（`cert.pem` + `key.pem` + `names.json`）或旧版无 `ca_fingerprint` 的单叶子 `bundle.pem` 目录升级时，保留既有 SAN 名称集合并生成新的本机根 CA + 叶子 `bundle.pem`，随后停止写入并在 `ca.pem`/`bundle.pem`/`cert.pem` 原子落盘后主动删除磁盘上残留的 `key.pem` 与 `names.json`（不再在磁盘保留冗余明文私钥副本，后续即使 `bundle.pem` 损坏也只由现有根 CA 重签新叶子而绝不静默回退到旧单张叶子证书）。
- **理由**：彻底解耦“客户端长期信任锚（根 CA）”与“随网络动态变化的服务器 SAN（叶子证书）”，解决运行期 DHCP 变 IP 后 HTTPS 不可用与重复换证的问题，同时按 D26 清理遗留明文私钥副本，且完全复用现有 `rcgen 0.14` 能力不引入新依赖。
- **代价**：首次从旧版单张叶子证书升级时，此前信任过旧叶子 `cert.pem` 的浏览器或远端 `--ca` 客户端需重新信任一次新根 CA（已在中英 `CHANGELOG` 升级注意事项写明）。
- **重新评估**：若未来支持外部 ACME/Tailscale 自动签发或系统证书库集成，本机根 CA 仍作为零配置局域网默认方案保留。
