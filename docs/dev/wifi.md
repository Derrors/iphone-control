# Wi-Fi 控制（设计）

macOS 上用系统 usbmuxd 列出的网络设备，Linux 上由守护进程自己发现手机、自己保活（8.4），两者都支持 USB/Wi-Fi 换线。iOS 27 及以上默认用原生控制；iOS 17～26 和设了 `ICTL_IOS_BACKEND=wda` 的设备经 Wi-Fi 时，WDA 只监听隧道里手机一侧的地址，守护进程经这条隧道连它（5.5、D20）。参见[架构](../architecture.md)、[关键决策](../decisions.md)（D3、D5、D10、D11、D17、D18、D20）、[iOS 27 原生控制](ios27-native.md)和 [WDA 依赖调研](archive/wda-dependency-research.md)。

先用 USB 完成配对、打开开发者模式，运行 `iphone-control wifi on`。拔线后用 `iphone-control status` 查看当前线路。再次插线优先使用 USB。手机离线时也可用 `iphone-control wifi off <UDID>` 撤销授权。

## 1. 范围

要做的：

- 已经用 USB 配对过的手机，在主机上为它打开 Wi-Fi 控制（`iphone-control wifi on`），之后拔掉线，全部工具照常可用：截图、读界面、点击、输入、启动 App、控制台画面、AI 任务。
- 同一台手机 USB 和 Wi-Fi 都在时用 USB。拔线换到 Wi-Fi、插线换回 USB，不用重启守护进程、不用重新注册 MCP，控制台页面不用刷新。
- 每个守护进程只控制一台设备（D11、D19）。没打开 Wi-Fi 控制的手机，在局域网里出现了也不理。

分阶段（第 8 节）：

| 阶段 | 内容 |
|---|---|
| 第一版 | macOS；iOS 27 及以上、原生控制（不用 WDA）；系统 usbmuxd 列出的网络设备 |
| 8.4 | Linux：守护进程自己发现手机、自己保活（`ICTL_WIFI_DISCOVERY`） |
| 第二版（已实现，D20） | iOS 17～26（经 WDA）走 Wi-Fi：WDA 只听隧道地址、经隧道连；控制台的 MJPEG 画面经守护进程（#192），同一条通道 |
| 以后 | iOS 27 起完全不用线的首次配对 |

不做：跨网段、经路由器或 VPN 连手机（手机只接受同一网段来的连接，发现也靠组播）；按 IP 地址直连没配对过的手机；第一次配对、打开开发者模式不用线（这两步手机只在 USB 上答应，第一版仍要接一次线）。

## 2. 实施前的基线

以下是制定方案时的代码行为，供理解后续改动。

- **只认 USB**：`ictl_device::list_devices` 把 usbmuxd 列出的网络设备过滤掉（`crates/ictl-device/src/lib.rs`，`Connection::Usb`）。`Device` 只持有 `UsbmuxdProvider`，`is_connection` 比 UDID 和 usbmuxd 编号。
- **连接换了会自动重建**：巡检发现同一个 UDID 的 usbmuxd 编号变了，就丢掉旧会话、按新编号重建（`supervise.rs` 的 `online`）。USB 和 Wi-Fi 的编号不同，所以换线在守护进程看来就是一次重新接入，这条路已经有了。
- **热插拔监听 + 10 秒巡检兜底**：守护进程已接入 `usbmuxd Listen` 长连接（#221，当前过滤非 USB 事件）实现 USB 毫秒级唤醒（`Daemon::wake`），并保留 10 秒定时巡检兜底；Wi-Fi 阶段只需放开已启用 Wi-Fi 设备的网络事件过滤。
- **iOS 27 原生控制全走隧道**：读界面（remoteAXService）、点击按键（HID）、启动结束 App（AppService）、截图（screencaptureservice）、控制台画面（HEVC 媒体流）都在 CoreDeviceProxy 隧道里，隧道外只用 lockdown 的几个服务：设备信息、锁屏状态、开发者模式、方向（springboardservices）、App 列表和安装（installation_proxy）、描述文件（misagent）、崩溃报告、日志、Web Inspector。
- **WDA 回环绑定已落地（#180）**：后台启动 WDA 已带上 `USE_IP=127.0.0.1`（`ictl_wda::runner::WDA_BIND_IP`），8100（HTTP）和 9100（MJPEG）仅监听手机回环地址，手机连 Wi-Fi 时局域网已无法访问；后续第二版经 Wi-Fi 隧道访问 WDA 时按 5.5 节评估改听隧道地址。
- **TLS 不校验手机**：idevice 的 lockdown TLS（`sni.rs`）对服务器证书和握手签名一律放行。USB 上无所谓；在 Wi-Fi 上，能冒充手机 IP 的人就能冒充手机，看到主机发出的内容（输入的文字、自动解锁的密码、上传的包）。见 4.1。
- **控制台**：iOS 27 的画面经守护进程（`Request::ScreenStream`），不直连手机；低版本的 MJPEG 画面原来由 viewer 自己 `Device::find` 连手机 9100（只认 USB），2026-11 起改为向守护进程要（`Request::MjpegStream`，见 5.4），守护进程现在经 USB 连 9100。
- **写操作不重放**已经有：WDA 请求开始写入后的失败归为 `WRITE_FAILED`/`AFTER_SENT`，不退到 HID 重做（`crates/ictl-wda/src/http.rs`、`client.rs`）。

## 3. 怎么连上手机

### 3.1 三条路

| 路 | 发现 | 连接 | 需要的配对记录 |
|---|---|---|---|
| A. 网络 lockdown 上开 CoreDeviceProxy | Bonjour `_apple-mobdev2._tcp` | TCP 连手机的 lockdown（62078）→ 用配对记录做 TLS → 启动 `com.apple.internal.devicecompute.CoreDeviceProxy` → 和 USB 上一样的隧道、RSD | USB 配对得到的普通配对记录；手机上打开 `EnableWifiConnections` |
| B. Remote Pairing 隧道 | Bonjour `_remotepairing._tcp` | 配对验证（X25519 + Ed25519）→ 让手机开一个隧道端口 → TLS-PSK（密钥来自配对验证）→ 隧道、RSD | 另一种配对记录（Remote Pairing），可以经 USB 建，iOS 27 起也能从手机设置里发起、不用线 |
| C. 老办法：网络 lockdown 直接开服务 | 同 A | lockdown 上逐个启动服务，不建隧道 | 同 A |

