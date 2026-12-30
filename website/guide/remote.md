---
description: "使用 iphone-control viewer 浏览器 60 fps 控制台、局域网 HTTPS、登录与只读令牌、远程 HTTP MCP（/mcp）以及运行中 task say 插话纠偏。"
---

# 控制台与远程使用

`iphone-control viewer` 是浏览器里的控制台：看实时画面、直接点按滑动输入、看设备面板，把任务交给本机的 Claude Code 或 Codex 执行，暂停、接管、确认它的每一步。这一页讲怎么打开它、怎么从局域网和别的机器用它，以及别的 agent 平台怎么接入。命令和参数的完整列表见[命令行](./cli)。

![控制台、局域网 HTTPS 与跨主机任务拓扑：四种角色分别凭 operate 令牌、只读令牌、Bearer 令牌与 Task Token 接入控制台并由守护进程统一裁决](/diagrams/remote-topology-zh-light.svg){.light-only}
![控制台、局域网 HTTPS 与跨主机任务拓扑：四种角色分别凭 operate 令牌、只读令牌、Bearer 令牌与 Task Token 接入控制台并由守护进程统一裁决](/diagrams/remote-topology-zh-dark.svg){.dark-only}

## 打开控制台

```bash
iphone-control viewer          # 在这个终端里运行，Ctrl-C 停止
iphone-control viewer token    # 另开一个终端：显示登录令牌和点开就能登录的链接
```

控制台默认只监听本机的 `127.0.0.1:8200`（端口用 `--port` 或 `IPHONE_CONTROL_VIEWER_PORT` 改）。**所有经 HTTP 的访问都要登录，本机也一样**：控制台分不清是你在本机的浏览器，还是经 frp、nginx、cloudflared 这类反向代理转发进来的访问，它们看起来都来自 `127.0.0.1`。

- **浏览器**：点开 `viewer token` 打印的链接（`http://127.0.0.1:8200/?token=…`），或者打开控制台后在登录页粘贴令牌。登录一次后记住 30 天（`v3` 签名 cookie 由服务端校验签发时间，不再兼容早期 `v1`/`v2` 旧 cookie，升级后重新登录一次即可），地址栏里的令牌会被去掉。
- **程序**：请求头带 `Authorization: Bearer <令牌>`。
- 命令行、stdio 方式的 `iphone-control mcp`、`task run` 走本机的 Unix socket，不用登录。

令牌存在数据目录的 `viewer-tokens.json`（0600）。令牌就是钥匙，别发到聊天里或写进会公开的配置。

## 物理键盘实时直通（iOS 27+）

连接 iOS 27 及以上设备并使用操作令牌登录时，可以直接用电脑物理键盘向手机实时发键（经 `POST /api/keys` → `Request::Keys` 走 CoreDevice HID，锁屏密码也可直接输入）：

- **启用与退出**：点击实时手机画面，或点击画面下方的「点画面直通物理键盘」状态按钮激活捕获（机身出现聚焦边框且按钮显示「物理键盘直通中 · Esc 退出」）。按 `Esc`、再次点击按钮、点击页面其他区域、切换设备或打开弹窗都会立即退出捕获并清空待发队列；按 `Esc` 退出聚焦时不会误关右侧设备抽屉。
- **输入法、欧式死键与电脑剪贴板粘贴**：遇到中文等 CJK 输入法组字事件（`isComposing` / `Process` / 非死键 `keyCode 229`）绝不拆成裸键下发，中文输入继续使用画面下方的文字输入框；欧式键盘的硬件死键（`Dead`，如 `á`/`ü`/`ñ`）与 Apple ISO 键位对调（`IntlBackslash` ↔ `Backquote`）直接按物理键码送给 iOS 原生组字。聚焦画面时按 `Ctrl+V`（Windows/Linux）或 `Cmd+V`（macOS）会把**电脑剪贴板**纯文本按同一有序队列经 `/api/type` 粘贴到手机。
- **修饰键、Caps Lock、小键盘与浏览器快捷键边界**：macOS 上 `Ctrl` → `0xE0` Control、`Cmd` → `0xE3` Command；Linux / Windows 上 `Ctrl` 自动映射为 iOS `Command`（`0xE3`，使 `Ctrl+A/C/X/Z` 生效），`AltGr` 映射为 Right Option（`0xE6`）；`Shift` 随主机 `Caps Lock` 自动同步字母大小写，关闭 `Num Lock` 时小键盘映射为方向/导航键，单独按裸修饰键不发键。浏览器/系统级标签页快捷键（如 `Ctrl/Cmd + R/T/W/L/Tab/N/Q/1–9`、`F5/F11/F12`、`Alt+Tab`）始终保留给浏览器；手机内常用编辑键（`Ctrl/Cmd + A/C/X/Z`、`Shift+Z`、方向键、退格/删除与回车）直通到手机。
- **安全与并发边界**：在页面自身输入框打字、只读令牌登录、AI 任务运行中（未点「接管」）、或连接切换（`handoff` / 切换设备）期间均不会捕获物理键盘与粘贴；快速连打自动按单飞有序队列微批合并（单批最多 64 键，长按重复键积压超 4 项自动节流防松手后继续连删），不会并发乱序。

