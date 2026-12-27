---
description: "iphone-control 数据目录结构、Apple ID 签名凭据与配置备份还原说明。"
---

# 数据与备份

## 数据目录里有什么

| 路径 | 内容 | 丢了会怎样 |
|---|---|---|
| `account/` | Apple ID 会话、开发签名私钥和证书（只有用 WDA 时有） | 要重新登录；会生成新证书 |
| `wda/` | 签好的 WebDriverAgent（只有用 WDA 时有） | 自动重签 |
| `ddi/` | 开发者镜像缓存 | 自动重新下载 |
| `secrets/passcodes/` | 各设备的锁屏密码（仅开启自动解锁时） | 要重新 `passcode set` |
| `secrets/unlock-disabled/` | 按设备的自动解锁停用记录 | 停用记录没了会撤销这层保护：之前输错过密码的设备可能再次尝试 |
| `viewer-tokens.json` | 控制台的登录令牌（像密码一样保管，别放进会同步到别处的备份） | 控制台第一次启动时生成新的 `owner`；之前的令牌、登录过的浏览器和 MCP 客户端都要换新的 |
| `viewer-tls/` | 控制台局域网 HTTPS 用的自签证书和私钥（同样要保密） | 重新生成，证书指纹变了：浏览器会再提示一次，`--ca` 要换新证书 |
| `mcp-devices.json` | HTTP MCP 各令牌最近观察到的设备记录（每个实例独立，供控制台重启或会话重建后继续启用跨设备防误点保护） | 不用备份，丢了只会在下次操作前重新要求查看当前设备 |
| `video-encoder.json` | 控制台 H.264 硬件编码器探测缓存 | 不用备份，启动时自动重新探测 |
| `tasks/` | 最近 50 个 AI 任务的记录 | 控制台上看不到以前的任务，不影响使用 |
| `hid-open/` | 哪台手机的屏幕媒体流开着（空文件） | 不用备份 |
| `run-state.json` | 守护进程运行标记、看门狗退出记录和异常重启告警冷却状态 | 不用备份 |
| `state.json` | 签好的 WDA 包信息（Team ID、Bundle ID、描述文件到期时间）、选定的设备、每台设备的屏幕尺寸、上次重签结果、Wi-Fi 授权与停用列表（不再写入 0.3.x 旧键，升级时单向迁移） | 守护进程按「WDA 还没签名」启动：要重新 `sign` 或 `setup`，选过设备的要重新 `select`，已开 Wi-Fi 的要重新 `wifi on` |
| `wda-adopt/` | 后台运行中 WDA 的接管记录（按 UDID，多实例共用） | 不用备份；守护进程下次需要时会重新启动 WDA |
| `devices/` | 多实例跨进程设备租约锁文件（`<UDID>.lock`） | 不用备份，启动时按需重建 |
| `instances/<实例名>/` | 命名实例（见[多实例](../guide/instances)）各自独立的数据目录（含该实例的 `state.json`、`mcp-devices.json`、`tasks/`、`logs/`、`wda/`、`ddi/` 等） | 丢了该实例的选择、Wi-Fi 授权、任务记录与 WDA/DDI 缓存；账号、密码和控制台令牌在根目录不受影响 |
| `logs/` | 事件日志 `daemon.log`（不再写入 0.3.2 及更早版本的 `UNLOCK-DISABLED` 影子文件，旧版升级时一次性迁移后自动删除） | 日志没了不要紧；停用记录以 `secrets/unlock-disabled/` 为准 |

位置：`~/.local/share/iphone-control`（Linux 与 macOS 一致，权限 0700；Windows 为 `%USERPROFILE%\.local\share\iphone-control`，受保护 ACL），不管是一行命令、Homebrew、deb、`install.ps1` 还是从源码装的。配对记录不在这里，由系统的 usbmuxd 或苹果设备服务保存：Linux 上在 `/var/lib/lockdown`，macOS 上在 `/var/db/lockdown`（和 Finder 共用），Windows 上在 `%ProgramData%\Apple\Lockdown`。设置在 `~/.config/iphone-control/env`（Windows 为 `%USERPROFILE%\.config\iphone-control\env`），里面有通知密钥，同样别外传；使用[多实例](../guide/instances)时，命名实例登记文件与独立设置还在 `~/.config/iphone-control/instances/` 目录里。

::: danger 这些是秘密
数据目录能用来登录你的 Apple ID 开发者账号、免确认地连接手机，开启自动解锁时还有明文锁屏密码。不要提交到 git，不要发给别人，备份也要加密保存。
:::

## 备份

```bash
iphone-control service stop
# 如有命名实例，先停掉它们对应的后台服务，或确保无任务在运行
tar czf iphone-control-data.tar.gz -C ~/.local/share iphone-control
tar czf iphone-control-config.tar.gz -C ~/.config iphone-control   # 含 env 与多实例登记 instances/
sudo tar czf lockdown.tar.gz /var/lib/lockdown                     # 配对记录，只在 Linux 上
iphone-control service start
```

守护进程是前台运行的，就先在它的终端按 Ctrl-C 停掉。macOS 上配对记录归系统管理，不用备份，换了 Mac 在手机上重新点一次「信任」即可。

## 迁移到新主机

先在新主机上安装（见[快速开始](../guide/getting-started#install)），不要急着运行 `iphone-control`。把数据目录、配置目录（`~/.config/iphone-control`，单实例时也可只复制 `env`；Linux 上还有 `/var/lib/lockdown`）原样恢复到同一位置，再运行 `iphone-control`，不需要重新登录；恢复了配对记录的也不用重新配对。若迁移了多实例，恢复后再按需启动各命名实例服务或通过 `instance add --resume` 补齐服务单元。

## 从 Docker 部署迁过来

从 0.2.0 起不再提供 Docker 镜像。原来的数据在 compose 文件旁边的 `./data`（或 `DATA_DIR` 指的目录），属于 root。装好新版本后、第一次运行 `iphone-control` 之前：

```bash
docker compose down                                  # 在原来的 compose.yaml 所在目录
mkdir -p ~/.local/share
sudo cp -a ./data ~/.local/share/iphone-control
sudo chown -R "$(id -un)": ~/.local/share/iphone-control
```

`~/.local/share/iphone-control` 已经存在时（比如已经运行过 `iphone-control`），先 `iphone-control service stop`，把它改名留着，再复制。

- 原来 `.env` 里的设置搬到 `~/.config/iphone-control/env`（格式一样，`KEY=value`），权限设成 0600，见[配置](../guide/configuration#settings-file)。也可以直接运行 `iphone-control`，让引导重新问一遍。
- 容器里的配对记录在 `./data/lockdown/`，系统的 usbmuxd 不读这里。第一次运行时手机会再问一次「要信任此电脑吗？」，引导会带你点「信任」。
- `ICTL_MANAGE_USBMUXD`、`ICTL_USBMUXD_BIN` 已经去掉。Linux 上装系统的 usbmuxd（`sudo apt install usbmuxd`；deb 包会自动装），以前为 Docker 做过 `sudo systemctl mask usbmuxd` 的，先 `sudo systemctl unmask usbmuxd`。