**第一版用 A**：和现在的 USB 代码几乎一样，只是 lockdown 那一段从 USB 换成网络；配对记录、隧道、RSD、HID、无障碍、媒体流全都复用。C 拿不到 iOS 17 起的隧道服务，用不上。B 留到「不用线首次配对」那一步（8.5）：它要另一套配对记录，而且隧道外没有 lockdown 服务，隧道外的那些服务都要改走 RSD 的 `*.shim.remote`。

A 的要求和代价：

- **保活（heartbeat）**：主机要一直开着 lockdown 的 `com.apple.mobile.heartbeat` 连接，手机发 `Marco`，主机回 `Polo`。没有它，手机开了服务马上关掉；保活断了，约 10 秒后这台主机在这台手机上的**所有**服务都关掉，包括别的进程的。所以一台手机、一台主机只能有一个保活，由守护进程或 usbmuxd 持有，不能每个连接各开一个。
- **macOS 的 usbmuxd 自己做发现和保活**：它经 mDNSResponder 发现手机，在设备列表里给出 `ConnectionType: Network` 的一项，并替主机保活。所以第一版在 macOS 上不用自己发现、自己保活，只要不再把网络设备过滤掉（要真机确认 usbmuxd 的保活对本进程的连接也算数，第 9 节）。
- **Linux 的 usbmuxd 不支持网络设备**，拔掉最后一台手机后还会退出。守护进程在 Linux 上自己发现、自己保活（8.4）。
- iOS 26.4 起 Bonjour 实例名里的 MAC 地址是轮换的私有地址，靠 TXT 记录里的 `identifier` 和每台已配对主机一个的 `authTag` 认手机（`authTag = HMAC-SHA256(HKDF-SHA512(HostID), identifier)` 的前 8 字节，idevice 的 `mdns::txt_record_matches` 已经实现）。这只决定「去试哪个地址」，不是认证；认证靠 4.1 的 TLS 校验。

### 3.2 隧道里还是隧道外

隧道建好以后，隧道外用的 lockdown 服务（第 2 节列的）在 Wi-Fi 上有两种走法：照旧经网络 lockdown 开（每个服务一条 TLS 连接，都依赖保活），或者经隧道里 RSD 的 `*.shim.remote`（idevice 已经支持 installation_proxy、amfi、misagent、springboardservices、崩溃报告、os_trace、afc 的 shim）。

第一版**照旧走 lockdown**：macOS 上 usbmuxd 已经在保活，改动最小，USB 和 Wi-Fi 是同一段代码。已知例外：显示开发者模式开关（AMFI）在 Wi-Fi 上手机不回答，这一步本来就只在 `setup` 里、要求接线。shim 留给 B 路和自己保活的场景。

## 4. 安全

D3 的原则不变：**不让没认证的东西出现在局域网上**。Wi-Fi 控制之后，主机和手机之间的每一条连接都走经过认证、加密的通道。

### 4.1 TLS 校验手机（Wi-Fi 的硬前提）

在 idevice 的 `create_client_config` 换掉放行一切的校验器：

1. **证书**：对端叶证书的公钥（SPKI）必须和配对记录里 `DeviceCertificate` 的公钥逐字节相同。比公钥不比整张证书，避开设备证书没有 SAN、有效期的问题。
2. **握手签名**：TLS 1.2、1.3 的签名照常用 rustls 的 `verify_tls12_signature`/`verify_tls13_signature`（ring）验证，证明对端持有那把私钥。
3. **作用于所有连接**：lockdown、CoreDeviceProxy 以及其他所有走 lockdown TLS 的服务都经过同一个 `create_client_config`，没有「先查一次、后面裸连」的空档。USB 也一样校验，免得两条路行为不同。
4. **失败**：不匹配时这次连接失败，状态显示「手机身份校验失败」，Wi-Fi 下停止尝试这台、推送通知，请用户插线确认配对；不自动重新配对。