## 令牌：有名字的、只读的

第一个令牌叫 `owner`，什么都能做。可以再加有名字的令牌，比如每人一个、每台设备一个：

```bash
iphone-control viewer token add 客厅电视 --read-only   # 只读：显示令牌和登录链接
iphone-control viewer token add 小王                   # 和 owner 一样能操作
iphone-control viewer token list                       # 名字和权限（不显示令牌本身）
iphone-control viewer token show 小王 --new            # 换一个新的
iphone-control viewer token remove 客厅电视            # 用它登录的浏览器马上进不来
```

- **只读令牌**能看画面、设备状态、App 列表、元素、任务和它的每一步；点按、输入、开任务、暂停、确认、切换设备、`/mcp` 都会被拒绝；手机锁着时也不会替它解锁（读元素会说明已锁屏）。页面上顶栏会显示「只读」，输入框和按键都不显示。
- 任务记录里写下是哪个令牌做的控制，比如 `viewer:小王`。
- 增删、换令牌**马上生效**，不用重启控制台；被删或被换掉的令牌，用它登录的浏览器下一次请求就回到登录页，用它打开的画面、任务事件、`/mcp` 和任务租约 5 秒内断开。
- 最后一个能操作的令牌不能删；要换掉它用 `show <名字> --new`。

### 三种凭证权限对照

| 凭证类型 | 看画面 / 状态 / 任务事件 | 点按 / 输入 / 切设备 | 开任务 / 暂停 / 审批 | 访问 `/mcp` | 触发自动解锁 |
|---|---|---|---|---|---|
| **操作令牌**（`owner` / 命名操作令牌） | ✅ | ✅ | ✅ | ✅ | ✅ |
| **只读令牌**（`--read-only`） | ✅ | ❌（403） | ❌（403） | ❌（403） | ❌ |
| **任务口令**（`Iphone-Control-Task-Token`） | ❌ | 仅经 `/mcp` 为本任务操作 | ❌（仅允许 `/tasks/finish` 结束任务） | ✅（绑定本任务） | ✅（随本任务动作） |

## 局域网访问和 HTTPS

```bash
iphone-control viewer --lan    # 或设置文件里 IPHONE_CONTROL_VIEWER_LAN=1
```

- 还是同一个端口，同时监听局域网。只接受回环、私有网段（10/8、172.16/12、192.168/16）、链路本地和 100.64/10（Tailscale）来的连接；`Host` 只认本机的名字和动态刷新的本机网卡 IPv4（DHCP 换址后自动放行），别的名字用 `--lan-host` 加。
- **实时状态推送**：页面通过 `/api/events`（SSE）实时接收设备状态、切换设备、任务列表与编码器就绪通知，不再依赖定时轮询。
- **局域网里用 HTTPS**：浏览器只在 HTTPS 或 localhost 上提供 WebCodecs，用 HTTPS 打开时画面才能是 H.264 或手机自己的 HEVC（HTTP 下只能退回每秒几 MB 的 MJPEG），令牌和画面也加了密。局域网来的 `http://` 会跳到 `https://`；本机的 `http://127.0.0.1` 照旧。
- **证书**：默认在数据目录的 `viewer-tls/` 生成本机持久根 CA（公钥导出到 `cert.pem`），并由它动态签发服务器叶子证书（运行期网卡 DHCP 换 IP 时自动热重签叶子 SAN，无需重启控制台，`cert.pem` 保持不变）。浏览器第一次打开会提示不受信任：在警告页的证书详情里核对 SHA-256 指纹，和启动时或 `iphone-control service status` 显示的一致就继续访问；也可将 `cert.pem` 一次性导入系统/浏览器信任。
- **不想看到警告**：用自己的证书，`--tls-cert`/`--tls-key`（或 `IPHONE_CONTROL_VIEWER_TLS_CERT`/`_KEY`），比如 mkcert 生成、装到你电脑上的本地 CA，或者 `tailscale cert` 拿到的正式证书。
- `--tls off` 关掉 HTTPS，见[配置](./configuration)。

