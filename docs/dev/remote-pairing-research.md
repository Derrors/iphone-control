# RemotePairing（`remotepairingdeviced`）技术调研与接入评估

> 局域网免线配对已接入。当前使用方法和实测范围见[免线配对指南](remote-pairing.md)。下文保留调研时的候选方案和阶段结论。

> **调研日期**：2026-12-12  
> **调研范围**：Apple RemotePairing / `remotepairingdeviced` 协议栈原理、版本演进、开源生态现状，将其接入 `iphone-control` 作为**免数据线首次配对**与**跨网段 / VPN 控机**方案（B 路）的架构设计细节，以及引入收益与是否值得投入的决策分析。  
> **关联文档**：[Wi-Fi 控制设计](wifi.md)、[iOS 27 原生控制](ios27-native.md)、[架构](../architecture.md)、[关键决策](../decisions.md)（D1、D3、D11、D19、D20、D25、D26）。

---

## 核心结论（TL;DR）

1. **RemotePairing 是 Apple CoreDevice（iOS 17+）体系的新一代配对与隧道认证协议**，设备端由系统守护进程 `remotepairingdeviced` 提供，macOS 主机端对应 `remotepairingd` 与私有框架 `RemotePairing.framework`。它用现代密码学（SRP-6a + X25519 + Ed25519 + ChaCha20-Poly1305）完成认证，并通过 **TLS 1.2 PSK + CDTunnel** 建立加密三层（IPv6）开发者隧道，承载全部 RSD / RemoteXPC 服务。
2. **iOS 27 带来了质变：设备主动发起的免线无线配对**。主机广播 `_remotepairing-pairable-host._tcp`，用户在 iPhone「设置 → 隐私与安全性 → 开发者模式 → Remote Device Pairing」输入 6 位码即可完成首次配对，不再需要插 USB 线、`usbmuxd` 或 `EnableWifiConnections`。
3. **底层协议代码已现成**：本项目维护的 fork `Derrors/idevice` 已经完整包含 `remote_pairing` 模块（客户端 `RemotePairingClient`、iOS 27 无线被配对端 `PairableHost`、纯 Rust `tls_psk`、`CdTunnel` 及 19 个 `*.shim.remote` 服务）。
4. **对 `iphone-control` 的定位建议**：**不替代**已经历 5A/5B 全量回归的现有 USB / Wi-Fi A 路（lockdown + `CoreDeviceProxy`），而是作为可选 **B 路传输**接入，精准补齐两个空白场景：**iOS 27+ 真·免线首次配对**与**经 Tailscale / WireGuard / 三层内网路由跨网段控机**。
5. **落地前有 3 个必须先跨过的硬门槛**：
   - **安全加固缺口**：实查 `idevice` 源码发现，`RpPairingFile` 当前未保存手机长期 Ed25519 公钥，`validate_pairing` 在 Pair-Verify M2 也未校验手机签名，存在局域网/跨网段 MITM 风险，接入前必须在 `Derrors/idevice` 补齐双向认证；
   - **锁屏检测缺口**：脱离 lockdown 后，原生与 WDA 依赖的 `PasswordProtected` 锁屏查询没有现成的直接替代（需先做真机探针确认 RSD / MobileGestalt / AX 替代方案）；
   - **跨网段网络前提**：`createListener` 会动态分配高位 TCP 端口，因此跨网段要求三层端口全通（如 Tailscale/WireGuard），**不支持只转发单个固定端口的公网 NAT**。
6. **是否值得现在引入（详见第三部分）**：**建议先做低成本的「阶段 0 真机探针 + 安全验证」，但暂不立刻全面接入生产主线**。现有 A 路 + 远程 HTTPS MCP 已覆盖绝大多数用户场景，立刻维护双传输栈的长期测试与安全成本高于短期增量收益；一旦触发特定信号（如苹果收紧网络 lockdown、免线成为高频刚需，或探针证实锁屏检测存在干净解法），再以**「仅面向 iOS 27+ 原生后端」**的收窄范围切入，性价比最高。
7. **实测后修订（见第四部分 4.3 与第五部分 5.6–5.8）**：后续真机探针与加固已补齐第 5 条中的两项门槛——① `Derrors/idevice#13`（tag `v0.1.68-8`，已合入主仓 `Cargo.lock`）完成了双向 Ed25519 验签与原生 TLS-PSK 加固；② 隧道内 `com.apple.mobile.lockdown.remote.trusted` 在 A 路与 B 路上均可直接读取 `PasswordProtected` 等键，锁屏检测缺口已闭合；③ 确认 A/B 路隧道暴露完全一致的 RSD 服务集，且 Wi-Fi 隧道 ~50 ms 底噪已定位为 iOS 外层 Nagle × Linux 40 ms 延迟 ACK 死锁（Linux 修复已于 `Derrors/idevice#14` / `v0.1.68-9` / `#381` 落地，压低至 ~10.1–11.7 ms；macOS 已于 5.7 节第 5 小节真机复测，确认默认 `delayed_ack=3` 不存在该死锁，无需额外修补）；跨网段端口动态化仍限制纯静态 IP 直连。5.8 节评估后，「把隧道外 lockdown 服务统一迁入隧道」**暂不实施**（单独做收益很小，还会让诊断通道失去独立性），详见 [D28](../decisions.md)；B 路保留为后续 iOS 27+ 可选免线无线路线，真正接入时按 5.8 节用「服务双来源」方式复用上层代码。

---

## 第一部分：RemotePairing 与 `remotepairingdeviced` 技术原理

### 1.1 定位与进程架构

在 iOS 17 之前，电脑与 iPhone 之间完全依赖传统 `lockdownd`（TCP 62078）+ `usbmuxd` 体系：配对基于 X.509 证书，开发者服务通过 `StartService` 逐个拉起。

从 iOS 17 起，苹果将调试、安装、截图、HID、无障碍、媒体流等核心开发者能力迁移至 **CoreDevice + RemoteXPC（HTTP/2）+ RSD（Remote Service Discovery）**，并强制要求受信任服务必须运行在一条**加密的 L3 IPv6 开发者隧道（CDTunnel）**之内。

在这一体系里，RemotePairing 负责「找到设备 → 验证身份 → 协商隧道」：

| 侧 | 核心进程 / 组件 | 职责 |
|---|---|---|
| **iOS / iPadOS / tvOS 设备端** | `remotepairingdeviced` | 监听局域网 `_remotepairing._tcp` 端口；通过 USB lockdown 服务 `com.apple.dt.remotepairingdeviced.lockdown` 与 RSD 服务 `com.apple.internal.dt.coredevice.untrusted.tunnelservice` 暴露控制信道；执行 SRP/X25519/Ed25519 认证；动态拉起 TLS-PSK 隧道监听端口 |
| **macOS 主机端** | `remotepairingd`、`remoted`、`/Library/Apple/System/Library/PrivateFrameworks/RemotePairing.framework` | 发现、配对并维护 CoreDevice 信任隧道，为 Xcode、`devicectl`、Device Hub 提供统一设备连接 |

### 1.2 四层协议栈详解

结合 `Derrors/idevice` 的现行实现（`idevice/src/remote_pairing/`）与社区逆向规范，RemotePairing 的完整交互如下：

```text
主机（Host / Controller）                                   iPhone（remotepairingdeviced）
  │                                                                   │
  │  [1. 发现层]                                                      │
  │  ◀──── mDNS _remotepairing._tcp (TXT: identifier, authTag) ────── │  (已配对设备广播)
  │  ──── mDNS _remotepairing-pairable-host._tcp (iOS 27 免线配对) ──▶ │  (角色反转，手机主动连)
  │                                                                   │
  │  [2. 控制信道建立: TCP + "RPPairing" + u16_len + JSON 信封]       │
  │  ──── handshake (attemptPairVerify=true, wireProtocolVersion) ──▶ │
  │  ◀──── handshake response (peerDeviceInfo, deviceOptions) ─────── │
  │                                                                   │
  │  [3A. 首次配对 Pair-Setup M1–M6 (若未配对)]                       │
  │  ◀──▶ SRP-6a (G_3072, SHA-512, user="Pair-Setup", PIN/000000) ──▶ │
  │  ◀──▶ ChaCha20-Poly1305 (PS-Msg05/06) 交换 Ed25519 公钥/签名/OPACK │
  │                                                                   │
  │  [3B. 复连验证 Pair-Verify M1–M4 (已配对)]                        │
  │  ──── M1: 临时 X25519 公钥 ─────────────────────────────────────▶ │
  │  ◀──── M2: 设备 X25519 公钥 + EncryptedData(设备 Ed25519 签名) ── │  ※ 必须校验！
  │  ──── M3: EncryptedData(主机 identifier + Ed25519 签名) ────────▶ │
  │  ◀──── M4: 验证通过; 派生控制信道密钥 Client/ServerEncrypt-main ─ │
  │                                                                   │
  │  [4. 协商并建立加密隧道 (streamEncrypted RPC → TLS-PSK → CDTunnel)]│
  │  ──── createListener(key=shared_secret, transport="tcp") ───────▶ │
  │  ◀──── { port: <动态高位端口> } ───────────────────────────────── │
  │                                                                   │
  │  ════ 新建 TCP 连 <device_ip>:<port> ════════════════════════════ │
  │  ◀──▶ TLS 1.2 PSK (PSK=shared_secret, AES256-CBC-SHA384) ───────▶ │
  │  ──── "CDTunnel" + len + {"type":"clientHandshakeRequest","mtu"} ▶│
  │  ◀──── clientAddress(IPv6), serverAddress(IPv6), mtu, rsdPort ─── │
  │  ════ 裸 IPv6 包收发 (jktcp 用户态 TCP 栈) → RSD 握手 ═══════════ │
```

#### ① 发现层（mDNS / Bonjour）
- **`_remotepairing._tcp`**：设备监听并广播（常见默认端口如 `49152`）。TXT 记录携带 `identifier`（UUID）与 6 字节 Base64 编码的 `authTag`。主机利用配对时保存的 16 字节 `altIRK` 计算 `authTag = reverse(SipHash-2-4(key = altIRK, msg = service_identifier)_LE[0..6])`（取 8 字节小端输出的前 6 字节反序），以此在不暴露固定设备标识的情况下认出已配对设备（区别于传统 lockdown `_apple-mobdev2._tcp` 使用的 `HMAC-SHA256(HKDF-SHA512(HostID), identifier)` 前 8 字节）。
- **`_remotepairing-manual-pairing._tcp`**：tvOS 等手动配对专用入口，仅支持配对操作，不支持 `createListener` 开隧道；配完后需重连 `_remotepairing._tcp`。
- **`_remotepairing-pairable-host._tcp`**（**iOS 27 新增**）：角色反转模式。电脑作为 responder（`PairableHost`）监听随机 TCP 端口并发布 mDNS 记录（含 `name`、`identifier`、`authTag`、`model`、`flags=1`、`ver=26`、`minVer=17`）；用户在手机「设置 → 隐私与安全性 → 开发者模式 → Remote Device Pairing」点击该主机，手机主动连向电脑并驱动 SRP-6a 配对，输入电脑端生成的 6 位随机数 PIN 即可建立双向信任。

#### ② 控制信道帧封装
同一套状态机可承载在两种底层传输上：
- **TCP 直连（Wi-Fi `_remotepairing._tcp` / USB lockdown `com.apple.dt.remotepairingdeviced.lockdown`）**：`b"RPPairing"`（9 字节魔数）+ `u16` 大端长度 + JSON `ControlChannelMessageEnvelope`，包含 `originatedBy`（`"host"` 或 responder 侧 `"device"`）、单调递增 `sequenceNumber`，以及 `message.plain._0` 或 `message.streamEncrypted._0`（Base64 密文）。
- **USB `remoted` / `CoreDeviceProxy` 的 `com.apple.internal.dt.coredevice.untrusted.tunnelservice`**：跑在 HTTP/2 RemoteXPC 上，外层封装 `mangledTypeName: "RemotePairing.ControlChannelMessageEnvelope"`，字节负载直接走 XPC Data 而不做 Base64。

#### ③ 配对与认证密码学（HAP TLV8 风格）
- **首次配对（Pair-Setup，M1–M6，`setupManualPairing`）**：
  - M1–M4 执行 **SRP-6a**（RFC 5054 3072-bit 素数群 `G_3072` + SHA-512，用户名固定 `"Pair-Setup"`，口令为 6 位 PIN；经 USB 信任通道或弹窗点「信任」时用 `"000000"`），双方互验 Proof 后得到会话密钥 `K`。
  - M5–M6 用 `HKDF-SHA512(K, salt="Pair-Setup-Encrypt-Salt", info="Pair-Setup-Encrypt-Info")` 派生 32 字节密钥，以 **ChaCha20-Poly1305**（12 字节 nonce `\0\0\0\0PS-Msg05` / `\0\0\0\0PS-Msg06`，空 AAD）加密交换双方的 `Identifier`、长期 **Ed25519 公钥（LTPK）**、Ed25519 签名，以及 **OPACK** 编码的 `Info` 字典（含 `altIRK`、`accountID`、`remotepairing_udid`、`model`、`name` 等）。
- **复连认证（Pair-Verify，M1–M4，`verifyManualPairing`）**：
  - M1–M2 交换临时 **X25519** 公钥完成 ECDH，得到 32 字节 `shared_secret`。
  - 用 `HKDF-SHA512(shared_secret, salt="Pair-Verify-Encrypt-Salt", info="Pair-Verify-Encrypt-Info")` 派生密钥，以 ChaCha20-Poly1305 分别在 M2（nonce `\0\0\0\0PV-Msg02`）和 M3（nonce `\0\0\0\0PV-Msg03`）加密发送双方 `Identifier` 与长期 Ed25519 签名（签名输入为 `own_x25519_pub || own_identifier || peer_x25519_pub`）。
  - M4 确认后，用 `HKDF-SHA512(shared_secret)` 分别以 info `ClientEncrypt-main` / `ServerEncrypt-main` 派生控制信道双向 ChaCha20-Poly1305 密钥，后续加密消息使用 8 字节小端递增序号 + 4 字节零作为 nonce。

#### ④ 加密隧道建立（TLS 1.2 PSK + CDTunnel）
1. 主机通过已加密的控制信道发起 `createListener` RPC，传入 `key = Base64(shared_secret)` 与 `transportProtocolType = "tcp"`。
2. 设备临时绑定一个高位 TCP 端口并返回端口号。
3. 主机连接该端口，进行无证书的 **TLS 1.2 PSK** 握手（RFC 4279，PSK 直接取 `shared_secret`，iOS 优先选用 `TLS_PSK_WITH_AES_256_CBC_SHA384` `0x00AF`，回退 `TLS_PSK_WITH_AES_128_CBC_SHA` `0x008C`）。
4. 在 TLS-PSK 流上发送 `b"CDTunnel"` + `u16` 大端长度 + JSON `{"type": "clientHandshakeRequest", "mtu": <N>}`，设备回包给出虚拟点对点 IPv6 地址（`clientParameters.address`、`serverAddress`）、协商后 `mtu` 以及 `serverRSDPort`。
5. 此后 TLS 应用数据直接承载裸 IPv6 分组，接入用户态 TCP 栈 `jktcp`（免 root、不建系统 TUN 网卡），连接 `[serverAddress]:serverRSDPort` 完成 RSD 握手，即可透明访问所有 CoreDevice 与 `*.shim.remote` 服务。

### 1.3 版本演进（iOS 17.0 → 17.4 → 27）