Cargo 通过 `[patch.crates-io]` 指向维护者 fork [Derrors/idevice](https://github.com/Derrors/idevice) 的 tag `v0.1.69-1` 及 [Derrors/jktcp](https://github.com/Derrors/jktcp) 的 tag `v0.1.8-3`（`Cargo.lock` 锁提交，见 D1）。依赖和主项目的测试均覆盖错误公钥和无效握手签名。

**没合入这个补丁之前，Wi-Fi 控制不放出**（不做成「有风险但可以打开」的开关）：Wi-Fi 上会输入锁屏密码、粘贴文字，冒充的手机能拿到它们。

### 4.2 WDA 只在隧道里

- **已单独修复**（和 Wi-Fi 无关，D3 的补充）：后台启动 WDA 时在环境里带 `USE_IP=127.0.0.1`，8100、9100 只听手机的回环地址，局域网访问不到；旧版本启动的后台 WDA 重新启动一次。
- **Wi-Fi 上**（D20 起放行）：WDA 只听隧道里手机一侧的地址（`USE_IP=<隧道的服务器地址>`，`DeviceTransport::bind_address`），守护进程经这条隧道的用户态 TCP 连它（`Route::Tunnel`、`ictl_device::TunnelConnector`），不经 usbmuxd，绝不连手机的局域网 IP。隧道由配对记录认证、校验固定公钥 TLS（4.1）。
- **接回后台 WDA 时核对它听的地址**：接管记录（`wda-adopt/<UDID>.json` 的 `loopback`/`tunnel_address`，默认实例另写 `state.json` 的 `loopback_wdas`/`tunnel_wdas`）记下 WDA 启动时听的地址。只有本次连接正好通往这个地址（USB 对回环，Wi-Fi 对同一个隧道地址）才接回，否则在当前地址上重新启动（会先结束旧的）。旧版本看到 `loopback: false` 不会接回无线启动的 WDA。
- **信任**：USB 上本来也没有加密手段证明监听 8100 的就是我们的 WDA，信任来自「我们签名、我们启动的 runner，经只有本机能走的通道连它」。Wi-Fi 上把「手机回环 + usbmuxd」换成「手机隧道地址 + 经认证的隧道」，信任程度相同（D20）。#238 时曾要求无线启动前先证明 runner 的代码身份（`wifi_wda_unverified`），这在 USB 上同样做不到，D20 撤销了这条要求。
- `wda-bridge` 只支持 USB。

### 4.3 只理会打开了 Wi-Fi 控制的手机

- 打开是显式的、按设备的（第 5.3 节）。usbmuxd 列出的其他网络设备，守护进程不读信息、不建连接、不出现在设备列表里。
- 没打开时，即使手机自己开着「通过 Wi-Fi 显示」，守护进程也不经 Wi-Fi 连它。

### 4.4 其余不变

控制接口仍是 0600 的 Unix socket；控制台的登录、`--lan`、任务口令（D3、D17）与手机怎么连无关。

## 5. 改动

### 5.1 `ictl-device`：线路

```rust
pub enum Link { Usb, Wifi }

/// usbmuxd 列出的一项：同一台手机 USB 和 Wi-Fi 各一项，编号不同
pub struct Endpoint {
    pub udid: String,
    pub device_id: u32,
    pub link: Link,
    pub network_address: Option<std::net::SocketAddr>,   // usbmuxd 提供，保留 IPv6 接口编号
}

pub async fn list_endpoints() -> Result<Vec<Endpoint>>;   // USB 和网络设备都列
pub async fn list_devices() -> Result<Vec<UsbDevice>>;    // 不变：只列 USB，setup、配对、debug、doctor 的 USB 检查用
pub async fn watch_endpoints(on_connected: impl FnOnce(), on_event: impl FnMut(MuxEvent)) -> Result<()>;
```

- `Device::from_endpoint` 从发现记录创建连接。`link()` 返回线路，`is_endpoint()` 比较 UDID、编号、线路和地址。`is_connection()` 兼容已有 USB 调用方。
- `Device::wifi_connections()` / `set_wifi_connections(bool)`：读写 lockdown 域 `com.apple.mobile.wireless_lockdown` 的 `EnableWifiConnections`，写完读回核对。
- 隧道：Wi-Fi 上隧道的 MTU 不用手机报的值，限制到 1280（经 Wi-Fi 上传开发者镜像这类大块数据时，大 MTU 可能卡住；要真机确认，第 9 节）。
- `connect_port` 只在 USB 上用（`wda-bridge`）；Wi-Fi 上要连手机端口一律经隧道（第二版）。

### 5.2 `ictl-daemon`：选哪台、走哪条线

- **合并**：巡检先把 `list_endpoints` 的结果按 UDID 合并，每台手机一项，记下有哪几条线。网络项只留 `wifi_udids` 里的（4.3）。每个实例按自己的固定设备、登记和设备租约选台。只有持有租约的实例可以控制设备。有 USB 时优先使用 USB。
- **换线**：控制中的手机换了线，就是一次已有的「重新接入」：`online` 发现编号变了，丢掉旧隧道、HID、无障碍会话和缓存，按新线重建。排队中和执行中的操作按现在的规则失败，不重放。换线写事件日志（「改经 Wi-Fi 控制」「改经 USB 控制」），不推送通知。
- **USB 拔掉、Wi-Fi 还没出现**：usbmuxd 往往要几秒才列出网络项。正在控制的手机打开了 Wi-Fi 控制时，USB 断开后等一段时间（`ICTL_WIFI_HANDOFF_SECS`，默认 30 秒）：期间状态是「正在换到 Wi-Fi」，自动选设备时**不换到别的手机**（D11：宁可等，不换台）；超时才算离线。
- **更快发现**：`watch_endpoints` 的接入、断开事件叫醒巡检（`Daemon::wake`），不等 10 秒那一轮。Listen 连接断了就退回只靠巡检，退避后重连。
- **插回 USB**：USB 项出现时，正在控制的手机在 Wi-Fi 上就换回 USB。正在执行的请求先做完再换（等设备锁），不打断一个进行中的操作。
- **AI 任务**：任务绑定的是 UDID，换线不结束任务。换线后的下一个操作要求先看一次屏幕（和「用户交还后先看一次」同一套规则，D17）：断开期间屏幕可能变了。
- **休眠**：手机锁屏休眠后 Wi-Fi 会断断续续，可能每隔几十秒从 usbmuxd 里消失一次，连上时还会点亮屏幕。HID 媒体流开着时手机不自动锁屏（现在就是这样），有人在用时不受影响。只经 Wi-Fi 的手机消失时：状态写「手机经 Wi-Fi 连不上（可能锁屏休眠了）」；离线通知照旧在 10 分钟后发，文字说明是 Wi-Fi；巡检不因为它时有时无反复拆、建会话（消失 3 轮以内保留会话的空壳，同列设备出错的规则）。
- **持久化**：`state.json` 加 `wifi_udids`（`serde(default)`，旧文件照常读；旧版本忽略它）。

### 5.3 命令、协议、显示

- `iphone-control wifi on [UDID]`：通过 USB 读取目标设备的系统版本并确认使用原生后端。设备必须已配对且已开启开发者模式。在手机上打开 `EnableWifiConnections`，把 UDID 加进 `wifi_udids`。手机拒绝写入时提示在 Finder 里勾选「在 Wi-Fi 网络中显示此 iPhone」。
- `iphone-control wifi off [UDID]`：从 `wifi_udids` 去掉（手机不在也能做），手机在 USB 上时顺带把开关关掉。正在经 Wi-Fi 控制它时马上断开。
- `iphone-control wifi`：列出每台打开了 Wi-Fi 控制的手机、现在看不看得到、经哪条线。
- 协议（向后兼容，D10、D12）：新请求 `Wifi { udid, on }`、`WifiList`；`Snapshot` 加可选字段 `link`（`usb`/`wifi`）、`handoff`（正在换线）；`ListDevices` 的结构化数据每项加 `links`。旧客户端忽略新字段。MCP 的 `iphone_list_devices` 默认保留原来的逐行输出；传入 `links: true` 可获取各设备的连接线路。
- `status`、`devices`、控制台标明线路：`经 Wi-Fi`、`USB（Wi-Fi 也可用）`。
- `doctor`：只经 Wi-Fi 连着时「USB 上没有手机」不算错误；另查 `wifi_udids` 里的手机：usbmuxd 列没列出网络项、手机上的开关、TLS 校验是否通过、保活是否正常。usbmuxd 长时间列不出一台确实在网的手机时，提示用户可以重启 usbmuxd（守护进程不替用户重启，D5）。
- `setup`：最后一步可以选「拔线后也想控制吗？」（默认选是），选是就做 `wifi on`。

### 5.4 控制台

- iOS 27 的画面本来就经守护进程（`ScreenStream`），Wi-Fi 上不用改。换线时守护进程结束旧的流，页面按现有逻辑重连，新流先发关键帧。
- 换线期间（`handoff`）页面显示「正在换到 Wi-Fi / USB」，不发触摸：HID 的 `down` 在旧连接上、`move`/`up` 到了新连接上不成立。守护进程这边也拒绝：触摸序列记下开始时的连接编号，编号变了的 `move`/`up` 一律丢掉，页面重新按下。
- 低版本 MJPEG 画面（`/stream`、本机编码的 `/video`）已改为向守护进程要（`MjpegStream`，`crates/ictl-daemon/src/mjpeg.rs`），viewer 不再自己连手机。守护进程在 USB 上通过 usbmuxd 连接 9100，无线 WDA 的启动受 4.2 节限制。

### 5.5 iOS 17～26（已实现，D20）

- 低于 iOS 27（或 `ICTL_IOS_BACKEND=wda`）一律经 WDA。Wi-Fi 上：经隧道挂开发者镜像，后台启动 WDA 时 `USE_IP` 设为这条隧道的服务器地址（4.2）；`DeviceTransport::for_device` 在 Wi-Fi 上走 `Route::Tunnel`，就绪检查、之后的请求和控制台的 MJPEG 画面都经它。
- 这条隧道在 Wi-Fi 上留着（`g.tunnel`），WDA 要经它连；USB 上用完就关。设备断开、换线时随设备一起拆掉。
- 换线（USB ↔ Wi-Fi）或隧道重建后地址变了：接管记录对不上，WDA 在新地址上重新启动（10～60 秒）。换线期间工具调用退到 HID 的那条路，在低版本上不存在，所以低版本换线期间读屏、点击都会失败。
- 自动重签在 Wi-Fi 上也做（`can_auto_resign`）：一直经 Wi-Fi 的 WDA 设备否则 7 天后描述文件过期。安装走 lockdown 的 installation_proxy，Wi-Fi 上超时放宽到 30 分钟；无线安装期间插回 USB，守护进程等安装结束后再换线。
- `wifi on` 对 iOS 17 及以上的设备都可以开（`require_wifi_capable`），`setup` 也对 WDA 设备问「拔线后也想控制吗」。

## 6. 对 Agent 和用户可见的差别

- 经 Wi-Fi 时每一步都比 USB 慢，建会话、截图、读界面尤其明显；画面帧率随网络波动。工具结果不变，`iphone_status` 写明经 Wi-Fi。
- 换线那几秒内的操作失败，Agent 照常看一次屏幕再继续。
- 手机锁屏休眠时可能连不上；按一下电源键或插线即可。
- 第一次配对、打开开发者模式、显示开发者模式开关仍要接线。

## 7. 不改的

- 有命名实例时，每个守护进程固定一台设备（D11、D19）。该设备离线后保留归属，等待同一设备恢复。
- 守护进程独占设备（D2）：Wi-Fi 上的隧道、HID 会话同样只有守护进程一个持有者。
- 使用系统的 usbmuxd，不重启它（D5）。
- 自动解锁的规则（D8）不变；Wi-Fi 上要 4.1 的 TLS 校验在才允许。

## 8. 分阶段与验收

### 8.0 真机探针（`debug wifi`，feature `debug-cmds`）

用 `cargo run -p iphone-control --features debug-cmds -- debug wifi --help` 查看探针参数。仅运行 `debug wifi` 会列出端点。指定已配对的 `--udid` 和 `--link usb|wifi` 可测试选定线路。真机验收矩阵包含iPhone 15 Pro Max（iOS 27.x）、iPhone 18 Pro Max（iOS 27.2.x）、iPad mini 5（iPadOS 26.7.x）；主机：macOS 27。记录：

1. `EnableWifiConnections` 能否经 USB lockdown 写入、立即生效。
2. usbmuxd 列出网络项要多久；拔线后、插线后多久变化。
3. 经网络项建 CoreDeviceProxy 隧道，读树、HID 点击、截图、HEVC 画面都通；各自耗时和 USB 对比。
4. 打上 TLS 校验补丁后，USB 和 Wi-Fi 上手机出示的证书公钥都和 `DeviceCertificate` 一致；换一张证书被拒绝。
5. 本进程的连接靠 usbmuxd 的保活就够，不用自己再开。
6. WDA 设 `USE_IP=127.0.0.1` 时 USB 上照常可用、局域网访问不到 8100/9100；设成隧道地址时经隧道可用。
7. Wi-Fi 隧道里挂开发者镜像，默认 MTU 和 1280 各试一次。

2026-11-26 实测，主机为 macOS 26.6.2，手机为 iPhone 14（iOS 27.0.1）。

| 项目 | 结果 |
|---|---|
| USB 基线 | 配对 TLS 通过，读回 `EnableWifiConnections=true`。MCP 读到了时钟 App 的秒表控件。两次从请求 HEVC 画面到收到首个关键帧分别耗时 1.705 秒和 1.463 秒。 |
| 第一次拔线 | 以 usbmuxd 的 USB 项消失为起点，1.52 秒后守护进程报告正在换线，35.85 秒后报告离线。配置的等待窗口为 30 秒，状态在巡检时更新。期间 usbmuxd 没有列出这台手机的网络端点，尚未测到无线就绪或首帧。 |
| 插回 USB | 从重新枚举到 USB 设备至守护进程报告就绪约 0.78 秒（每 250 毫秒采样）。拔线前建立的 MCP 会话再次成功读取界面。 |
| 无线发现排查 | Finder 的「接入 Wi-Fi 时显示此 iPhone」起初未勾选，当时手机上已读到 `EnableWifiConnections=true`。在 Finder 勾选并应用后，两端 Wi-Fi 名称一致，但用各自 IPv4 掩码核对，地址分属不同子网。与配对记录匹配的 Bonjour 服务只出现在两个 USB 网络接口，Mac 的无线接口未发现该服务。 |
| 启用 Finder 后再次拔线 | 15:44:17 守护进程报告连接中断，15:44:52 转为离线。至 15:45:21，usbmuxd 仍未列出目标端点。拔线后采样期间未发现无线 lockdown 的 Bonjour 服务。Xcode 仍识别这台已配对的设备，隧道状态为 `unavailable`。未进入无线 TLS 握手或读屏阶段。 |

2026-11-28 在同一台 iPhone 14（iOS 27.0.1）上复测。usbmuxd 只列出目标手机的网络端点，配对 TLS 和 CoreDeviceProxy/RSD 隧道建立成功。以 1280 MTU 实测，从发起截图到收到 PNG 耗时 1.12 秒；同一条隧道空闲 20 秒后再次截图耗时 0.66 秒。原生 AX 读取成功。调试探针单次请求 HEVC 关键帧时出现 15 秒超时，使用与控制台相同的周期性请求方式后，约 1.69 秒收到 72,608 字节的关键帧。本次使用设备层探针，WDA、MCP 换线和点击仍待独立真机验证。

**原型记录。** 以下强制 WDA 的真机结果来自增加无线代码身份检查之前的构建，D20 恢复的就是这条路。

2026-11-29 在同一台 iPhone 14（iOS 27.0.1）上，分别运行默认原生后端和 `ICTL_IOS_BACKEND=wda`。用独立的守护进程经 USB 执行 `wifi on`。拔线后 usbmuxd 只列出该机的网络端点。

| 项目 | 真机结果 |
|---|---|
| 原生 USB → Wi-Fi | USB 上的 MCP 先读到时钟的四个标签。USB 端点消失时网络端点已在，2.89 秒后守护进程经 Wi-Fi 就绪。从请求画面算起，USB 和 Wi-Fi 的首个 HEVC 关键帧分别耗时 1.46 秒和 1.54 秒。同一 MCP 会话经 Wi-Fi 点击「秒表」，读回确认选中项从「世界时钟」切到「秒表」。 |
| 原生 Wi-Fi → USB | 在 Wi-Fi 上从零启动秒表，读到「停止」按钮。USB 端点重新出现后 0.77 秒就绪，同一 MCP 会话经 USB 停止秒表并复位，读回零值。另一个横跨两次换线的 MCP 会话在插回后也读到了时钟界面和 HEVC 关键帧。 |
| 原生设备层探针 | 指定 Wi-Fi 端点，核对时钟前台进程和标签坐标，HID 点击「世界时钟」后 0.98 秒通过 AX 确认选中项变化。将探针调为与控制台相同的 250 毫秒关键帧请求间隔后，重新构建的 `debug wifi --link wifi` 在 1.34 秒收到截图，在 1.46 秒收到 18,252 字节的 HEVC 关键帧。 |
| WDA 无线控制 | 原有描述文件过期。用现有开发身份重签仓库指定的 Appium v16.15.3 构建并安装后，WDA 在 USB 上就绪，拔线后又在 Wi-Fi 上就绪。无线 MCP 读出时钟的四个标签，点击后确认「秒表」切到「世界时钟」。经守护进程的 MJPEG 接口 0.24 秒收到完整的 85,397 字节 JPEG。 |
| WDA Wi-Fi → USB | USB 端点重新出现后 3.08 秒就绪。无线连接时建立的 MCP 会话在 USB 上继续读出时钟标签。经 USB 请求 MJPEG，0.06 秒收到完整的 78,296 字节 JPEG。 |
| WDA 监听范围 | 无线 WDA 正常运行时，从 Mac 对 usbmuxd 公布的手机网络地址建立 TCP 连接。配对服务端口 62078 可达，WDA 8100 和 MJPEG 9100 都返回连接被拒绝。 |

本次 WDA 测量使用 iOS 27 强制 WDA 模式，iOS 17～26 设备仍待实测。

#### 多步任务耗时与成功率（2026-11-29）

同一台 iPhone 14（iOS 27.0.1）分别使用原生和 WDA 后端。每种后端、每条线路各跑两项任务，每项 10 次，共 80 次，包含 1,123 次 MCP 调用。USB 组先跑，随后物理拔线运行 Wi-Fi 组。无线测试期间 usbmuxd 始终只列出该机的网络端点。两种任务交替执行，每次开始前核对设备、线路和后端就绪状态。USB 完成 38/40，Wi-Fi 完成 39/40。

- **搜城市**。从世界时钟打开城市选择器，输入「东京」，独立读回结果行，接收截图，关闭搜索并取消添加，确认回到世界时钟。常规路径 13 次 MCP 调用。
- **跨 App 操作秒表**。切到设置并核对前台，回到时钟，从零启动秒表，读到「停止」控件并接收截图，停止、复位、读回零值，再回到世界时钟。常规路径 15 次 MCP 调用。

成功率以整项任务为单位。耗时为成功轮次从第一次 MCP 请求到最后一次界面回读的墙钟时间。P90 采用最近秩法。仅统计正式任务，试跑和失败后的现场恢复不计时。动作未重发，城市选择器关闭后最多读三次确认。以下为脚本驱动的已连接设备测量，不含模型推理和初次连接时间。

| 任务 | 后端 | USB 成功 | Wi-Fi 成功 | USB P50 / P90 | Wi-Fi P50 / P90 | Wi-Fi P50 增幅 |
|---|---|---:|---:|---:|---:|---:|
| 世界时钟搜城市 | iOS 27 原生 | 9/10 | 10/10 | 13.67 / 14.09 秒 | 16.68 / 17.15 秒 | +22% |
| 世界时钟搜城市 | WDA | 9/10 | 9/10 | 17.53 / 17.99 秒 | 19.50 / 22.75 秒 | +11% |
| 跨 App 操作秒表 | iOS 27 原生 | 10/10 | 10/10 | 9.73 / 10.24 秒 | 12.94 / 13.13 秒 | +33% |
| 跨 App 操作秒表 | WDA | 10/10 | 10/10 | 8.39 / 8.62 秒 | 11.33 / 11.37 秒 | +35% |

三次失败都发生在搜城市。USB 的 WDA 第 2 轮中途切到 Wi-Fi，本轮按起始线路计为失败。USB 的原生第 5 轮关闭选择器后没读回时钟标签，随后检查发现另一款 App 在前台。Wi-Fi 的 WDA 第 4 轮输入调用返回成功，下一次读界面没有找到匹配的城市结果行。当时没有额外采样，无法确定是输入未生效还是结果尚未显示。

原生输入「东京」的中位耗时从 USB 的 3.06 秒增至 Wi-Fi 的 4.95 秒。原生从时钟切到设置从 1.31 秒增至 2.27 秒，WDA 的同一步从 0.94 秒增至 1.89 秒。WDA 无线秒表有一轮耗时 21.19 秒，其中复位调用占 10.73 秒，该轮最终读回了零值。每格只有 10 轮，这组成功率用于比较本机本次表现。

另外在 USB 保持连接时交替运行只读的 `debug wifi` 探针，每次指定 USB 或 Wi-Fi 端点，并核对网络端点的接口为 Mac 的 Wi-Fi 接口。配对服务查询、建隧道、截图、AX 和 HEVC 首帧整套检查两条线路均为 8/8。整套检查的中位耗时为 USB 3.43 秒、Wi-Fi 5.70 秒。这 16 次独立测量不计入上面的任务样本。

#### 多实例回归（合入上游 `ddc2719` 后）

在隔离目录中启动默认实例和一个命名实例，各自运行本次构建的守护进程，分别固定一台模拟设备。通过测试用 usbmuxd 发布 USB 和 Wi-Fi 端点，经 CLI 与实例 socket 读取结果。两台设备同时在线时都优先使用 USB。默认实例的设备拔线、无线消失、插回三个阶段，命名实例始终保留原设备和 USB 线路。两边均忽略未授权的第三台无线设备。默认实例对命名实例设备的撤权请求被拒绝，命名实例可在设备离线时撤权，重启该实例后授权仍已撤销，只公布无线端点时再次启用也会被拒绝。Chrome 测试通过模拟守护进程切换线路，验证同一控制台页面在两次换线后都重新收到 MJPEG 帧，页面保持打开。上面的真机测试在合入上游之前完成。iOS 17～26 尚未进行真机测试。

### 8.1 安全前提（可以先发，和 Wi-Fi 无关）

- [x] idevice TLS 校验补丁 + 测试；USB 全部回归通过（已在自维护 fork `Derrors/idevice` 落地，现状见 [THIRD_PARTY.md](../../THIRD_PARTY.md)）。
- [x] 后台启动 WDA 带 `USE_IP=127.0.0.1`（已在 #180 完成，手机连 Wi-Fi 时局域网访问 8100/9100 被拒）。

### 8.2 第一版：macOS、iOS 27

- `ictl-device` 的 `Link`/`Endpoint`/`watch_endpoints`、`wifi_connections`；守护进程的合并、换线、等待窗口、`wifi_udids`；`wifi` 命令、协议字段、`status`/`devices`/`doctor`/控制台的显示；触摸序列绑定连接编号。
- 单测：同一台的 USB 项和网络项合并；没打开 Wi-Fi 控制的网络项被忽略；USB 断开后等待窗口内不换到另一台；插回 USB 换回；编号变化的触摸被丢掉；旧 `state.json` 照常读。
- 真机验收（`docs/dev/regression-cases.md` 加用例）：打开秒表 App → 拔线 → 同一个 MCP 会话点「开始」→ 控制台看到计时 → 插线 → 点「停止」。记录三段耗时：拔线到看到网络项、到就绪、到控制台第一帧。另测：换线中拖动、Wi-Fi 断网时不接管旁边插着线的另一台、锁屏休眠后再操作、`wifi off`。

### 8.3 第二版：iOS 17～26、控制台 MJPEG（已实现，D20）

- WDA 经隧道（5.5）、`MjpegStream`（5.4）。真机：iPad mini 5 上同样的拔线、插线回归（见回归清单 #301）。

2026-12-03 实测，主机 Debian 12（守护进程自己发现手机，8.4），iPad mini 5（iPadOS 26.7.3，WDA，192.168.10.14）：

| 项目 | 结果 |
|---|---|
| `wifi on` | 经 USB 打开成功；守护进程随即在局域网里找到它并开始保活 |
| 拔线 | 发现拔线后 4.8 秒在隧道地址（`fd99:9bbd:7edc::1`）上后台启动 WDA，约 7 秒「就绪 · 经 Wi-Fi」；接管记录 `loopback: false`、`tunnel_address` 为该地址 |
| 经 Wi-Fi 操作 | 打开时钟、读界面、点「启动」、截图都正常；锁屏后自动解锁 22.7 秒 |
| 局域网访问 | 从主机连 iPad 局域网地址：8100、9100 被拒，62078 可连 |
| 插回 | 发现 USB 后 5.4 秒在回环上重新启动 WDA，约 7 秒就绪；经 USB 停止、复位秒表并读回 |

2026-12-03 晚复测（0.3.5 之后的 main `0d4e05e`，同一台 iPad mini 5，主机 Debian 12，守护进程自己发现）：

| 项目 | 结果 |
|---|---|
| 拔线 | 发现拔线后约 13 秒「就绪 · 经 Wi-Fi」（WDA 在隧道地址上重新启动） |
| 控制台画面 | 经 Wi-Fi 出画面（H.264，由主机 ffmpeg 从 MJPEG 转码）；拉 MJPEG 流约 10～13 帧/秒、每帧 110～160 KB（全分辨率）；点击生效后约 0.3 秒画面变化 |
| 经 Wi-Fi 重签 | `resign --force` 共 22 秒（签名加经 Wi-Fi 安装），WDA 重启约 9 秒，没有弹「Enable UI Automation」；控制台画面不刷新页面自己恢复 |
| 控制台点击 | 点一下约 0.8～1.1 秒才执行完（USB 约 0.6 秒），见下面的耗时对照 |

同一组 17 种工具调用各 3 轮（`iphone_status`、Home、启动 App、读界面、按名字点、截图、`wait_for`、`scroll_collect` 等），USB 与 Wi-Fi 对照（USB 那组在 #251 之前测，按 Home 的两项不能直接比）：

| | USB | Wi-Fi |
|---|---:|---:|
| 一轮（各调用中位数相加） | 22.5 秒 | 36.0 秒（+60%） |
| `GET /source` 单次中位 | 0.33 秒 | 0.44 秒 |
| `POST /actions` 单次中位 | 0.52 秒 | 0.65 秒 |
| `GET /wda/activeAppInfo` 单次中位 | 0.16 秒 | 0.31 秒 |
| `locked`、`orientation`、`rotation`、`appium/settings` 单次中位 | 0.01～0.02 秒 | 0.08～0.11 秒 |

每个 WDA 请求在 Wi-Fi 上大约固定多出 70～150 毫秒，与请求大小无关；每个请求都要经隧道新建一条 TCP 连接。小请求在 USB 上几乎不花时间但次数最多（每次调用 3～5 个，控制台每点一下 4 个），Wi-Fi 上多出的时间约一半来自它们。

还没测：iPhone 强制 WDA 走 Wi-Fi。

### 8.4 守护进程自己发现、自己保活（Linux 已实现）

系统 usbmuxd 不列网络设备时（Linux），守护进程自己找手机（`crates/ictl-device/src/discovery.rs`）。由 `ICTL_WIFI_DISCOVERY` 决定：`auto`（默认）在 Linux 上是 `self`，在 macOS 上是 `usbmuxd`。macOS 默认不变，因为同一台主机对同一台手机只应有一个保活，而 macOS 的 usbmuxd 已经在保活。

- **发现**：每个守护进程持有独立的 `Discovery` 实例（非进程级全局单例），用 mdns-sd（纯 Rust，不依赖 avahi）浏览 `_apple-mobdev2._tcp`，只监听不发布。只认 `wifi_udids` 里、在本实例范围内、没被封（4.1）、不归别的实例的手机：每台手机只有一个守护进程给它保活。按 TXT 的 `identifier` 和 `authTag` 认（`idevice::mdns::txt_record_matches`，用配对记录的 `HostID`）；iOS 26.4 以前按实例名里的 Wi-Fi MAC。广播只决定去试哪个地址，认证仍靠 4.1 的 TLS 校验。多地址拨号遵循 **RFC 8305 Happy Eyeballs**（`HAPPY_EYEBALLS_DELAY = 1.2s` 交错发起双栈尝试，避开正常机 300–800 ms 完整探活期间的重复心跳；遇到 `ECONNREFUSED` 等快失败立即切下一候选，单目标上限 4 并发；IPv4 优先，其次可路由 IPv6，最后带网卡编号的链路本地地址），避免失效旧地址拖慢连接。
- **保活**：每台手机一个任务，经和其他连接相同的固定公钥 TLS 打开 `com.apple.mobile.heartbeat`，**完成首次 Marco/Polo 心跳交互后**才把这台手机记为可达（避免半开连接误上线）：`list_endpoints` 把它列成 Wi-Fi 端点，连接编号从 `0x70000000` 起，每次接入一个新的，守护进程据此认出重新接入。保活断了立刻撤下端点，所有断连原因（含 `SleepyTime`、超时、连接被关）统一按 2 秒起翻倍、最多 30 秒退避，手机重新广播 mDNS 时立刻唤醒试连；`LostReason` 用于结构化诊断（`Report::last_reason` 与多候选失败优先级汇总），遇到 `IdentityFailed` 时触发重读配对记录并清除旧可达记录。
- **不依赖 usbmuxd**：Debian 的 udev 规则在拔掉最后一台苹果设备时让 usbmuxd 退出（`usbmuxd -x`）。所以配对记录在内存里缓存（先问 usbmuxd，它不在时直接读 `/var/lib/lockdown/<UDID>.plist`），这些手机的 `Device` 用缓存的记录（`Transport`），不再问 usbmuxd；有发现在运行时，连不上 usbmuxd（套接字不在或被拒）算「USB 上没有设备」而不是出错。守护进程重启时 usbmuxd 不在、配对记录又读不到（权限）的话，要插一次线。
- **`doctor`**：usbmuxd 没在运行时说明不影响 Wi-Fi；手机没接上时说出是没在局域网里看到（同一子网、AP 隔离、容器要 `--network host`）还是看到了连不上，以及上次的错误。

2026-12-02 实测，主机 Debian 12（`enp1s0-ovs` 192.168.10.100/24），iPhone 15 Pro Max（iOS 27.2.1，192.168.10.31），另插着一台 iPad 让 usbmuxd 先不退出。先用 netmuxd（shim 模式）验证过同一条路，之后换成守护进程自己发现：

| 项目 | 结果 |
|---|---|
| 守护进程启动 | 0.7 秒内经 Wi-Fi 找到手机并开始保活，状态「USB（Wi-Fi 也可用）」；`doctor` 经这个端点 TLS ✓ |
| 拔 iPhone | 守护进程发现拔线后 2.6 秒「经 Wi-Fi」就绪；经 Wi-Fi 启动时钟、开始秒表，读回在走 |
| 再拔 iPad，usbmuxd 退出 | 一直「就绪 · 经 Wi-Fi」；经 Wi-Fi 停止秒表并读回；`doctor` 新建的配对 TLS 会话通过 |
| 两台都插回 | udev 拉起 usbmuxd；iPhone 的 USB 端点出现后 0.5 秒换回 USB |

2026-12-03 晚在 iPad mini 5（iPadOS 26.7.3，WDA）上补测保活断开与恢复（守护进程自己发现）：

| 项目 | 结果 |
|---|---|
| 锁屏 20 分钟（拔线、只经 Wi-Fi、正在控制它） | 保活没断：守护进程约每 10 秒查一次 WDA 健康（`/status`、`activeAppInfo`、`rotation`，20 分钟 405 个请求），Wi-Fi 没机会休眠。随时可用，代价是锁屏放着也不省电 |
| 锁屏 20 分钟（只剩保活，控制的是另一台） | 保活也没断，手机一直在网上；插线充电时同样不休眠。真正的休眠路径仍没测到 |
| 在 iPad 上关掉无线局域网 2 分钟再打开 | 关掉后约 3 秒保活报 `heartbeat timeout`；2 秒后开始重试，每轮依次试 IPv4、可路由 IPv6、链路本地 IPv6（链路本地每次等满 10 秒），一轮约 23 秒，轮与轮之间等 2→4→8→16 秒（`backoff`）；约 35 秒后守护进程报「手机离线」。打开 Wi-Fi 后收到 mDNS 广播 0.9 秒内重新保活（不等退避），约 14 秒后 WDA 在新隧道上重启、「就绪 · 经 Wi-Fi」，经 MCP 读界面正常 |

还没测：真正的锁屏休眠（只剩保活且不充电时仍未休眠）、长时间运行、iOS 26.4 以前按 MAC 认、macOS 上 `ICTL_WIFI_DISCOVERY=self` 和 usbmuxd 的保活是否冲突。可改进：重试时链路本地 IPv6 地址每次等满 10 秒，一轮被拉长；关 Wi-Fi 时状态写「可能锁屏休眠了」，原因不一定是休眠。

### 8.5 阶段 5A / 5B 无线链路与会话复用演进（2026-12）

- **用户态隧道关闭预检与半关闭（阶段 5A，`jktcp v0.1.8-3` + `idevice v0.1.68-7`）**：
  - `Tunnel::is_closed()` 包装 `jktcp::AdapterHandle::is_closed()`，`Daemon::ensure_tunnel()` 在复用缓存隧道前先预检底层驱动状态，已退出即调用 `drop_tunnel` 丢弃重建；
  - `jktcp::StreamHandle::poll_shutdown` 实现真实 TCP 半关闭（`FinWait1`/`FinWait2`，写半关闭后仍可读对端响应与 FIN），供 Wi-Fi WDA `hyper` 链路使用（**2026-12-11/12 已在 iPhone 纯 Wi-Fi 与 iPad 纯 Wi-Fi WDA 全量回归验证通过，0 WARN/ERROR/异常 RST**）；
  - `idevice` 合并 plist 4 字节头与正文单次写出、将 HTTP/2 16 KiB 读缓冲移至堆并对 usbmuxd `read_plist` 设 16 MiB 限额。
- **Wi-Fi Lockdown 热会话复用（阶段 5B，`ictl-device/src/kept.rs`）**：
  - `Kept::lockdown` 保持 120 秒已认证配对 TLS lockdown 会话，Wi-Fi 下的 `info`（`info_wifi_on`，400 ms 热尝试）、`wifi_connections`、`passcode_locked` 及各 lockdown 服务均复用同一条 lockdown TLS 会话；其中服务启动分两阶段执行——先对热 `StartService` RPC 限时 1 s，拿到 `(port, ssl)` 后立即归还健康 lockdown 会话，再独立建立服务端口 TCP 连接与服务配对 TLS 握手，防止慢服务 TLS（如 `com.apple.webinspector`）误触发重连与重复 `StartService`；
  - 错误按三类处理：`KeepAndFail`（健康设备态拒绝如 `PasswordProtected`/`InvalidService`，保留会话不重试）、`DropAndFail`（`UnencryptedNetworkService`/`DeviceIdentityVerification`/`InvalidHostID` 等安全或配对错误，立即丢弃并报错不重试；服务阶段出现此类错误时同样清空热槽）、`DropAndRetry`（半开超时/EOF/`SessionInactive` 等，丢旧重连一次）；
  - `Device::disconnect_wifi()` 在关断 `NetworkSession` 后立即 `clear_kept()` 清空热槽；`heartbeat()`（发现保活）与 `set_wifi_connections()`（USB 写）保持独立不入槽。
  - **真机状态**：2026-12-11/12 已在 iPhone（iOS 27.2.1，USB 与纯 Wi-Fi，含静置 >2 分钟超 `KEEP_FOR` 自动重建）及 iPad（iPadOS 26.7.3，USB 与纯 Wi-Fi）全量回归通过。
- **Wi-Fi MTU 实验（2026-12-11 已完成，结论维持默认 `1280`）**：
  - 在 iPhone16,2（iOS 27.2.1）纯 Wi-Fi 下依次对照实测 MTU `1280`（前）→ `4096` → `8192` → `16000` → `1280`（后逆序复照）：四档 `run.py --repeat 3` 均 `51/51` 0 错 0 WARN；`run.py` 中位总耗时（逆序复照 `16.88 s` vs `8192` `16.86 s` / `16000` `17.57 s`）、设置页 AX 走树 8 次中位（`229.7–250.3 ms`）及 HEVC 动态流（`32.4–40.5 fps`）均无实质收益，仅全屏 PNG 截图快约 `45–50 ms`（`392–402 ms → 345–355 ms`）；且未覆盖重启后高 MTU 上传大块 DDI 镜像的风险。基于实测数据，Wi-Fi 隧道维持默认 MTU `1280`。

### 8.6 以后

- 不用线的首次配对（iOS 27 起）与跨网段评估：Remote Pairing 配对记录和 B 路隧道，隧道外的服务改走 RSD shim，发现手机这一层可以沿用 8.4；完整协议调研、接入设计细节与收益/决策评估见 [RemotePairing 技术调研与接入评估](remote-pairing-research.md)。

## 9. 风险与待确认

| 风险 / 问题 | 影响 | 对策 |
|---|---|---|
| 经网络 lockdown 开 CoreDeviceProxy 在某些 iOS 版本上失败 | 第一版走不通 | 8.0 第 3 条；不通就改走 B 路建隧道（隧道以上不变），配对记录经 USB 建 |
| usbmuxd 的保活不覆盖本进程的连接 | 服务开了就被关 | 8.0 第 5 条；不够就守护进程自己开一个保活（每台手机一个，会话期间一直开着） |
| WDA 只听回环时 USB 上连不上 | 8.1 的修复不能直接上 | 8.0 第 6 条；不行就改听隧道地址，USB 上也经隧道连 WDA |
| 手机锁屏休眠时 Wi-Fi 时有时无 | 状态来回变、操作偶尔失败 | 5.2 的「休眠」规则；文字提示按电源键或插线 |
| usbmuxd 断过一次后很久不再列出这台手机 | Wi-Fi 上长时间离线 | `doctor` 识别并提示重启 usbmuxd；自己发现时（8.4）不受影响 |
| 大块数据经 Wi-Fi 隧道卡住 | 挂镜像、安装失败 | Wi-Fi 上当前默认 MTU 1280（8.0 第 7 条）；2026-12-11 MTU 1280/4096/8192/16000 对照实验确认高 MTU 对日常操作无实质收益，维持默认 1280 |
| idevice / jktcp fork 维护 | 需避免无序分叉 | 按 [D25](../decisions.md#d25自维护-forkidevicejktcp-及按需-apple-codesign服务本项目不向上游提-pr并裁剪-vendorapple-codesign2026-12-09) 直接服务本项目、不向上游提 PR，严控改动范围并全部登记在 [THIRD_PARTY.md](../../THIRD_PARTY.md) |
| Wi-Fi 慢 | Agent 每步更久 | 不是功能问题；`status` 写明线路，文档说明；阶段 5B 已引入 lockdown 热会话复用并在 iPhone/iPad 纯 Wi-Fi 真机验证通过 |
