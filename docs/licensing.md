# 许可证

## 结论

- 本项目自己的代码使用 **MIT**。
- 可以做到：依赖中没有 GPL 代码被链接进本项目的二进制。
- 但依赖里有 **MPL-2.0**（文件级 copyleft），vendor 和修改这些文件时要遵守 MPL，见下文。这一点比早期分析（"全部 MIT"）更严格，是读源码后修正的。

## 依赖许可证（按源码和 crates.io 核实，2026-12）

| 依赖 | 用途 | 许可证 | 使用方式 | 义务 |
|---|---|---|---|---|
| idevice（fork Derrors/idevice `v0.1.68-10`） | 设备通讯 | MIT | git 依赖（`[patch.crates-io]`，我们维护的 fork）；`ictl-device/src/media.rs` 与 HID 键码表改写自它的 tools，日志改用其 `os_trace_relay` 与 `stream_flags::LIVE`（MIT） | 保留版权声明 |
| jktcp（fork Derrors/jktcp `v0.1.8-4`） | 用户态 TCP（idevice 间接依赖） | MIT | git 依赖（`[patch.crates-io]`，我们维护的 fork） | 同上 |
| plume_core（Impactor） | Apple ID、开发者 API、描述文件、证书 | **MPL-2.0**（目录内 LICENSE） | vendor 到 `vendor/plume_core`，源码改动见 `THIRD_PARTY.md`（`certificate.rs` 适配 rcgen 0.14 与 `rsa 0.10.0` 及 `0600` 原子写私钥；`anisette_data.rs` 取头时不再把值转小写，#171），另改了 Cargo.toml（展开 workspace 继承、reqwest 用 `rustls-no-provider`、omnisette 只开远程 anisette） | 以 MPL-2.0 随仓库提供源码；文件头保留 |
| plume_store（Impactor） | 账号会话存储 | MIT（Impactor 根 LICENSE） | vendor 到 `vendor/plume_store`，`src/store.rs` 改为同步原子写入（`0600`、`fsync`、改名）以支持多实例共享账号目录 | 保留版权声明（`vendor/plume_store/LICENSE-MIT-Impactor`） |
| omnisette（Impactor 3rdparty） | anisette 数据 | **MPL-2.0**（目录内 LICENSE；早期文档误写为 MIT，读源码后更正） | vendor 到 `vendor/omnisette`，`src/lib.rs` 加了 v3 服务地址的 getter/setter，`src/remote_anisette_v3.rs` 增加 15s 连接 / 30s 请求超时并消除服务端异常与断连时的 `panic!`/`.unwrap()` 和 WebSocket 死循环（#224），新增 `src/state_file.rs` 为多实例提供带锁原子读写与来源校验（改动处均有 `// iphone-control:` 注释，保持 MPL-2.0）；Cargo.toml 把本地 anisette 改成可选 feature `local-anisette`，本项目不启用，所以不编译没有许可证声明的 `android-loader`/`sysv64` 和 AGPL-3.0 的 `remove-async-await` | 同 plume_core |
| plume_utils（Impactor） | Bundle、Signer | MIT（Impactor 根 LICENSE） | **未 vendor**：`ictl-sign/src/bundle.rs` 改写自它的 `bundle.rs`，签名流程在 `ictl-sign/src/lib.rs` 重写 | 文件头注明来源和版权 |
| apple-codesign 0.29.0 | 代码签名 | **MPL-2.0** | vendor 到 `vendor/apple-codesign`（Impactor 打过 0o755 权限补丁的副本；去掉了上游的 tests/、docs/、src/testdata/；升级 `zip`/`dialoguer`/`rsa 0.10.0` 并关闭 `object` 的默认 `compression` 特性以消除安全告警），经 `[patch.crates-io]` 替换 | 以 MPL-2.0 随仓库提供源码 |
| rmcp 3.15.0 | MCP SDK | Apache-2.0（部分历史代码 MIT） | crates.io 依赖 | 保留 NOTICE/版权声明 |
| tokio、reqwest、quick-xml、image、clap、serde 等 | 通用 | MIT / Apache-2.0 | crates.io 依赖 | 保留声明：`THIRD_PARTY_LICENSES.html` 由 cargo-about 按 Cargo.lock 生成，含许可证全文，放在每个发布的压缩包里（.deb 里在 `/usr/share/doc/iphone-control/`），和 `LICENSE`、`THIRD_PARTY.md` 一起 |
| WebDriverAgent（Appium） | 手机端代理 | BSD-3-Clause（Facebook 原始） | 第一次签名前在用户的机器上下载 Appium 官方的未签名真机包（v16.15.3，校验 sha256）打成 IPA，项目本身不分发；计划改为本项目 macOS CI 编译 | 不分发时没有义务；改为自己编译并分发时要保留 BSD 声明 |
| usbmuxd | USB 守护进程 | **GPL-3.0**（以其 README 为准；GitHub 显示 GPL-2.0 有误） | 系统包（Linux 上用发行版的包，.deb 只声明依赖；macOS 自带），独立进程，不链接 | 不随项目分发，没有额外义务（以前的 Docker 镜像里带着它，要提供对应源码） |

## MPL-2.0 怎么处理

MPL-2.0 是按文件计算的弱 copyleft：

- 我们自己新写的文件可以是 MIT，与 MPL 文件编译进同一个二进制没问题。
- 我们修改过的 MPL 文件（例如 `vendor/plume_core/src/auth/anisette_data.rs`、`vendor/omnisette/src/remote_anisette_v3.rs` 及 Impactor 打补丁后的 `vendor/apple-codesign`）必须继续保持 MPL-2.0，并在分发二进制时让接收者能拿到这些文件的源码。仓库公开即可满足。
- 做法：`vendor/` 下每个上游目录保留原 `LICENSE` 和文件头；`THIRD_PARTY.md` 列出每个文件的来源、上游提交号和改动摘要。

## 依赖许可证检查

`packaging/licenses/about.toml` 列出允许的许可证（MIT、Apache-2.0、BSD、ISC、MPL-2.0 等）。依赖里出现列表以外的许可证（例如 AGPL、没有许可证声明的 crate）时 cargo-about 报错，CI 和发布都会失败，要人看过再决定。

## 不能分发的东西

| 东西 | 原因 | 处理 |
|---|---|---|
| 开发者镜像（DDI、Cryptex 组件、BuildManifest） | 苹果的文件 | 运行时下载到 `ddi/` 缓存；发布包和仓库都不包含。下载来源默认与 pymobiledevice3 一致（社区维护的镜像仓库），也允许用户指向从 Xcode 提取的目录 |
| XCTest.framework 等苹果框架 | 苹果的文件 | 编译 WDA 时不嵌入（Appium 官方包也不带），由手机上的开发者镜像提供 |
| 证书、描述文件、配对记录、Apple ID 会话 | 用户秘密 | 只在用户的数据目录里，`.gitignore` 排除 |

## 其它合规提示

- 免费开发者账号（Xcode Free Provisioning）签出的描述文件只适合个人在自己设备上使用。
- 登录时 anisette 数据默认来自第三方服务（Impactor 的默认值）。文档要明确说明，并允许改成自建服务。
- 本项目不包含、也不帮助绕过任何 iOS 安全机制：重启后首次解锁、XCTest 自动化授权都需要用户本人在手机上完成。
