---
description: "iphone-control 安全与隐私说明：本地数据目录权限、Wi-Fi TLS 公钥钉扎校验、控制台令牌鉴权、人工确认门控与开发者工具风险。"
---

# 安全与隐私

iphone-control 本质上是一个手机遥控器：能访问它的人，就能在手机解锁时做机主能做的任何事。像对待手机本身一样对待运行它的主机。

这一页是要点。存了什么、谁能访问、每项风险的细节见完整的 [SECURITY.md](https://github.com/Derrors/iphone-control/blob/main/SECURITY.md)。

## 存了什么

- **数据目录**里有开发签名私钥和 Apple ID 会话（只有用 WDA 时），开启自动解锁时还有**明文**的锁屏密码，要像密码一样保管和备份。Apple ID 密码本身不保存。配对记录不在数据目录：由系统的 `usbmuxd` 保存在 `/var/lib/lockdown`（Linux）或 `/var/db/lockdown`（macOS）。
- **控制接口**是权限 0600 的 Unix socket，能连上它就能操控手机：主机 root 和运行守护进程的那个用户。
- **通知密钥**在设置文件 `~/.config/iphone-control/env` 里，权限 0600。

## 默认的保护

- **不开网络端口。** 守护进程经 usbmuxd 直连手机。`wda-bridge` 和实时画面 `viewer` 都要显式开启，默认只绑 127.0.0.1（`viewer --lan` 也对局域网开放，走 HTTPS），浏览器里的其他网页借不了它们操作手机。`wda-bridge` 没有登录，本机任何用户都能用，用完就停。`viewer` 和它同一个端口上的 MCP（`/mcp`）要令牌登录，本机也一样：控制台分不清本机的浏览器和经 frp、cloudflared 等反向代理转发进来的访问。令牌存在数据目录（0600），`viewer token` 显示、`--new` 换掉；可以加有名字的只读令牌（`viewer token add <名字> --read-only`），只能看不能操作。另一台机器上的 agent 只拿任务口令，只能为它的任务操作手机，不能暂停或确认自己的任务。`viewer --lan` 会把控制台开放给局域网，只接受局域网地址来的连接，局域网里走 HTTPS。
- **不用 root。** 守护进程以你的普通用户身份作为用户服务运行，安装脚本拒绝以 root 运行。
- **自动解锁默认关闭**，输错一次即停用。
- **开发者工具默认关闭**。
- 依赖锁定精确版本。发行包随附 Ed25519 签名的清单，安装脚本和 `iphone-control update` 核对签名、名字、大小和 sha256；下载的 WebDriverAgent 也核对 sha256。

## 需要知道的风险

- **anisette 服务（只有用 WDA 时）。** 登录 Apple ID 默认用公共的第三方服务（`mac-ani.jkcoxson.com`）。它拿不到你的密码，但能看到你什么时候登录。介意的话自建 [anisette-v3-server](https://github.com/Dadoum/anisette-v3-server)，设 `ICTL_ANISETTE_URL`。
- **用专门的 Apple ID（只有用 WDA 时）。** iOS 27 及以上的原生控制不用 Apple ID。主机被入侵时，专门的账号能把影响限制住。
- **agent 用你的手在操作。** 它能发消息、付款、改设置。服务端会要求 agent 在这类操作前先问你，但这只是指示，不是强制。
- **开发者工具开着时风险更大。** `iphone_web_eval` 能在任意可检查的页面（含 Safari 标签页）执行 JavaScript，读 cookie 和 localStorage，以已登录身份发请求；`iphone_install_app` 接受运行守护进程的机器上的任意路径；系统日志和崩溃报告会进入 agent 的上下文，可能含隐私。开关 `IPHONE_CONTROL_DEV_TOOLS` 只决定 MCP 提不提供这些工具，不是权限边界。用完就关。

## 免责声明

本项目与 Apple Inc. 没有任何关联，也未获其认可或赞助。iPhone、iOS、Xcode 是 Apple Inc. 的商标。只在你自己拥有或获得授权的设备和账号上使用；自动操作第三方 App 可能违反其服务条款；苹果可能限制免费开发者账号。本软件按「原样」提供，不提供任何担保。

发现安全问题请[私下报告](https://github.com/Derrors/iphone-control/security/advisories/new)。
