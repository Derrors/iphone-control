# iOS 27+ 局域网免线配对

## 使用

手机先开启开发者模式，和运行守护进程的 Mac 或 Linux 主机处在能互访的同一局域网。需要允许 Bonjour / mDNS、手机连入电脑的临时 TCP 端口、电脑连入手机的控制和动态数据端口。强制 `ICTL_IOS_BACKEND=wda` 时无法使用这条线路。

首次运行 `iphone-control`，不插线时在引导中选择免线配对。已有服务的用户先确认 CLI 和正在运行的守护进程都支持 `remote`，然后在主机本地终端运行

```sh
iphone-control remote pair --name MyMac
```

1. 在手机打开「设置 → 隐私与安全 → 开发者模式 → 其他设备」，选择 MyMac。
2. 在手机上确认身份，把终端显示的六位配对码输入手机。配对码不需要发给 agent，也不经守护进程或 Web 控制台传输。
3. 用 `iphone-control remote list` 检查身份校验，运行 `iphone-control status` 看是否就绪。原有 MCP 工具和控制台复用当前连接。

默认等待 120 秒，`--wait` 可设 1 到 600 秒。成功、取消、超时或退出后停止广播。连接时若需要挂载开发者镜像，沿用原生后端的镜像准备流程。

| 命令 | 作用 |
| --- | --- |
| `remote list` | 列出当前实例可管理的设备、授权和最近的连接阶段 |
| `remote off <UDID>` | 停止本实例的自动发现和连接，保留凭证 |
| `remote on <UDID>` | 恢复已配对设备的连接，不需要再输入配对码 |
| `remote on <UDID> --prefer` | 将这台手机的 RemotePairing 设为无线首选，USB 仍然优先。再次运行不带 `--prefer` 的 `remote on` 恢复默认顺序 |
| `remote unpair <UDID>` | 停用并删除本机共享的这台手机的配对记录。还需在手机「设置 → 开发者 → 配对的电脑」中移除该主机 |
| `doctor` | 检查连接、认证、开发者镜像和原生控制状态 |

## 诊断

- 未收到 mDNS 广播时，唤醒手机并检查两端是否处在允许互访的网络。访客网络、客户端隔离及防火墙可能阻断发现。
- 控制端口可达、已认证但动态端口未连通时，检查手机和主机之间的防火墙。手机动态分配数据端口，放行一个固定端口无法覆盖连接过程。
- 身份校验失败会停用该手机的 RemotePairing 路径，其他线路的授权不受影响。核对设备后，先在两端解除配对，再重新配对。已存在的凭证不会被自动覆盖。
- 仍显示 USB 或普通 Wi-Fi 时，检查同一台设备是否有更优先的连接。优先级为 USB、已授权的 lockdown Wi-Fi、RemotePairing。原来的 `wifi on/off` 只管理 lockdown Wi-Fi。
- 多实例按 UDID 归属管理授权。请在对应实例下运行命令，使用和守护进程相同的数据目录与控制套接字。

## 实现边界

采用[调研文档](remote-pairing-research.md)第 4.3 节的局域网范围和[决策 D28](../decisions.md)的服务分工。没有静态地址、跨网段直连或 WDA 通道。

- 配对由手机发起，CLI 临时广播 `_remotepairing-pairable-host._tcp`。共享主机身份在 `<root>/remote-pairing/host.json`，逐台手机的凭证在 `<root>/remote-pairing/peers/<UDID>.plist`。目录权限 0700，文件权限 0600。各实例在自己的 `state.json` 保存授权和身份异常状态。
- 守护进程按已授权的记录匹配 `_remotepairing._tcp` 广播的动态标识和 authTag。获得设备租约后再做 Pair-Verify、协商动态端口、建立 MTU 1280 的 TLS-PSK 隧道，检查 RSD 返回的设备标识。广播只用于定位候选地址。
- USB 和原有 Wi-Fi 保留热 lockdown 会话。免线配对使用隧道内的 `lockdown.remote.trusted` 和 `*.shim.remote`，原生控制沿用现有 Tunnel。设备换线、断开或撤销时，一并关闭该连接的旧套接字。
- 加密协议由锁定版本的 `idevice` 实现。RemotePairing 需要 Ed25519 / X25519。依赖检查仅准入已审查的 `curve25519-dalek 5.1.0`，见 [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620.html)。

## 验收记录

2026-12-14 在 Apple Silicon Mac 与已开启开发者模式的 iOS 27.0.1 真机上，用空数据目录、独立套接字和不可用的 usbmuxd 地址进行验证。配对时已拔线。手机发现配对主机，人工确认后写入新凭证，原生控制就绪。关停再开启、重启测试守护进程均未要求再次输入配对码。重启前后通过本地 stdio MCP 调用 `iphone_status`、`iphone_list_devices`、`iphone_list_elements`、`iphone_screenshot` 和 `iphone_list_apps` 均成功。

本次未在真机执行点击、输入、安装或卸载、破坏性撤销，也未验证从未开启开发者模式的全新设备、重启后首次解锁前的手机和 Linux 主机。