不开局域网也可以用 SSH 隧道：`ssh -L 8200:127.0.0.1:8200 <用户>@<主机>`，浏览器开 `http://127.0.0.1:8200/`。

## 装成后台服务

```bash
iphone-control service viewer install   # 登录后自动启动；读设置文件里的 IPHONE_CONTROL_VIEWER_*
iphone-control service status           # 是否在运行，以及 HTTPS 证书的指纹
```

安装时会记下当前终端的 `PATH`，好让控制台找到 `claude` 和 `codex`；`PATH` 变了再装一次（Windows 上控制台用的是你的用户 `PATH`：把它们所在的目录加进去，再 `service viewer restart`）。改了 `IPHONE_CONTROL_VIEWER_*` 设置后 `service viewer restart`。升级时会先停下控制台、升级完再启动；有 AI 任务在跑时，自动升级会推迟。

## 从别的机器用

手机接在一台机器上（比如 NAS），在别的机器上用它：

| 你要做的 | 怎么做 |
|---|---|
| 在浏览器里看、操作 | 打开 `https://<那台机器>:8200/?token=…`（控制台开着 `--lan`） |
| 只能填 URL 的 MCP 客户端 | `https://<那台机器>:8200/mcp`，请求头 `Authorization: Bearer <令牌>`，见[接入 AI 客户端](./mcp-clients#通过-url-接入-http) |
| 只能填命令的 MCP 客户端 | 在这台机器上装好 iphone-control，填 `iphone-control mcp --url https://<那台机器>:8200`（加 `--ca cert.pem`），登录令牌放在 `IPHONE_CONTROL_VIEWER_TOKEN`。它把 stdio 转到那台机器的 `/mcp` |
| 在那台手机上开 AI 任务 | `iphone-control task run --url https://<那台机器>:8200 -- <命令>`，见下一节 |
| 看、控制那台机器上的任务 | `iphone-control task list`、`events <id>`、`pause`、`approve <id>`… 都加 `--url`（或设 `IPHONE_CONTROL_URL`） |

自签证书时，别的机器要信任它：把那台机器上的 `~/.local/share/iphone-control/viewer-tls/cert.pem` 拷过来，iphone-control 的命令加 `--ca cert.pem`（或设 `IPHONE_CONTROL_CA`），Node 写的客户端用 `NODE_EXTRA_CA_CERTS=cert.pem` 启动。那台电脑配了代理时，把这台机器的 IP 加进 `NO_PROXY`。

## 给 agent 平台用：AI 任务

AI 任务让控制台看到 agent 的每一步，可以暂停、接管、停止，付款、发消息之前会等你确认；任务进行中，别的客户端只能看，不能操作手机。

**同一台机器上**：

```bash
iphone-control task run --title "整理相册" [--app 照片] -- <启动 agent 的命令>
```

`task run` 开任务、持有租约，再带着任务口令（`IPHONE_CONTROL_TASK_TOKEN`）运行命令；命令里启动的 `iphone-control mcp` 自动加入任务。命令结束，任务就结束；任务在别处被停止，命令也会被停止。`--app` 把任务限定在这些 App 里，到了别的 App 每一步都先等你确认。

**在另一台机器上**：加 `--url`，登录令牌放在 `IPHONE_CONTROL_VIEWER_TOKEN`：

```bash
export IPHONE_CONTROL_VIEWER_TOKEN=<令牌>
iphone-control task run --url https://<那台机器>:8200 --ca cert.pem -- <启动 agent 的命令>
```

命令拿到任务口令、`IPHONE_CONTROL_URL` 和 `IPHONE_CONTROL_MCP_URL`，**拿不到登录令牌**。里面的 agent 照常配置 `iphone-control mcp` 就行：它看到 `IPHONE_CONTROL_URL` 会自动转接到那台机器、只带任务口令；也可以直接用 `$IPHONE_CONTROL_MCP_URL` 加请求头 `Iphone-Control-Task-Token` 走 HTTP。

**执行和控制分开**：agent 只拿任务口令，只能为这个任务操作手机，不能暂停、继续、接管或批准自己的确认；这些由人在控制台上、或由平台用登录令牌来做。同一台机器上，agent 的进程（以及它启动的进程）发来的控制请求也会被拒绝，经 Unix socket（`SO_PEERCRED`）和经本机 HTTP 控制台接口（Linux 读 `/proc`，macOS 经 `libproc`）在 Linux 和 macOS 上都生效。

**不装 iphone-control 的平台**直接调控制台的接口（都要登录令牌，除了标明的两个）：

| 接口 | 作用 |
|---|---|
| `POST /api/agent/tasks/open`，`{title, owner?, apps?, mode?}` | 开任务（`mode` 可选 `drive` 默认 / `dry_run` / `guide` / `read_only`）。返回事件流：第一条 `opened` 带 `{id, token}`，之后是任务的事件。**连接保持着就是租约**，断开后任务记为 abandoned；每 15 秒有一条注释防代理掐断 |
| `GET /api/agent/tasks` | 最近的任务 |
| `GET /api/agent/tasks/<id>/events` | 任务的事件（先重放，再跟着推送） |
| `POST /api/agent/tasks/<id>/pause`（`resume`、`takeover`、`handback`、`stop`） | 控制任务 |
| `POST /api/agent/tasks/<id>/mode`，`{"mode": "dry_run"}` | 动态切换运行中任务的控制模式（`drive` / `dry_run` / `guide` / `read_only`）；仅限人工调用。非 `drive` 模式下人在控制台可直接点击手机，切回 `drive` 时自动要求 AI 先重读屏幕 |
| `POST /api/agent/tasks/<id>/confirm`，`{"approve": true}` | 回答确认 |
| `POST /api/agent/tasks/<id>/say`，`{"text": "用第二个账号"}` | 给进行中的任务补一句话，AI 下一次调用工具时看到 |
| `/mcp`，请求头 `Iphone-Control-Task-Token`（可选 `X-Ictl-Mode`） | agent 用：只凭任务口令，不用登录；传 `X-Ictl-Mode` 只能进一步收紧控制模式，不能把受限任务提权回 `drive` |
| `POST /api/agent/tasks/finish`，`{ok, summary}`，同样的请求头 | agent 用：结束任务、写总结 |

## 经反向代理或隧道访问

用 frp、nginx、cloudflared 把控制台转发到公网时：

- 登录照样起作用，令牌是 256 位随机数；一分钟里错 20 次后，这一分钟内错的令牌一律返回 429（正确的令牌照样能进，别人乱试挡不住你）。
- 用 HTTPS（反向代理那一侧配正式证书），否则令牌和 cookie 在公网上明文传输。
- 更推荐 Tailscale 这类只有你自己的设备连得进来的方式，比直接暴露在公网安全得多。

## 安全须知

- 有能操作的令牌，就能看屏幕、操作手机、用本机登录的 Claude Code / Codex 执行任务：只发给你信任的人，泄露了马上 `viewer token show <名字> --new` 或 `remove`。给只需要看的人发只读令牌。
- **控制台内置 Agent 隔离**：从控制台发起任务时，Claude Code 和 Codex 均被收敛为仅使用手机 MCP 工具，不开放本机文件系统或命令执行：
  - **Claude Code**：以 `--tools ""`、`--strict-mcp-config`、`--disable-slash-commands` 及隔离 `--settings` 启动，屏蔽本机工具、用户/插件 hooks、自动记忆和 Chrome 扩展，仅保留已有登录态与模型提供商配置。
  - **Codex**（需 `>= 0.160.0`）：以空隔离目录启动，忽略 `~/.codex/config.toml`，禁用 shell、文件、网络搜索、浏览器、插件、hooks、skills 与子代理；模型与提供商通过 `IPHONE_CONTROL_CODEX_*` 环境变量配置（见[配置](./configuration)）。
- **不可逆操作拦截**：在 AI 任务内调用 `iphone_uninstall_app` 卸载 App 无论任务是否限定 `--app` 范围，守护进程一律先暂停等待人工确认。
- 同一个系统用户下，进程能读到彼此的文件：本机上的 agent 能读到令牌文件，但它的控制请求会按进程关系被拒绝（经 Unix socket 和本机 HTTP 控制台接口在 Linux 和 macOS 上都能认出进程）。这不是严格的安全边界，要真正隔离，让 agent 换一个系统用户运行或放进沙箱。
- 更多见[安全与隐私](./security)。