| 版本节点 | 协议与连接机制变化 |
|---|---|
| **iOS 17.0 – 17.3** | 引入 CoreDevice + RemotePairing。USB 需经虚拟以太网接口发现 `_remoted._tcp` 并走 `untrusted.tunnelservice`（初期支持 QUIC / TLS-PSK）；无线配对主要面向 tvOS、visionOS、Corellium |
| **iOS 17.4 – 26.x** | 引入 lockdown 服务 **`com.apple.internal.devicecompute.CoreDeviceProxy`**，直接经传统 lockdown TLS 建立 `CDTunnel`，无需虚拟网卡，成为第三方工具主流路径（也是本项目当前 USB + Wi-Fi A 路基础） |
| **iOS 27.0+** | 配合 Xcode Device Hub 引入**设备主动发起无线配对**（`_remotepairing-pairable-host._tcp`，手机端「Remote Device Pairing / Paired Macs」输入 6 位码），首次配对不再强依赖 USB 线 |

### 1.4 两种无线方案对比（A 路 vs B 路）

| 维度 | A 路：网络 lockdown + `CoreDeviceProxy`（本项目当前方案） | B 路：RemotePairing（`remotepairingdeviced`） |
|---|---|---|
| **首次配对** | 必须插 USB 线配对并写入 `EnableWifiConnections=true` | **iOS 27+ 完全免线**（手机端输 6 位 PIN）；iOS 17–26 可经 USB `com.apple.dt.remotepairingdeviced.lockdown` 免弹窗导出配对文件 |
| **局域网发现** | `_apple-mobdev2._tcp`（62078） | `_remotepairing._tcp`（配对时主机广播 `_remotepairing-pairable-host._tcp`） |
| **信任凭据** | 传统 lockdown X.509 证书（`/var/lib/lockdown` 或 macOS `/var/db/lockdown`） | 独立 `RpPairingFile`（Ed25519 密钥对 + 对端公钥 + `altIRK`） |
| **隧道加密** | 固定公钥校验的 lockdown TLS | Pair-Verify 协商密钥 → **TLS 1.2 PSK** |
| **保活机制** | 必须单连接持有 `com.apple.mobile.heartbeat`（Marco/Polo），断连 ~10 s 全服务回收 | 不依赖 lockdown `heartbeat`；依赖控制信道与隧道自身活性 |
| **老 lockdown 服务** | 直接走网络 lockdown（已有 120 s 热会话复用） | 无外层 lockdown，必须走隧道内 RSD `*.shim.remote` |
| **跨网段 / VPN** | 强依赖局域网组播与 lockdown 网络策略 | 纯 TCP 协议，只要三层路由全端口可达即可跨网段（需跳过 mDNS 指定目标地址） |

### 1.5 开源生态现状

- **`idevice`（Rust，含本项目 fork `Derrors/idevice`）**：已实现 `RemotePairingClient`、`PairableHost`（iOS 27 免线配对）、纯 Rust `tls_psk`（无 OpenSSL 依赖）、`CdTunnel`、`RemotePairingLockdownService`、OPACK 编解码、`authTag` 校验以及 19 个 `*.shim.remote` 服务，并自带 `pair_host`、`pair_rsd_ios`、`rppairing`、`remotepairing_lockdown` 等示例工具。
- **`pymobiledevice3`（Python）**：最早系统性逆向并实现 RemotePairing、`tunneld` 与无 root `--userspace` 隧道的工具集。
- **`go-ios`（Go）**：在 `ios/tunnel` 包中实现了 `setupManualPairing` 与 TUN 隧道。
- **`remote-device`（npm）**：基于 iOS 27 Device Hub 无线配对（Remote Device Pairing + 6 位码）打造的零依赖 CLI，面向 Coding Agent 实现免 Xcode、免数据线驱动真机。

---

## 第二部分：把 RemotePairing 接入 `iphone-control` 的设计评估（免线 / 跨网段方案）

### 2.1 目标定位与边界（做什么 / 不做什么）

**定位**：将 RemotePairing 定位为 `iphone-control` 的 **B 路传输选项**，与现有 USB + Wi-Fi A 路（lockdown + `CoreDeviceProxy`）并存而非取代。

| 场景 | 是否纳入目标 | 说明 |
|---|---|---|
| **iOS 27+ 真·免线首次配对** | **做** | 主机广播 `_remotepairing-pairable-host._tcp`，用户在手机设置里输 6 位码完成配对；无需插 USB 线、不依赖 `usbmuxd` 和 `EnableWifiConnections` |
| **跨网段 / VPN（Tailscale / WireGuard / 跨 VLAN）直连控机** | **做** | 允许为已配对设备登记显式目标地址（IP / MagicDNS + 端口），跳过 mDNS 组播直接走 TCP 连接与隧道 |
| **iOS 17–26 经 USB 生成 RP 配对文件后跨网段使用** | **可选支持** | 通过 `com.apple.dt.remotepairingdeviced.lockdown` 静默导出 `RpPairingFile`，让旧系统也能受益于跨网段 B 路（需真机确认 iPadOS 26 行为） |
| **替代现有 USB 或已配对的同局域网 Wi-Fi A 路** | **不做** | 现有 A 路已经过 5A/5B 全量回归，且可直接访问 lockdown 全功能；同一设备同时具备 USB / A 路 / B 路时，默认优先级 `USB > Wi-Fi A 路 > RemotePairing B 路`（允许单设备配置优先 B 路） |
| **免线打开「开发者模式」开关** | **做不到（系统限制）** | iOS 安全模型决定首次开启开发者模式仍需用户在手机端操作（旧版需 USB `reveal_developer_mode` 显示开关）；iOS 27 无线配对入口本身也在「开发者模式」菜单下 |
| **仅映射单个固定端口的公网 NAT 穿透** | **不支持** | `createListener` 每次返回的隧道端口为设备动态分配的高位端口，单端口端口转发必然在建隧道阶段失败 |

### 2.2 安全设计与 `Derrors/idevice` 必须补齐的加固项（硬前提）

