# 第三方组件

本项目自己的代码以 MIT 发布。下列组件保留各自的许可证。详细分析见 [docs/licensing.md](docs/licensing.md)。

| 组件 | 版本 / 提交 | 许可证 | 引入方式 | 改动 |
|---|---|---|---|---|
| [DeviceKit](https://github.com/devicekit/DeviceKit/blob/fab82bd988405367c915143e293479f481e93ba0/Source/Device.generated.swift) | `fab82bd988405367c915143e293479f481e93ba0` | MIT | `crates/ictl-types/src/models.rs` | 提取 iPhone 和 iPad 的硬件标识与型号名称 |
| [idevice](https://github.com/jkcoxson/idevice) | 我们维护的 fork [Derrors/idevice](https://github.com/Derrors/idevice)（tag `v0.1.68-7`，提交 `101ffc4`） | MIT | git 依赖，`[patch.crates-io]` | fork 上的改动：lockdown TLS 配对身份校验与网络发现加固；HTTP/2 RFC 9113 流控/窗控/PING/PADDED 修复、接收窗合并、16 KiB 读缓冲移至堆、文件传输切片借用消拷贝与发送超时/取消防连接污染；`rsa 0.10.0` + `x509-cert 0.3.1` 升级（消除 RUSTSEC-2023-0071）及配对私钥 `Debug` 脱敏；usbmuxd（16 MiB 上限）/XPC/AFC/DVT/`os_trace_relay` 边界检查、64 MiB 限额与按需递增读入（`read_exact_growing`，避免伪造大长度预分配）、`send_plist`/`send_bplist` 合并 4 字节头与正文单次写出、跳过合法帧内的非日志 `os_signpost` 记录、HEVC 乱序回绕修复；TCP keepalive + `TCP_USER_TIMEOUT`、唯一安装暂存路径、每设备 TLS 配置缓存（缓存键改 SHA-256 摘要，不驻留私钥明文）、`LockdownClient::start_service_stream` 复用已认证 lockdown 会话启动服务、`os_trace_relay` 独立特性与 `stream_flags::LIVE`、`launch_application_with_payload_url`、`PasteboardServiceClient::set_items`、`utils::ns_error` 递归 `NSKeyedArchive` 解包、`IdeviceError::InternalError` 显示明细、`PayloadHeader::return_value`、DVT 放宽负载/aux 解码以保活读循环、`RemoteServerClient::spawn_reader` 按值分发消克隆并对未请求推送设 256 条上限（满时丢最旧，绝不背压 reader）且公开 `ProcessControlClient::launch_with_options` 与结构化 `DvtError::LaunchFailed`、`UniversalHidServiceClient::default_timestamp` 锚定首次 `SystemTime` + 单调 `Instant`（防重启回跳与 NTP 回拨）、`build_screen_video_offer` / `MediaNegotiationBlob::video_offer` 码率上限参数化、`CoreDeviceProxy::with_mtu` 单次写出 8192 字节上限（`MaxWriteChunk`，避免 iOS CoreDeviceProxy TLS 8192 字节读取停滞）及 doctest 修复 |
| [jktcp](https://github.com/jkcoxson/jktcp) | 我们维护的 fork [Derrors/jktcp](https://github.com/Derrors/jktcp)（tag `v0.1.8-3`，提交 `535c381`） | MIT | git 依赖，`[patch.crates-io]` | fork 上的改动：滑动发送/接收窗 + RFC 7323 Window Scale + 动态 RTT/RTO 重传 + RFC 6582 NewReno 部分 ACK 快速恢复 + 部分分片 ACK 推进 + 零窗探针 + 保活 + 取消安全 `StreamHandle` + `poll_shutdown` 真实 TCP 半关闭（`FinWait1`/`FinWait2`，Wi-Fi WDA 待真机验证）、`AdapterHandle::is_closed` 供上层预检已关闭隧道、`Ipv4Packet`/`TcpPacket` 头与长度边界校验、`bind_udp(0)` 尝试上限（4096）与 `SendUdp` 写错立即 `fail_all`、公平轮询批量排空、有界 UDP 队列（满载丢最旧）与写超时 |
| [rmcp](https://github.com/modelcontextprotocol/rust-sdk) | 3.12.1 | Apache-2.0（部分历史代码 MIT） | crates.io | 无 |
| [apple-codesign](https://github.com/indygreg/apple-platform-rs) | 0.29.0（取自 Impactor `3rdparty/apple-codesign-0.29.0`） | MPL-2.0 | `vendor/apple-codesign`，`[patch.crates-io]` | Impactor 的 0o755 权限补丁（上游提交 428b42f）；本仓库删掉了上游的 `tests/`、`docs/`、`src/testdata/`（单元测试的证书和密钥样例）、`Cargo.lock`、`Cargo.toml.orig`；`Cargo.toml` 去掉 `[[test]]` 目标、`zip` 升到 9.5.1、`dialoguer` 升到 0.12、`object` 改为 `default-features = false, features = ["macho"]`（去掉未用 `ruzstd` 及 RUSTSEC-2026-0344）、`rsa` 升至 `0.10.0` 并改用 `getrandom 0.4` `SysRng`（消除 RUSTSEC-2023-0071，`src/cryptography.rs`/`src/certificate.rs`/`src/remote_signing/session_negotiation.rs` 做 `rsa 0.10` API 适配）；按 D25 对未用功能做纯增量 `#[cfg(feature = ...)]` 门控（不删 `.rs` 文件，`default` 保留上游全部功能，`plume_core` 以 `default-features = false` 仅编 Mach-O/Bundle 签名核心）：改动文件为 `Cargo.toml`（新增 `cli`/`dmg`/`ecdsa`/`os-keychain`/`pfx`/`reader-inspect`/`remote-signing`/`stapling`/`verify`/`xar` 特性并完善 `notarize`/`yubikey` 独占依赖，`[[bin]] rcodesign` 加 `required-features = ["cli"]`，移除零引用的死依赖 `md-5`/`x509`，将仅测试用的 `tempfile` 移至 `dev-dependencies`）、`src/lib.rs`（门控上述可选模块导出）、`src/error.rs`（门控仅属于可选特性的错误枚举分支）、`src/cryptography.rs`（门控 `remote-signing` 的 `PublicKeyPeerDecrypt`、`ecdsa` 的 `InMemoryEcdsaKey`/`EcdsaP256` 并在关闭时由 `from_pkcs8_der` 返回明确错误、`pfx` 的 `parse_pfx_data`、`xar` 的 `XarChecksumType` 转换、`cli` 的 `clap::ValueEnum`、`yubikey` 的 OAEP 后处理）、`src/signing.rs`（门控 `sign_dmg`/`sign_xar` 及对应分支）、`src/reader.rs`（保留核心 `PathType`，将 YAML/XML 详情读取移入 `reader-inspect` 并门控 DMG 探测分支）、`src/policy.rs`（门控 `clap::ValueEnum` 及单测 `pem` 辅助函数）、`src/macos.rs`/`src/windows.rs`/`src/yubikey.rs`（门控 `PublicKeyPeerDecrypt` 及 `to_public_key_peer_decrypt`），从而从工作区 `Cargo.lock` 裁掉 77 个未用传递依赖并彻底消除 `spake2`/`curve25519-dalek`（RUSTSEC-2026-0620）与 `crypto-bigint 0.5.5`（RUSTSEC-2026-0387）；其余源码未改（因此 vendor 里的单元测试不能运行，本仓库也不跑它们） |
| [Impactor](https://github.com/claration/impactor) `plume_core` | v2.7.2（提交 b13d99559febd63e3710dfdd0ef8cdd78d10ae13） | MPL-2.0 | `vendor/plume_core` | `src/utils/certificate.rs` 生成证书请求的几行改成 rcgen 0.14 的写法（和本项目共用一份 rcgen，同样只开 `ring`、`pem`），`rsa` 升至 `0.10.0` 并改用 `getrandom 0.4` `SysRng`（消除 RUSTSEC-2023-0071）；`src/auth/anisette_data.rs` 的 `get_header` 不再把头的值转成小写（上游把 `X-MMe-Client-Info` 发成小写，苹果回 403，#171；改动处有注释）；`src/utils/certificate.rs` 写开发私钥改成写临时文件（一开始就是 0600）、fsync、改名（`write_private`，多实例共用账号目录，原来原地写、按 umask 是 0644）；`src/auth/anisette_data.rs`、`src/auth/account/{login,mod,token,two_factor_auth}.rs` 与 `src/developer/session.rs` 消除 anisette 刷新/时钟回拨/过期检查/服务端响应解包与空错误数组下标的 `panic!` 和 `.unwrap()`，并拆出 `Error::AnisetteExpired` / `Error::AnisetteHeaderInvalid` 供 `ictl-sign` 归类（#327）；其余源码未改；Cargo.toml 把 workspace 继承展开成显式版本、修正 omnisette 路径；reqwest 用 `rustls-no-provider`（不编 aws-lc-rs）；omnisette 改为 `default-features = false, features = ["remote-anisette", "remote-anisette-v3"]` |
| Impactor `plume_store` | 同上 | MIT | `vendor/plume_store` | `src/store.rs` 的 `save`/`save_sync` 改成同步地写临时文件（0600）、fsync、改名、fsync 目录（`write_whole`；原来 `save` 用 `tokio::fs` 原地写，调用方放弃 future 时可能写一半，没加锁的读者也可能读到半截；多实例共用账号目录，见 docs/dev/multi-instance-plan.md 4.2）；Cargo.toml 展开 workspace 继承 |
| Impactor `omnisette` | 同上 | MPL-2.0 | `vendor/omnisette` | `src/lib.rs` 加了 `anisette_url_v3()`/`set_anisette_url_v3()`（原来 v3 地址没有 setter，自建 anisette 服务配不进去）；`src/remote_anisette_v3.rs` 给 `make_reqwest` 加上 15 秒连接 / 30 秒总超时（仅本机回环地址跳过代理，公网仍走系统代理），去掉 `get_headers`/`get_anisette_headers`/`provision`/`bin_deserialize_16`/`base64_decode` 在服务端异常或断连时的 `panic!`/`.unwrap()` 与 WebSocket 断连死循环（改动处均有 `// iphone-control:` 注释，文件仍是 MPL-2.0）；新增 `src/state_file.rs`（同样 MPL-2.0）：`state.plist` 在文件锁 `state.lock` 下重读、配置、原子写（0600、fsync、改名），配置时用的地址记在 `AnisetteState.provisioned_by`（和状态同一个文件；旧版本写的没有，读作「来源未知」，旧版本读新文件时忽略这个字段），`get_anisette_headers` 改用它（`provision_shared`），并在发出请求前核对要发的那份状态的来源（`AnisetteConfiguration::set_require_known_origin`、错误 `OriginMismatch`/`OriginUnknown`），供多实例共用账号目录（docs/dev/multi-instance-plan.md 4.2、10.5）；Cargo.toml 展开 workspace 继承，`remote-anisette-v3` 多依赖 `tokio`（`time`，轮询文件锁）；reqwest 用 `rustls-no-provider`；本地 anisette（StoreServicesCore，要苹果 Android 版的 `libstoreservicescore.so` 和没有许可证声明的 git 依赖 `android-loader`）改成可选 feature `local-anisette`，默认 feature 里保留与上游一致，本项目不启用（只用远程 anisette v3）；移除源码零引用的 3 个 macOS 依赖（`dlopen2`、`objc`、`objc-foundation`） |
| Impactor `plume_utils` | 同上 | MIT | 未 vendor；`crates/ictl-sign/src/bundle.rs` 改写自其 `bundle.rs` | 增加 `BundleType::XCTest`，修复 `.xctest` 漏签 |
| idevice tools | v0.1.68 | MIT | `crates/ictl-device/src/media.rs`、`hid.rs` 的按键/键码表改写自 `tools/src/coredevice_stream.rs`、`hid.rs` | 去掉日志、改错误类型 |
| [WebDriverAgent](https://github.com/appium/WebDriverAgent) | v16.15.3（Appium 官方构建，sha256 2176793538d9…） | BSD-3-Clause | 第一次签名前在用户的机器上下载、校验，打成未签名 IPA，不随项目分发；计划改为本项目 macOS CI 编译 | 不嵌入苹果框架 |
| [usbmuxd](https://github.com/libimobiledevice/usbmuxd) | 系统包（Linux；macOS 自带） | GPL-3.0 | 独立进程，不链接，不随项目分发（.deb 只声明依赖它） | 无 |

**不随项目分发**：开发者镜像（DDI/Cryptex）、XCTest.framework 等苹果文件；证书、描述文件、配对记录、Apple ID 会话等用户数据。

因为不启用 omnisette 的默认 feature，AGPL-3.0 的过程宏 `remove-async-await` 和没有许可证声明的 `android-loader`/`sysv64` 都不会被编译。

完整的传递依赖许可证清单 `THIRD_PARTY_LICENSES.html` 由 cargo-about 0.9.3 按 `Cargo.lock` 生成（配置 `packaging/licenses/about.toml`），放在每个发布的压缩包里，.deb 里在 `/usr/share/doc/iphone-control/THIRD_PARTY_LICENSES.html`。vendor 组件的许可证文件在仓库的 `vendor/<组件>/` 里。

## DeviceKit

Copyright (c) 2015 Dennis Weissmann

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
