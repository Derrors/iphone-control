# 项目整体架构 Review 与彻底优化改造计划（2026-12-25，基线 v0.5.5 + #437）

> **现状（2026-12-27 已完结归档）**：本轮方案（阶段 0 → 阶段 8）已全部实施完成并合入主线（`29de9b1..348c028` 共 23 个主仓 PR、4 个自维护 fork PR / 2 个新 tag，本机部署就绪）。下方「实施记录」写明每一阶段与批次的最终处理结果；「零」至「四」节保留 2026-12-25 定稿时的原文不改，仅作历史记录，其中的行号、文件名与旧状态请以最新代码与当前文档为准。
>
> - **起止代码基线**：
>   - `iphone-control`：起点 `main @ 29de9b1`（`v0.5.5` + `#437` 控制接口实时按键 `Request::Keys`）→ 收官 `main @ 348c028`（PR `#464`）；
>   - `Derrors/idevice`：`v0.1.68-9`（`fb9a4d7`）→ `v0.1.68-10`（`7efd57c`）；
>   - `Derrors/jktcp`：`v0.1.8-3`（`535c381`）→ `v0.1.8-4`（`bcbcd75`）。
> - **既有与新增决策承接**：
>   - 现行架构以 [architecture.md](../../architecture.md) 与 [decisions.md](../../decisions.md)（D1–D29 及本轮新增 [D31](../../decisions.md#d31ai-任务内-webeval-强制人工确认门禁与编译期-witness-收口2026-12-26)、[D32](../../decisions.md#d32控制台局域网-https-采用本机持久根-ca--动态叶子-san并清退旧版降级双写文件2026-12-26)，未占用 `D30` 编号）为准，回归用例登记见 [regression-cases.md](../regression-cases.md)（本轮新增 `#388`–`#402`）；
>   - 承接上一轮完结方案 [review-and-refactor-plan-2026-12-v2.md](review-and-refactor-plan-2026-12-v2.md)（D24 Workspace 无环分层且**不强拆 `ictl-daemon` 内部强耦合的单设备状态机出新 crate**、D25 自维护 fork 服务本项目且严控无序分叉、D26 彻底删除 0.3.x 降级写入并保留加载期单向升级迁移、D28 服务双来源、D29 Windows 11 实验性边界）；
>   - 承接 2026-12-11 用户已拍板落地的 [stage-5b-protocol-comparison.md](stage-5b-protocol-comparison.md) 第四节决议：**维持 H3（本地帧级 HEVC RTP 管线，强绑 WebCodecs / `watched` / RCTL 语义）与 D3（`ictl-ax/src/dtx.rs` 自留约 140 行严格 DTX 帧校验），本轮无新反证，不重开下沉**。
> - **公开仓库安全披露纪律**：原方案定稿时涉及的安全条目（`B4`、`N2`、`idevice` 调试日志脱敏）均已在本轮完成修复与合入；正文保持仅记录代码位置、防御不变量、修复规格与验收要求，不记录利用路径。
> - **原文证据分级标记**：正文每项问题保留定稿时的 `[线上实测]`、`[源码核实]`、`[源码推断]` 或 `[待核]` 标记。

---

## 实施记录（2026-12-26 ～ 2026-12-27）

本轮严格遵循「先修缺陷、再搬代码」「自维护 fork 批量收敛」「性能项基准一票否决」三条铁律，共合入 **23 个主仓 PR**（`29de9b1..348c028`）与 **4 个自维护 fork PR / 2 个新 tag**，新增 15 条回归用例（`#388`–`#402`）与 2 条 ADR（`D31`、`D32`）：

| 阶段 / 批次 | PR / Commit / Tag | 回归用例 / ADR | 最终结果与要点 |
|---|---|---|---|
| **阶段 0**（基准裁定与 ADR） | 本机 `--release` + `GlobalAlloc` 实测；ADR 随 `PR-1C` / `PR-2D` / `PR-2F` 合入 | `D31`、`D32`（未占用 `D30`） | 实测证伪并放弃 **P-1 / PR-6A**（`!watched` 10 s 仅 9.09 ms / 0.091% CPU）与 **P-6a**（0.115 ms）；确认保留并落地 `P-2`、`P-3`、`P-4a/b`、`P-6b` |
| **PR-7A**（落地页与安全文档纠偏） | `#441`（`209bd52`） | — | 修复英文落地页断图、补齐 SEO / manifest 与 `hreflang="x-default"` 一致性、统一中文架构图机械蟹暖橙配色、新增 `tests/check_assets.py` 守卫并纠正安全文档事实冲突 |
| **阶段 1 · PR-1A**（`B4` / Q1-A） | `#442`（`34f2f4c`） | `#388` | `vendor/omnisette` 远程 v3 强制启用 TLS 证书校验（系统根 + `APPLE_ROOT` 隔离苹果端点），新增可选 `ICTL_ANISETTE_CA` 并接入三方环境变量对账 |
| **阶段 1 · PR-1B**（`B6`） | `#443`（`e842192`） | `#389` | `HidSession` 将按键、全部键盘键码与全部触控入口统一纳入 `InputRecovery` 状态恢复 |
| **阶段 1 · PR-1C**（`N2` / Q4-A） | `#444`（`0f5e28b`） | `#390`、`D31` | AI 任务内（无论是否设 `--app` 范围）调用 `Request::WebEval` 强制先选页、释放锁与准入凭证、单次人工确认，并在批准后复核页面身份防 TOCTOU |
| **阶段 2 · PR-2A**（`B1`+`B2`+`B3`+`B9`） | `#445`（`7dc421c`） | `#391` | 修复折叠屏 AX 命中坐标、Wi-Fi 发现配对刷新、锁屏错误序与 `touch_and_hold` 参数校验 |
| **阶段 2 · PR-2B**（`S1`+`B8`+`S6-mdns`+`S6-ax`） | `#446`（`99df3fc`） | `#392` | `doctor` 非控设备 Wi-Fi 探测移出设备锁、`resolve_app` 负缓存、mDNS 与 AX 关停竞态收口 |
| **阶段 2 · PR-2C**（`S4`+`S6-line` 等） | `#447`（`6889758`） | `#393` | HTTP MCP 活跃任务会话免于 LRU 淘汰、IPC/桥接有界行读取与 `Host`/`OsStr` 校验收紧 |
| **阶段 2 · PR-2D**（`B7` / Q3-A） | `#448`（`e442cf7`） | `#394`、`D32` | `viewer --lan` 升级为本机持久根 CA（`ca.pem` / `cert.pem`）+ 动态叶子 SAN 热重签（`bundle.pem`），单向迁移并清退旧版 `key.pem` / `names.json` 双写 |
| **阶段 2 · PR-2E**（`S3`+`A6-b`） | `#449`（`abd8c5d`） | `#395` | 控制台隐藏标签页自动挂起视频流与弱网退出升级去抖 |
| **阶段 2 · PR-2F**（`A6-a` / Q4-A） | `#450`（`db9c8c2`） | `#396`、`D31` | 在 `ictl-tasks` 建立常规车道 / `WebEval` / 高危按钮三条编译期 Witness 凭证链并移除可伪造公开 `Admission` 枚举 |
| **阶段 3 · fork 治理**（`PR-3A` / `PR-3B` + `P-3` / `P-6b`） | `Derrors/jktcp` `#7`（`e1f5606`）+ `#8`（`bcbcd75`）→ tag `v0.1.8-4`<br>`Derrors/idevice` `#15`（`50daf9c`）+ `#16`（`7efd57c`）→ tag `v0.1.68-10` | — | 合入隧道关闭专用信号、异族 IP / UDP 长度与 `FinWait1/2` 超时、`RUST_LOG=debug` 脱敏、`browse` 末帧、`RunningProcess.start_date`、`InvalidService` 映射、Windows `usbmuxd` 500 ms 超时、CDTunnel IPv6 同族校验及 `P-3`/`P-6b` 零拷贝优化，用户批准后各打 1 个新 tag |
| **阶段 3 · PR-3C**（`A2`） | `#451`（`6fd8702`） | `#397` | 主仓切换至 `idevice v0.1.68-10` 与 `jktcp v0.1.8-4`，删净主仓 3 处裸协议与英文错误字符串绕过，全量登记入 `THIRD_PARTY.md` |
| **阶段 4 · PR-4A** | `#452`（`dbd9ee8`） | `#398` | 移除 Windows 静默空操作 `unixfs::DirBuilderExt::mode`，统一 6 处敏感/状态目录 ACL 收口 |
| **阶段 4 · PR-4B**（`B5` / Q2-A + `B10-win`） | `#454`（`e898c4a`） | `#399` | 统一 Windows 路径规范化、单快照 `descends_from` 与任务/守护校验；按 Q2-A 保持 `own_wifi_discovery` 默认值不变，待 Windows 11 真机对比后再定 |
| **阶段 4 · PR-4C** | `#455`（`b61c511`） | `#400` | Windows CI 全量运行 `tests/viewer/*.test.mjs` 并统一命名管道 `listenPath` 辅助 |
| **阶段 5 · PR-5A**（零行为变化） | `#456`（`8bb6189`） | — | 拆分 `doctor/redact.rs` 与 `ictl-device` 内聚子模块 |
| **阶段 5 · PR-5B**（零行为变化） | `#457`（`12b1b6b`） | — | `apps/iphone-control` 直接依赖 `ictl-protocol`，去重快照 DTO、`CappedLineReader` 与 HTTP MCP 设备绑定（`binding.rs`） |
| **阶段 5 · PR-5C**（零行为变化） | `#458`（`c2cd24c`） | — | 默认构建门控裁剪 `debug-cmds` / `xctest` 依赖并清理死代码 |
| **阶段 6 · PR-6A**（`P-1`） | 放弃 | — | 按阶段 0 基准实测证伪放弃（`!watched` 10 s 仅 9.09 ms / 0.091% CPU） |
| **阶段 6 · PR-6B**（`P-2`） | `#459`（`76ebbb4`） | — | 仅落地 `P-2`（视频消息源头预组 `Bytes` 实现 `Pipe` 零拷贝投递）；按阶段 0 基准放弃 `P-6a` |
| **阶段 6 · PR-6C**（`P-4a`+`P-4b`） | `#460`（`bc6367d`） | — | `ictl-ax` 定长 `bplist00` 热点模板缓存（`P-4a`，实测 209.9×）与 `node::text` 单遍 ASCII 快路径（`P-4b`，实测 1.95×） |
| **阶段 6 · PR-6D** | `#461`（`8bcf236`） | — | `notify.rs` 与 `omnisette` 复用共享 `reqwest::Client`（fork 侧 `P-3`/`P-6b` 已随阶段 3 新 tag 落地） |
| **阶段 8 · PR-8A**（Q5-a） | `#462`（`fc8748d`） | `#401` | 控制台网页接入 `Request::Keys` 聚焦式物理键盘实时按键直通（独立 `S.hidCapable`、IME/安全门禁与前端全量单测） |
| **阶段 8 · PR-8B**（Q5-b） | `#463`（`7fff9d8`） | `#402` | Windows 平台 `ictl-video` 优先探测 NVENC / QSV 硬件 H.264 编码器并自动回退 x264，`doctor` 同步提示 |
| **阶段 7 · PR-7B**（文档收尾与归档） | `#464`（`348c028`）及本归档 PR | — | 全仓 Windows 11 与近期特性文档同步、删除未部署 `landing/{sitemap.xml,robots.txt}`、CI 增加 `!landing/**`、归档前期 4 份历史方案并清零死链；本归档 PR 将本方案补齐实施记录移入 `docs/dev/archive/` 并与上一轮归档串联 |

---

## 零、三条贯穿全程的工程铁律

1. **先修缺陷、再搬代码；行为变化与纯代码搬迁绝不混在同一个 PR**。
   - 阶段 1–4 专注修复安全边界、状态机、跨平台与磁盘状态缺陷，每个问题配齐具名回归单测与变异核验；
   - 阶段 5 仅做纯代码搬迁、死代码删除与编译期特性裁剪，验收硬标准为：**磁盘格式与线上行为零变化、`cargo tree` 符合目标、既有单测全部保留通过、默认特性与 `--all-features` 两套 `clippy -D warnings` 全绿**。
2. **自维护 fork 直接服务本项目、不向上游提 PR，但严控分叉复杂度（D25）**。
   - `Derrors/jktcp` 与 `Derrors/idevice` 按**“一批一个 tag”**收敛推进，仅合入有确凿源码依据的修复与主仓去绕过能力；
   - 创建不可逆的 `v*` tag 前**必须先报请用户批准**；主仓切换 tag 后必须在两台真机（iOS 27+ 原生路线 + iPadOS 26 WDA 路线，覆盖 USB 与 Wi-Fi）完成全量回归，并将分叉改动登记入 `THIRD_PARTY.md`。
3. **性能优化以可复现基准数据为唯一准入门槛**。
   - 阶段 6 所有性能项必须先在阶段 0 交出可复现的基准对比数据（CPU / 内存分配次数 / 吞吐 / 延迟）；达标一项合入一项，不达标直接放弃，绝不为理论微优化牺牲令牌吊销即时性、连接隔离安全语义或代码可读性。

---

## 一、七大维度整体架构 Review 结论

### 1.1 架构设计合理性与腐化诊断
- **核心架构稳健，无系统性腐化**：
  - 「`daemon` 单进程独占设备 + 单线程 `LocalSet` 协作调度 + `mcp`/CLI 无状态薄客户端 + `viewer` 按需独立进程 + 多实例一机一守护进程（D19）」完全契合硬件会话独占约束；
  - D24 建立的 19 个 crate 无环分层保持干净：`ictl-types` 严守零 I/O 纯值类型叶节点，`ictl-imaging` 彻底隔离 `image`/`png` 编译重依赖，`ictl-tasks` 保持零设备依赖；
  - `crates/ictl-daemon/src/core/locks.rs:1-26` 的 `select_latch -> inner` 类型化锁序守卫与 `crates/ictl-daemon/src/core/conn.rs:8-16` 的编译期证人令牌（`GateAdvanceToken`、`AttachmentBoundary`、`ShutdownWitness`）有效杜绝了切换与停机竞态。
- **需从整体出发彻底治理的 5 处局部腐化与抽象泄漏**：
  1. **`ictl-daemon` 与 `ictl-device` 局部大文件职责再度淤积（A1）**：`ictl-daemon` 自 v2 拆分后低点 `33,696` 行（`a049862`）增长约 1.0 万行至 `43,701` 行（生产代码约 2.5 万行、测试约 1.85 万行）。其中 `doctor.rs`（1,342 行，L744–1199 内嵌整套通用文本/URL/IPv6/主目录脱敏器，且在 `inner` 锁内串行探测其他 Wi-Fi 设备）与 `ictl-device/src/lib.rs`（2,296 行，生产代码 1,791 行，混放宿主机 USB 扫描、配对、DDI、App 裸流、DVT 裸通道、截图、剪贴板、日志与崩溃报告）职责过载，需把正交模块外迁并在 crate 内按领域拆清子模块。
  2. **主仓为绕开 `idevice` 小缺陷残留 3 处裸协议/字符串匹配代码（A2）**：`ictl-device/src/lib.rs:735-745, 1627-1710` 掏出 `proxy.idevice` 手写约 95 行 4 字节大端 plist 帧浏览 App；`lib.rs:1446-1457` 手开裸 DVT channel 查进程 `startDate`；`kept.rs:147-149` 与 `lib.rs:220-230` 用字符串匹配代替 `idevice`/`jktcp` 类型化错误。（注：`ictl-webinspector/src/lib.rs:331-392` 自带 `rbuf` 是为保证 `tokio::select!` 读取消安全，与 `Idevice::read_plist` 语义不同，属合理独立实现。）
  3. **Windows 兼容层 `ictl_fs::unixfs` 的“伪 `0700`”抽象泄漏（A3）**：`crates/ictl-fs/src/unixfs.rs:85-158` 在 Windows 上将 `DirBuilderExt::mode(_)` 与 `PermissionsExt::set_mode(_)` 实现为静默空操作，`MetadataExt::mode()` 恒返回伪造的 `0o040700` / `0o100600`，导致上层 6 处私有目录只写了 `.mode(0o700)` 而漏设 Windows DACL，另几处又手写 `if cfg!(windows)` 补丁。
  4. **CLI 反向经 `ictl_daemon` 取协议类型，且 `mcp_bridge` 与 `ictl-mcp` 平行维护会话防误触状态（A4）**：`apps/iphone-control` 未直接声明 `ictl-protocol` 依赖，源码中存在 87 处 `ictl_daemon::protocol` / `ictl_daemon::instance` 反向引用；`mcp_bridge.rs:48-59, 392-415` 与 `ictl-mcp/src/server.rs:1094-1160` 各自维护一套设备绑定防误触状态机。
  5. **AI 任务执行者门禁尚未完成编译期 Witness 闭环（A6-a）**：v2 阶段 3 留下的候选项——当前 `dispatch.rs::scope_gate` 仍靠运行时编排调用 `check_scope`，结合本次新发现的无范围任务 `WebEval` 缺口（`N2`），应在本轮升级为 `ictl-tasks` 编译期 Witness 门禁彻底收口。（注：控制接口“每请求短连接”承载了每请求独立的 `expect_udid` / `endpoint` / 任务口令安全校验语义，无实测瓶颈数据前**不做控制面长连接改造**。）

### 1.2 功能实现、潜在缺陷与技术债评估
- 业务逻辑整体扎实，无 `TODO`/`HACK` 烂尾代码，`.cargo/audit.toml` 保持零漏洞豁免（`ignore = []`）。
- 交叉核验确认需修复的真实缺陷包括：
  - **安全与权限边界**：`vendor/omnisette` 远程 v3 客户端未启用 TLS 证书校验且 WS 连接缺单步超时（`B4`）；无 `--app` 范围的任务中 `WebEval` 未经人工确认门禁（`N2`）；`idevice` 在 `RUST_LOG=debug` 下打印未脱敏配对记录 plist；Windows 6 处目录绕过 `ensure_private_dir`（`B6`）；`wda-bridge` 未拦截重复 `Host:` 头。
  - **设备控制与状态机**：`HidSession` 的 `press` / `tap` 及多处首个 `CONTACT` 未在发送前登记 `InputRecovery`（`S2 + N1`）；折叠屏内屏 `ax_element_at` 漏传 `displayId`（`B1`）；Wi-Fi 在线保活期间 `Discovery::refresh` 未执行配对重读（`B2`）；`launch_refused` 顺序颠倒致 `locked/passcode` 分支被 `unexpected response` 提前短路（`B3`）；`resolve_app` 未命中无条件清空缓存无负缓存保护（`B8`）；`viewer --lan` 网卡动态换 IP 后自签证书 SAN 未同步（`B7`）；`tls.rs` 仍残留 D26 之前的 `key.pem` / `names.json` 降级双写（`B10-tls`）；`ipc::pipe_name` 未归一化 Windows 8.3 短路径与 `\\?\` 前缀（`B5`）。

### 1.3 无效文件、死代码、`debug-cmds` 裁剪与单元测试评估
- **死文件与静态资源**：`landing/sitemap.xml` 与 `landing/robots.txt` 从未被 `.github/workflows/docs.yml` 部署，可直接删除；`.claude-plugin/icon.png`（插件自有图标）与 `landing/assets/*`（供 `landing/serve.py` 本地独立预览）**必须保留**，通过修复 `landing/assets/arch-zh-light.svg` 配色并新增 CI 同源字节校验防止漂移。`docs/dev/` 下 4 份已完结历史方案迁入 `docs/dev/archive/`。
- **死代码与特性门控**：确认 `ictl_device::apps::parse_apps`（仅测试自测）与 `ictl-viewer/web/js/ui.js:81` `ICONS.conversation`（零引用）为死代码；`WdaRunner::start`、`Tunnel::screenshot_as`、`ictl_ax::Session::wait_push` 仅被 `debug.rs` 调用，在根 `Cargo.toml` 显式补上 `idevice/dvt` 后可将它们与 `idevice/xctest` 一并收归 `debug-cmds` feature（默认生产构建少编约 3,455 行 DVT XCTest 代码）。（注：`cryptographic-message-syntax 0.27.0` 非 vendored 且硬依赖 `reqwest 0.12.28`，按 D25 不为其新建 fork。）
- **测试套件质量**：全仓 1,485 个 Rust 测试 + 79 个前端交互测试（`tests/viewer/*.test.mjs`）+ 无头 Chrome 冒烟（`smoke.mjs`）+ PTY 终端测试（`terminal.py`）+ 387 条回归清单（895 个测试引用 0 缺失）质量很高；主要缺口是 **Windows CI 尚未运行 79 个 `tests/viewer/*.test.mjs`**（`page.mjs` 仅监听了 Unix socket），将在阶段 4 补齐命名管道支持并接入 Windows CI。

### 1.4 服务稳定性评估
- 看门狗自愈（600s 无进展退出 + 30 分钟持久化防风暴告警）、SSE/视频流三层有界缓冲 + 写超时断连、`state.json` 读错禁回写与 `.corrupt` 备份机制均可靠。
- 需加固的稳定性边界：`HidSession` 按下恢复闭环（`S2 + N1`）、`doctor` 非当前受控设备 Wi-Fi 探测移出 `inner` 锁（`S1`）、控制台后台隐藏标签页暂停视频流（`S3`）、HTTP `/mcp` 会话满额 LRU 淘汰豁免活跃任务会话（`S4`）、控制接口客户端 `16 MiB` 与 `mcp_bridge` stdin `4 MiB` 有界行读取（`S6-line`）、`remote.rs` TCP Keepalive、`DiscoveryInner::drop` 重试 `mdns.shutdown()` `Again`、以及 `jktcp` 异族 IP 与超长 UDP 边界防护（`S7`）。

### 1.5 服务性能优化评估
- `ictl-imaging`（单遍流式 PNG 解码 + 整数盒式缩放）与 `ictl-viewer/src/auth.rs`（`tokens()` 实测均值 ~1.80 µs，不加节流以免牺牲令牌即时吊销）现状良好，无需折腾。
- 值得做基准实测验证的 5 个优化点：`media.rs` 无人观看（`!watched`）时跳过 VCL 切片拼帧与二次起始码扫描（`P-1`）、`ictl-video -> ictl-viewer::pipe` 预封 5 字节头 `Bytes` 零拷贝（`P-2`）、`jktcp` 入站切片解析与 `StreamHandle::poll_read` 游标化（`P-3`）、`ictl-ax` 遍历请求定长 `bplist00` 模板化与 `node::text` 快路径（`P-4`）、已知原生模式跳过必败 `MjpegStream` 探测及 XPC/CDTunnel 握手合并 flush 与 `reqwest::Client` 复用（`P-6`）。

### 1.6 文档、官网与宣传页一致性评估
- **线上实测已确认故障与事实矛盾**：
  1. 英文宣传页 `landing/en/index.html:1152` 引用 `../../assets/arch-en-light.svg` 多一层 `../`，线上 `/assets/arch-en-light.svg` 返回 **HTTP 404**；
  2. `docs.yml:55-61` 覆盖首页导致站点根路径丢失 `google-site-verification` 验证标签；
  3. 中英文宣传页 `hreflang="x-default"` 互相冲突（中文指 `/`、英文与 VitePress 指 `/en/`）；
  4. 中文宣传页 `landing/assets/arch-zh-light.svg` 仍为旧青蓝色（`#0891b2`），未同步 `#410` 机械蟹暖橙配色；
  5. `SECURITY.md:30,39`、中英 `website/guide/security.md:22,32`、`docs/task-control.md:60,127-141,172` 与 D26（已删 `UNLOCK-DISABLED` 影子双写）及 `v0.5.5` `#430`（默认开启 `IPHONE_CONTROL_GUARD_SENSITIVE` 强制确认敏感按钮）存在事实冲突。
- **滞后遗漏**：Windows 11 实验性支持（`#428/#431`）与近期特性（`#328` HID 方向优先走 SpringBoard、`#398` `TYPE_KEYS`、`#400` `secret: true` 与 `task-waiting`、`#430` 系统 App 跨语言别名/前台短路/`doctor --raw` 默认脱敏）在 `landing/`、`website/`、`docs/`、`skills/`、`server.json`、`CONTRIBUTING.md`、CLI `--help` 中尚未同步齐全；`ci.yml` `paths-filter` 漏排 `!landing/**`。

### 1.7 自维护 `Derrors/idevice` 与 `Derrors/jktcp` 评估
- 首批各发 1 个 tag 即可干净解决：`jktcp` 的隧道关闭专用信号、异族 IP 防 panic、超长 UDP 长度校验、`FinWait1/FinWait2` 关闭与超时回收；`idevice` 的 `RUST_LOG=debug` 脱敏、`browse` 末帧、`RunningProcess.start_date`、`InvalidService`（含带后缀前缀）映射、Windows 回环 `usbmuxd` 500ms 连接超时及 CDTunnel IPv6 同族校验，从而彻底删净主仓的裸协议绕过与英文错误字符串匹配。

---

## 二、架构与产品决策项（Q1–Q5，用户 2026-12-25 已拍板）

> 用户已于 2026-12-25 确认：**Q1–Q4 全部采用双会话推荐方案（选项 A），Q5（Q5-a 与 Q5-b）全部纳入**（作为独立阶段 8 排在核心治理之后，绝不与缺陷修复或纯代码搬迁混 PR）。

| 编号 | 决策议题 | 备选方案与影响 | 用户拍板结论（2026-12-25） |
|---|---|---|---|
| **Q1** | **`vendor/omnisette` 启用 TLS 证书校验后，如何处理自建 HTTPS Anisette 的自签证书？（B4）** | **选项 A**：默认校验系统根证书（`webpki-roots`）+ 苹果根证书（`APPLE_ROOT`），同时新增可选环境变量（如 `ICTL_ANISETTE_CA`）供自建自签 HTTPS Anisette 用户指定自定义 CA PEM，绝不提供“关闭校验”开关。<br>**选项 B**：仅信任公共/系统根证书 + `APPLE_ROOT`，不增加环境变量。 | **拍板选项 A**（纳入 `PR-1A`，新变量同步登记入 `ictl-protocol::env` 三方自动对账） |
| **Q2** | **Windows 平台 `ICTL_WIFI_DISCOVERY` 默认值策略？（B5）** | **选项 A**：先在 Windows 11 真机上对比 `self`（守护进程自建 Bonjour + 心跳）与 `usbmuxd`（Apple Devices 服务）的无线发现与保活表现，凭实测结果再定默认值，避免盲改打断 `website/deploy/windows.md:11` 已试通的路径。<br>**选项 B**：直接改为仅 Linux 默认 `self`、Windows 默认 `usbmuxd`。 | **拍板选项 A**（先在 Windows 11 真机实测对比后再定默认值） |
| **Q3** | **`viewer --lan` 网卡动态换 IP 后自签 TLS 证书 SAN 缺失的彻底方案？（B7）** | **选项 A**：升级为**“本机持久自签根 CA（导出为 `cert.pem`，长期不变）+ 按当前网卡 IPv4/主机名动态签发叶子证书”**。DHCP 换 IP 或晚拿 IP 时自动热更新叶子证书 SAN，远端 `--ca cert.pem` 与已信任根 CA 的浏览器永久免重配（首次升级到该版本时旧客户端需重新信任一次新根 CA）。<br>**选项 B**：保持单张自签叶子证书不变，仅输出重启/重签提示。 | **拍板选项 A**（纳入 `PR-2D` 彻底根治动态 IP 断连，并在 ADR 与升级说明记清） |
| **Q4** | **AI 任务内（尤其未设 `--app` 范围时）调用开发者工具 `iphone_web_eval` 的安全门禁策略？（N2）** | **选项 A**：在任务内（`Admission::Actor`）无论是否设置 `--app` 范围，调用 `Request::WebEval` 均须经人工确认，并纳入阶段 2F 的 `ictl-tasks` 编译期 Witness 门禁。<br>**选项 B**：保持无范围任务不拦 `WebEval`，仅写文档声明。 | **拍板选项 A**（纳入 `PR-1C` + `PR-2F` 编译期 Witness 门禁闭环） |
| **Q5** | **两项新功能增强是否纳入本轮计划？（非缺陷/非技术债）** | **Q5-a（网页实时键盘直通）**：在 `ictl-viewer`（`actions.rs` + `web/js/screen.js`）接入 `#437` 的 `Request::Keys`，支持在控制台网页直接敲物理键盘向 iOS 27+ 手机发键。<br>**Q5-b（Windows 硬件 H.264 编码）**：在 `crates/ictl-video/src/ffmpeg.rs:163-188` 为 Windows 开放 `Nvenc` / `Qsv` 候选编码器探测。 | **拍板全部纳入**（作为独立**阶段 8**：`PR-8A` 与 `PR-8B` 实施，不与修复/搬迁混 PR） |

---

## 三、分阶段彻底改造实施计划（阶段 0 → 阶段 8）

### 阶段 0：性能基准建立与 ADR 准备（零生产代码变更）

- **目标**：
  1. 基于用户已拍板的 **Q1–Q5** 决议，准备本机持久根 CA（Q3-A）与任务内 `WebEval` 强制确认 + Witness 门禁（Q4-A）的 ADR 条目草案（随对应实现 PR 落盘 `docs/decisions.md`）。
  2. 为阶段 6 候选性能项（`P-1`、`P-2`、`P-3`、`P-4`、`P-6`）编写可复现的微基准或真机计时脚本，采集改造前基线数据与合并阈值（例如：`P-1` `!watched` 60fps RTP 喂入 CPU/分配降幅、`P-2` 60fps 单帧广播 `memcpy`/分配次数、`P-3` `jktcp` 5 MB 传输吞吐与拷贝耗时、`P-4` 400 节点 `ictl-ax` 请求编码与树转换耗时）。

---

### 阶段 1：安全边界加固与 HID 输入恢复闭环

#### PR-1A：`vendor/omnisette` 远程 Anisette v3 TLS 证书校验与连接超时加固（B4，按 Q1-A）
- **代码位置**：`vendor/omnisette/src/remote_anisette_v3.rs:213-223, 399`；`vendor/omnisette/src/lib.rs:7-18, 170-205`；`crates/ictl-sign`；`crates/ictl-protocol/src/env.rs`；`packaging/env.example`；`website/{,en/}guide/configuration.md`；`THIRD_PARTY.md`。
- **现状** `[源码核实]`：`remote_anisette_v3::make_reqwest` 无条件设置 `.danger_accept_invalid_certs(true)`，导致连接 Apple GSA 与远程 Anisette 服务时未校验服务端 TLS 证书（对比同仓 `vendor/plume_core/src/lib.rs:89-91` 已加载 `APPLE_ROOT` 正常校验）；L399 `tokio_tungstenite::connect_async` 缺少单步连接超时；`vendor/omnisette/src/lib.rs:15` 导出了仅未启用特性 `local-anisette` 才会调用的 `ADIProxy` 实现代码。
- **修法**：
  1. 移除 `danger_accept_invalid_certs(true)`，默认强制校验系统信任根（`webpki-roots`）+ 苹果根证书（`APPLE_ROOT`）；按 **Q1-A** 新增可选 `ICTL_ANISETTE_CA` 配置项，供自建自签 HTTPS Anisette 用户显式传入自定义 CA PEM（同步登记至 `env.rs`、`env.example` 与中英 `configuration.md`，绝不提供关闭校验开关）；
  2. 为 `remote_anisette_v3.rs:399` WebSocket 握手改用 `tokio_tungstenite::connect_async_tls_with_config(..., Some(Connector::Rustls(...)))` 显式注入同一套 TLS 根证书（含可选 `ICTL_ANISETTE_CA`），并增加与 HTTP 一致的 `REQUEST_CONNECT_TIMEOUT`（15s）单步超时包装；
  3. 在 `omnisette` 中将仅 `local-anisette` 使用的 `ADIProxy` 供应路径置于 `#[cfg(feature = "local-anisette")]` 门控下（保留 `remote_anisette_v3` 使用的 `LOOKUP_CLIENT_INFO` 与 `normalize_remote_identity`）；更新 `THIRD_PARTY.md`。
- **验收测试**：本地自签无信任证书 HTTPS/WSS 桩断言连接被拒绝；配置 `ICTL_ANISETTE_CA` 指向该自签 CA PEM 后断言 HTTPS 与 WSS 均连接通过；黑洞 TCP 端口断言 WS 握手在超时内返回 `AnisetteError`；环境变量对账单测及默认/`--all-features` `cargo clippy` 全过。
- **是否需真机/联网验证**：需在本机执行一次真实 Apple ID 会话检查（`check_session` / `doctor`）确认默认 Anisette 与 GSA 握手正常。

#### PR-1B：`HidSession` 按键、修饰键与触摸按下恢复统一闭环（S2 + N1）
- **代码位置**：`crates/ictl-device/src/hid.rs:355-385, 477-594, 725-730`。
- **现状** `[源码推断]`：`InputRecovery` 仅在 `send_drag_samples` 发包前记录了 `tentative_contact`，而：
  1. `HidSession::press`（L582–594）发送硬件键 `ButtonState::Down` 后等待 `wait_arrived()` 与 `sleep(hold)`，完全未记入 `InputRecovery`；
  2. `HidSession::tap`（L477–483 -> `Touch::tap` L726–730）在 50 ms 按住窗口内完全未记入 `InputRecovery`；
  3. `held_drag`（L514–517）、`touch`（L535–537）、`long_press`（L568–570）的首个 `TOUCHSCREEN_STATE_CONTACT` 均在 `.await?` 返回**之后**才写入 `recovery.contact`。
  上述任一路径在按下已发出但未完成释放前遭遇超时、链路报错或调用方取消，`HidSession::close()` 不会补发对应释放事件，设备侧可能一直处于按下状态。
- **修法**：重构 `InputRecovery`，覆盖硬件按键（`held_button: Option<(u64, u64)>`）、键盘修饰键与全部触摸入口（将 `Touch::tap` 收拢至带 `recovery` 追踪的路径），严格遵循**“发出任何 `Down`/`CONTACT` 前先登记待恢复状态，确认 `Up`/`RELEASE` 发送成功后清除，`HidSession::close()` 按逆序统一补发释放事件”**（同时保持 `confirmed_contact()` 不把未确认的 sample-0 tentative 接触当成跨重连 `finish_at` 点击，防幽灵轻点）。
- **验收测试**：为 `press`、`tap`、`long_press`、`held_drag`、`touch(true)` 分别编写在 `Down`/`CONTACT` 写出后立即超时/取消并调用 `close()` 的单测，断言虚拟传输层精确收到对应的 `ButtonState::Up` 或 `TOUCHSCREEN_STATE_RELEASE`；验证变异体（去掉任一入口的发前登记）必使测试失败。
- **是否需真机验证**：是（iOS 27+ iPhone 真机回归点击、长按、拖拽、Home/锁屏键）。

#### PR-1C：任务内 `Request::WebEval` 强制人工确认门禁收口（N2，按 Q4-A）
- **代码位置**：`crates/ictl-tasks/src/scope.rs:24-33, 70`；`crates/ictl-daemon/src/core/dispatch.rs:178-200, 542-624`；`crates/ictl-daemon/src/web.rs:25-36, 110-114, 240-254`。
- **现状** `[源码核实]`：`scope_check(Request::WebEval)` 返回 `Some(Check::Page)`，在未指定 `--app` 范围的任务（`!task.scoped()`）中会直接在 `scope_gate` 与 `Lane::Web` 跳过人工确认，且不经过坐标敏感按钮检查。
- **修法**：按用户拍板的 **Q4-A**，在任务内（`Admission::Actor`）无论任务是否设置 `--app` 范围，调用 `Request::WebEval` 均须经人工确认（在释放 `self.web` 锁与准入 `Pass` 的状态下等待人工确认，获批后复核目标页面归属；限定范围任务同时保持原有宿主 App 范围校验），并同步更新 `docs/task-control.md`、`SECURITY.md` 与 `docs/decisions.md`。
- **验收测试**：模拟无 `--app` 范围的活跃 AI 任务发起 `Request::WebEval`，断言未确认前绝不触碰 `WebInspector::evaluate`、拒绝后返回 `Delivery::NotSent` + `FailureStage::Preflight`、批准后正常执行且期间不占住 `inner` 与 `web` 锁。
- **是否需真机验证**：否（守护进程门禁层逻辑单测可完全覆盖，真机冒烟一轮 Web Inspector 即可）。

---

### 阶段 2：状态机、并发可用性与协议边界加固

#### PR-2A：设备层状态与输入校验修复（B1 + B2 + B3 + B9）
- **包含条目**：
  1. **B1（中危，`[源码推断]`）**：`crates/ictl-device/src/ax.rs:537-540` `Tunnel::ax_element_at` 改为先取 `let display = self.target_display().await.map(|d| d.id);` 再传给 `s.element_at_within(x, y, display, wait)`，修复折叠屏展开内屏且开启 `IPHONE_CONTROL_TAP_KNOWN` 时命中测试误查外屏的问题（并同步更新 L534–536 注释）。
  2. **B2（中危，`[源码推断]`）**：`crates/ictl-device/src/discovery.rs:283-300, 597-609` 将目标设备的“配对记录读取任务”与“在线心跳连接任务”拆为两个独立任务槽位。当设备正处于无线心跳在线（`t.attached.is_some()`）期间收到 `Discovery::refresh(udid)` 时，**不中断健康在线心跳**，立即并行拉起一次配对重读：若读到的配对身份未变则无缝更新；若配对证书/主机 ID 已变更（重新配对过），再中止旧心跳切换新配对重连。
  3. **B3（中低危，`[源码推断]`）**：`crates/ictl-wda/src/runner.rs:148-156` `launch_refused` 将 `if lower.contains("locked") || lower.contains("passcode") { return false; }` 移至 `if lower.contains("unexpected response") { return true; }` **之前**，保持裸 `"unexpected response"` 继续判为拒绝以兼容既有测试与排障文档。
  4. **B9（低危，`[源码推断]`）**：`crates/ictl-wda/src/client/actions.rs:36-38` `WdaClient::touch_and_hold` 补齐 `seconds.is_finite() && seconds >= 0.0` 校验（非法值报明确输入错误，不再静默转为 `0 ms` 点击；不做动态超时调整，守护进程入口已限 `MAX_GESTURE_SECONDS = 10.0`）。
- **验收测试**：
  - `B1`：模拟双屏折叠设备激活 `displayId = 2`，断言 `ax_element_at` 发出的 DTX 请求携带 `displayId = 2`；
  - `B2`：模拟 `attached.is_some()` 心跳存活期间调用 `refresh(udid)`，断言 `load_pairing` 立即执行、配对不变时旧心跳不断、配对变更时旧心跳轮换且 `pairing_for` 返回新配对；
  - `B3`：断言 `"unexpected response from device: test runner failed to bootstrap: Device Locked"` 返回 `false`，而裸 `"unexpected response from device"` 仍返回 `true`；
  - `B9`：断言 `NaN` / `INFINITY` / `-1.0` 均报错且不发 HTTP 请求。
- **是否需真机验证**：常规真机回归（折叠屏多屏由单元测试 + 外部折叠屏用户反馈验证）。

#### PR-2B：`doctor` 锁外跨设备探测、`resolve_app` 短负缓存与会话关闭收尾（S1 + B8 + S6-mdns/ax）
- **包含条目**：
  1. **S1（中高危，`[源码推断]`）**：`crates/ictl-daemon/src/doctor.rs:73-168` 与 `crates/ictl-daemon/src/core/dispatch.rs:649-667`。当前受控设备的无线检查继续留在 `inner` 锁内（保持 `maybe_block_identity` 策略写入原子性）；其余在 `usbmuxd`/`discovery` 列有端点但非当前受控的 `wifi_udids` 设备，移至获取 `inner` 锁之前（或在分段释放 `inner` 锁期间）持各自的 `wifi_lease` 执行 `wifi_connections()` 网络探测，回到 `inner` 锁内后校验 `gate.generation()` 拼接报告，消除失联端点拖住守护进程主锁数十秒的风险。
  2. **B8（中危，`[源码推断]`）**：`crates/ictl-daemon/src/tools/launch.rs:86-102` 与 `crates/ictl-daemon/src/core.rs:207-249`。将 `resolve_app` 未命中时的刷新策略改为**“按归一化查询名的短负缓存（如 5–10 秒）”**：首次查一个未知名字（例如用户刚在手机上新装的 App）仍立即清空缓存重拉一次 `list_apps` 保证秒级识别；若重拉后仍不存在，则将该名字记入短负缓存，冷却期内重复查询同一不存在名字直接返回未找到，不再反复打爆 `list_apps(true)`；`PerDevice::invalidate_apps()`（安装/卸载/重连）时同步清空该负缓存。
  3. **S6-mdns（低危，`[源码推断]`）**：`crates/ictl-device/src/discovery.rs:149` `DiscoveryInner::drop` 对 `self.mdns.shutdown()` 返回的 `Err(mdns_sd::Error::Again)` 增加有界短退避重试，避免队列瞬时繁忙导致 `ictl-mdns` 线程不退出。
  4. **S6-ax（低危，`[源码推断]`）**：`crates/ictl-ax/src/session.rs:1455-1469` `Session::close_within` 在 `self.reader.abort()` 前后同步置 `self.abandoned.store(true, Ordering::SeqCst)`，消除异步任务回收前 `is_closed()` 的短暂竞态窗口。
- **验收测试**：
  - `S1`：构造一台慢响应（挂起数秒）的非受控 Wi-Fi 设备端点运行 `doctor`，断言探测期间并发 `Request::Status` / `Tap` 不被 `inner` 锁阻塞；
  - `B8`：单测验证（a）缓存建立后新装 App `Foo` 首次 `resolve_app("Foo")` 立即触发刷新并命中；（b）不存在的 `"NonExistent"` 连续查询 5 次仅触发 1 次刷新；（c）调用 `invalidate_apps()` 后再次查 `"NonExistent"` 允许重新刷新；
  - `S6-ax`：断言 `close_within` 返回瞬间（无额外 `yield_now`）`session.is_closed()` 立即为 `true`。
- **是否需真机验证**：iPhone 真机运行 `iphone-control doctor` 与按名启动 App 冒烟验证。

#### PR-2C：HTTP MCP 任务会话淘汰保护、IPC 有界行读取与客户端边界加固（S4 + S6-line/remote + 小项）
- **包含条目**：
  1. **S4（中低危，`[源码推断]`）**：`crates/ictl-mcp/src/server.rs:417-443` `BoundedSessionManager::evict_to_fit` 淘汰会话时优先选择**未绑定活跃任务**（`!meta.task_of.contains_key(id)`）的最旧会话，仅当全部 64 个会话均绑定任务时才按全局 `last_used` 淘汰；`crates/ictl-viewer/src/routes.rs:164-175` 在绑定任务 MCP 会话时核对任务仍处于活跃态（或在任务开启/请求进入时原子登记），防止任务恰好在请求返回瞬间结束留下孤儿映射。
  2. **S6-line（中低危，`[源码推断]`）**：
     - **控制接口客户端回复上限（`16 MiB`）**：`crates/ictl-protocol/src/client.rs:64, 304, 349, 378` 将无界 `read_line` 改为有界读取，上限设为 `16 MiB`。**定值依据**：守护进程请求上限为 `MAX_REQUEST_LINE = 1 MiB`（`ictl-daemon/src/lib.rs:56`）；单次控制接口最大合法回复为 `Request::AppLogs`（`devtools.rs:29-31` `MAX_LINES = 20_000`、`MAX_BYTES = 8 MiB` 原始文本，加时间戳与 JSON 转义后约 10–12 MiB；单张点分辨率/局部放大 JPEG 截图 base64 `< 1 MiB`；`CrashReports`/`WebEval` 限 40k–50k 字符），`16 MiB` 在覆盖全部合法大回复的同时严格兜底内存（低于 `mcp_bridge.rs:62` 容纳 20 步批处理 SSE 的 `MCP_MAX_EVENT = 32 MiB`）。**错误处理硬约束**：回复超限时手机侧动作可能**已经执行**，必须返回明确超限错误并将失败阶段标为 `FailureStage::Reply`（`Delivery::Unknown`），**严禁静默截断，也严禁标为 `NotSent` 误导上层重放动作**。
     - **`mcp_bridge` stdin 请求行上限（`4 MiB`）**：`apps/iphone-control/src/mcp_bridge.rs:105` 对输入行施加 `4 MiB` 上限（高于 20 步 `iphone_batch` JSON-RPC 请求体积）；**错误处理硬约束**：超限时持续读取并丢弃直至下一个 `\n`（或 EOF），向 stdout 回写一条标准 JSON-RPC 错误响应，然后**继续服务后续输入行，绝不主动断开桥接会话**。
  3. **S6-keepalive（低危，`[源码推断]`）**：`apps/iphone-control/src/remote.rs:60-69` `reqwest::Client::builder()` 增加 `.tcp_keepalive(Duration::from_secs(30))`。
  4. **协议与 CLI 小项**：`apps/iphone-control/src/bridge.rs:59-80, 126-139` `wda-bridge` 拆出独立 `400 Bad Request` 分支拒绝缺失、畸形或包含多个 `Host:` 头的请求（符合 RFC 9112 §3.2，对齐 `ictl-viewer/src/head.rs:216`；单个非回环 `Host:` 头继续保持 `403 Forbidden`）；`apps/iphone-control/src/main.rs:393-396` `--socket=` 前缀解析改用无损 `OsStr` 字节切分（消除 `String::from_utf8_lossy`）；同时编写 `ictl-mcp` 与 `mcp_bridge` 防误触会话状态机的同源行为对比单测（如有细微行为偏差在此 PR 一并对齐，为阶段 5 纯提取铺路）。
- **验收测试**：
  - 构造 1 个绑定活跃任务且长时间静默（模拟等待 `iphone_confirm`）的 `/mcp` 会话，再新建 64 个普通 `/mcp` 会话，断言被淘汰的全是普通会话，任务会话继续可用；
  - 假守护进程返回 `> 16 MiB` 单行回复，断言客户端返回明确错误且带 `Delivery::Unknown` + `FailureStage::Reply`；
  - 向 `mcp_bridge` stdin 先喂一行 `> 4 MiB` 数据、紧跟一行正常 JSON-RPC 请求，断言第一条回 JSON-RPC 错误、第二条正常转发并收到响应；
  - 向 `wda-bridge` 发送双 `Host:` 头请求断言返回 `400 Bad Request`，发送单个非回环 `Host:` 头断言保持 `403 Forbidden`；
  - 同一套用例矩阵（首次观察、中途切设备、404 会话重建、显式 `iphone_select_device`）同时驱动 `ictl-mcp` 与 `mcp_bridge` 状态机，断言两者放行/拦截决策 100% 一致。
- **是否需真机验证**：否。

#### PR-2D：控制台局域网本机持久根 CA + 动态叶子 SAN 与遗留降级双写清理（B7 按 Q3-A + B10-tls）
- **代码位置**：`crates/ictl-viewer/src/tls.rs:149-192, 329-387`；`crates/ictl-viewer/src/lan.rs:18-54`；`crates/ictl-viewer/src/lib.rs:381-386`。
- **顺序约束**：两者均修改 `crates/ictl-viewer/src/tls.rs`，且删除磁盘文件属于行为变更（非阶段 5 纯搬迁），在同一阶段按“先 B7（Q3-A）、后 B10-tls”顺序落地。
- **修法**：
  1. **B7（中危，`[源码推断]`，按 Q3-A）**：在 `viewer-tls/` 建立本机持久自签根 CA（导出至 `cert.pem` 供远端 `--ca` 与浏览器长期信任，根 CA 一经生成持久复用），服务端按当前网卡 IPv4 / 主机名 / `--lan-host` 签发短期/动态叶子证书，并在 `lan::Access` 刷新发现新增本机 IPv4 时自动用该根 CA 热重签叶子证书扩展 SAN（无需重启 `viewer`，也不改变 `cert.pem` 根证书指纹）；在中英 `CHANGELOG` Upgrade notes 与 `docs/decisions.md` 记清首次从旧版单张叶子证书升级时远端客户端需重新信任一次新根 CA。
  2. **B10-tls（技术债清理，`[源码核实]`）**：按 D26 收尾 `tls.rs:366-387` `export()`——**必须保留 `cert.pem` 导出**（导出本机根 CA 供 `--ca` 使用）并**保留旧数据目录加载期单向升级迁移**（旧单张叶子证书目录平滑升级生成新根 CA + 叶子 bundle），停止向磁盘额外写出 `key.pem` 与 `names.json`；并且在 `bundle.pem`（及 CA 状态）原子落盘成功后，**主动删除磁盘上已有的旧 `key.pem` 与 `names.json`**，确保磁盘不留多余明文私钥副本，且日后即使新状态文件损坏也不会静默回退到旧单张叶子证书。
- **验收测试**：
  - 模拟旧版目录仅含 `cert.pem` + `key.pem` + `names.json` 启动升级，断言成功生成本机根 CA 与叶子证书、`cert.pem` 为根 CA 且正常可用、旧 `key.pem` 与 `names.json` 已被删除；
  - 模拟启动后网卡动态新增局域网 IP `192.168.50.88`，断言无需重启且 `cert.pem` 字节完全不变的前提下，连接 `https://192.168.50.88/` 出示的叶子证书 SAN 包含该新 IP，并通过 `--ca cert.pem` 严格主机名与证书链校验。
- **是否需真机验证**：否（宿主机网络/TLS 层测试全覆盖）。

#### PR-2E：控制台后台隐藏标签页视频挂起恢复与弱网退出防抖（S3 + A6-b）
- **代码位置**：`crates/ictl-viewer/web/js/video.js`；`crates/ictl-daemon/src/screen.rs:214-246`。
- **现状** `[源码推断]`：
  - `S3`：`info.js:332` 与 `alert.js:11` 均在 `document.hidden` 时暂停轮询，但 `video.js` 在标签页切到后台数小时期间仍持续维持视频流（手机端 60fps HEVC 编码与宿主机 `ffmpeg` 转码持续耗电），且浏览器节流后台 `100 ms` `/api/video/ack` 定时器后会触发服务端 `Flow::behind` 暂停与关键帧退避请求；
  - `A6-b`：同时打开弱网页面与普通页面并一起关闭窗口时，若弱网连接早几毫秒触发 `Viewer::drop`，会因 `low_bandwidth_viewers == 0 && screen_viewers > 0` 瞬时触发一次多余的 `close_hid` 码率重协商。
- **修法**：
  - `video.js` 监听 `visibilitychange`：隐藏超过短暂宽限期（如 10–15s，避免切窗口看一眼就断流）主动断开视频连接并停发 `ack`，切回可见时立即重连（依赖 `HevcHub` GOP 缓存 / 关键帧请求秒级恢复画面）；
  - `screen.rs` 对最后一路弱网观众退出触发的升码率 `close_hid` 增加短暂防抖（如 200–300 ms 后复核仍有 `screen_viewers > 0 && low_bandwidth_viewers == 0` 再重开），消除批量关页时的无效抖动。
- **验收测试**：`tests/viewer/` 新增 `visibilitychange` 交互单测（断言短切不重连、超时隐藏主动 abort、恢复可见立即重连出帧）及 `screen.rs` 同步双 drop 不误关 HID 单测；**并在真实桌面浏览器（Chrome / Safari）实测切后台与切回体验**。
- **是否需真机验证**：建议配合 iOS 27 真机在浏览器实测后台挂起与切回恢复流畅度。

#### PR-2F：`ictl-tasks` 执行者编译期 Witness 确认门禁（A6-a，独立架构加固 PR）
- **代码位置**：`crates/ictl-tasks/src/{lib.rs, scope.rs}`；`crates/ictl-daemon/src/core/dispatch.rs`。
- **前置依赖**：排在 `PR-1C`（N2）及阶段 2 前序变更稳定之后，单独开 PR。
- **修法**：将 `Tasks::admit` 对活跃任务执行者的返回类型收紧为未决准入令牌（`PendingAdmission -> GateStep`），使可放行设备操作的已验证 `Admission` 凭证**只能**由 `ictl-tasks` 在完成范围检查、无条件高危确认（`UninstallApp` 与 Q4-A 拍板的 `WebEval`）与敏感按钮确认闭环后构造，从类型系统上根除未来新增请求或新车道漏调 `scope_gate` 的可能。
- **验收测试**：全量任务门禁单测 + 变异核验（确保任何未走完 `GateStep` 的分支在编译期即无法拿到已授权凭据）。
- **是否需真机验证**：否。

---

### 阶段 3：自维护 Fork（`Derrors/jktcp`、`Derrors/idevice`）一批一 Tag 与主仓去绕过

> **审批与回归红线**：先在各自仓库合入并通过全部单测/clippy/doctest，**打 `v*` tag 前必须报请用户批准**；主仓更新 `Cargo.lock` 后必须在两台真机完成 USB + Wi-Fi 全量回归。

#### PR-3A：`Derrors/jktcp` 协议边界与关闭状态机加固（目标 tag：`v0.1.8-4`）
- **包含条目**：
  1. **隧道/适配器关闭专用错误信号** `[源码核实]`：`jktcp/src/handle.rs:389, 708-717, 983-1008`。当底层 CDTunnel 传输断开或 `Adapter` 退出导致活跃流失败时，统一注入可与单条 TCP 流 `RST` / 正常对端 `EOF` 明确区分的错误类型（如 `ErrorKind::NetworkUnreachable` 或内嵌公开标记错误供 `io::Error::get_ref().downcast_ref()` 识别），供主仓 `is_tunnel_closed_io` 精确判定。
  2. **主从 IP 协议族一致性校验（S7，低危）** `[源码核实]`：`jktcp/src/adapter.rs` / `packets.rs:613, 845`。在构造或发包入口校验 `host_ip` 与 `peer_ip` 同为 IPv4 或同为 IPv6，不一致时返回 `io::Error(InvalidInput)` 而非 `panic!`。
  3. **UDP 载荷上限校验** `[源码核实]`：`jktcp/src/packets.rs:185, 404`、`adapter.rs:1916-1932`。校验 `8 + data.len() <= usize::from(u16::MAX)`（65,527 B），超限返回 `io::Error(InvalidInput)`，防止 `(payload.len() as u16)` 截断回绕导致外层 CDTunnel 帧错位。
  4. **半关闭 `FinWait1` / `FinWait2` 回收修复** `[源码核实]`：`jktcp/src/adapter.rs:838-840, 971-976`。修复 `begin_close` 对 `FinWait1`/`FinWait2` 直接 `states.remove` 导致未确认 FIN 停发、后到对端 FIN 无人回 ACK 的问题（若 `!state.peer_fin` 则置 `closing = true` 走 `close_timeout` 排空；已 `peer_fin` 则直接移除），并在 `next_deadline` 中将 `closing` 的 `FinWait2` 纳入 `close_timeout` 期限。
- **验收测试**：针对上述 4 项分别在 `jktcp` 补齐确定性报文级单测。

#### PR-3B：`Derrors/idevice` 安全脱敏与 5 项能力补齐（目标 tag：`v0.1.68-10`）
- **包含条目**：
  1. **`RUST_LOG=debug` 敏感字段脱敏与二进制摘要** `[源码核实]`：`idevice/src/usbmuxd/mod.rs:497`、`idevice/src/lib.rs:463, 491, 691` 在打印 plist 字典前对含私钥/凭据的键（`HostPrivateKey`、`RootPrivateKey`、`DevicePrivateKey`、`EscrowBag` 等）脱敏；`idevice/src/xpc/format.rs:624` 对 `XPCObject::Data` 仅输出字节长度而非逐字节数组。
  2. **`InstallationProxyClient::browse` 末帧修复** `[源码核实]`：`idevice/src/services/installation_proxy.rs:389-405` 兼容仅含 `{"Status": "Complete"}` 而无 `CurrentList` 的结束帧（不刷 `warn!`，同时保留对非 `Complete` 意外缺失字段的校验）。
  3. **`RunningProcess` 暴露 `start_date`** `[源码核实]`：`idevice/src/services/dvt/device_info.rs:18-24` 为 `RunningProcess` 补齐 `start_date: Option<plist::Date>` 字段反序列化。
  4. **`InvalidService` 完整映射（含带后缀形式）** `[源码核实]`：`idevice/src/lib.rs:1263` `from_device_error_type` 增加 `s if s == "InvalidService" || s.starts_with("InvalidService ") => Some(Self::ServiceNotFound)`（严格只匹配整串或空格分隔后缀，确保 `"InvalidServiceExtra"` 等仍走 `UnknownErrorType`）。
  5. **Windows 回环 `usbmuxd` 500 ms 连接超时** `[源码核实]`：`idevice/src/usbmuxd/mod.rs:94-100` `UsbmuxdAddr::to_socket` **仅在 `cfg!(windows)` 且目标地址为回环地址（`ip().is_loopback()`）时**施加 500 ms 连接超时（避免未启动 Apple Devices 时卡满 2 s，同时**绝不影响用户自定义的远程 `USBMUXD_SOCKET_ADDRESS`**）。
  6. **CDTunnel IPv6 同族校验** `[源码核实]`：`idevice/src/services/core_device_proxy.rs:199-216` 校验 `client_address` 与 `server_address` 协议族一致，避免异族地址流入 `jktcp::Adapter`。
- **验收测试**：`idevice` 全量单测、doctest 与 `clippy --all-targets` 通过（重点单测 `"InvalidService"`、`"InvalidService (not mounted)"` 与 `"InvalidServiceExtra"` 三种输入，以及 plist 日志脱敏输出不含私钥字节）。

#### PR-3C：主仓升级 `jktcp` / `idevice` Tag 并彻底删除裸协议与字符串绕过
- **代码位置**：`Cargo.toml`、`Cargo.lock`、`THIRD_PARTY.md`、`crates/ictl-device/src/lib.rs:220-230, 735-745, 1446-1457, 1627-1710`、`crates/ictl-device/src/kept.rs:147-149, 674-675, 816, 1714`。
- **修法**：
  1. 切换 tag，删除 `ictl-device/src/lib.rs` 中约 95 行裸 `proxy.idevice` plist 浏览代码（改调 `InstallationProxyClient::browse`）与裸 DVT `runningProcesses` channel 调用（改调 `DeviceInfoClient::running_processes`）；
  2. `is_tunnel_closed_io` 改用 `jktcp` 提供的专用关闭信号，删掉 `"adapter closed"` / `"channel closed"` 字符串匹配；
  3. 删除 `kept.rs:147-149` 的 `UnknownErrorType("InvalidService...")` 字符串匹配（已统一走 `IdeviceError::ServiceNotFound`），同步更新 `kept.rs:674-675, 816, 1714` 的单测构造与错误文本断言，并核对上层面向用户的错误提示语清晰度不退化。
- **是否需真机验证**：**必须执行两台真机全量回归**（iPhone iOS 27+ 原生 USB/Wi-Fi + iPad iPadOS 26 WDA USB/Wi-Fi，覆盖 `run.py`、`scenarios.py` 与开发者工具）。

#### 附：暂不纳入阶段 3 首批 Tag 的 3 项 `[待核]` 观察项
1. `idevice/src/xpc/http2/mod.rs:521-528`：`Http2Client::cache` 未消费流无上限——因 `WINDOW_UPDATE` 已回发，直接丢数据会破坏 XPC 帧同步（只能发 `RST_STREAM`），且目前无任何真实 CoreDevice 服务在未读流上持续推送数据，标 `[待核]` 不动。
2. `idevice/src/utils/installation/{mod.rs:80, helpers.rs:234-236}`：`.ipa` 全量读入内存（受 `async_zip` 切片解析约束）及 `InstallationProxy` 连接中途失败时 `PublicStaging` 是否有残留——尚无真机残留实证，标 `[待核]` 不动。
3. `idevice/src/network_session.rs:177-202`：macOS 已配置 `TcpKeepalive`（15s + 3×5s）且上层均有 `tokio::time::timeout` + `TrackedSocket` 关闭兜底，`TCP_RXT_CONNDROPTIME` 尚无实测故障支撑，标 `[待核]` 不动。

---

### 阶段 4：Windows 平台权限、路径与测试彻底收口

#### PR-4A：消除 `ictl_fs::unixfs` Windows 伪 `0700` 抽象泄漏并收口全部私有目录（A3 + B6）
- **代码位置**：`crates/ictl-fs/src/{lib.rs, unixfs.rs:85-158, win_acl.rs}`；`crates/ictl-protocol/src/instance.rs:82, 113`；`apps/iphone-control/src/guide.rs:55`；`crates/ictl-update/src/{envfile.rs:82-86, schedule.rs:52, transaction.rs:109}`；`crates/ictl-daemon/src/lib.rs:75, 149`；`crates/ictl-viewer/src/{agent.rs:396-400, tls.rs:307-311}`。
- **现状** `[源码核实]`：`unixfs::DirBuilderExt::mode` 在 Windows 下为空操作，导致 6 处敏感/状态目录未走 `win_acl` 设置受保护 DACL（当用户自定义数据/安装目录位于 `%USERPROFILE%` 之外时继承父目录宽松权限），而 `tls.rs` / `agent.rs` 手写 `if cfg!(windows) { ensure_private_dir(...) }`、`envfile.rs:82-86` 手写 `#[cfg(windows)] { create_dir_all(...); restrict_dir(...); }` 双重逻辑。
- **修法**：移除 Windows 下会制造安全假象的 `unixfs::DirBuilderExt::mode` 空操作调用，将全仓所有私有目录创建统一收口到跨平台 `ictl_fs::ensure_private_dir`（同时清理 `tls.rs` / `agent.rs` / `envfile.rs` 中的冗余 Windows 条件分支）。
- **验收测试**：Windows 单测在含宽松继承 ACE 的临时父目录下验证上述各路径创建后 `win_acl::only_mine_to_write` 全部通过；Unix 单测验证 `0700` 权限与符号链接拒绝保持不变。

#### PR-4B：Windows 命名管道/实例路径归一化与进程/计划任务边界整理（B5 + B10-win）
- **代码位置**：`crates/ictl-fs/src/lib.rs`；`crates/ictl-protocol/src/{ipc.rs:45-50, instance.rs:415-417}`；`crates/ictl-daemon/src/config.rs:152-158`；`crates/ictl-tasks/src/procs.rs:29-79`；`crates/ictl-update/src/{task_win.rs:50-52, 365-375, transaction.rs:291-299}`。
- **修法**：
  1. 在 `ictl-fs` 提供跨平台路径比较与归一化原语：对已存在的祖先目录解析长路径并剥离 Windows `\\?\` 前缀、拼接未创建子段，在 Windows 下统一大小写，供 `ipc::pipe_name`（解决 `%TEMP%` 8.3 短路径 vs 长路径、`\\?\` 前缀差异导致管道哈希不一致）与 `instance.rs:415` 托管路径冲突检测共用；
  2. 按 **Q2-A** 决议：`config.rs:152-158` `own_wifi_discovery` 暂不盲改默认值，待 Windows 11 真机实测对比 `ICTL_WIFI_DISCOVERY=self` 与 `usbmuxd` 的发现及保活表现后再定是否调整；
  3. `procs.rs:29-79` Windows `descends_from` 改为单次 `CreateToolhelp32Snapshot` 构建 `pid -> ppid` 映射查表，并将根进程截止条件对齐 `procgroup_win.rs:17`（`p > 4`）；
  4. `task_win.rs:50-52` **保持现有非空 `USERNAME` 的计划任务名格式不变**（防止已装服务的 Windows 用户升级后无法匹配/卸载旧计划任务），仅在 `USERNAME` 为空时回退附加 `user_sid()` 尾部标识；L365–375 错误返回前补 `CloseHandle(job)`；收紧 `transaction.rs:291-299` `check_clients` 对 `service run` 的豁免判据——仅豁免可执行文件与目标安装 `same_file`（`process_path(pid)`）且 PID 匹配参与本次升级的托管服务记录（`task_win` `<name>.pid` 的 supervisor PID）的监管进程，不再单凭命令行前缀 `service run` 盲目放行其他安装目录或未纳入本次升级的服务进程。
- **验收测试**：Windows CI 单测覆盖 8.3 短路径 vs 完整长路径、`\\?\` 前缀、不同盘符大小写下的 `pipe_name` 一致性与 `instance` 路径比对。

#### PR-4C：前端 79 个交互测试（`tests/viewer/*.test.mjs`）登上 Windows CI
- **代码位置**：`tests/viewer/page.mjs`；`.github/workflows/ci.yml:132-136`。
- **现状** `[源码核实]`：`tests/viewer/smoke.mjs` 已支持 Windows 命名管道，但 `tests/viewer/page.mjs` 的 mock daemon 仅绑定 Unix socket，导致 Windows CI 漏跑全部 79 个前端交互单测。
- **修法**：在 `tests/viewer/page.mjs` 复用与 `ipc::pipe_name` 一致的 Windows `\\.\pipe\...` 监听逻辑，并在 `.github/workflows/ci.yml` 的 `windows` job 中加入 `node --test tests/viewer/*.test.mjs`。
- **验收测试**：GitHub Actions `windows` job 79 个前端交互测试 + `smoke.mjs` 全绿。

---

### 阶段 5：纯代码搬迁、死代码清理与 `debug-cmds` 特性裁剪（零行为变化）

> **硬门槛**：本阶段每个 PR 必须保持运行时与磁盘行为 100% 零变化，禁止夹带任何逻辑修改。

#### PR-5A：`doctor` 脱敏器独立与 `ictl-device/src/lib.rs` 领域拆文件
- **代码位置**：`crates/ictl-daemon/src/doctor.rs:744-1199`；`crates/ictl-device/src/lib.rs`。
- **内容**：
  1. 将 `doctor.rs` 尾部的纯文本/URL/IPv4/IPv6/UDID/邮箱/主目录脱敏器拆为独立模块（如 `doctor/redact.rs` 或 `ictl-protocol::redact`）；
  2. 将 `ictl-device/src/lib.rs`（1,791 行生产代码）按内聚领域拆为子模块（宿主机 USB 探测、配对与 lockdown 封装、隧道与 DVT 辅助、日志/崩溃报告），对外导出签名保持不变。

#### PR-5B：CLI 协议依赖正交化、行读取器与快照辅助去重、`mcp_bridge` 状态结构共享
- **代码位置**：`apps/iphone-control/Cargo.toml` 及 `apps/iphone-control/src/*.rs`（87 处 `ictl_daemon::protocol` / `instance`）；`apps/iphone-control/src/client.rs:39-47`、`crates/ictl-viewer/src/lib.rs:77-91`、`crates/ictl-update/src/lib.rs:50-56`；`crates/ictl-viewer/src/agent.rs:37-94`、`crates/ictl-video/src/process.rs:48-87`；`crates/ictl-mcp` 与 `apps/iphone-control/src/mcp_bridge.rs`。
- **内容**：
  1. `apps/iphone-control/Cargo.toml` 直接依赖 `ictl-protocol`，将客户端模块中的 `ictl_daemon::protocol` / `ictl_daemon::instance` 全部改为直接引用 `ictl_protocol`；
  2. 收敛 3 处重复的 `daemon_snapshot` 请求反序列化辅助函数至 `ictl-protocol`；
  3. **仅合并语义同为“超长行截断并继续读取”的两个读取器**（`ictl-viewer/src/agent.rs:37-94` `CappedLineReader` 与 `ictl-video/src/process.rs:48-87` `drain_stderr`）；**`crates/ictl-video/src/mjpeg.rs:68-81` 语义为“超长头行报错终止”，保持独立不合并**；
  4. 在 `PR-2C` 已用同一套单测证实两边语义 100% 一致的前提下，将设备绑定防误触纯状态结构提取至 `ictl-mcp` 供 `server.rs` 与 `mcp_bridge.rs` 共用。

#### PR-5C：`debug-cmds` 特性裁剪（摘除默认 `idevice/xctest`）与死代码清理
- **代码位置**：根 `Cargo.toml:40-65`；`apps/iphone-control/Cargo.toml`；`crates/ictl-wda/{Cargo.toml, src/runner.rs:1-48, 197-372, 451-474}`；`crates/ictl-device/{Cargo.toml, src/lib.rs:1121-1146, src/apps.rs:55-60, 198-411}`；`crates/ictl-ax/{Cargo.toml, src/session.rs:256-260, 613-623, 698-728, 3041, src/tree.rs:311-397, 451}`；`crates/ictl-viewer/web/js/ui.js:81`；`crates/ictl-sign/src/lib.rs:1069`；`crates/ictl-video/src/lib.rs:791`。
- **关键编译依赖顺序** `[源码核实]`：
  - 根 `Cargo.toml` 目前未显式列出 `idevice` 的 `"dvt"` feature（此前仅由 `"xctest = [\"dvt\", ...]"` 间接带入），而默认生产构建的 `ictl-device/src/lib.rs:1421, 1447` 与 `ictl-ax/src/dtx.rs:11` 均依赖 `idevice::dvt`！
  - 因此必须**先在根 `Cargo.toml` 的 `idevice` 默认 features 中显式加入 `"dvt"`**，再从默认 features 中移除 `"xctest"`；在 `crates/ictl-wda/Cargo.toml`（启用 `idevice/xctest`）与 `crates/ictl-ax/Cargo.toml` 中显式新增 `debug-cmds` feature（复用 `crates/ictl-device/Cargo.toml:13` 已有的 `debug-cmds`），并由 `apps/iphone-control/Cargo.toml` 的 `debug-cmds` 统一透传启用。
  - 在 `ictl-wda/src/runner.rs` 中将顶部 `xctest` 相关 `use` 与仅 `start()` 使用的 `InstallationProxyClient`（L15–16）、`LOOKUP_TIMEOUT`/`PLAN_START_FALLBACK` 常量（L43, 46；保留 `attach_for_pid` 在用的 `AUTOMATION_WAIT` 与 `AUTOMATION_PROMPT_AFTER`）、`WdaRunner` 的 `task` 字段及依赖 `task` 的 `alive()`（L454）/`detached()`（L459）/`Drop`（L468–474）分支、`WdaRunner::start`（L266）、`ErrorListener`/`XCUITestListener`（L197–372）一并纳入 `cfg(feature = "debug-cmds")` 门控；同步门控仅 `debug.rs` 使用的 `Tunnel::screenshot_as`（`ictl-device/src/lib.rs:1121`）与 `ictl_ax` 推送树读取接口（`wait_push` / `from_dump`，其对应单测 `session.rs:3041` 与 `tree.rs:451` 同步归入 `cfg(feature = "debug-cmds")`，由 CI `--all-features` 测试持续覆盖）；
  - 删除纯死代码 `ictl-device/src/apps.rs:55-60` `parse_apps`（**将 `apps.rs:198, 208, 229, 290, 374, 380, 384, 408` 共 8 处单测调用完整迁移至生产入口 `parse_apps_list`，不删减任何测试用例**）与 `ictl-viewer/web/js/ui.js:81` `ICONS.conversation`；将 `ictl-sign/src/lib.rs:1069` 桩测试的 `2s` 硬睡眠改为 `std::future::pending::<()>()`；修正 `ictl-video/src/lib.rs:791` 忽略测试注释中的 `-p ictl-video` 包名。
- **验收测试**：必须同时通过默认特性 `cargo clippy --workspace --lib --bins --locked -- -D warnings`、`cargo clippy --workspace --all-targets --locked -- -D warnings` 与全特性 `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`（覆盖 Linux / macOS / Windows），并核对 `cargo tree -e features -p iphone-control` 默认构建不再包含 `idevice/xctest`。

---

### 阶段 6：基准驱动的热路径性能优化（仅合入阶段 0 基准达标项）

- **PR-6A（P-1）**：`crates/ictl-device/src/media.rs:936-951, 1018-1161` 在无人订阅画面（`!watched`）时跳过 VCL 切片字节拼帧与整帧 `00 00 01` 二次扫描；**硬不变量**：`!watched` 下仍必须照常更新 VPS/SPS/PPS 参数集、推进首帧就绪状态并按原节奏回传 RTCP 帧确认 / 50ms RCTL / 1s RR，确保此后任意时刻打开控制台可立即请求 IDR 出画不花屏。
- **PR-6B（P-2 + P-6a）**：`crates/ictl-video/src/{device.rs:109-160, transcode.rs:524-753, lib.rs:251-257}` 至 `crates/ictl-viewer/src/pipe.rs:76` 改为源头一次性分配带 5 字节帧头的 `BytesMut -> Bytes` 直送 `Pipe` 广播；`crates/ictl-viewer/src/stream.rs:65-93` 在已知受控设备处于 iOS 27+ 原生模式时直接进入 `HevcHub` 共享转码，省去必败的 `MjpegStream` IPC 往返。
- **PR-6C（P-4）**：`crates/ictl-ax/src/archive.rs:625-735` 遍历属性请求改用定长预编码 `bplist00` 模板原地填入 `(pid, id, is_app)`，配逐字节等价单测（断言模板输出与原 `plist` 编码器输出在边界正负 `pid`/`id` 下完全一致或解码等价）；`crates/ictl-ax/src/node.rs:264-285` `node::text` 增加无控制字符快路径。
- **PR-6D（P-3 + P-6b，若阶段 0 基准达标，可随阶段 3 fork 批次或下一版 tag 落地）**：`jktcp` 入站借用切片解析 + `StreamHandle::poll_read`（`jktcp/src/handle.rs:957-995`）游标化消除 `16 KiB` 分块 `Vec::drain` 搬移；`idevice` `RemoteXpcClient::do_handshake`（`xpc/mod.rs:102-136`）8 次 flush 合并为 1 次、`CdTunnel::handshake_with_mtu`（`tunnel.rs:61-65`）3 次写合并为 1 次；`crates/ictl-daemon/src/notify.rs:277` 与 `vendor/omnisette` 复用 `reqwest::Client`。

---

### 阶段 7：官网断图/安全文档纠偏与全仓文档归档（须经用户批准后实施）

#### PR-7A：线上断图、SEO 标签与安全文档事实冲突快修（用户批准后可独立先行）
- **包含条目** `[线上实测 & 源码核实]`：
  1. 修复 `landing/en/index.html:1152` 图片路径 `../../assets/arch-en-light.svg` -> `../assets/arch-en-light.svg`（解决线上 404 断图）；
  2. 在 `landing/index.html` 与 `landing/en/index.html` `<head>` 补齐 `website/.vitepress/config.mts:31` 的 `<meta name="google-site-verification" ...>`，统一中英 `hreflang="x-default"` 指向（与 VitePress 全站一致）、对齐 favicon `?v=crab1` 参数与英文版 manifest；
  3. 将 `landing/assets/arch-zh-light.svg` 更新为与 `website/public/architecture-zh-light.svg` 一致的机械蟹暖橙配色（**保留 `landing/assets/` 与 `.claude-plugin/icon.png` 实体文件不断本地 `landing/serve.py` 预览**，并新增 CI 脚本校验同源图标与架构图字节一致，防止日后再次走样）；
  4. 修正 `SECURITY.md:30, 39`、中英 `website/guide/security.md:22, 32`、`docs/task-control.md:60, 127-141, 172` 中两处与现行源码矛盾的表述：① 按 D26 删除“仍同时写入 `logs/UNLOCK-DISABLED` 影子文件”的旧描述（改为仅升级时单向迁移旧影子）；② 如实反映 `v0.5.5`（`#430`）已默认开启 `IPHONE_CONTROL_GUARD_SENSITIVE` 在执行点强制拦截支付/删除/发送高危按钮（同时客观写明启发式匹配边界及 `iphone_confirm` 的互补作用）。

#### PR-7B：全仓特性文档同步、无效文件清理、CI 过滤与历史方案归档
- **包含条目**（注：涉及 `apps/iphone-control/src/main.rs` `--help` 文案与 `.github/workflows/ci.yml` 的改动会触发全平台 Rust CI，也可按需拆为独立小 PR 先行合入，让其余纯 Markdown/HTML 文档变更走轻量检查）：
  1. **Windows 11 实验性支持与平台口径统一**：同步更新 `landing/{,en/}index.html`（含修正 `Homebrew · macOS` 为 `Homebrew · macOS / Linux` 及补充 PowerShell `install.ps1`）、`server.json:5`、`README.md` / `README.zh-CN.md` 顶栏与底部导航、CLI `apps/iphone-control/src/main.rs:41, 43-47, 74, 114` `--help` 文案、`docs/architecture.md`（补充 D29 命名管道/ACL/`LockFileEx`/`service run`、`TYPE_KEYS`、`sensitive.rs`、`Request::Keys`）、`docs/troubleshooting.md`、`SECURITY.md`、`CONTRIBUTING.md:179, 185`（修正 4 个压缩包为 5 个并补 `landing/**` 触发说明）、`.github/ISSUE_TEMPLATE/bug_report.yml`、`website/` 各相关页摘要；
  2. **近期已上线特性按文件精确补齐**（避免重复改写已有内容）：
     - `docs/tools.md`（已含 `secret: true` 与 `IPHONE_CONTROL_TYPE_KEYS`）：补齐 32 个系统 App 英/简/繁别名与前台免重启短路（`#430`）、HID 方向优先查询 `SpringBoardServices`（`#328`）；
     - 中英 `website/guide/tools.md`（已含 `IPHONE_CONTROL_TYPE_KEYS`）：补齐 `iphone_type_text` `secret: true`（`#400`）、32 个系统 App 别名与前台免重启短路（`#430`）、HID 方向优先查询 `SpringBoardServices`（`#328`）；
     - 中英 `website/guide/cli.md` 与 `website/troubleshoot/faq.md:27, 131`：补齐 `doctor [--raw]` 默认脱敏（`#430`）及更新 `faq.md:27` HID 方向优先走 `SpringBoardServices`（`#328`）；
     - 中英 `website/guide/notifications.md` 与 `packaging/env.example:94-100`（`env.example:90-92` 已含 `IPHONE_CONTROL_TYPE_KEYS`）：补齐 `task-waiting` 通知触发场景与 `notify-test` 事件（`#400`）；
     - `skills/iphone-control/`：补齐 `secret: true`（`#400`）、`IPHONE_CONTROL_TYPE_KEYS`（`#398`）、32 个系统 App 别名与前台短路（`#430`）、HID 方向优先查询 `SpringBoardServices`（`#328`）；
     - 更新 `docs/licensing.md:20` `rmcp 3.13.0 -> 3.15.0` 与 `landing/README.md` 版本说明；
  3. **清理死文件与 CI 过滤**：删除未被 `docs.yml` 部署的 `landing/sitemap.xml` 与 `landing/robots.txt`；在 `.github/workflows/ci.yml:31-36` 的 `paths-filter` 中加入 `!landing/**`，避免纯宣传页 PR 排队跑 macOS / Windows 编译；
  4. **历史方案归档与内链修复**：将已完结的 `review-and-refactor-plan-2026-12.md`、`review-and-refactor-plan-2026-12-v2.md`、`stage-5b-protocol-comparison.md`、`wda-dependency-research.md` 移入 `docs/dev/archive/` 并更新全仓引用；修复 `docs/dev/archive/review-and-refactor-plan-2026-11.md:3` 现有的两处相对路径死链；对因源码大量引用章节号而保留在 `docs/dev/` 的 `multi-instance-plan.md:3, 16, 18`、`wifi.md:241`、`ios27-native.md:36` 加注/更新已变更的现状说明。

---

### 阶段 8：已纳入的新功能增强（Q5-a + Q5-b，排在核心架构治理之后独立 PR）

> **隔离约束**：本阶段为纯增量功能增强，排在核心缺陷修复、架构搬迁与性能治理收口之后，以两个独立 PR 落地，绝不与前序修复或搬迁混在同一个 PR。

#### PR-8A：控制台网页接入 `Request::Keys` 物理键盘实时按键直通（Q5-a）
- **代码位置**：`crates/ictl-viewer/src/actions.rs:127-190`；`crates/ictl-viewer/web/js/{info.js, screen.js, i18n.js}`（及前端样式/焦点提示）；`tests/viewer/actions.test.mjs`；中英控制台文档。
- **实现规格**：
  1. **后端动作映射**：`ictl-viewer/src/actions.rs` 新增 `"keys"` 动作，将前端上报的 `keys` 数组反序列化并校验为 `1..=MAX_KEYS` 个合法 `ictl_protocol::KeyChord`（`KeyChord::is_valid()` 非法或超长返回 `400`），绑定当前页面受控设备 `expect_udid`（无受控设备返回 `409`）转发 `Request::Keys { keys }`（只读令牌在 `server.rs:188-194` `pass.may(&head)` 原生拒绝 `403`，AI 任务未接管期间由守护进程 `Tasks::admit` 原生拒绝）。
  2. **前端键盘捕获与安全边界**：
     - 独立记录服务端上报的 `v.live_touch` HID 能力位（不直接复用 `S.liveTouch`，因 `info.js:45` 会在触摸连续失败 `T.fails >= 2` 时将 `S.liveTouch` 置 `false`）；仅当手机画面区域处于显式聚焦/激活态、`S.mode === 'live'`、`!S.handoff`、`!S.switching`、`!document.querySelector('dialog[open]')`、当前 `document.activeElement` **不是**页面自身的 `<input>`/`<textarea>`/`[contenteditable]`/`<select>`/按钮、非只读模式（`!data-readonly`）、具备 HID 能力（iOS 27+）、且无未接管 AI 任务运行时捕获物理键盘事件；
     - **IME、裸修饰键与快捷键保护**：遇到输入法组字事件（`event.isComposing` 或 `keyCode === 229`）绝不拆成裸 HID 按键下发（中文等组字输入继续走页面文字输入/粘贴框）；单独按下裸修饰键（`Shift*`/`Control*`/`Alt*`/`Meta*`）仅作组合键修饰态，**不得**作为独立 `KeyChord` 下发（`KeyChord::is_valid()` 亦禁止 `modifier == key`）；保留浏览器/系统级标签页快捷键，按 `Escape` 退出画面键盘捕获焦点时调用 `stopPropagation()` 避免同时误关 `layout.js:94` 抽屉，并在画面旁给出清晰的键盘捕获状态提示与中英双语说明；
     - 将标准 `KeyboardEvent.code` 与当前按住的修饰键映射为 USB HID Keyboard usage（`0x04..=0xE7`），以单飞有序队列（队列积压在 `MAX_KEYS` 内自动微批合并为一次 `keys` 请求）发送，防止快速打字时并发 HTTP 请求乱序抵达。
- **验收测试**：`ictl-viewer` 后端单测（校验 `KeyChord` 合法性、只读 `403`、设备绑定 `expect_udid`）+ `tests/viewer/` 前端交互单测（断言在页面输入框打字、打开 `dialog[open]`、只读模式、IME `isComposing`、单独按裸修饰键、`handoff`/`switching`、任务未接管时均零发键；断言 `Escape` 退出焦点不误关抽屉；断言画面聚焦时按键与组合键正确映射、微批保序且切设备/失焦立即停止）+ iOS 27+ iPhone 真机浏览器实测。

#### PR-8B：Windows 平台开放 `ffmpeg` `Nvenc` / `Qsv` 硬件 H.264 编码器候选探测（Q5-b）
- **代码位置**：`crates/ictl-video/src/{ffmpeg.rs:163-189, 474-478, 597-616, transcode.rs}`；中英 Windows 部署与控制台画面文档。
- **实现规格**：
  1. 在 `crates/ictl-video/src/ffmpeg.rs:163` `candidates()` 的 `cfg!(windows)` 分支中，在软编 `Kind::X264` 之前加入 `Kind::Nvenc { hw_jpeg: true }`、`Kind::Nvenc { hw_jpeg: false }` 与 `Kind::Qsv`；
  2. **编码器磁盘缓存失效迁移**：当前 `ffmpeg.rs:474-477, 597-616` 在非 Linux 平台 `cache_devices()` 恒为 `["windows:x86_64"]` 且 `ENCODER_CACHE_SCHEMA = 1`，升级前已运行过 `viewer` 的 Windows 机器会在 `video-encoder.json` 命中旧 `Kind::X264` 缓存而永远不重探 `Nvenc`/`Qsv`；需同步更新 Windows 的缓存指纹（更新 `cache_devices()` 候选标签或提升 `ENCODER_CACHE_SCHEMA`），使升级后首次启动自动重新探测硬件编码器；
  3. 逐项核对 `ffmpeg.rs` 与 `transcode.rs` 中 `Nvenc` / `Qsv` 的 `ffmpeg` 命令行参数（包括 MJPEG->H.264 与 HEVC->H.264 两条转码路径），确保不包含任何 Linux 专属设备节点假设（如 `/dev/dri`），在无对应显卡驱动或 `ffmpeg` 构建不含该编码器的 Windows 机器上，依赖既有 `CALIBRATE_FOR`（8s）样帧校准快速回退至 `Kind::X264`（探测在后台运行，不阻塞 `viewer` 启动与首屏 MJPEG 兜底）；
  4. 同步更新 `doctor` 的编码器说明与 Windows 文档。
- **验收测试**：`ictl-video` 跨平台候选列表、参数生成与**旧版 Windows `X264` 磁盘缓存自动失效重探单测** + Windows CI `cargo test --workspace` 与 `smoke.mjs` 全绿（无硬件编码器的 GitHub Windows runner 验证自动平稳回退 `x264`）+ Windows 11 独显/核显真机实测（可归入 Windows 待测项）。

---

## 四、交叉复审撤回与排除项留档（避免后续重复提议）

为防后续维护重新踩坑，特此记录本轮双会话源码核验后明确**撤回或不做**的条目及依据：

1. **不重开 HEVC RTP 管线与原始 DTX 帧层下沉 `idevice`**：2026-12-11 用户已在 `stage-5b-protocol-comparison.md` 拍板 H3 与 D3，本轮无新证据，维持原决定。
2. **不强拆 `ictl-daemon` 单设备状态机出独立 crate**：遵照 D24 / v2 4.1 结论，避免跨 crate 暴露大量耦合内部状态。
3. **不做控制接口（Unix Socket / Named Pipe）长连接复用**：每请求独立短连接天然隔离 `expect_udid` / `endpoint` / 任务口令与 `cancel_on_close` 安全语义，无实测瓶颈数据不引入有状态多路复用复杂度。
4. **不为 `ictl-viewer/src/auth.rs` 增加 250–500 ms 令牌文件检查节流**：v2 实测 `tokens()` 均值仅 ~1.80 µs，节流会让已吊销令牌多存活数百毫秒，不拿安全即时性换微秒级收益。
5. **不调整 `ictl-device/src/kept.rs:47-49` 的 `1s / 1s` 热服务回退预算**：源码注释已写明系基于真机实测的有意预算分配，无弱网失败新证据不动。
6. **不合并 `ictl-webinspector` 的长度前缀 plist 帧读取器**：其 `rbuf + take_frame` 专为 `tokio::select!` 读取消安全设计，与 `idevice::Idevice::read_plist` 语义不同。
7. **不将 `ictl-unlock` 的密码读取与停用落盘改为异步 `spawn_blocking`**：仅解锁时触发一次，且停用标记必须在第 2 位密码按下前强同步 `fsync` 落盘以守住 `#25` 安全不变量。
8. **不为裁剪 `reqwest 0.12.28` 去修改 `vendor/apple-codesign` 或额外 fork `cryptographic-message-syntax`**：非 vendored 的 `cryptographic-message-syntax 0.27.0` 硬依赖 `reqwest 0.12.28`，且当前 `cargo audit` 已零漏洞零豁免，遵照 D25 不增加无收益 fork。
9. **不在 `idevice` 中强行合并 `sha2 = "0.10"` 到 `0.11.3`**：`idevice` 的 `mdns` 与 `remote_pairing` 依赖 `hkdf 0.12` / `hmac 0.12`（底层绑定 `digest 0.10`），仅替换 `sha2` 无法编译；且主仓 `Cargo.lock` 中 `p12-keystore` / `pkcs5` / `scrypt` 仍依赖 `sha2 0.10.9`，升级后也无法消除双版本 `sha2`。
10. **撤回 4 项源码误判与 2 项伪优化**：`Bundle::executable`（`ictl-sign/src/lib.rs:498` 正在使用）、`sign_ipa` 异步阻塞（`supervise/resign.rs:474-486` 已在 `spawn_blocking` 中）、`doctor.rs` 原生无 WDA 跳过 `misagent`（`doctor.rs:300-306` 无 `wda_bundle` 时本来就不查）、`same_dir` 同一目录存在性不一致推演、`ScreenFeed::keyframe` 零字节 `()` 通道及热读缓冲 `shrink_to`。