延续 [D3](../decisions.md#d3wda-不在本机监听端口) 与 [wifi.md 第 4.1 节](wifi.md)「网络上绝不裸信未验证对端」的原则——跨网段场景下流量会经过更多网络节点，认证要求不能低于现有 Wi-Fi A 路。

#### 加固项 1：补齐 Pair-Verify 双向认证（阻断局域网/跨网段 MITM）

**现状缺口（实查 `Derrors/idevice` 源码确认）**：
- `idevice/src/remote_pairing/rp_pairing_file.rs` 的 `RpPairingFile` 仅保存了主机的 `e_private_key` / `e_public_key`、`identifier` 和 `alt_irk`，**没有保存手机的长期 Ed25519 公钥（`peer_public_key`）与 `peer_identifier`**；
- `peer_device.rs` 的 `parse_peer_device_from_tlv` 在 Pair-Setup 阶段只提取了 TLV `Info`（`0x11`），**忽略了手机返回的 `Identifier`（`0x01`）、`PublicKey`（`0x03`）和 `Signature`（`0x0a`）**；
- `mod.rs` 的 `RemotePairingClient::validate_pairing` 收到 M2 后，直接取出 `PublicKey`（临时 X25519 公钥）算出 `shared_secret` 并签发 M3，**完全没有解密和验证 M2 的 `EncryptedData`（`0x05`）里的手机长期 Ed25519 签名**。

这意味着若直接使用上游实现，同网段或路由路径上的主动攻击者可以在 M2 注入伪造 X25519 公钥、冒充手机套取后续隧道流量（含自动解锁密码与输入文本）。

**加固方案（在 `Derrors/idevice` fork 内完成，遵循 D25）**：
1. **扩展 `RpPairingFile`**：新增必填字段 `peer_public_key: VerifyingKey`（32 字节 Ed25519 公钥）与 `peer_identifier: String`（可选同步存 `peer_udid` / `peer_name` / `peer_model`）；旧格式无 `peer_public_key` 的文件在无线连接时一律拒绝并要求重新配对。`Debug` 实现继续对私钥和 `alt_irk` 脱敏。
2. **Pair-Setup 验签与落盘**：
   - 客户端主动配对（M6 解密后）与 `PairableHost` 设备主动配对（M5 解密后），提取对端 TLV 的 `Identifier`、`PublicKey`、`Signature`；
   - 按 HAP 规范派生 `AccessoryX` / `ControllerX`（`HKDF-SHA512(session_key, "Pair-Setup-{Accessory|Controller}-Sign-Salt/Info")`），用 `PublicKey` 验证 `Signature(X || Identifier || PublicKey)`；验签通过后才将 `peer_public_key` 与 `peer_identifier` 写入 `RpPairingFile`。
3. **Pair-Verify M2 强制验签**：
   - 收到 M2 后，先用 `Pair-Verify-Encrypt` 密钥和 nonce `\0\0\0\0PV-Msg02` 解密 `EncryptedData`；
   - 校验 `Identifier == pairing_file.peer_identifier`，并用固定 `pairing_file.peer_public_key` 校验 `Signature(device_x25519_pub || peer_identifier || client_x25519_pub)`；
   - 任一步失败立刻终止握手（**绝不发送 M3，绝不将其 `shared_secret` 用作 TLS-PSK**），向上映射为 `DeviceError::IdentityVerification`，触发守护进程现有的 `wifi_blocked` 熔断逻辑并推送告警，不自动重配。

#### 加固项 2：审计并加固纯 Rust `tls_psk.rs` 与 `CdTunnel`
- 核查 `idevice/src/remote_pairing/tls_psk.rs` 的 TLS 1.2 CBC 记录解密：MAC 比较需使用常量时间（`subtle`），避免 padding/MAC 时序侧信道；补齐单次读写上限与边界校验，防止恶意畸形 record 导致大内存分配或死等；
- 实测 TLS-PSK 隧道在高吞吐下（如 4K 截图 / 挂载大块 DDI 镜像）是否存在类似 `CoreDeviceProxy` 8192 字节读取停滞的问题；无线/跨网段场景沿用现有实测结论，**强制限制 CDTunnel 请求 MTU 为 `1280`**；
- `CdTunnel` 握手后沿用 `ictl-device` 现有检查：校验 `serverAddress` 必须为合法单播 IPv6（非未指定、非组播、非回环、非 IPv4-mapped），防止恶意服务端下发回环地址诱使 `jktcp` / 守护进程误连。

#### 加固项 3：凭据与主机身份持久化
延续 `ictl-daemon/src/config.rs` 的安全约定（秘密只落文件、不进环境变量、目录 `0700` / 文件 `0600`、跨实例共享放在 `root` 数据目录）：
- `<root>/remote-pairing/host.json`：持久化本机作为 `PairableHost` 的长期身份（固定 `identifier`、`alt_irk`、`name`、`model`），保证重启后已配对手机仍能通过 mDNS `authTag` 认出这台电脑；
- `<root>/remote-pairing/peers/<UDID>.plist`：每台设备的 `RpPairingFile`（含固定 `peer_public_key`、`peer_identifier`、`alt_irk`）；
- **多实例防冲突（D11、D19）**：同一台手机在跨实例间沿用 `<root>/devices/<UDID>.lease` 设备租约；非持有租约的实例不向该手机发起 `createListener` 建隧道，避免互踢。

---

### 2.3 隧道外服务的完整迁移审计（核心工程量）

当前 `iphone-control` 在隧道之外直接通过 lockdown 完成的服务一共有 11 项（见 `crates/ictl-device/src/lib.rs` 与 `kept.rs`）。切换到纯 RemotePairing B 路后**没有外层 lockdown 通道**，每一项能力的去向必须明确：

| 序号 | 当前能力（`ictl-device` 方法） | 当前走法 | B 路（纯 RemotePairing）映射方案 | 现状与缺口等级 |
|---|---|---|---|---|
| 1 | 屏幕元素树 / 点击按键 / 截图 / 剪贴板 / HEVC 视频流 / 启动结束 App / iOS 27 DDI（`cryptexd`） / WDA 经隧道通信 | 隧道内 RSD / CoreDevice | **完全不变**，只要 `Device::open_tunnel()` 返回同一 `Tunnel`，全部零改动复用 | **无缺口** |
| 2 | 屏幕方向 `interface_rotation` | lockdown `springboardservices` | 走 `com.apple.springboardservices.shim.remote`（`idevice` 已有）或 iOS 27 `com.apple.coredevice.devicecontrol` | **低**（`idevice` 已有 shim，需封装在 `Tunnel` 上并保活复用） |
| 3 | App 列表 / 安装 / 卸载（`list_apps` / `install` / `uninstall`） | lockdown `installation_proxy` + `afc` | 走 `com.apple.mobile.installation_proxy.shim.remote` + `com.apple.afc.shim.remote`（`idevice` 已有） | **低**（注意 `install_package` 需增加支持 `RsdProvider` 的变体） |
| 4 | 描述文件查询 `installed_profiles` | lockdown `misagent` | 走 `com.apple.misagent.shim.remote`（`idevice` 已有） | **低** |
| 5 | 开发者模式状态查询 `developer_mode_enabled` | lockdown `amfi` | 走 `com.apple.amfi.lockdown.shim.remote`（`idevice` 已有） | **低**（显示开关 `reveal_developer_mode` 本就限定 USB） |
| 6 | 实时统一日志 `log_stream` | lockdown `os_trace_relay` | 走 `com.apple.os_trace_relay.shim.remote`（`idevice` 已有） | **低** |
| 7 | 崩溃报告拉取 `crash_reports` / `crash_report` | lockdown `crashreportmover` + `crashreportcopymobile` | 拉取走 `com.apple.crashreportcopymobile.shim.remote`（`idevice` 已有）；`crashreportmover` 在 RSD 下是否有 shim **待真机验证**（无则跳过 flush，原实现注释即标注 `only a hint`） | **中低** |
| 8 | iOS 17–18 旧版 DDI 查询/挂载（`legacy_ddi_mounted` / `mount_legacy_ddi`） | lockdown `mobile_image_mounter` + `UniqueChipID` | 走 `com.apple.mobile.mobile_image_mounter.shim.remote`（`idevice` 已有），ECID 从 `RsdHandshake.properties["UniqueChipID"]` 读取（**待真机验证**） | **中**（iOS 27+ 不受影响） |
| 9 | Web Inspector `web_inspector` | lockdown `com.apple.webinspector` | iOS RSD 存在 `com.apple.webinspector.shim.remote`；`ictl-webinspector` 已抽离 `WebInspector::open_stream(stream)`，只需经 RSD check-in 连该 shim | **中**（需补 RSD 连接器并真机验证是否裸流免二次 TLS） |
| 10 | 设备基础信息 `Device::info`（名称、型号、版本） | lockdown `GetValue` | 建隧道前用 `RpPairingFile` 缓存的 `name`/`model`/`udid`；隧道握手后从 `RsdHandshake.properties` 读取 `ProductType`、`OSVersion`/`ProductVersion`、`DeviceName` 刷新（**需真机核对字段名**） | **中** |
| 11 | **锁屏状态查询 `passcode_locked`（`PasswordProtected`）** | lockdown `GetValue("PasswordProtected")` | **最大技术不确定点**：原生自动解锁、`lock_screen` 确认及 WDA 锁屏判定（#373）均依赖此值。纯 B 路下需真机验证 3 条候选路线的可行性（详见下文 2.4 节） | **高（必须先做真机探针）** |

> **关键发现**：`ictl-device` 中真正会卡住「纯 B 路与现有功能 100% 对等」的并不是协议栈本身，而是 **第 11 项（锁屏检测）** 与 **第 9 项（`webinspector.shim.remote` 实测）**。

---

### 2.4 关键难点剖析与应对方案

#### 难点 A：无 lockdown 时的锁屏状态检测（`passcode_locked`）
在当前设计中，每次自动解锁、操作前判锁、以及 `lock_screen` 确认是否真的锁上，都依赖 `Device::passcode_locked()`（响应 <30 ms，且不打扰屏幕状态）。在纯 B 路下有 3 条候选替代方案，需要通过**真机探针**定夺：

1. **候选 1：查 `RsdHandshake.properties` / RemotePairing `handshake.peerDeviceInfo.deviceKVSData` / `diagnostics_relay.shim.remote`**
   - 核查设备在锁屏 vs 解锁状态下，以上三者是否暴露实时锁屏标志（注意区分 MobileGestalt 的 `PasswordProtected`——在 iOS 上它常代表「是否设置了锁屏密码」而非「当前是否处于锁定态」，切忌直接套用）。
2. **候选 2：通过隧道内 `remoteAXService` 判锁屏**
   - 现有 `ax` 已经证明 `remoteAXService` 在锁屏时可工作（见 [wda-dependency-research.md](wda-dependency-research.md) 第 5 节）。缺点是：冷读比 lockdown 慢（~0.2–0.9 s），且若当前开着 HID 媒体流，iOS 会对 AX 隐藏锁屏界面（见 `crates/ictl-daemon/src/tools/native/unlock.rs:49-53`），需要先关 HID 再读。
3. **候选 3：分层回退（务实方案）**
   - 如果真机证实纯 RemotePairing 在**锁屏状态下根本无法新建隧道**（例如 `createListener` 返回被拒），那么「已建好的长隧道保持不断 + 靠已有服务/AX 探活判锁屏」就是天然路径；如果锁屏态可以建隧道但没有轻量锁屏标志，则在纯 B 路下把 `passcode_locked` 退化为隧道内轻量探测（或显式标注自动解锁/锁屏检测的延迟代价）。

#### 难点 B：控制信道与隧道的生命周期耦合
在 `RemotePairing` 协议里，主机先开一条控制信道 TCP（`RemotePairingClient`），调用 `createListener` 后再开第二条 TCP 走 TLS-PSK + `CDTunnel`。需要真机验证：
- 控制信道关闭后，`remotepairingdeviced` 是否会立刻拆除对应的隧道？
- 若会拆除，则 `Tunnel` 必须**共同持有**该 `RemotePairingClient` 控制连接（并开启 TCP keepalive）；一旦控制信道或 `jktcp` 任意一方退出，`Tunnel::is_closed()` 立即返回 `true`，触发守护进程 `ensure_tunnel` 丢弃重建。
- 反之，若控制信道可在隧道生命周期内持续保活，还能复用这条控制信道做轻量心跳检测，替代 lockdown 的 `heartbeat`。

#### 难点 C：跨网段组网拓扑与动态端口约束

RemotePairing 协议本身不绑定链路层，但**建隧道分两步连接两个不同端口**，直接决定了哪些跨网段拓扑能跑通：

| 跨网段拓扑 | 首包端口（如 49152） | `createListener` 动态高位端口 | 可行性 | 备注 |
|---|---|---|---|---|
| **Tailscale / WireGuard（手机直装客户端，或手机同局域网部署 Subnet Router）** | 可达 | **全部可达** | **推荐（完全可行）** | 三层 IP 直通，无需端口映射；需注意 iPhone 息屏后 VPN 休眠重连 |
| **企业/家庭跨 VLAN 三层路由（无 NAT 限制）** | 可达 | **全部可达** | **完全可行** | 防火墙需放通主机到手机网段的高位 TCP 端口 |
| **公网路由器单端口映射（只映 49152）** | 可达 | **不可达（被 NAT 挡住）** | **不可行** | `doctor` 必须明确识别「控制信道通、动态端口不通」并给出提示 |
| **同网段部署 `iphone-control` + 远程 HTTPS/Token MCP & 控制台** | — | — | **现已可用** | 见下方 ROI 对比 |

---

### 2.5 分层架构落点（贴合现有 crate 边界）

整体改动严格限制在 `ictl-types`、`ictl-device`、`ictl-daemon` 与 CLI 入口，**不破坏 `ictl-ui`、`ictl-tasks`、`ictl-imaging`、`ictl-wda`、`ictl-webinspector` 的上层契约**。

#### 1. `ictl-types`（纯值类型）
- `Link` 枚举评估：
  - 方案 1：扩展 `Link` 增加 `Remote`（序列化 `"remote"`，展示 `"Remote"` / `"远程"`），让 `status`、控制台和事件日志清晰区分「局域网 Wi-Fi A 路」与「RemotePairing / 跨网段 B 路」；
  - 方案 2（更保守）：`Link` 保持 `Usb | Wifi`，另增可选字段 `transport` 仅用于 `status` / `doctor` 诊断。
  - **推荐方案 1**（符合 D26 不背负过度历史兼容包袱的风格，同时便于多路优先级与跨网段提示文案分流）。

#### 2. `ictl-device`（设备传输与发现抽象）
- **Endpoint 扩展**（`crates/ictl-device/src/endpoint.rs`）：
  ```rust
  pub enum EndpointTransport {
      Usb,
      WifiLockdown(SocketAddr),
      RemotePairing {
          addr: SocketAddr,
          /// true = 用户显式登记的跨网段/直连地址；false = 局域网 mDNS 发现
          direct: bool,
      },
  }
  ```
- **Device 内部传输抽象**（`crates/ictl-device/src/lib.rs`）：
  将当前写死 `Arc<Transport>`（仅支持 `UsbmuxdProvider` + `Kept`）重构为内部 `enum DeviceTransport`：
  - `Lockdown(Arc<LockdownTransport>)`：完整保留现有 USB + Wi-Fi A 路及 5B 热会话复用逻辑，**零行为改动**；
  - `RemotePairing(Arc<RpTransport>)`：持有目标 `SocketAddr`、`RpPairingFile`、设备信息缓存与可选保活控制句柄；`open_tunnel()` 走 `RemotePairingClient::validate_pairing`（含 M2 验签）→ `create_tcp_listener()` → `connect_tls_psk_tunnel_native()` → 强制 MTU `1280` → `jktcp::Adapter` → `RsdHandshake`，最终返回**与 A 路完全一致的 `Tunnel` 结构体**。
- **把 RSD shim 服务挂到 `Tunnel`（或 `Device` 自动路由）**：
  - 当 `Device` 为 `Lockdown` 时，继续沿用热 lockdown 会话（零回归）；
  - 当 `Device` 为 `RemotePairing` 时，将 `interface_rotation`、`list_apps`、`install`、`uninstall`、`installed_profiles`、`developer_mode_enabled`、`crash_reports`、`log_stream`、`web_inspector` 自动路由至当前 `Tunnel` 内的 `*.shim.remote`；其中 `SpringBoardServicesClient` 同样可复用短生命周期缓存，减少每次触摸前的往返。
- **新增模块**：
  - `crates/ictl-device/src/rp_pair.rs`：封装 iOS 27 `PairableHost` 无线配对（mDNS 广播 `_remotepairing-pairable-host._tcp` + 回调输出 6 位 PIN + 落盘加固版 `RpPairingFile`）及可选的 USB 静默导出（`RemotePairingLockdownService`）。
  - `crates/ictl-device/src/rp_discovery.rs`：
    - **局域网模式**：复用 `mdns_sd::ServiceDaemon` 浏览 `_remotepairing._tcp.local.`，按 `PeerDevice::validate_auth_tag(alt_irk, identifier, auth_tag)` 匹配已授权设备；
    - **跨网段直连模式**：按配置的静态地址（支持 IP、域名 / Tailscale MagicDNS）执行周期性探活（Happy Eyeballs 拨号，指数退避 `2s → 30s`，超时上限受控）；为避免未授权连接，**只对 `RpPairingFile` 存在且已启用的 UDID 发起探活**。

#### 3. `ictl-daemon` 与 CLI / 控制台
- **持久化状态**（`<root>/remote-pairing/` 与 `state.json`）：
  - 主机身份：`<root>/remote-pairing/host.json`（权限 `0600`）；
  - 配对文件：`<root>/remote-pairing/peers/<UDID>.plist`（权限 `0600`）；
  - 设备登记表（写入 `state.json` 或 `<root>/remote-pairing/targets.json`）：
    ```json
    {
      "udid": "00008130-00AA00AA00AA00AA",
      "enabled": true,
      "discovery": "lan",
      "direct_address": "100.64.0.12:49152",
      "prefer_over_wifi_lockdown": false
    }
    ```
- **线路切换与优先级**（`supervise.rs` / `devices.rs`）：
  - 合并端点时遵循 `USB > Wi-Fi A 路（lockdown） > RemotePairing（局域网） > RemotePairing（跨网段直连）`（允许通过 `prefer_over_wifi_lockdown` 覆盖 A/B 顺序，方便调试和纯免线用户）；
  - 拔插线切换复用现有 `ICTL_WIFI_HANDOFF_SECS`（默认 30 s）防抖，不误切其他手机（D11）。
- **CLI 命令面草案**：
  - `iphone-control remote pair [--name <显示名>]`：开启 iOS 27 免线配对监听，终端打印 6 位 PIN 与操作指引，配对完成后自动启用该设备 B 路；
  - `iphone-control remote pair --usb`（可选）：经 USB 静默生成 RP 配对文件；
  - `iphone-control remote set-address <UDID> <HOST[:PORT]>` / `clear-address <UDID>`：配置或清除跨网段直连地址（默认端口 `49152`）；
  - `iphone-control remote off <UDID>` / `unpair <UDID>` / `list`：停用、删除配对凭据、查看状态；
  - `iphone-control doctor`：针对 B 路输出结构化诊断——区分「mDNS 未见广播」「直连控制端口不可达（查 VPN/防火墙）」「控制信道已认证但 `createListener` 动态端口超时（典型单端口转发问题）」「Pair-Verify 手机身份校验失败」。
- **跨网段弱网适配**：
  - 当链路为 `RemotePairing(direct = true)` 时，隧道 MTU 锁定 `1280`，控制台视频流默认起手采用 `LOW_BANDWIDTH_BITRATE`（已有码率参数化支持），各 RPC 超时按 Wi-Fi 档位或适度放宽。

---

### 2.6 正式开发前的真机验证清单（Spike Gate）

在改动主仓架构前，应先用 `Derrors/idevice` 的工具加少量探针在真机（iPhone iOS 27.2.1 + iPad iPadOS 26.7.3）跑完以下 **8 项前置验证**，任何一项结论改变都直接影响设计：

| # | 验证项 | 关注的问题 | 预期产出 |
|---|---|---|---|
| 1 | **iOS 27 `pair_host` 免线首次配对** | 在未插 USB 线、未做 lockdown 配对的前提下，手机「设置 → 开发者模式 → Remote Device Pairing」能否发现 Linux 主机广播的 `_remotepairing-pairable-host._tcp` 并凭 6 位码配对成功 | 确认 Linux `mdns-sd` 广播兼容性、TXT 字段要求与配对体验 |
| 2 | **Pair-Setup M5/M6 & Pair-Verify M2 实包抓包** | 实测手机在 Pair-Setup 返回的 Ed25519 `PublicKey` / `Signature` 格式，以及 Pair-Verify M2 `EncryptedData`（`\0\0\0\0PV-Msg02`）的精确签名原文 | 拿到字节级实测样本，支撑 `Derrors/idevice` 双向验签单测与真机验证 |
| 3 | **控制信道与隧道生命周期关系** | 建好 TLS-PSK + `CDTunnel` 后，主动关闭 `RemotePairingClient` 控制 TCP 连接，观察隧道和其上的 `remoteAXService` / HID 是否立即断开 | 决定 `Tunnel` 是否必须持有控制信道以及保活方案 |
| 4 | **锁屏态下的行为与锁屏检测替代** | ① 手机锁屏（AFU）时，经 RemotePairing 能否完成 Pair-Verify + `createListener` 建隧道？② `RsdHandshake.properties`、`deviceKVSData`、`diagnostics_relay.shim.remote`（MobileGestalt）、`remoteAXService` 在锁屏/解锁下分别返回什么？ | **拍板 `passcode_locked` 替代方案**（最高优先级） |
| 5 | **全套 `*.shim.remote` 实测** | 经 RemotePairing 隧道逐一调用 `springboardservices`、`installation_proxy`、`afc`、`misagent`、`amfi`、`os_trace_relay`、`crashreportcopymobile`、**`com.apple.webinspector.shim.remote`**，以及查 `crashreportmover` 是否存在 shim | 核实是否所有非 lockdown 缺口都可闭合，确认 `webinspector` 经 RSD 是否免二次 TLS |
| 6 | **TLS-PSK 吞吐与大块写入稳定性** | 在 MTU `1280` 下连续跑高分辨率截图、`run.py` 回归与大文件（WDA / DDI）上传，观察是否出现类似 `CoreDeviceProxy` 8192 字节停滞或 `tls_psk.rs` 异常断连 | 确认纯 Rust `tls_psk.rs` 的生产可用性 |
| 7 | **跨网段（Tailscale）端到端实测** | 手机走 Tailscale 或独立子网，主机跳过 mDNS 按固定 IP:49152 直连，完成建隧道、AX 读树、HID 点击、HEVC 画面流，并测手机息屏 10 分钟后恢复 | 验证跨网段真实延迟、息屏行为与动态端口连通性 |
| 8 | **macOS 共存性验证** | macOS 开着 Finder / Xcode 时，本进程发起 RemotePairing 连接是否与系统 `remotepairingd` 抢连接或互相踢下线 | 补入 [macos-verification.md](macos-verification.md) |

---

### 2.7 分阶段实施路线图

| 阶段 | 内容 | 交付与准出标准 |
|---|---|---|
| **阶段 0：安全加固与真机探针** | 在 `Derrors/idevice` 实现 `RpPairingFile` 持久化 `peer_public_key` + Pair-Setup 验签 + Pair-Verify M2 验签 + `tls_psk.rs` 常量时间 MAC 审计；完成第 2.6 节 8 项真机验证 | 双向认证单测 + 真机正反例通过；锁屏检测方案定稿 |
| **阶段 1：B 路设备层与 RSD shim 补齐** | `ictl-device` 拆分 `DeviceTransport`（`Lockdown` / `RemotePairing`），打通隧道内 `*.shim.remote`（含 `ictl-webinspector` RSD 接入） | 同一份 `scenarios.py` 经 B 路隧道在 iPhone（iOS 27）全量通过 |
| **阶段 2：iOS 27 免线首次配对与局域网发现** | 落地 `remote pair`（`PairableHost`）、`_remotepairing._tcp` mDNS 发现与 `authTag` 过滤、`host.json` / `peers/<UDID>.plist` 持久化、`doctor` 诊断 | 全程不插 USB 线完成 iPhone 配对并经 MCP 控制 |
| **阶段 3：跨网段显式直连与弱网调优** | 落地 `remote set-address`、跨网段退避探活、弱网默认低码率、`doctor` 动态端口诊断 | 经 Tailscale 跨网段完成回归与断网恢复验证 |

---

## 第三部分：引入收益评估与决策分析（是否值得引入？）

在技术可行之外，决定是否投入研发的核心问题有两个：**它到底能为 `iphone-control` 带来多少不可替代的真实收益？** 以及 **这些收益是否配得上它的开发与长期维护成本？**

### 3.1 引入后能带来的真实收益（逐项拆解）

#### 收益 1：大幅降低 iOS 27+ 新用户的首次上手门槛（核心产品收益）
当前 Quick Start（见 [README.md](../../README.md)）要求用户：**找一根带数据传输功能的 USB 线 +（Linux 上）安装 `usbmuxd` + 插线配对 + 跑 `wifi on` + 拔线**。实际使用中，新手最容易在第一步就卡住：
- 误拿了纯充电线，设备完全不被识别；
- Linux 主机、NAS、虚拟机、WSL2 或容器宿主机不方便插物理 USB 线，或受限于 `usbmuxd` 权限与 udev 规则；
- 社区已经出现基于 iOS 27 Device Hub 的新工具（如 `npx remote-device`），直接主打「免 Xcode、免数据线、输 6 位码即可让 Coding Agent 控真机」。随着 iOS 27 普及，**「免插线直接无线配对」很可能逐渐变成用户对同类工具的默认预期**。

引入 RemotePairing 后，已开启开发者模式的 iOS 27+ 手机可以做到**全程不碰数据线、Linux 端不装 `usbmuxd`**，打开手机设置输入 6 位码即可直接受控，和项目「No Xcode, no Apple ID, nothing to install on the phone」的极简定位高度契合。

> **需要保持清醒的折扣**：如果一台新手机**从未开启过开发者模式**，部分 iOS 版本在设置里默认隐藏「开发者模式」入口，首次把开关调出来仍可能需要插一次线（触发 `reveal_developer_mode`）。因此免线配对覆盖的是「已开开发者模式的换机/换电脑/重装/无 USB 主机」场景，而不是 100% 消灭所有首次物理接线。

#### 收益 2：系统解耦与面向苹果未来版本的「协议保险」（长期架构收益）
- **彻底去 `usbmuxd` 依赖**：现有 Linux Wi-Fi 方案虽然已经做到拔线后不依赖 `usbmuxd` 运行，但首次配对仍依赖 `usbmuxd` 落盘 `/var/lib/lockdown`；macOS 上则依赖系统 `usbmuxd` 做发现和保活（偶发升级后网络设备消失）。RemotePairing 是一套完全在用户态自闭环的纯 TCP + mDNS 协议，跨 Linux / macOS 行为高度一致。
- **摆脱 lockdown `heartbeat` 单点约束**：A 路必须维持每机每主机唯一一条 `com.apple.mobile.heartbeat` 连接，断连 ~10 秒手机即回收该主机名下所有服务，极易与其他工具或 macOS `usbmuxd` 互相干扰。
- **对冲苹果淘汰老 lockdown 通道的长期风险**：苹果自 iOS 17 起持续把新能力迁往 CoreDevice / RemotePairing，而 `CoreDeviceProxy` 仍挂在老 lockdown 体系下。未来某个大版本（如 iOS 28+）如果收紧网络 lockdown 或取消经网络 lockdown 启动 `CoreDeviceProxy`，提前验证并储备 B 路能力就能避免无线控机突然失效。

#### 收益 3：支持无中转主机的跨网段 / VPN 直连控机（细分场景收益）
- 适用场景：**手机与开发机/Agent 跑在不同网段（如公司电脑 / 云主机 ↔ 随身手机，经 Tailscale / WireGuard / 企业 VPN 三层互通）**，且用户**不想在手机旁边额外部署一台常驻 Linux / Mac 守护进程主机**。
- **与本项目已有远程方案的正面对比（避免高估此项收益）**：
  - `iphone-control` 现已内置 **HTTPS + 令牌认证的远程 HTTP MCP（`mcp --url`）和远程控制台**（见 [task-control.md](../task-control.md)）。如果手机旁边原本就有常驻主机（如家里的 Linux 服务器、NAS 或 Mac mini），由同网段守护进程就近控机、远端经 HTTPS 单端口访问，**在稳定性、延迟、穿透公网 NAT 能力（只需 443 端口）上都全面优于把底层 CDTunnel 直接拉过跨网段**。
  - 而且手机切蜂窝网络或锁屏休眠时，VPN 侧的动态高位端口和长隧道会频繁抖动，跨网段直连更适合「临时交互开发/调试」，很难胜任「无人值守长时间挂机」。

---

### 3.2 引入的真实成本与隐性代价

这部分容易在技术调研阶段被低估，必须在拍板前算清楚：

1. **两套凭据体系完全隔离，不存在「只借配对、复用 A 路」的捷径**
   - `RpPairingFile`（Ed25519 + `altIRK`）与传统 lockdown 配对记录（X.509 证书）在 iOS 侧是彼此独立的信任库。**用 RemotePairing 免线配对出来的手机，依然连不上 lockdown 62078 端口**。
   - 这意味着只要想拿到「免线首次配对」的收益，就**必须**完整承接整条 B 路：隧道建立、全套 RSD `*.shim.remote` 迁移、锁屏检测重构，而不是只写一个配对命令那么简单。
2. **双传输栈带来的代码复杂度与回归矩阵倍增**
   - `ictl-device` 当前针对 lockdown 热会话复用（阶段 5B）、错误三分类（`KeepAndFail` / `DropAndFail` / `DropAndRetry`）、锁屏检测与 Wi-Fi 发现已打磨得相当成熟（主仓回归用例已超 350 条）。
   - 引入 B 路后，`Device` 内部需要长期同时维护两套传输、两套发现、两套身份熔断与两套服务启动路径（lockdown vs `*.shim.remote`）。今后每次升级 `Derrors/idevice` 或适配新 iOS 版本，真机回归维度都会再乘以「A 路 / B 路」，排障与维护精力成倍放大。
3. **更高的密码学安全维护责任**
   - 现有 A 路底层 TLS 由成熟社区库 `rustls`（ring 后端）承担；而 `idevice` 的 RemotePairing 隧道使用的是**手工编写的纯 Rust TLS 1.2 PSK-CBC 实现**（`tls_psk.rs`，因为 `rustls` 不支持 TLS 1.2 PSK）。
   - 加上必须自行在 `Derrors/idevice` 补齐 Pair-Setup / Pair-Verify M2 双向验签，项目等于多背了一块自维护的底层密码学与私有协议代码，安全审计和缺陷兜底责任完全落在自身。
4. **私有协议的演进脆性**
   - `_remotepairing-pairable-host._tcp` 与 `wireProtocolVersion` 均属苹果未公开私有协议，无官方文档承诺兼容性；Xcode / iOS 小版本更新随时可能调整字段或握手要求，带来突发性适配工作。

---

### 3.3 收益—成本综合评估矩阵

| 评估维度 | 得分 / 评级 | 现有方案可替代程度 | 关键判断依据 |
|---|---|---|---|
| **iOS 27+ 零线开箱体验** | **高收益** | 无法替代（现有方案必插一次线） | 最能直观提升产品竞争力与无 USB 环境可用性，尤其利好 Linux / 虚拟机 / NAS 用户 |
| **去 `usbmuxd` 与去 `heartbeat` 解耦** | **中收益** | 部分可替代（Linux 已自发现自保活） | 降低平台兼容与多进程抢保活隐患，属于架构层面的长期减负 |
| **对抗苹果未来废弃网络 lockdown** | **中～高（长期保险）** | 无法替代 | 短期无感，但属于关键前瞻储备 |
| **跨网段 / VPN 直连控机** | **中低收益（细分刚需）** | **高度可替代**（已有 HTTPS 远程 MCP + 控制台） | 仅在「无同网段常驻主机 + 三层全端口 VPN 互通」场景有净增量，不支持单端口 NAT |
| **初期开发成本** | **中等** | — | 底层协议 `idevice` 已有，主要工作在双向验签加固、锁屏检测、`DeviceTransport` 抽象与 `*.shim.remote` |
| **长期测试与安全维护成本** | **较高** | — | 双传输栈并存、350+ 用例回归矩阵扩张、自维护纯 Rust TLS 1.2 PSK + 私有协议跟进 |

---

### 3.4 最终结论：到底值不值得引入？

**明确结论：现阶段「值得做阶段 0 低成本验证留后手，但不值得立刻全量接入为生产双栈」；待触发明确信号后，再以「仅 iOS 27+ 原生后端」的收窄范围落地。**

#### 为什么现在「暂不立刻全量引入」？
1. **当下核心盘已足够扎实**：本项目刚刚完成阶段 5A（用户态隧道半关闭与关闭预检）和阶段 5B（Wi-Fi lockdown 热会话复用），USB + Wi-Fi A 路在 iPhone（iOS 27）和 iPad（iPadOS 26）上均已全量回归通过，且远程控机已有 HTTPS + 令牌方案覆盖。当前没有迫切的「Wi-Fi 连不上」痛点。
2. **最大未知数（锁屏检测）尚未落地**：在没确认无 lockdown 情况下能否低延迟、零副作用检测锁屏前，直接设计全量双栈容易返工，甚至可能为了兼容 B 路破坏现有自动解锁和 `lock_screen` 的确定性。
3. **机会成本**：维护两套传输栈 + 手工 TLS-PSK 会持续占用后续发版回归精力；相比之下，先把当前已知待收口项（真机待测项、Wi-Fi 锁屏休眠稳定性等）做扎实，单位投入产出比更高。

#### 什么时候立刻转为「值得全面引入」？（Go 触发条件）
只要满足以下**任意一条**，B 路的 ROI 就会明确转正，建议立项推进阶段 1–3：
1. **苹果侧倒逼**：iOS 27.x / 28 出现收紧或禁用「经网络 lockdown 启动 `CoreDeviceProxy`」的苗头，使 B 路从体验增强变为 Wi-Fi 控机刚需；
2. **用户侧强拉动**：实际用户反馈（GitHub Issues / Discussions）中，「没有数据线 / Linux 无 USB 透传 / Docker 环境装不了 `usbmuxd`」或「无中转机经 Tailscale 直连手机」成为高频流失原因；
3. **阶段 0 探针结果超预期**：花 1–2 天跑完第 2.6 节 8 项真机探针后，证实：① 锁屏检测有干净低延迟的隧道内解法；② 控制信道与 `tls_psk` 长期运行稳定无停滞；③ 免线配对体验丝滑。

#### 如果将来决定引入，如何把 ROI 做到最高？（范围裁剪建议）
若触发上述条件决定实施，强烈建议做**一条关键的范围裁剪**：
- **B 路（RemotePairing）只支持 iOS 27+ 原生后端，不背 iOS 17–26 / WDA / legacy DDI 历史包袱**。
  - 理由：真正能做到「免数据线首次配对」的本来就只有 iOS 27+；同时跳过 iOS 17–26 就免去了 `mobile_image_mounter` 旧版 DDI 挂载、WDA 无线签名/重签与 `misagent` 描述文件检查在 B 路上的全部适配与 iPad 真机回归。
  - 效果：可以砍掉约 **50%～60%** 的双栈改造量与测试矩阵，同时保留 **90%** 的核心产品收益（iOS 27+ 零线开箱 + 去 `usbmuxd` + 跨网段直连 + 面向未来的 CoreDevice 协议储备）。

---

## 第四部分：阶段 0 真机实测与双向认证加固记录（2026-12-12）

> **测试环境**：Debian Linux 主机（Docker Rust 1.99.1 编译、宿主直接运行），两台真机同局域网并存：
> - **iPhone 15 Pro Max**（`iPhone16,2`，iOS 27.2.1，RemotePairing `wireProtocolVersion=26`）
> - **iPad mini 5**（`iPad11,1`，iPadOS 26.7.3，RemotePairing `wireProtocolVersion=24`）
> - 另有一台同局域网未配对的第三方 iPhone（用于验证 MITM / 错机拦截）

### 4.1 真机 8 项探针结果总表

| # | 验证项 | 状态 | 关键实测结论 |
|---|---|---|---|
| 1 | **iOS 27 `pair_host` 免线首次配对** | **全量通过（M5 验签 + 免线隧道全闭环）** | Linux `mdns-sd` 广播 `_remotepairing-pairable-host._tcp` 立即可被 iPhone 发现。真实中文路径为 **设置 → 隐私与安全 → 开发者模式 → 其他设备 → `Pair with <主机名>`**（而「设置 → 开发者 → 配对的电脑」只列已配对主机）。点击后系统先弹确认框并经 LocalAuthentication 验证本机锁屏密码，随后手机主动连向主机、发送 `attemptPairVerify: false` 并完成 6 位 PIN SRP 配对；加固版 `PairableHost` 成功校验了手机 M5 Ed25519 签名（`Pair-Setup-Controller-Sign-Salt/Info`）并固定 `peer_public_key` + `peer_identifier`。用这份**纯免线**生成的 `RpPairingFile` 立即完成无线 Pair-Verify M2 验签 + 严格 TLS-PSK（MTU `1280`）+ 10 次热 `lockdown.remote.trusted`（`PasswordProtected=false`，P50 `56.16 ms`），且全部 4 项篡改/错机反例均精准报 `DeviceIdentityVerification` 拦截。另测出本机回环连接会误触发首次 `accept()`，生产实现必须过滤回环并循环监听。 |
| 2 | **Pair-Setup M6 & Pair-Verify M2 实包与双向验签** | **全量通过（双机正反例）** | 实测确认 M6 解密 TLV8 包含 `Identifier`（36B UUID）、`PublicKey`（32B Ed25519 LTPK）、`Signature`（64B Ed25519 签名，原文为 `HKDF("Pair-Setup-Accessory-Sign-Salt/Info") \|\| id \|\| ltpk`）与 `Info`（OPACK）；M2 `EncryptedData`（nonce `\0\0\0\0PV-Msg02`）解密后包含 `Identifier` 与 64B Ed25519 签名（原文 `dev_xpub \|\| peer_id \|\| client_xpub`）。实测还发现 iOS 27.2.1（`ver=26`）在未配对时必须发 `handshake(attemptPairVerify: false)` 直接进 Pair-Setup，发 `attemptPairVerify: true` 会阻塞等待 M1。 |
| 3 | **控制信道与隧道生命周期关系** | **通过（解耦）** | 建立 TLS-PSK + `CDTunnel` + RSD 后，主动关闭 `RemotePairingClient` 控制 TCP 连接（发送 FIN），分别在 `+2s`、`+7s`、`+17s` 复测既有 `springboardservices` 连接和新建 `screencaptureservice`（9.6 MB PNG），均全部成功、隧道未断。结论：**隧道建立后不依赖控制信道常驻**。 |
| 4 | **锁屏态行为与锁屏检测替代** | **重大突破（全量闭合）** | ① 实测 `diagnostics_relay.mobilegestalt` 已被苹果废弃，返回 `MobileGestaltDeprecated`；② **重大发现**：RSD 隧道内直接提供 **`com.apple.mobile.lockdown.remote.trusted`**（`xpc=false`），经 `rsd_checkin()` 后即可免 X.509 证书、免二次 TLS、免 `StartSession` 直接发标准 `LockdownClient::get_value`，在 iOS 27.2.1 与 iPadOS 26.7.3 上均准确返回实时 `PasswordProtected`（锁屏 `true` / 解锁 `false`）、`DeviceName`、`ProductVersion`；复用单连接 10 次查询中位耗时 **58.5 ms**（iPhone）/ **59.6 ms**（iPad）；③ 实测 RemotePairing 在手机锁屏（AFU）状态下可在 ~270 ms 内冷建隧道。**（后续更正，详见 5.3）**：阶段 0 当时未在同态 AFU 锁屏下做 A 路对照组，误把历史上的 BFU（重启后首次解锁前）`NeedsUnlock` 当成了普通 AFU 锁屏下 `CoreDeviceProxy` 必报 `PasswordProtected`；第五部分实测证明 **AFU 锁屏下 A 路（USB/Wi-Fi）与 B 路同样都能冷建隧道并通过原生启动全流程**，因此「AFU 锁屏可冷建隧道」并非 B 路独有优势（真正重启后的 BFU 态 B 路尚未实测）。 |
| 5 | **全套 `*.shim.remote` 与 CoreDevice 实测** | **全部通过（0 缺口）** | iOS 27.2.1 共暴露 85 个 RSD 服务（iPadOS 26.7.3 为 81 个）。逐一实测全部通过：`springboardservices.shim.remote`、`installation_proxy.shim.remote`、`afc.shim.remote`、`misagent.shim.remote`、`amfi.lockdown.shim.remote`、`os_trace_relay.shim.remote`（3/3 实时日志）、`crashreportcopymobile.shim.remote`、**`crashreportmover.shim.remote`**（`rsd_checkin` 后返回 `b"ping"`）、**`com.apple.webinspector.shim.remote`**（`rsd_checkin` 后直接裸流二进制 plist、**免二次 TLS**，成功返回 `_rpc_reportCurrentState:`），以及 `screencaptureservice`、`appservice` 等。 |
| 6 | **TLS-PSK 吞吐与大块写入稳定性** | **通过（无 8192B 停滞）** | MTU `1280` 下：冷建隧道总耗时 **181–272 ms**；连续 10 次 9.6 MB 全屏 PNG 截图 10/10 通过（min `669 ms` / P50 `680 ms` / max `1460 ms`）；`afc.shim.remote` 依次写入并回读校验 `8192 B`、`8193 B`、`16 KiB`、`64 KiB`、`512 KiB`、`2 MiB` 六档载荷，**6/6 SHA-256 完全一致**，2 MiB 写入 `179 ms`（~11.7 MB/s）、回读 `228 ms`（~9.2 MB/s）。 |
| 7 | **跨网段直连与端口稳定性实测** | **发现关键限制（Tailscale 未装待补）** | 跳过 mDNS 按 `IP:port` 直连可正常工作，但实测推翻了「`_remotepairing._tcp` 固定监听 `49152`」的假设：同局域网 3 台苹果设备中，主力测试机 iPhone（iOS 27.2.1）实际监听在**动态高位端口 `56572`**（其余两台为 `49152`），且 `identifier` 与 `authTag` 会每隔数分钟自动轮换。结论：**跨网段无法靠硬编码 `IP:49152` 可靠直连**——除了 `createListener` 的隧道端口是动态的，连第一跳控制端口都可能是动态端口，跨网段必须借助 mDNS 反射器/中继或端口同步机制。本机未装 Tailscale，真实 WAN 弱网实测待补。 |
| 8 | **macOS `remotepairingd` 共存性** | **待 Mac 实测** | 本机为 Linux，需在 macOS 开着 Finder / Xcode 时实测是否与系统 `remotepairingd` 争抢会话。 |

### 4.2 `Derrors/idevice` 双向认证与 `tls_psk.rs` 安全加固（分支 `feat/remote-pairing-hardening`）

在审计 `idevice/src/remote_pairing/` 源码期间，除原计划补齐的 Pair-Setup / Pair-Verify 双向认证外，还额外发现并修复了纯 Rust TLS 1.2 PSK 实现中的 **6 处严重安全/正确性缺陷**：

1. **双向 Ed25519 身份认证（`rp_pairing_file.rs`、`peer_device.rs`、`mod.rs`、`responder.rs`）**：
   - `RpPairingFile` 新增持久化字段 `peer_public_key`（32B Ed25519 公钥）与 `peer_identifier`，解析时拒绝损坏的固定公钥；
   - Pair-Setup M6（客户端主动配对）与 M5（`PairableHost` 设备主动配对）强制校验对端 Ed25519 签名，失败返回 `IdeviceError::DeviceIdentityVerification`；移除 M5 硬编码 `[..254]` 切片与 M6 `.expect("decryption failure!")` panic 风险；
   - Pair-Verify M2 强制要求 `RpPairingFile` 已固定 `peer_public_key` 与 `peer_identifier`，解密 `\0\0\0\0PV-Msg02` 并常量时间校验 `Identifier` 与 Ed25519 签名；任一步失败立刻拒绝，**绝不发送 M3、绝不提交 `shared_secret`**；`connect()` 遇到 `DeviceIdentityVerification` 直接向上报错，**绝不静默降级到 `pair()`**；
   - `handshake(attempt_pair_verify: bool)` 区分未配对与已配对路径，修复 iOS 27.2.1 初次配对发 `attemptPairVerify: true` 卡死问题。
2. **`tls_psk.rs` 与 `tunnel.rs` 严重缺陷修复**：
   - **修复忽略 `Server Finished` 失败漏洞**：原代码在 `verify_data` 不匹配时仅打印 debug 日志并继续（`"continuing anyway"`），现改为常量时间比对并强制要求先收到 `ChangeCipherSpec`，不匹配立即返回 `IdeviceError::DeviceIdentityVerification`；
   - **修复 CBC padding 整数下溢 panic 与侧信道**：校验密文长度 ≥32B 且为 16 字节倍数、带边界检查与常量时间全填充字节校验 + 常量时间 MAC 比对，合并为统一错误消除 padding oracle；
   - **修复 `AsyncWrite::poll_write` 在 `Poll::Pending` 下重复加密发送明文的严重 bug**：原实现在底层返回 `Poll::Pending` 时已递增 `write_seq` 并缓存密文却向调用方返回 `Poll::Pending`，导致调用方重试写入同一段明文造成重复发包；现改为正确返回 `Poll::Ready(Ok(chunk.len()))`、处理 `WriteZero`，并在 `poll_shutdown` 先刷空 `write_buf`；
   - **补齐记录边界与 Alert 处理**：强制 RFC 5246 上限 `TLS_MAX_CIPHERTEXT = 18432`、按单条 handshake 消息解析 `ServerHello`、将加密 `close_notify` Alert 正确转为干净 EOF 而非把 2 字节 Alert 当 IPv6 包喂给 `jktcp`；
   - `tunnel.rs` 新增 `connect_tls_psk_tunnel_native_with_mtu` 并补齐 `CDTunnel` 响应体切片越界保护与 `mtu >= 1280` 校验。

**验证结果**：
- **CI 离线全套（Rust 1.99.1）**：`cargo fmt -- --check`、lib 单测 `96/96`（`IPHONE_CONTROL_FEATURES`）与 `134/134`（`ring,full`，含新增双向认证与 `tls_psk` 回归单测）、doctest `26/26`、`idevice` 与 `idevice-tools` `clippy --all-targets -- -D warnings` **全部通过**。
- **两台真机正反例验证（iPhone iOS 27.2.1 + iPad iPadOS 26.7.3）**：
  - 正例：USB `connect()` M6 验签落盘 + 无线 `validate_pairing()` M2 验签 + 严格 `Server Finished` TLS-PSK（MTU `1280`）+ 10 次热 `lockdown.remote.trusted` 查询，双机全过；
  - 反例（双机）：篡改 `peer_public_key`、篡改 `peer_identifier`、清空 `peer_public_key`（旧格式未固定文件），以及将局域网另一台真实未配对 iPhone 作为错机/MITM 目标传入 `connect()`，**全部精准报 `DeviceIdentityVerification` 拦截且不回退 `pair()`**。

### 4.3 阶段 0 后的结论修订

对比第三部分调研时的预判，阶段 0 实测带来了**两项显著改变决策权重的新事实**：

1. **「同局域网免线方案（iOS 27+）」的工程阻力比原预估大幅下降、收益上升**：
   - 原以为最棘手的锁屏检测（`PasswordProtected`）和 `webinspector` / `crashreportmover` **已 100% 闭合**（`com.apple.mobile.lockdown.remote.trusted` 是完美解法）；
   - 底层安全加固已在 `Derrors/idevice#13`（tag `v0.1.68-8`，已合入主仓 `Cargo.lock`）完成并通过双机正反例验收；
   - **（5.3 更正）**：阶段 0 原先误以为「AFU 锁屏可冷建隧道」是 B 路相对 A 路的独有优势；第五部分补做三路同态对比后确认，AFU 锁屏下 A 路（USB/Wi-Fi）同样能冷建隧道并通过原生启动全流程，历史上触发 `NeedsUnlock`（`PasswordProtected`）属于 BFU（重启后首次解锁前）或受限锁屏场景，而真正重启后的 BFU 态在 B 路上尚未实测，故不再将「锁屏冷建隧道」计作 B 路净增量优势。
2. **「跨网段静态 IP 直连」的性价比比原预估进一步下降**：
   - 实测发现连首跳 `_remotepairing._tcp` 端口都可能是动态高位端口（实测 `56572`）而非固定 `49152`，且 mDNS `identifier`/`authTag` 周期轮换；没有 mDNS 反射器/中继时，纯靠手工填静态 `IP:port` 在设备重启或端口变化后极易失效。跨网段控机依然优先推荐使用本项目现有的 **同网段守护进程 + HTTPS/Token 远程 MCP & 控制台**。

**更新后的推进建议**：
- **若排期推进 B 路**：建议**放弃「纯静态 IP 跨网段」目标**，把 B 路聚焦为 **「同局域网（mDNS）免数据线首次配对 + 去 `usbmuxd`/去 `heartbeat`」的 iOS 27+ 原生无线路线**，Linux 侧核心协议与安全验证已闭环（仅剩 macOS `remotepairingd` 共存待 Mac 验证，且 BFU 态行为待真机重启确认）；
- **当前状态**：`Derrors/idevice#13` 已合并并发布 `v0.1.68-8`，主仓已通过 `#377` / `#378` 同步文档与 `Cargo.lock`；在排期 B 路之前，先通过第五部分验证「A 路统一走隧道」以降低双栈维护面（验证已完成，是否实施的结论见 5.8：暂不实施）。

---

## 第五部分：A 路（CoreDeviceProxy）隧道内 RSD 服务与锁屏存活真机验证（2026-12-12）

> **验证目标**：在 `Derrors/idevice#13` 合入并升级至 `v0.1.68-8`（主仓 `main @ 51ad19be`）后，评估「统一走隧道」前置可行性——即确认 **A 路（`CoreDeviceProxy`）** 建出的隧道是否暴露与阶段 0 **B 路（RemotePairing）** 完全一致的 RSD 服务集、`com.apple.mobile.lockdown.remote.trusted` 与隧道外 `kept.rs` 的同窗耗时差异、已建 A 路隧道在锁屏及 >2 分钟息屏后的存活能力、现有 11 项隧道外 lockdown 服务在 A 路隧道内的实跑表现，以及对 Wi-Fi `heartbeat` 和 120 秒热 lockdown 会话的影响。
>
> **测试环境与探针说明**：
> - **设备矩阵（4 组全测）**：iPhone 15 Pro Max（`iPhone16,2`，iOS 27.2.1，原生后端）与 iPad mini 5（`iPad11,1`，iPadOS 26.7.3，WDA 后端），均分别测 **USB A 路**（`MTU=16000`）与 **Wi-Fi A 路**（`MTU=1280`）；另在锁屏（AFU）启动对照中追加 **Wi-Fi B 路（RemotePairing）** 复测。
> - **探针代码（未入库）**：本次使用一次性独立 Rust 探针二进制（直接链接主仓 `ictl-device`、`ictl-ax`、`ictl-webinspector` 与 `Derrors/idevice@v0.1.68-8`，未改动任何生产代码，也未将临时探针脚本与含设备信息的原始日志提交入库）。核心复现步骤为：通过 `CoreDeviceProxy::connect` → `create_software_tunnel` → `RsdHandshake::new` 建立 A 路隧道，再依次调用各服务的 `RsdService::connect_rsd`、`rsd_checkin()`（`crashreportmover` / `webinspector`）及 `Device::passcode_locked`（`kept.rs`）做同窗交替计时。
> - **守护进程与 Wi-Fi `heartbeat` 协调方式**：
>   1. **解锁态 Wi-Fi 全量探针（含第 5 项干扰测试）**：先 `systemctl --user stop iphone-control.service`（用 `trap` 确保退出即恢复），避免与守护进程双 `heartbeat` 互踢；由探针直接拉起生产版 `ictl_device::discovery::Discovery`（Bonjour `_apple-mobdev2._tcp` + `HeartbeatClient`）与 `Device::passcode_locked()`（120 秒 `Kept::lockdown`），测完立即恢复 `iphone-control.service`。
>   2. **锁屏 135 秒息屏存活探针**：保持 `iphone-control.service` 运行，通过 MCP 锁屏与自动解锁闭环，探针不另起第二个 `heartbeat`（Wi-Fi 复用守护进程的 `heartbeat`，并核对同时间窗口 `journalctl --user -u iphone-control` 全程无掉线/`SleepyTime` 记录）；**注：测试期间两台设备均插着 USB 线供电**，测完切回 iPhone 并确认恢复 `Ready`。

### 5.1 A 路 vs B 路 RSD 服务清单核对

| 设备 | 阶段 0 B 路（RemotePairing） | A 路 USB（CoreDeviceProxy） | A 路 Wi-Fi（CoreDeviceProxy） | 集合差异（服务名 & `uses_remote_xpc`） | RSD `properties` |
|---|---|---|---|---|---|
| **iPhone**（`iPhone16,2`，iOS 27.2.1） | **85** | **85**（建隧道 `59.8 ms`） | **85**（建隧道 `385.4 ms`） | **0 差异**（`only_in_A=0, only_in_B=0, xpc_diff=0`） | 47 键 |
| **iPad**（`iPad11,1`，iPadOS 26.7.3） | **81** | **81**（建隧道 `139.8 ms`） | **81**（建隧道 `435.0 ms`） | **0 差异**（`only_in_A=0, only_in_B=0, xpc_diff=0`） | 46 键 |

- iPhone（iOS 27.2.1）比 iPad（iPadOS 26.7.3）多出的 4 项均为系统/平台服务：`com.apple.carkit.remote-iap.service`、`com.apple.internal.ptdremoted`、`com.apple.private.siriappintentsd.orchestrator`、`com.apple.timed.remote`（均 `xpc=true`）。
- **结论**：A 路（USB / Wi-Fi）与 B 路进隧道后拿到的 RSD 服务清单**逐项完全一致，零服务缺口**。

### 5.2 `lockdown.remote.trusted` 功能与同时段耗时对比

在 4 组（双机 × USB/Wi-Fi）A 路隧道中，`LockdownClient::connect_rsd`（连接 `com.apple.mobile.lockdown.remote.trusted` 并 `rsd_checkin()`，**无需二次 TLS 与 `StartSession`**）均成功读取全部目标键：
- `PasswordProtected`（布尔，实时反映锁屏态）、`DeviceName`、`ProductVersion`（`27.2.1` / `26.7.3`）、`ProductType`（`iPhone16,2` / `iPad11,1`）、`UniqueChipID`（非零 ECID）；
- 额外验证：`EnableWifiConnections`（domain `com.apple.mobile.wireless_lockdown`）返回 `Ok(true)`；无 key 根字典 `get_value(None, None)` 返回 84 键（iPhone）/ 47 键（iPad）。

**同时段热会话耗时对比**（各自 1 次预热后，在同一时间窗内交替执行 **15 次** `PasswordProtected` 查询）：

| 设备与链路 | 隧道内 `lockdown.remote.trusted` 冷开+首查 | 隧道内 `lockdown.remote.trusted` 热连接（min / **P50** / P95 / **max**） | 隧道外 `kept.rs` `passcode_locked` 热连接（min / **P50** / P95 / **max**） | 对比分析 |
|---|---|---|---|---|
| **iPhone USB A 路** | `6.20 ms` | `0.88` / **`1.00 ms`** / `1.79` / **`1.79 ms`** | `0.44` / **`0.53 ms`** / `0.83` / **`0.83 ms`** | 仅慢 `+0.47 ms`，体感无差异 |
| **iPhone Wi-Fi A 路** | `154.05 ms` | `51.50` / **`53.66 ms`** / `62.65` / **`62.65 ms`** | `6.15` / **`6.53 ms`** / `7.38` / **`7.38 ms`** | **慢约 `+47.1 ms`（~8×）** |
| **iPad USB A 路** | `15.70 ms` | `2.16` / **`2.92 ms`** / `3.96` / **`3.96 ms`** | `1.18` / **`1.38 ms`** / `1.88` / **`1.88 ms`** | 仅慢 `+1.54 ms`，体感无差异 |
| **iPad Wi-Fi A 路** | `161.22 ms` | `51.35` / **`53.92 ms`** / `64.16` / **`64.16 ms`** | `5.54` / **`7.91 ms`** / `11.88` / **`11.88 ms`** | **慢约 `+46.0 ms`（~7×）** |

- **重要延迟特征与根因定位（已于 5.7 节实测确认）**：Wi-Fi 隧道内所有小包一问一答热连接均呈现稳定的 **~50 ms 底噪**（`lockdown.remote.trusted` P50 `53.7–53.9 ms`、`springboardservices.shim.remote` 热查 P50 `52.04 ms` / `60.10 ms`，与阶段 0 B 路 Wi-Fi 的 `58.5–59.6 ms` 吻合），明显高于本节交替压测中隧道外直连热 TLS 的 `6.5–7.9 ms`；而同样经过 `jktcp` 隧道的 USB 路径仅 `1.0–2.9 ms`，说明不是用户态隧道本身的序列化开销。已核对主仓侧源码：
  - `Derrors/jktcp v0.1.8-3`（`src/adapter.rs` `write_buffer_flush`）：未实现 Nagle 算法，也没有延迟 ACK 定时器或 `nodelay` 类开关，非空 `write_buffer` 每次都会立即拆段 `PSH` 并单次刷出；
  - `Derrors/idevice`（`idevice/src/network_session.rs:155`）：外层 Wi-Fi TCP 套接字已启用 `socket.set_nodelay(true)`，且 `send_plist` 已合并 4 字节头与正文单次写出。
  - **已查明根因（详见 5.7 节）**：问题源于 **iPhone 外层 TCP Nagle × Linux 接收端 40 ms 延迟 ACK（`TCP_ATO_MIN = 40 ms`）死锁**；外层 socket 每次读后重设 `TCP_QUICKACK` 可将 Wi-Fi 隧道内单次热查 P50 从 `52–57 ms` 直接压低至 **`10.1–11.7 ms`**（仅比隧道外直连多 1 个 Wi-Fi RTT，约 `+3.5 ms`）。

### 5.3 已建 A 路隧道锁屏与 135 秒（>2 分钟）息屏存活实测

每组均在解锁态先建立 A 路隧道并预热 `lockdown.remote.trusted` 与 `springboardservices.shim.remote`，锁屏检测到 `PasswordProtected=true` 后在 `T+2s` 探查一次，随后**完全空载静置 135 秒**（无隧道流量、无 HID/媒体流），在 `T+137s` 复查隧道、既有热流、新建流及对照组冷建 `CoreDeviceProxy`：

| 设备与链路 | `T+2s` 既有热 `lockdown.remote.trusted` | `T+2s` 隧道内新建 `lockdown.remote.trusted` | `T+137s` `adapter.is_closed()` | `T+137s` 既有热 / 新建 `lockdown.remote.trusted` | `T+137s` 隧道内新建 `springboardservices` | 锁屏态冷建 `CoreDeviceProxy` 对照 |
|---|---|---|---|---|---|---|
| **iPhone USB A 路** | `true`（`6.3 ms`） | `true`（`13.9 ms`） | `false`（存活） | `true`（`1.6 ms`）/ `true`（`5.2 ms`） | `Portrait`（`64.2 ms`） | `T+2s` OK（`58.1 ms`）；锁屏 >4 min 另测全隧道+RSD OK（`81.4 ms`） |
| **iPhone Wi-Fi A 路** | `true`（`92.6 ms`） | `true`（`131.6 ms`） | `false`（存活） | `true`（`52.3 ms`）/ `true`（`108.0 ms`） | `Portrait`（`152.1 ms`） | `T+2s` OK（`282.8 ms`）/ `T+137s` OK（`273.6 ms`）；全隧道 OK（`379.9 ms`） |
| **iPad USB A 路** | `true`（`3.5 ms`） | `true`（`8.5 ms`） | `false`（存活） | `true`（`4.5 ms`）/ `true`（`9.9 ms`） | `LandscapeRight`（`140.9 ms`） | `T+2s` OK（`73.4 ms`）/ `T+137s` OK（`90.7 ms`）；锁屏数小时全隧道 OK（`104.5 ms`） |
| **iPad Wi-Fi A 路** | `true`（`53.6 ms`） | `true`（`111.8 ms`） | `false`（存活） | `true`（`55.8 ms`）/ `true`（`124.1 ms`） | `LandscapeRight`（`213.0 ms`） | `T+2s` OK（`346.2 ms`）/ `T+137s` OK（`338.6 ms`）；锁屏数小时全隧道 OK（`458.4 ms`） |

- **结论与实测边界**：
  1. **已建 A 路隧道锁屏后完全可用**：4/4 组在锁屏瞬间与 **135 秒完全空载息屏后**隧道全部保持存活，既有热流与隧道内新建 `lockdown.remote.trusted` 均准确返回 `PasswordProtected=true`，同时隧道内新建 `springboardservices.shim.remote` 也正常应答；Wi-Fi 两组期间 `journalctl` 均无任何 `heartbeat` 掉线或 `SleepyTime`。
  2. **三路（USB A / Wi-Fi A / Wi-Fi B）锁屏 AFU 原生启动全流程复测与 4.1/4.3 结论更正**：
     由于上表对照组在锁屏后冷建 `CoreDeviceProxy` 意外成功，为查清是否与 4.1 第 4 项及历史 `NeedsUnlock`（`PasswordProtected`）矛盾，探针按 `supervise.rs` → `supervise/native.rs` 原生启动顺序，在 **iPhone（iOS 27.2.1）锁屏 AFU 态**（USB/Wi-Fi A 路为连续锁屏 >20 分钟、B 路为同机锁屏后立即测，`PasswordProtected=true`）对 **USB A 路、Wi-Fi A 路、Wi-Fi B 路** 逐步对照复测：

     | 启动 / 服务步骤 | USB A 路（锁屏 AFU >20 min） | Wi-Fi A 路（锁屏 AFU >20 min） | Wi-Fi B 路（锁屏 AFU） |
     |---|---|---|---|
     | 隧道外 `paired` / `developer_mode` / `info` | 全 `Ok`（`iPhone16,2` `27.2.1`） | 全 `Ok`（`iPhone16,2` `27.2.1`） | —（走隧道） |
     | 生产 `Device::open_tunnel()` / B 路冷建隧道 | **`Ok`**（`47.3 ms`，85 服务） | **`Ok`**（`386.9 ms`，85 服务） | **`Ok`**（`210.5 ms`，85 服务） |
     | `ensure_ddi` → `cryptexd::installed_ddi` | **`Ok(Some("27.1.5228.8"))`** | **`Ok(Some("27.1.5228.8"))`** | **`Ok(Some("27.1.5228.8"))`** |
     | `native_check` → `remoteAXService`（建连 + 读树 / `frontmost_app`） | **`Ok`**（`ax_screen` 7 元素） | **`Ok`**（`ax_screen` 7 元素） | **`Ok`**（`frontmost_app` 返回） |
     | 隧道外 `Device::list_apps(false)` | **`Ok(10)`** | **`Ok(10)`** | — |
     | 隧道内 `installation_proxy.shim.remote`（`get_apps` / `browse`） | **`Ok(10)`** / **`Ok(10)`** | **`Ok(10)`** / **`Ok(10)`** | **`Ok(10)`** / **`Ok(10)`** |
     | `lockdown.remote.trusted`（`PasswordProtected`） | **`Ok(true)`** | **`Ok(true)`** | **`Ok(true)`** |
     | 其余服务（`springboard`/`amfi`/`misagent`/`afc`/`os_trace`/`crash*`/`mounter`/`screencapture`/`appservice`） | **全 `Ok`**（`webinspector` 注见下） | **全 `Ok`**（`webinspector` 注见下） | **全 `Ok`**（含 `webinspector` `apps=3`） |

     - *注*：A 路复测中紧跟在隧道外 `Device::web_inspector()` 之后调用隧道内 `webinspector.shim.remote` 出现一次 5 秒读超时，而 B 路未先开隧道外连接时 `webinspector.shim.remote` 立即返回 `apps=3`，属 `webinspectord` 短时会话占用而非 `PasswordProtected` 拒绝。生产守护进程也在本次测试末尾切回锁屏 AFU 态 iPhone 时实测直接 1 秒进入 `Ready`，未触发 `NeedsUnlock`。
     - **根因澄清（更正阶段 0 误判）**：
       1. 在 **AFU（首次解锁后）锁屏态**，**USB A 路、Wi-Fi A 路与 Wi-Fi B 路表现完全一致，原生启动链路中没有任何一步返回 `PasswordProtected`**；阶段 0（4.1 第 4 项 / 4.3）未做 A 路同态对照，把「AFU 锁屏冷建隧道」误记为了 B 路独有优势，现已一并更正。
       2. 主仓 `docs/architecture.md`、`docs/dev/regression-cases.md`（用例 #18）及控制台文案中记录的 `CoreDeviceProxy` 报 `PasswordProtected` → `NeedsUnlock`，准确对应的是 **BFU（设备重启后尚未首次解锁）**（以及历史上的 USB 限制模式 / 未挂 DDI 重启场景）。本次未重启真机，**真正 BFU 态下 B 路能否建隧道尚属未验证状态**。
       3. 此外，本次锁屏测试均在插线供电环境下进行，未涵盖**拔线纯电池 Wi-Fi 深度休眠**（已知可能因 `SleepyTime` 断开 `heartbeat` 与隧道）；因此在 BFU、USB 限制模式、拔线深度休眠断隧道以及冷启动尚未建隧道时，A 路仍必须保留隧道外 lockdown 作为兜底。

### 5.4 11 项服务在 A 路隧道内逐项实跑结果

| # | 隧道内 RSD 服务名 | iPhone USB | iPhone Wi-Fi | iPad USB | iPad Wi-Fi | 备注与实测细节 |
|---|---|---|---|---|---|---|
| 1 | `com.apple.mobile.lockdown.remote.trusted` | 通过 | 通过 | 通过 | 通过 | 免二次 TLS/StartSession，全目标键可读（见 5.2 / 5.3） |
| 2 | `com.apple.springboardservices.shim.remote` | `Portrait`（热 P50 `1.34 ms`） | `Portrait`（热 P50 `52.04 ms`） | `LandscapeRight`（热 P50 `4.98 ms`） | `LandscapeRight`（热 P50 `60.10 ms`） | 热复用与锁屏后新建流均正常 |
| 3 | `com.apple.mobile.installation_proxy.shim.remote` | `user=10, sys=239`（`54.6 ms`） | `user=10, sys=239`（`185.1 ms`） | `user=17, sys=228`（`310.5 ms`） | `user=17, sys=228`（`369.3 ms`） | 仅测列表（无一次性签名小包，未动用户现有 WDA/App）；`idevice` 已有 `install_package_rsd`，迁移安装前补测小包装卸即可 |
| 4 | `com.apple.afc.shim.remote` | 14 目录；16 KiB SHA-256 校验通过（写 `10.0 ms`/读 `3.6 ms`） | 14 目录；16 KiB 通过（写 `173.4 ms`/读 `175.0 ms`） | 18 目录；16 KiB 通过（写 `11.7 ms`/读 `9.1 ms`） | 18 目录；16 KiB 通过（写 `166.3 ms`/读 `216.7 ms`） | 验证 `/PublicStaging` 跨 8192B 写入、回读、删档清理；注意需显式 `file.close().await` |
| 5 | `com.apple.misagent.shim.remote` | `copy_all() = 0` | `copy_all() = 0` | `copy_all() = 1` | `copy_all() = 1` | 描述文件读取完整可用 |
| 6 | `com.apple.amfi.lockdown.shim.remote` | `dev_mode = true` | `dev_mode = true` | `dev_mode = true` | `dev_mode = true` | 只读状态查询可用（未测 USB 首次 `reveal_developer_mode`） |
| 7 | `com.apple.os_trace_relay.shim.remote` | 3/3 实时日志（`85.1 ms`） | 3/3 实时日志（`260.3 ms`） | 3/3 实时日志（`60.4 ms`） | 3/3 实时日志（`<1 ms` 首批） | `stream_flags::LIVE` 工作正常 |
| 8 | `com.apple.crashreportmover.shim.remote` | 返回 `"ping"` | 返回 `"ping"` | 返回 `"ping"` | 返回 `"ping"` | `rsd_checkin()` 后 `read_raw(4)` 收到 `"ping"` |
| 9 | `com.apple.crashreportcopymobile.shim.remote` | `ls=40`, `pull=35802 B` | `ls=40`, `pull=35802 B` | `ls=118`, `pull=859 B` | `ls=118`, `pull=859 B` | 列表与拉取均通过 |
| 10 | `com.apple.webinspector.shim.remote` | **裸流通过**（`open_stream` `apps=4`） | **裸流通过**（`open_stream` `apps=3`） | `rsd_checkin` 后 `early eof`（开关关闭） | `rsd_checkin` 后 `early eof`（开关关闭） | **确认免二次 TLS**：iPhone 裸流收 172 B `_rpc_reportCurrentState:`，且现有 `ictl_webinspector::WebInspector::open_stream` 零改动跑通；iPad 因 Safari「网页检查器」未开，表现与隧道外一致（未改用户隐私设置） |
| 11 | `com.apple.mobile.mobile_image_mounter.shim.remote` | 存在，`copy_devices=1`，`lookup=NotFound` | 存在，`copy_devices=1`，`lookup=NotFound` | 存在，`copy_devices=1`，`lookup=NotFound` | 存在，`copy_devices=1`，`lookup=NotFound` | iOS 26/27 均走 `cryptexd` 挂 DDI 故 `lookup` 返回 `NotFound` 属预期；**重要踩坑**：该服务为单会话阻塞模型，并发开第二条连接未关闭前一条会直接卡死 |

### 5.5 Wi-Fi `heartbeat` 与 120 秒热 lockdown 会话干扰验证

- **实测方式**：停用守护进程期间，探针用生产 `Discovery` 持有 Wi-Fi `heartbeat` 并预热 `Device::passcode_locked()`（`Kept::lockdown`），跑完全部 11 项 A 路隧道服务后再并发保活 `os_trace_relay` 与隧道内 `lockdown.remote.trusted` 持续 **24 秒**（跨越 ≥2 个 10 秒 `Marco/Polo` 心跳周期），每 6 秒同时巡检三者状态。
- **实测结果（双机一致）**：
  - `Discovery::report` 全程保持 `reachable: true, last_error: None, last_reason: None`，零踢线、零重连；
  - 跑完 11 项隧道服务后及 24 秒并发期间，隧道外 120 秒 `Kept::lockdown` 始终命中同一条热 TLS 会话（iPhone `5.1–8.7 ms`，iPad `6.8–9.87 ms`），未被隧道内 `lockdown.remote.trusted` 或其他 shim 驱逐；
  - 反向隧道内 `adapter.is_closed() == false`，`lockdown.remote.trusted` 持续正常应答。
- **结论**：A 路隧道内服务与隧道外 Wi-Fi `heartbeat` / 120 秒热 lockdown 会话**完全正交、互不干扰**，支持渐进式分批迁移，无需一次性切干净。

### 5.6 最终分层结论：哪些直接搬进隧道，哪些必须留在隧道外 lockdown

基于上述 4 组真机全量数据，**「统一走隧道」方案在协议与稳定性上完全成立**；各服务的清晰归属如下：

> **（5.8 修订）**：本节只回答「技术上能不能搬」。至于「值不值得搬」，5.8 节的结论是**暂不实施**；表中「可显著削减 A/B 双栈维护面」的判断偏高，原因见 5.8 节第 1 条。

| 归属分类 | 服务 / 能力 | 决策与原因 |
|---|---|---|
| **可直接统一搬进隧道**（A/B 共用一套 RSD 实现） | `installation_proxy.shim.remote`、`afc.shim.remote`、`misagent.shim.remote`、`amfi.lockdown.shim.remote`（只读查开发者模式）、`os_trace_relay.shim.remote`、`crashreportmover.shim.remote`、`crashreportcopymobile.shim.remote`、`webinspector.shim.remote` | 4/4 真机实测全通；`webinspector` 确认免二次 TLS、可直接复用 `WebInspector::open_stream`；迁移后可显著削减隧道外 `StartService` + 二次服务 TLS 握手样板与 A/B 双栈维护面（安装/卸载落地前补做一次小 IPA 冒烟验证）。 |
| **可搬进隧道（Linux 补 `TCP_QUICKACK` 后 Wi-Fi 仅多 1 RTT，macOS 原生无卡顿）** | `springboardservices.shim.remote`（屏幕方向）、`lockdown.remote.trusted`（**已建隧道后的** `PasswordProtected` / `DeviceInfo` / 只读 `EnableWifiConnections`） | 功能与锁屏 135 秒存活均已证实可用。5.7 节已查明 ~50 ms 底噪来自 **iPhone 外层 Nagle × Linux 40 ms 延迟 ACK**：Linux 侧已在 `Derrors/idevice#14`（`v0.1.68-9`，主仓 `#381`）落地每次读后重设 `TCP_QUICKACK`，隧道内热查从 `52–57 ms` 降至 **`10.1–11.7 ms`**（仅比隧道外直连 `6.5 ms` 多 1 个 Wi-Fi RTT）；macOS 侧已于 5.7 节第 5 小节在双机真机实测确认不存在延迟 ACK 死锁（外层首包后立即回 ACK），双平台均可放心统一迁入隧道。 |
| **建议暂留隧道外**（低收益 / 缺真机） | `mobile_image_mounter`（iOS 17–18 旧版 Personalized DDI 挂载） | 虽在 iOS 26/27 RSD 中存在且可 `copy_devices`/`lookup`，但实际挂载仅用于 iOS 17–18（手头无 iOS 17–18 真机验证完整 `mount_personalized`，且该服务严格单会话阻塞）；B 路本就只面向 iOS 27+，无需冒险迁移旧版挂载路径。 |
| **必须留在隧道外 lockdown**（A 路底座，无法搬进隧道） | ① USB 首次配对 / 查配对记录（`pair` / `paired`）与未配对 USB `Device::info`；<br>② USB 首次引导写操作：`amfi.reveal_developer_mode_option_in_ui`、`set_wifi_connections`；<br>③ A 路建隧道本身：`CoreDeviceProxy`；<br>④ Wi-Fi A 路保活：`heartbeat`；<br>⑤ **无隧道时的兜底读查**：冷启动尚未建隧道、BFU、USB 限制模式或拔线 Wi-Fi 休眠断隧道时的 `passcode_locked` / `info` | ①–④ 为建立或维持 A 路隧道的前置条件（鸡生蛋问题）；⑤ 防止在隧道未建起或拔线深度休眠断开后陷入「无法判断锁屏/设备状态」的盲区。 |

### 5.7 Wi-Fi 隧道 ~50 ms 底噪根因定位与 `TCP_QUICKACK` 反证实验（2026-12-12）

> **观测方式与宿主机权限说明**：
> - 本机未安装 `tcpdump` / `tshark`，且 `sudo` 需要交互密码（未执行无授权提权），因此**未使用 `tcpdump` 抓包或写入 pcap**；
> - 改用**用户态外层 TCP 套接字逐次 `poll_write` / `poll_read` 微秒级打点 + Linux `getsockopt(TCP_INFO)`（读取内核实时 `tcpi_rtt` / `tcpi_ato` / `tcpi_segs_*`）+ 反证实验（每次外层 `poll_read` 读入 `> 0` 字节后调用 `setsockopt(IPPROTO_TCP, TCP_QUICKACK, 1)`）**。该方式直接观测外层 TCP 读写事件边界、精确到单条 TLS 记录字节数与毫秒级停顿，并且不含任何 IP / UDID / 原始抓包文件。
> - **实验条件**：测试期间保持 `iphone-control.service` 运行（复用其 Wi-Fi `heartbeat`，探针不另起第二路 `heartbeat`）；每组先预热 2 次，随后连续执行 **20 次** `LockdownClient::get_value("PasswordProtected")`（前 5 次记录外层逐包事件序列，外层 socket 均已开启 `TCP_NODELAY`）。**1–3 小节为 Linux 宿主机实测，macOS 真机补测见第 5 小节**。

#### 1. 反证实验前后耗时对比（`quickack=false` vs `quickack=true`，各 `n=20`）

| 设备与链路 | `quickack=false`（min / **P50** / P95 / **max**） | `quickack=true`（min / **P50** / P95 / **max**） | P50 降幅 | 内核 `TCP_INFO` 基线 |
|---|---|---|---|---|
| **iPhone Wi-Fi 隧道外 lockdown**（port 62078，连续背靠背） | `47.15` / **`48.65 ms`** / `50.51` / **`51.44 ms`** | `6.25` / **`6.54 ms`** / `8.71` / **`9.80 ms`** | **`-42.11 ms`**（7.4× 加速） | `rtt=2.83–2.90 ms`，`ato=40.00 ms` |
| **iPhone Wi-Fi A 路隧道**（`CoreDeviceProxy` + `rustls` + `jktcp`） | `50.84` / **`52.39 ms`** / `56.99` / **`57.11 ms`** | `9.52` / **`10.13 ms`** / `11.35` / **`14.64 ms`** | **`-42.26 ms`**（5.2× 加速） | `rtt=2.80–2.97 ms`，`ato=40.00 ms` |
| **iPhone Wi-Fi B 路隧道**（`RemotePairing` + `TLS-PSK` + `jktcp`） | `51.14` / **`54.07 ms`** / `57.53` / **`58.23 ms`** | `9.52` / **`10.49 ms`** / `11.19` / **`11.20 ms`** | **`-43.58 ms`**（5.2× 加速） | `rtt=2.89–2.94 ms`，`ato=40.00 ms` |
| **iPad Wi-Fi 隧道外 lockdown**（port 62078，连续背靠背） | `47.88` / **`52.20 ms`** / `56.52` / **`56.62 ms`** | `5.20` / **`6.51 ms`** / `11.53` / **`15.07 ms`** | **`-45.69 ms`**（8.0× 加速） | `rtt=3.85 ms`，`ato=40.00 ms` |
| **iPad Wi-Fi A 路隧道**（`CoreDeviceProxy` + `rustls` + `jktcp`） | `52.69` / **`56.65 ms`** / `59.78` / **`61.02 ms`** | `10.02` / **`11.67 ms`** / `12.85` / **`13.62 ms`** | **`-44.98 ms`**（4.9× 加速） | `rtt=2.99–3.01 ms`，`ato=40.00 ms` |

#### 2. 外层 TCP 逐包时序摘要（精确到单条 TLS 记录）

以 iPhone（iOS 27.2.1）典型单次查询为例（`W` = 主机外层 socket `poll_write`，`R` = 主机外层 socket `poll_read`，`ato = 40.0 ms` 为 Linux 内核实测延迟 ACK 定时器下限）：

- **A 路 Wi-Fi 隧道（`CoreDeviceProxy`，TLS 1.2 AEAD 记录开销固定 `29 B`；内层 IPv6+TCP 头 `60 B`）**：
  - `quickack=false`（`total = 51.50 ms`）：
    ```text
    W(416B @  0.10ms)   主机发送单条加密记录：内层 IPv6+TCP PSH（完整 GetValue plist 请求）
    R( 89B @  3.46ms)   手机回发 1 条 TLS 记录：60B IPv6+TCP 纯 ACK + 29B TLS = 89B
                        ──► 【+44.88 ms 停顿】Linux 处于 ping-pong 延迟 ACK 模式，扣住外层 ACK
                            最长 40 ms（tcpi_ato=40.0ms）；手机端 CoreDeviceProxy 外层 socket 开着
                            Nagle，因前一条 89B 未获确认而扣住下一条 93B 小记录不发！
    R( 93B @ 48.34ms)   Linux 40 ms 延迟 ACK 触发后，手机立刻吐出 93B = 60B + 4B plist 长度前缀 + 29B TLS
    W( 89B @ 48.38ms)   主机 jktcp 在 0.04 ms 内立刻回发内层纯 ACK（89B），该外层写顺带捎带确认了 R(93B)，
                        因此手机内层与外层都不再卡第二次 40 ms！
    R(404B @ 51.42ms)   手机 3.04 ms 后送达正文：60B + 315B plist XML 正文 + 29B TLS = 404B
    W( 89B @ 51.46ms)   主机 jktcp 立刻回发内层纯 ACK（89B）
    ```
  - `quickack=true`（`total = 9.72 ms`）：
    ```text
    W(416B @  0.05ms) -> R(89B @ 3.72ms) [读后重设 TCP_QUICKACK，Linux 立即回外层 ACK]
                      -> R(93B @ 5.64ms) [仅 +1.92 ms，40 ms 卡顿彻底消失！] -> W(89B @ 5.65ms)
                      -> R(404B @ 9.66ms) -> W(89B @ 9.67ms)
    ```

- **B 路 Wi-Fi 隧道（`RemotePairing`，TLS 1.2 `PSK-AES256-CBC-SHA384` 记录对齐 16B 块）**：
  - 机制完全一致：`60B` 内层纯 ACK → `133B`（`5+16+ceil((60+48+1)/16)*16`），`64B`（4B 长度头）→ `149B`，`375B`（315B 正文）→ `453B`：
  - `quickack=false`（`total = 54.20 ms`）：`W(469B@0.05ms) -> R(133B@3.90ms) -> [+44.01ms 卡顿] R(149B@47.91ms) -> W(133B@47.96ms) -> R(453B@54.15ms) -> W(133B@54.20ms)`
  - `quickack=true`（`total = 11.14 ms`）：`W(469B@0.05ms) -> R(133B@4.22ms) -> [+2.82ms] R(149B@7.04ms) -> W(133B@7.06ms) -> R(453B@11.07ms) -> W(133B@11.09ms)`

- **附带发现 — 隧道外 Wi-Fi lockdown（port 62078）连续请求也会触发同源死锁**：
  - iOS `lockdownd` 回复 plist 时同样把 **4 字节长度前缀**（`4+29 = 33B`）与 **XML 正文**（iPhone `315+29 = 344B` / iPad `314+29 = 343B`）拆成两次独立 TLS 写入：
    - `quickack=false`（连续背靠背，`total = 48.03 ms`）：`W(369B@0.04ms) -> R(33B@3.64ms) -> [+44.35ms 卡顿] R(344B@47.99ms)`
    - `quickack=true`（`total = 6.49 ms`）：`W(369B@0.03ms) -> R(33B@3.72ms) -> [+2.75ms] R(344B@6.47ms)`
  - **为什么 5.2 节中隧道外 `kept.rs` 测出的是 `6.53 ms` 而非 `48.65 ms`**：5.2 节是与隧道查询**交替**运行的，两次 `kept.rs` 调用之间天然间隔了 ~54 ms（大于 Linux `40 ms` 延迟 ACK 定时器），上一次 `R(344B)` 的外层 ACK 已在空闲期间定时发完，下一次 `W(369B)` 发出时没有待确认收包，因此 Linux 未被锁定在 `ping-pong` 延迟 ACK 模式；一旦连续快速查询（间隔 `< 40 ms`），隧道外 `lockdown` 也会落入同样的 40 ms 死锁。而在**隧道内**，无论查询间隔多久，单次查询中 `jktcp` 都会在收到 `R(93B)`/`R(404B)` 后 `0.04 ms` 立即写回内层 ACK `W(89B)`，瞬间让外层连接进入并锁死在 Linux `ping-pong` 模式，因此**每次**孤立查询都必中 40 ms 卡顿。

#### 3. 根因结论与「为何开 `TCP_QUICKACK` 后隧道是 ~10.1 ms 而隧道外是 ~6.5 ms」

1. **原假设完全成立**：50 ms 底噪 = **iOS 侧小包分次写出（Nagle 开启） × Linux 接收端 40 ms 延迟 ACK（`TCP_ATO_MIN = 40 ms`）死锁**。具体到隧道内，卡死点精准发生在**手机内层纯 ACK（`89B`/`133B`）与 4 字节 plist 长度前缀（`93B`/`149B`）之间**；打开外层 `TCP_QUICKACK` 后，A 路、B 路与隧道外背靠背三条链路均立即消除 ~42–45 ms 停顿（iPadOS 26.7.3 与 iOS 27.2.1 行为完全一致）。
2. **剩余 ~3.5 ms 差距的精确拆解**：开启 `TCP_QUICKACK` 后，隧道外直连为 **2 个 Wi-Fi RTT**（请求 → `33B` 4 字节头 → 外层立即 ACK → `344B` 正文，约 `6.5 ms`）；隧道内为 **3 个 Wi-Fi RTT**（请求 → `89B` 内层纯 ACK → 外层立即 ACK → `93B` 4 字节头 → `jktcp` 立即回 `89B` 内层 ACK 解锁手机内层 Nagle → `404B` 正文，约 `10.1–11.7 ms`）。多出的 ~3.5 ms 恰好是 1 个 Wi-Fi RTT，属于双层 TCP 语义固有开销，已无任何人为定时器停顿。
3. **为什么 USB 隧道不受影响**：USB 走 `usbmuxd` Unix 域套接字 + USB bulk 传输，外层不经过内核 TCP 栈，不存在 40 ms 延迟 ACK 定时器，所以仅 `1.0–2.9 ms`。

#### 4. 修复落点与落地状态

| 归属仓库与文件 | 具体改法 | 覆盖范围与说明 |
|---|---|---|
| **`Derrors/idevice`** — `idevice/src/network_session.rs`（`io::TrackedSocket::poll_read`） | **已落地（`Derrors/idevice#14`、`v0.1.68-9`，主仓 `#381`）**：在 `#[cfg(target_os = "linux")]` 下，当 `Pin::new(&mut self.stream).poll_read(cx, buf)` 返回 `Poll::Ready(Ok(()))` 且本次读入字节数 `> 0` 时，对 `self.stream.as_raw_fd()` 重新设置一次 `TCP_QUICKACK = 1`（`setsockopt(IPPROTO_TCP, TCP_QUICKACK)`，忽略一次性错误） | `UsbmuxdProvider`（网络路由）与 `TcpProvider` 所有 Wi-Fi 外层连接都经由 `NetworkSession::connect` 包装成 `TrackedSocket`。**同时修复 A 路 Wi-Fi 隧道（`CoreDeviceProxy`）与隧道外长连热会话（`kept.rs` 连续查询）**；已在 Linux 双机完成延迟、截图、视频流及 `scenarios.py` 回归。 |
| **`Derrors/idevice`** — B 路外层连接（`remote_pairing/tunnel.rs` 调用侧或 `NetworkSession`） | 若后续接入 B 路，让 B 路 `connect_tls_psk_tunnel_native_with_mtu` 传入的外层流复用同一个带 Linux `TCP_QUICKACK` 的 `TcpStream` 薄包装（或走 `NetworkSession::connect`） | `TlsPskStream<S>` 面向泛型 `S: ReadWrite`，直接在传入外层流封装最干净，不污染纯 Rust TLS-PSK 实现。 |
| **`Derrors/jktcp`** | **无需改动** | `jktcp` 已经对内层分段无延迟立即回 ACK（`0.04 ms`），且在收到内层纯 ACK `R(89B)` 时本就不应产生内层写包；卡顿位于外层内核 TCP，改 `jktcp` 无法消除。 |
| **macOS 平台** | **无需改动（已于第 5 小节真机实测确认）** | macOS 默认 `net.inet.tcp.delayed_ack = 3`（自适应流式检测）对交互小包立即回 ACK，隧道内外双机实测均无延迟 ACK 死锁；开启 `TCP_SENDMOREACKS` 与默认无差异。 |

#### 5. macOS 真机补测验证（2026-12-12）

> **测试环境与方法**：
> - **宿主机**：macOS（Darwin 27.2.0），主仓 `main @ 7468b80`（`idevice v0.1.68-9`），系统默认 `net.inet.tcp.delayed_ack = 3`。宿主机自身通过 **Wi-Fi（`en0`）** 接入路由器（两跳无线：Mac → AP → 设备），因此单跳基线 RTT 高于 Linux 有线宿主机（Linux ~2.8–3.0 ms）：
>   - iPhone（`iPhone19,7`，iOS 27.2.1）：探针显式直连 `en0` Wi-Fi IPv4 地址（测试期间 USB 线仍连接，但探针与路由均走独立 `en0` TCP 直连）；同链路 ICMP `ping` min = `5.24 ms`、**P50 = `7.13 ms`**；
>   - iPad（`iPad11,1`，iPadOS 26.7.3）：**完全拔线纯 Wi-Fi**（`en0` IPv6 link-local）；同链路 ICMP `ping6` min = `6.36 ms`（常态 `6.5–7.4 ms`）。
> - **观测方式**：使用与 Linux 5.7 同口径的外层 TCP `poll_write` / `poll_read` 微秒级打点 + macOS `getsockopt(TCP_CONNECTION_INFO)`，先预热 2 次再连续背靠背执行 `LockdownClient::get_value("PasswordProtected")`（`interval = 0 ms`，`n = 30`；同步抽测生产 `Device::passcode_locked` `TrackedSocket` 路径 `n = 20`），并分别拆分统计关键延迟 ACK 区间（隧道外 `R(33B)→R(正文)`、隧道内 `R(89B)→R(93B)`）。

##### （1）macOS 双机默认配置 vs `TCP_SENDMOREACKS` 耗时与分跳对比（`interval = 0 ms`，`n = 30`）

| 设备与链路 | `sockopt` | 总耗时（min / **P50** / P95 / max） | 关键延迟 ACK 区间 `leg2`（min / **P50** / P95 / max） | 内核 `TCP_CONNECTION_INFO` |
|---|---|---|---|---|
| **iPhone 隧道外热 lockdown**（port 62078） | 默认（`none`） | `13.25` / **`16.25 ms`** / `18.97` / `99.63 ms` | `R(33B)→R(344B)`：`4.97` / **`6.41 ms`** / `8.02` / `8.29 ms` | `srtt=10ms rttcur=6ms retx=0` |
| **iPhone 生产 `Device::passcode_locked`**（`n=20`） | 生产 `TrackedSocket` | `12.63` / **`15.14 ms`** / `96.15` / `99.16 ms` | — | 与探针默认路径一致 |
| **iPhone 隧道外热 lockdown** | `TCP_SENDMOREACKS` | `13.18` / **`15.40 ms`** / `19.16` / `101.40 ms` | `R(33B)→R(344B)`：`4.97` / **`6.66 ms`** / `8.45` / `90.92 ms` | `srtt=8ms rttcur=6ms retx=0` |
| **iPhone Wi-Fi A 路隧道**（`lockdown.remote.trusted`） | 默认（`none`） | `21.46` / **`25.78 ms`** / `33.54` / `101.71 ms` | `R(89B)→R(93B)`：`5.01` / **`6.30 ms`** / `9.20` / `13.27 ms` | `srtt=7ms rttcur=9ms retx=0` |
| **iPhone Wi-Fi A 路隧道** | `TCP_SENDMOREACKS` | `22.85` / **`25.42 ms`** / `29.18` / `106.07 ms` | `R(89B)→R(93B)`：`5.09` / **`6.22 ms`** / `8.92` / `87.86 ms` | `srtt=7ms rttcur=8ms retx=0` |
| **iPad 隧道外热 lockdown**（纯 Wi-Fi） | 默认（`none`） | `13.45` / **`15.60 ms`** / `24.10` / `89.69 ms` | `R(33B)→R(343B)`：`2.29` / **`6.39 ms`** / `10.54` / `13.95 ms` | `srtt=10ms rttcur=6ms retx=0` |
| **iPad 隧道外热 lockdown**（纯 Wi-Fi） | `TCP_SENDMOREACKS` | `13.39` / **`15.48 ms`** / `20.75` / `95.43 ms` | `R(33B)→R(343B)`：`3.80` / **`6.75 ms`** / `10.19` / `11.39 ms` | `srtt=8ms rttcur=6ms retx=0` |
| **iPad Wi-Fi A 路隧道**（纯 Wi-Fi） | 默认（`none`） | `21.21` / **`24.83 ms`** / `74.13` / `110.00 ms` | `R(89B)→R(93B)`：`4.98` / **`7.11 ms`** / `9.52` / `91.55 ms` | `srtt=16ms rttcur=7ms retx=0` |
| **iPad Wi-Fi A 路隧道**（纯 Wi-Fi） | `TCP_SENDMOREACKS` | `21.84` / **`25.25 ms`** / `73.35` / `104.75 ms` | `R(89B)→R(93B)`：`5.97` / **`6.94 ms`** / `12.77` / `85.05 ms` | `srtt=7ms rttcur=9ms retx=0` |

##### （2）典型外层逐包时序与边界复核

- **典型逐包时序（iPhone，默认 `sockopt=none`）**：
  - 隧道外（`14.06 ms`）：`W(374B@0.20ms) -> R(33B@8.62ms) -> R(344B@13.78ms)`（`leg2 = +5.16 ms`）
  - 隧道内（`22.72 ms`）：`W(416B@0.37ms) -> R(89B@7.43ms) -> R(93B@13.40ms) -> W(89B@13.78ms) -> R(404B@22.31ms)`（`leg2 = +5.97 ms`）
- **边界复核（确认不会因突发流或间隔变化进入延迟 ACK）**：
  1. **同隧道大包突发后（检验 XNU `delayed_ack=3` 流式检测是否会被截图触发）**：在同一条 `CoreDeviceProxy` 隧道上连截 2 张 PNG（iPhone `240 KB + 286 KB`，iPad `41 KB × 2`）后**零预热**立即连续执行 20 次 `lockdown.remote.trusted` 查询，iPhone P50 = **`26.33 ms`**（第 1 次 `22.72 ms`）、iPad P50 = **`24.63 ms`**（第 1 次 `26.93 ms`），未触发任何延迟 ACK 停顿；
  2. **间隔 50 ms 对照**：iPhone 隧道外 P50 = `14.58 ms`，隧道内 P50 = `26.12 ms`，与背靠背一致；
  3. **本机回环（`127.0.0.1`）纯 Nagle 拆包复现**：服务端启用 Nagle 并拆分 `33B + 344B` 写入（含先发 1 MB 突发再切交互小包），客户端收包间隔 `0.66 ms`（含服务端 `0.5 ms` 人工间隔），无 100 ms 延迟 ACK。

##### （3）macOS 结论

1. **不存在延迟 ACK 死锁，无需改动 `TrackedSocket`**：macOS 默认 `net.inet.tcp.delayed_ack = 3`（XNU 自适应流式检测）仅在持续收到连续满载大包流时启用延迟 ACK，对交互式小包（`33B`/`89B`）默认**立即回 ACK**——与 Linux 进入 ping-pong 模式后扣留 40 ms ACK 恰好相反。双机总耗时（~15 ms / ~25 ms）严格对应两跳 Wi-Fi 下的 **2 × RTT / 3 × RTT**，关键 `leg2` 区间 P50 仅为 **`6.3–7.1 ms`（1.0 × Wi-Fi RTT，0 ms 延迟 ACK 停顿）**，且开启 `TCP_SENDMOREACKS` 与默认无差异。
2. **偶发 ~90–110 ms `max` 尖峰与 TCP 延迟 ACK 无关**：无 TCP 参与的纯 ICMP `ping` / `ping6` 同样每 ~500 ms 出现一次 `83–93 ms` 脉冲抖动（macOS Wi-Fi / `awdl0` 离信道扫描）；在逐包打点中，这 ~95 ms 停顿均匀随机落在 `W→R1`、`R1→R2`、`W2→R3` 任意一跳，而非固定卡在 `R1→R2`。

### 5.8 「统一走隧道」是否实施：评估与结论（2026-12-12）

> 结论：**暂不实施**。单独做收益很小，还有几处实打实的负面影响。B 路真正接入时，用「服务双来源」的方式复用上层代码，A 路不搬迁。决策记录见 [D28](../decisions.md)。

#### 1. 原先高估了能省下的维护成本

5.6 节和 TL;DR 原本把「统一走隧道」当作降低 A/B 双栈维护成本的主要手段，理由是：服务都搬进隧道后，A、B 两路的上层代码只有一套。核对 `Derrors/idevice`（`v0.1.68-9`）源码后发现，这个前提不成立：

- 本文涉及的服务客户端（`InstallationProxyClient`、`AfcClient`、`MisagentClient`、`AmfiClient`、`OsTraceRelayClient`、`CrashReportCopyMobileClient`、`SpringBoardServicesClient`、`ImageMounter`、`LockdownClient`）**同时实现了 `IdeviceService`（经 lockdown `StartService` 连接）和 `RsdService`（经隧道 RSD 连接）**。两种方式连上后得到的是同一个客户端类型，之后的调用代码完全一样。
- 所以将来接 B 路时，每项服务多出来的只有「怎么连上」这一步。在 `ictl-device` 里加一层很薄的服务来源选择（A 路用热 lockdown，B 路用隧道 RSD）就够了，**不需要把 A 路的流量搬进隧道**。
- B 路真正的维护成本在配对、发现、建隧道、错误映射和生命周期管理（见 2.5 节），统一走隧道一项也省不掉。

#### 2. 单独实施的收益

| 可能的收益 | 实测情况 |
|---|---|
| 热路径更快 | 不会。`passcode_locked` 和 `interface_rotation` 走热 lockdown / 热 SpringBoard 会话，现在 0.5–7 ms；搬进隧道是 1–12 ms（5.2 节、5.7 节），反而稍慢 |
| 锁屏时也能用 | 没区别。5.3 节三路复测证明，AFU 锁屏下隧道外和隧道内都不受影响；BFU 下两条路都要先解锁 |
| 传文件更快 | iPhone Wi-Fi 下隧道内 AFC 约 20 MiB/s，隧道外约 13 MiB/s；但实际需要安装 WDA 的 iPad，两边速度基本一样（约 10 MiB/s） |
| 少一次服务 TLS 握手 | 只有 Web Inspector 明显受益：`webinspectord` 的 TLS 握手慢，`kept.rs` 为此专门把归还热 lockdown 会话放到服务 TLS 之前 |

#### 3. 实施后的负面影响

1. **诊断失去独立通道**。下面这些调用正是在「隧道没建起来或者出故障」时才用的：开发者模式检查（`ictl-daemon/src/supervise.rs` 非就绪时排查原因、`wifi.rs` 开启 Wi-Fi 前检查、setup 首次配置流程）、WDA 启动失败时的日志流（`supervise/wda.rs`）、崩溃报告（`devtools.rs`）。搬进隧道后，隧道一出问题，这些诊断手段就一起失效。2026-12-07 CoreDeviceProxy 8192 字节停滞把整条隧道双向卡死，当时能排查，靠的就是隧道外独立的日志通道。
2. **故障影响面变大**。现在每项服务单独开一条连接；搬进隧道后，安装 IPA、拉崩溃报告这类大流量操作，会和读界面、HID、视频流挤在同一条外层 TCP 上。jktcp 或 CoreDeviceProxy 一旦出 bug，受影响的就从「读界面和触控」扩大到全部功能。
3. **回归风险大**。`kept.rs` 现在把 `StartService` 的错误分成三类（`KeepAndFail` / `DropAndFail` / `DropAndRetry`），搬进隧道后要换成隧道断开、丢弃重建的另一套语义；iPad 的 WDA 路径也会被牵动，350 多条回归用例都要重跑。
4. **`kept.rs` 一行也省不掉**。锁屏和设备信息的兜底查询、`set_wifi_connections`、`heartbeat`、`CoreDeviceProxy` 建隧道本身都还得走 lockdown（5.6 节最后一行），搬迁之后只会多出一套隧道内服务的管理代码。

#### 4. 结论与后续

- **现在不实施**。A 路保持现有分工：隧道外热 lockdown 加 11 项服务，隧道内承载读界面、HID、截图、视频、App 启动等 CoreDevice 能力。
- **B 路启动时**，作为 B 路阶段 1 的一部分，给 `ictl-device` 的服务入口加「服务来源」抽象：A 路继续用热 lockdown，B 路改用隧道内对应的 `*.shim.remote` 和 `lockdown.remote.trusted`。A 路不搬迁，诊断通道保持独立。
- **可选的单项评估**：如果 Web Inspector 的连接耗时或 `kept.rs` 里那段绕行逻辑成了实际痛点，先在 Wi-Fi 下对比隧道外和隧道内的冷连接耗时，差距明显再单独迁这一项。
- **重新评估的时机**：苹果收紧或取消网络 lockdown 的 `StartService`；或者 B 路成为主力路线、A 路只剩 USB 兜底。

---

## 参考资料

- [Jackson Coxson — RPPairing Protocol Specification](https://jkcoxson.com/blog/rppairing-spec)
- [Frida 16.3.0 Released（CoreDevice / RemoteXPC 架构说明）](https://frida.re/news/2024/05/31/frida-16-3-0-released/)
- [NowSecure — The Road to Frida iOS 17 Support and Beyond](https://www.nowsecure.com/blog/2024/08/14/the-road-to-frida-ios-17-support-and-beyond/)
- [Apple Developer — Pairing your devices with your Mac](https://developer.apple.com/documentation/xcode/pairing-your-devices-with-your-mac)
- [Apple Developer — Managing your simulated and physical devices in Device Hub](https://developer.apple.com/documentation/Xcode/managing-your-simulated-and-physical-devices-in-device-hub)
- [Apple Developer — iOS & iPadOS 27 Release Notes](https://developer.apple.com/documentation/ios-ipados-release-notes/ios-ipados-27-release-notes)
- [Apple Platform Security — HomeKit communication security（Ed25519 / HAP 配对模型参考）](https://support.apple.com/en-asia/guide/security/sec3a881ccb1/web)
- [pymobiledevice3 Documentation](https://doronz88.github.io/pymobiledevice3/)
- [go-ios `ios/tunnel` Package](https://pkg.go.dev/github.com/danielpaulus/go-ios/ios/tunnel)
- [remote-device（npm — 基于 iOS 27 Device Hub 的免线配对 CLI）](https://www.npmjs.com/package/remote-device)
- [Bytetally — What Is `remotepairingd` on Mac?](https://bytetally.app/en/process/remotepairingd/)
- [Hex-Rays Docs — Debugging iOS Applications using CoreDevice](https://docs.hex-rays.com/docs/user-guide/debugger/debugger-tutorials/ios_debugging_coredevice)
- 本地核对源码：`Derrors/idevice`（`idevice/src/remote_pairing/`、`idevice/src/services/rsd.rs`、`idevice/src/tunnel.rs`）及本项目 `crates/ictl-device/`、`crates/ictl-daemon/`、`crates/ictl-webinspector/`。
