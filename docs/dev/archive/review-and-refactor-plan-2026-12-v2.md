# 项目整体 Review 与新一轮彻底优化改造方案（2026-12 第二轮，基线 v0.4.1）

> **现状（2026-12-12 已完结归档）**：本轮阶段 0 → 阶段 6 已全部实施完成并合入主线；下文保留 2026-12-09 批准启动时的原始方案记录。后续轮次全面审查与优化改造记录见 [review-and-refactor-plan-2026-12-25.md](review-and-refactor-plan-2026-12-25.md)。
>
> - **代码基线**：`iphone-control` `main @ 11c1904`（`v0.4.1` + #325 umask 0002 service 权限修复）；自维护依赖 `Derrors/idevice @ v0.1.68-6`（`554e959`，master 仅领先 1 个 doctest/CI 提交 `d331063`）、`Derrors/jktcp @ v0.1.8-2`（`61c6b99`）。
> - **承接关系**：上一轮改造记录见 [review-and-refactor-plan-2026-12.md](review-and-refactor-plan-2026-12.md)（已随 `v0.4.0` / `v0.4.1` 发布）；架构基线以 [architecture.md](../../architecture.md) 与 [decisions.md](../../decisions.md)（尤其是 D6 / D21 / D23 / D24 / D25 / D26）为准，回归用例登记见 [regression-cases.md](../regression-cases.md)。

---

## 零、两条贯穿全程的工程铁律

1. **先修缺陷、再搬代码；行为变化与代码搬迁绝不混在同一个 PR**。先合入阶段 1 的行为缺陷与安全修补，阶段 2/3 的架构重构只搬迁已有测试钉住的代码。纯搬迁类 PR 的验收标准是：**`cargo tree` 变化符合预期、测试数不变、行为零变化**，确保 review 时语义变更与结构调整完全隔离。
2. **自维护 fork 服务本项目、不向上游提 PR，但仍严控无序分叉**（见 [D25](../../decisions.md#d25自维护-forkidevicejktcp-及按需-apple-codesign服务本项目不向上游提-pr并裁剪-vendorapple-codesign2026-12-09)）。`Derrors/idevice`、`Derrors/jktcp`（及按需 `apple-codesign`）直接为本项目的稳定性、安全审计与性能服务，不向上游提 PR；同时把所有改动清晰登记在 `THIRD_PARTY.md`，方便后续按需拉取上游安全补丁，避免把未经论证的大量代码盲目塞进 fork 造成维护失控。

---

## 一、背景与总体判断

在 `v0.4.1` 发布后，双会话按“独立全量审计 → 逐行源码反驳 → 按‘彻底不留技术债、不计实施成本’二次架构重审”完成了全仓库（16 个 workspace crate、控制台前端 `web/`、vendored 依赖、全部测试与 CI、文档/VitePress 官网/SVG 架构图，以及自维护 `idevice` / `jktcp`）的深度 Review。

**交叉复核后的总体判断**：

- **无 P0 级阻断故障**：初稿 4 项 P0 经源码核验已撤回或降级（`hyper 1.13` 写流期间已有 `mid_message_detect_eof` 检测正常 FIN、`offline()` 已清理旧连接状态、`jktcp` 驱动退出已有错误信号可分类）。
- **真缺陷集中在 P1/P2 与安全边界**：`Lane::Web` 跨确认未释 `Pass`、AX/AppService 死隧道在只读循环下不重建、隐藏系统 App 致 `bundle_of_pid` 缓存雪崩、`state.json` 读/解析错防覆写清零、`vendor/plume_core` 多处 `panic!`、`mcp --url` 1 MiB 截断与平方扫描、`Hold`/`QUEUE` 缓冲失配、HEVC 转码双回退、`viewer` `l10n::scope` 缺失与前端 SSE 缺陷、任务内 `UninstallApp` 确认与 Claude Code 隔离。
- **架构与长期技术债需系统性根治（按“不计实施成本”彻底清债，同时排除过度碎片化与退化设计）**：
  1. **Workspace 分层重构**：新建纯值类型叶 crate `ictl-types`（同时服务 `ictl-device`/`ictl-ui`/`ictl-protocol`，合并双份 `ScreenSize`）、从 `ictl-daemon` 拆出正交的 `ictl-tasks` 与 `ictl-imaging`、下沉 `procgroup`（按严格依赖削减判据决定是否建 `ictl-host`）、`clap` 改为可选 `cli` feature；
  2. **`Daemon` 内部架构重构**：先把 `admission::Gate` 改为计数/令牌闸门，再封装 `Claimer`/`Registry`（类型区分 `fresh_scan` 与 `cached_scan`）/`RotationWatcher`，逐个 `spawn` 定性并接入 `CancellationToken` + `JoinSet`，仅对有耦合不变量的 `Inner` 字段收紧为状态转移方法并建立 `select_latch -> inner` 组合入口，随后安全落地 `B1-7(2)`；
  3. **供应链、协议与测试彻底化**：以纯增量 `#[cfg(feature = "remote-signing")]` 裁剪 `vendor/apple-codesign`（必要时可转为自维护 fork）清掉 ~50 个重复大版本依赖与 `RUSTSEC-2026-0620` 豁免；用强类型扁平信封统一 IPC 元数据单一事实源；**本轮直接彻底删除** 0.3.x 降级兼容代码与无过期 `v1`/`v2` cookie（先解耦 Bearer 内部会话标识）；彻底修复 CI 假绿与脆弱测试；分两批协同加固 `jktcp`/`idevice` 并以对比报告驱动协议整合。

---

## 二、Q1–Q6 关键决策最终共识（用户已拍板）

| 编号 | 议题 | 最终决议 | 技术依据与硬约束 |
|---|---|---|---|
| **Q1** | **Workspace Crate 拆分与 `Daemon` 内部重构** | **彻底做，严守不碎片化边界（已记 D24）** | - **建 `ictl-types`（D24 取代 D22）**：实际服务 `ictl-device`、`ictl-ui`、`ictl-protocol` 三方并合并双份 `ScreenSize`。准入铁律：仅依赖 `serde`、无 I/O、至少 2 个 crate 使用。<br>- **拆 `ictl-tasks`（~4.6k LOC）与 `ictl-imaging`（~0.9k LOC）**：前者零设备依赖且是安全核心状态机（独立 error 类型）；后者隔离重编译依赖 `image`。<br>- **`procgroup` 下沉 + 有条件建 `ictl-host`**：拆 `ictl-host` 的硬判据是**至少让 1 个 crate 彻底去掉对 `ictl-protocol` 的依赖**（做不到就不建 `ictl-host`，直接把 `procgroup` 下沉进 `ictl-fs` / 可重命名 `ictl-sys`，避免三个并列宿主 crate）。<br>- **不建 `ictl-ffmpeg`**：`ictl-video` 仅依赖 `ictl-fs`/`l10n`/`protocol` 等轻依赖、无 `hyper` 且不反向依赖 `daemon`，不存在倒挂；为 200 行拆 crate 属过度碎片化。<br>- **`clap` 改可选 `cli` feature**，不在 `apps/iphone-control` 维护镜像枚举。<br>- **`Daemon` 内部**：计数闸门 → `Claimer`/`Registry`/`RotationWatcher` → 逐项定性 `JoinSet` → 仅耦合字段收紧为状态转移方法 + `latch -> inner` 组合入口 → `B1-7(2)`。保留 `plume` 的 `spawn_blocking + block_on`（Tokio 推荐的 `!Send` 做法，非 hack）。 |
| **Q2** | **`tasks/scope.rs` `Check::Always` 对无范围任务的行为** | **仅对任务内（Actor）`UninstallApp` 无论有无范围均强制确认（P2）** | 开启 `IPHONE_CONTROL_DEV_TOOLS=1` 时，控制台 `dontAsk` 模式下无范围任务卸载并删数据会零确认且不可逆；`InstallApp` 需主机已有 `.ipa` 路径而 agent 无文件工具，维持仅范围任务询问；非任务调用照旧由客户端确认。同步修正 `scope.rs` 注释与 `docs/task-control.md` §5.5。 |
| **Q3** | **控制台 Claude Code 隔离对齐 D23** | **仅用本机假模型验证，严禁登录用户真实 AI 账号（落地写 ADR D27）** | **红线：用户明确不允许登录用户的真实 AI 账号**。针对本机 Claude Code `2.1.340` 仅通过本机假模型（`ANTHROPIC_BASE_URL`）+ hook/插件探针验证隔离效果：对确定不影响订阅/OAuth 登录且经假模型证实有效的隔离参数（如 `--settings '{"disableAllHooks":true,...}'`、`--disable-slash-commands` 等）直接落地；对可能影响真实 OAuth 认证链路的激进开关（如 `--restricted`），因禁止实测用户账号，**绝不盲目开启**，将调研结论与用户自测方法写入 ADR D27。 |
| **Q4** | **`vendor/apple-codesign` 裁剪** | **彻底裁剪，不向上游提 PR（已记 D25）** | 1. 优先以纯增量 `#[cfg(feature = "remote-signing")]` 门控并由 `plume_core` 关闭（默认开启以保原语义）；**若实作中发现须改语义（不止加 `cfg`）则先停下，向用户报告「维持现状」与「新建自维护 `apple-codesign` fork」两个选项由用户决定（新建 GitHub 仓库为对外操作，须用户批准）**；<br>2. 对比 `Cargo.lock` 必须真正移出 `spake2`/`curve25519-dalek` 并删掉 `.cargo/audit.toml` 豁免；<br>3. macOS CI 必须编译通过；<br>4. 所有改动登记在 `THIRD_PARTY.md`。 |
| **Q5** | **0.3.x 降级双写与无过期 `v1`/`v2` cookie** | **本轮删净降级写入与 `v1`/`v2` cookie，保留升级单向安全迁移（已记 D26）** | 1. 先拆分 `auth.rs` 中 Bearer 内部会话标识（`Who::session` / `knows()`）与浏览器 cookie，随后**彻底删除无过期静态 `v1`/`v2` cookie**（仅签发并接受服务端 30 天过期的 `v3` cookie；旧会话重新登录一次即可）；<br>2. **`ictl-unlock` 只删降级写入**：不再写/维护 `logs/UNLOCK-DISABLED` 影子文件，**保留升级读入为一次性迁移**（无 `ictl-shadow v2` 标记的旧影子转成 `LEGACY` 后删除，迁移失败照旧按全部停用处理守住 #25 不变量；本版写过的 `v2` 影子确认记录齐全后删除，并重写 `settled()` 避免残留旧 `v2` 影子致永久停用）；<br>3. **`state.json` 只删旧字段写入**：不再双写 `screen`/`screen_udid`、`last_resign`、`detached_wda`/`detached_wdas` 等旧格式；**读取保留加载期单向迁移**并入新字段（确保旧版后台 WDA 接管与状态不丢）；<br>4. 下版 `CHANGELOG` 写明「不再支持降级回 0.3.x，从旧版本直接升级仍然安全」。 |
| **Q6** | **自维护 `Derrors/idevice` / `Derrors/jktcp` 协同** | **分两批推进：基础加固批 + 对比报告驱动的协议整合批（已记 D25）** | fork 服务本项目、不向上游提 PR，但仍以工程洁净度控制分叉复杂度并登记 `THIRD_PARTY.md`：先集中发一次低风险加固 tag（`jktcp v0.1.8-3` + `idevice v0.1.68-7`）并两台真机全回归；随后对 HEVC RTP（`media.rs` vs `idevice/display_stream/hevc.rs`）和 DTX（`ictl-ax/dtx.rs` vs `idevice/dvt/message.rs`）先出逐项对比报告再定整合方向，`LockdownClient::start_service_stream`（`lockdown.rs:388` 已有）直接在 `iphone-control` 接线，Wi-Fi MTU 纯凭真机压测数据决策。 |

---

## 三、最终分阶段实施路线（阶段 0 → 阶段 6）

### 阶段总览

| 阶段 | 核心目标 | 包含 PR / 任务 | 验收门槛 |
|---|---|---|---|
| **阶段 0** | 架构决策与方案落盘（PR-0） | 写 D24（取代 D22）、D25（fork 与 `apple-codesign`）、D26（删 0.3.x 降级写入并保留安全升级迁移）并提交定稿方案 | 纯文档 PR，无代码变化 |
| **阶段 1** | 缺陷止血与安全收口（先修行为） | PR-1（守护进程 + `plume_core`）→ PR-2（原生设备层 + `Route::Hid`）→ PR-3（viewer/视频/远端/前端）→ PR-4（安全 Q2+Q3） | 变异测试钉住；PR-2 需 iOS 27 真机；PR-4 仅假模型实测（严禁登用户账号） |
| **阶段 2** | Workspace Crate 彻底分层（纯搬代码） | 2A `ictl-types` → 2B `procgroup` 下沉 / 有条件 `ictl-host` → 2C `ictl-imaging` → 2D `ictl-tasks` → 2E `clap` 改 feature | **每步独立 PR**；`cargo tree` 前后对比、测试数不变、零行为变化 |
| **阶段 3** | `Daemon` 内部架构重构 | 3A 计数/令牌闸门 → 3B `Claimer`/`Registry`/`RotationWatcher` → 3C 逐项定性 `JoinSet` → 3D 耦合字段状态转移 + `latch->inner` 组合入口 → 3E `B1-7(2)` | 并发与取消不变量单测全绿 |
| **阶段 4** | 协议/删兼容/供应链/质量/CI 彻底化 | 4A IPC 强类型信封 → 4B 彻底删除 0.3.x 兼容与 `v1`/`v2` cookie → 4C Q4 `apple-codesign` 裁剪 → 4D 性能与清洁项 → 4E CI 与测试彻底化 | 双向 golden 测试、`Cargo.lock` 清掉 `spake2`、macOS/Linux CI 全绿 |
| **阶段 5** | Fork 协同加固与协议整合 | 5A `jktcp v0.1.8-3` + `idevice v0.1.68-7` 接入 → 5B 协议对比报告 + 整合 + `start_service_stream` 接线 + MTU 实验 | **发 tag 须用户批准**；每次换 tag 须两台真机完整回归 |
| **阶段 6** | 纯文档、官网与架构图全量同步 | `architecture.md`、`arch-crate-deps-*.svg`、全量 SVG、VitePress 中英文官网、Skill、历史文档归档 | 只改文档与图示，零链接/版本/事实漂移 |

---

### 阶段 1：缺陷止血与安全收口（PR-1 ～ PR-4）

#### PR-1：守护进程小修与 `vendor/plume_core` 去 panic
1. **B1-1（P1）** `crates/ictl-daemon/src/core/dispatch.rs:425-486`：`Lane::Web` 在 `check_wifi_identity` 后立即 `drop(pass)`，不持 `Pass` 等 `t.check_scope(...).await`；第 470 行 `WebEval` 成功路径补 `.with_device(resp_dev)`。
2. **B1-4（顺手）** `crates/ictl-daemon/src/core/dispatch.rs:385-391`：将 `Lane::Select` 的 `admit()` 移入 `select_from` 的 `select_latch -> inner`（`lock_or_gone`）内。
3. **B1-5(1)（P2）** `crates/ictl-daemon/src/supervise/{wda,native}.rs`：为 `starting` / `preparing` 后台任务持有一份 `lease::Hold`（不在持 `inner` 时等 `abort` 结束）。
4. **B1-6（顺手）** `crates/ictl-daemon/src/lib.rs:540-544` & `crates/ictl-protocol/src/client.rs:388`：`task_stream::send` 补写超时与 `shutdown` 感知，`open_stream` 补 30 s 首行超时。
5. **B1-7(3)（P2）** `crates/ictl-daemon/src/supervise/resign.rs:44-75`：`maybe_heal_certificate` 改用进行中标记，确认真正发起重签后再写入 6 h `cert_heals` 冷却。
6. **B1-8(1)(2)(3)（P2）**：
   - `crates/ictl-daemon/src/core/persist.rs:258-271` & `watchdog.rs:246-258`：`state.json` 非 `NotFound` 读错误拒启动或禁止回写（防后续覆盖清零）；JSON 解析失败先原子备份为 `state.json.corrupt` 再按空状态启动；
   - `crates/ictl-daemon/src/config.rs:156-158` & `switch.rs:340`：`passcode_name` 统一转大写并兼容读旧大小写文件名；
   - `crates/ictl-daemon/src/wda_pkg.rs:30-55`：下载/解压改唯一临时文件 + 文件锁 + `spawn_blocking`；顺手将 `wifi.rs:94` 的同步 `lease::try_claim` 改为 `try_claim_async`。
7. **B1-13(1)(3)（P2）**：
   - `crates/ictl-update/src/fleet.rs:711-716,759-764`：修正英文超时提示写反的 `port`/`secs` 占位符并补英文单测；
   - `crates/ictl-update/src/service.rs:885-886`：systemd 模板改原子写，内容相同跳过写入。
8. **B1-19（P2）** `vendor/plume_core` + `apps/iphone-control/src/account.rs`：消除 `session.rs:213`、`login.rs:297` 的 `.refresh().await.unwrap()`、`needs_refresh` 的 `SystemTime::elapsed().unwrap()` 以及 `generate_headers` 的 `panic!`，统一改为返回错误交 `ictl-sign` 归类 `SignError::Transient`（同步保护 CLI `account login` 2FA 流程）。**动 `vendor/` 严禁 `cargo fmt --all`，只按单包 `-p` 格式化**。

#### PR-2：原生设备层、`Route::Hid` 方向优化与 `WebInspector`/`ictl-ui` 修复
1. **B1-15（P1）** `crates/ictl-daemon/src/tools/native/{ax,app}.rs` & `crates/ictl-device/src/ax.rs`：先按 `jktcp` 驱动退出信号（`NetworkUnreachable` / `"adapter closed"`）分类重建死隧道一次（不把 `axauditd` 单连接 RST 误判为隧道死），覆盖 `run_ax_retry` 与 `native_launch`/`native_terminate`/`bundle_of_pid`（阶段 5 再补 `is_closed()` 预检）。
2. **B1-16（P1）+ B2-7** `crates/ictl-device/src/apps.rs:26-32` & `crates/ictl-daemon/src/tools/native/ax.rs:447-473`：**合前先真机确认 `PDUIApp`/`CoreAuthUI` 属于 `hidden` 标签还是非常规 `ApplicationType`**；保留 `hidden: bool`（展示/名称解析过滤、进程反查保留）并对未知 `(pid, exe)` 加短 TTL 负缓存与清缓存冷却；如真机验证 `InstallationProxyClient::browse(Some(ClientOptions))` 传 `ReturnAttributes` 稳定，则直接改用 `browse` 精简拉取（不动 fork）。
3. **B1-17（P2）** `crates/ictl-device/src/discovery.rs:566-575,915-943`：不打断在途探测，在 `failed_round` 看到本轮期间的新广播时清零退避立即重探。
4. **B1-18（P1/P2）** `crates/ictl-device/src/hid.rs:282-292,446-456`：`HidSession::drag` 改为在 `ictl-device` 内循环发采样点追踪真实最后坐标 `self.contact`；`send_keys` 中途报错补发 `KEY_LEFT_SHIFT` Up。
5. **B1-20（P2）** `crates/ictl-webinspector/src/lib.rs:190-203,424` & `crates/ictl-ui/src/query.rs:241-243`：`WebInspector::evaluate` 取消时用 RAII 记录脏 sender 在下次调用前关闭或重建；`ictl-ui` 字节长度快路径限 `hay.is_ascii() && needle_lower.is_ascii()` 避免误杀 `'İ'` 等 Unicode。
6. **B3-1（P2）** `crates/ictl-daemon/src/tools/mod.rs:212-236`：`hid_touch_rotation` 对 `Route::Hid`/`After::Hid` 同样优先走 lockdown 热连接上的 `Device::interface_rotation()`（SpringBoardServices，`tools/mod.rs:220` 注释记约 7 ms，比全屏 PNG 截图快得多），失败再回退 PNG 截图。同步更新 `regression-cases.md` 用例 44、74 与 `architecture.md:141`，并在真机验证 iOS 27 + WDA 掉线时左、右横屏落点准确。

#### PR-3：控制台、视频流、远端 MCP 与前端收口（含前端死代码清理）
1. **B1-9（P2）** `crates/ictl-viewer/src/lib.rs:295-305` & `crates/ictl-video/src/lib.rs:502-536`：macOS 补 `TCP_KEEPINTVL = 10` / `TCP_KEEPCNT = 3`（对齐 Linux 约 60 s）；给 `client_disconnected` 补注释说明 hyper 路径下依赖 body drop；补两项确定性测试：(a) FIN 断开 1 s 内释放 `FeedGuard`；(b) macOS CI 用 `getsockopt` 读回三项 keepalive 参数。
2. **B1-10（P2）** `apps/iphone-control/src/remote.rs:235-272` & `mcp_bridge.rs:401-415`：**先修 `event_end` 记录扫描偏移消除平方复杂度**，再将 `Events` 上限参数化、为 `/mcp` 桥接配 16–32 MiB，超限返回显式错误而非静默 `None`。
3. **B1-11（P2）** `crates/ictl-video/src/{ffmpeg,transcode}.rs`：macOS `stand_in` 失败显式降级 `Kind::X264` 且跨连接共享失败状态；按短命崩溃（数秒内或少于 N 帧）计数降级，避免转屏/改分辨率误换硬编。
4. **`Hold` / `QUEUE` 失配修复（P2）** `crates/ictl-video/src/device.rs:192-208`：`Hold` 最多攒约 24 帧（400 ms）而 `out_tx` `QUEUE = 8`，追帧循环 `try_send` 超过 8 帧必然 `Full` 丢帧并请求关键帧，抵消 `Hold` 意图。二选一修彻底：flush 改为 `send().await`（`Closed` 时立即返回，不挂起）或将 `Hold` 帧上限收齐至 `<= QUEUE`。
5. **B1-12（P2）** `crates/ictl-viewer/src/agent.rs:597-615`：在 `child.wait()` 后的所有退出路径统一补 `any_left -> stop_and_wait` 清理残留孙进程；核实并防护“继承 `stdout` 的孙进程阻塞 `read_line_capped`”。
6. **`ictl-viewer` `l10n::scope` 修复（正确性）** `crates/ictl-viewer/src/{events,actions}.rs`：补齐 SSE 采样器与异步更新检查的 `ictl_l10n::scope`，避免忽略浏览器 `X-Ictl-Lang`。
7. **B1-14 小修 + B3-4(1)**：`stream.rs:81` `daemon_snapshot` 改 2 s 超时；`account.rs:51-67` `read_secret` RAII 恢复 `stty echo`；`guide.rs:667` 补 `shell_quote`；`schema.rs:172` `since` 改 `"integer"`；`flv.rs:67-79` 去 `tag.to_vec()` 中间拷贝；`service_cmd.rs:55-63`（`service stop` 等退出）与 `viewer_cmd.rs:94-98`（命名实例 `viewer token` MCP 名）**实施前先核实，不成立就删掉**。
8. **前端可靠项与死代码清理**：修 `info.js:284`（`EventSource.CLOSED` 重置重连）、`info.js:49-51,309`（SSE 连通期间恢复 MJPEG 僵死检测）、`tasks.js:158-167`（5 处 `JSON.parse` 加 `try/catch`）；清 `tasks.js::snapshot()`、`device.js:312`/`screen.js:43` 不可达 `user` tap mark（**实施前先核实，不成立就删掉**）、`i18n.js` 重复键与无用键（顺修第 76 行路径注释）、`viewer.css` 未用 `.od-*` 类。**硬约束：删任何 `i18n` 键或 CSS 类前必须同步扫描全部 Rust 源码（如 `auth.rs:658` 服务端 `data-t` 及动态拼接）防止误删**。

#### PR-4：安全边界收口（Q2 + Q3）
1. **Q2（P2）**：任务内（`Admission::Actor`）调用 `UninstallApp` 无论有无 `--app` 范围均先请求人工确认；同步修正 `scope.rs` 注释与 `docs/task-control.md` §5.5。
2. **Q3**：在 `crates/ictl-viewer/src/agent.rs:649-679` 仅使用本机假模型服务（`ANTHROPIC_BASE_URL`）+ hook/插件探针验证 Claude Code `2.1.340` 隔离方案，**严禁登录用户的真实 AI 账号**。落地确定不影响 OAuth 且经假模型证实有效的隔离参数并写 ADR **D27**；对无法在不登录真实账号前提下验证是否破坏 OAuth 的开关（如 `--restricted`）不盲目开启，在 D27 中记清边界与用户自测方法。

---

### 阶段 2：Workspace Crate 彻底分层（纯搬代码、零行为变化，逐项独立 PR）

> 每个子步单独开 PR，验收标准：**`cargo tree` 对比符合目标、全仓单测数量不变、行为零变化**。

- **PR-2A：新建 `ictl-types`（取代 D22）**
  - 严格准入：仅依赖 `serde`、零 I/O、至少被 2 个 crate 使用；迁入 `Link`、`DeviceInfo`、`models`、**唯一一份 `ScreenSize`**、`ImageRegion`/`ImageGeometry`/`DisplayGeometry`（以及核实后的 `Rotation`）；
  - `ictl-device`、`ictl-ui`、`ictl-protocol` 统一依赖 `ictl-types`，**去掉 `ictl-device` 对 `ictl-protocol` 的不必要依赖并消除双份 `ScreenSize`**。
- **PR-2B：`procgroup` 下沉 + 有条件建 `ictl-host`**
  - 先核查 `ictl-update` 等 crate 剥离 `paths`/`env`/`envfmt`/`instance`/`maintenance`/`time`/`constant_time_eq` 后的真实依赖图：
    - **若至少有 1 个 crate 彻底去掉对 `ictl-protocol` 的依赖**：新建 `ictl-host` 承接上述模块 + 从 `ictl-viewer` 下沉的 `procgroup`；
    - **否则不建 `ictl-host`**：直接把 `procgroup` 下沉进 `ictl-fs`（可评估改名 `ictl-sys`），绝不出现三个并列的宿主机基础设施 crate。
- **PR-2C：从 `ictl-daemon` 拆出 `ictl-imaging`**
  - 迁出 `imaging.rs`（~866 LOC），隔离重编译依赖 `image`/`png`，改动 `ictl-daemon` 不再重编 `image`。
- **PR-2D：从 `ictl-daemon` 拆出 `ictl-tasks`**
  - 迁出 `tasks/` + `procs.rs`（~4.6k LOC），独立定义错误类型，形成零设备依赖、以公开 API 为安全边界的任务状态机 crate。
- **PR-2E：库 crate `clap` 改为可选 `cli` feature**
  - `ictl-update` 与 `ictl-viewer` 的 `clap` 依赖改为 `optional = true` 并门控在 `cli` feature 下，由 `apps/iphone-control` 启用，不写镜像枚举。

---

### 阶段 3：`Daemon` 内部架构重构（按依赖顺序拆分 PR）

- **PR-3A：`admission::Gate` 改为计数/令牌闸门（B1-7(2) 的安全前置）**
  - `Handoff` 与 `SwitchGuard` 的 `Drop` 不再共同直接置 `closed = false`，改为引用计数或显式令牌：仅最后一个持有者释放时才重开闸门，防止并发切换提前打开闸门。
- **PR-3B：封装高内聚子控制器**
  - 从 `Daemon` 34 个扁平字段抽出 `Claimer`（单锁统一管理 `claimed`/`claim_for` + 可 abort 的 `JoinHandle`，彻底消灭 `claiming: AtomicBool` 竞态）、`Registry`（用类型方法显式区分 `fresh_scan()` 与 `cached_scan()`，将“何时必须实时扫盘”的注释不变量写进类型系统）、`RotationWatcher`（收拢 `rotation`/`rotation_sampling`/`rotation_wake`）。
- **PR-3C：逐个 `spawn` 定性并接入 `CancellationToken` + `JoinSet`**
  - 列出 `ictl-daemon` 中全部 `spawn_local`/`tokio::spawn` 清单并逐一标注退出策略：（1）退出时 `abort`、（2）有界等待、（3）有意分离（写明注释；**特别注意阻塞重签线程继续跑与 `forget(lease)` 的语义不可被 `JoinSet` 改变**）。
  - **单独待办（不混入 PR-3C）**：当同时打开一个弱网（`low_bandwidth`）与一个普通控制台页面，随后同步/批量断开（例如浏览器关窗口或停机撤销流未取消前）且弱网页面比普通页面早 1 ms 触发 `Viewer::drop` 时，`low_bandwidth_viewers` 归零而 `screen_viewers` 暂仍 > 0，会误触发一次 `close_hid` 并打印「控制台上没有弱网模式的页面了：屏幕媒体流按原码率重新开始」。单独评估是否做防抖或按页面退出模式处理。
- **PR-3D：收紧有耦合不变量的 `Inner` 字段与锁序守卫**
  - 仅针对必须同步联动的字段（`conn.device`、`conn.lease`、`gate.generation`、`revoke`）封装为显式状态转移方法（对应 `attach`/`took`/`let_go`/`offline`），不为 35k 行全量铺设无意义 getter/setter；
  - 新增 `select_latch -> inner` 组合锁入口，限制 `select_latch` 只能通过组合入口获取。
- **PR-3E：落地 B1-7(2)**
  - 基于 3A 计数闸门与 3D 组合入口，在 `drain_for_handoff` 排空期间释放 `select_latch`（不再阻断 `SelectDevice`/`TaskOpen` 15 s），排空后严格按 `latch -> inner` 重新加锁并复核 attachment generation，同时显式处理 `list_endpoints()` 失败退避。
- **阶段 3 候选项（单独评估）：`ictl-tasks` `Admission::Actor` 类型级确认门禁（Witness 模式）**
  - PR-2D 为守住阶段 2「纯搬代码、零行为变化」保留了原有 `scope_check` / `check_scope` 签名（由 `dispatch.rs::scope_gate` 编排与 4 个变异测试兜底）。后续可在阶段 3（独立 PR）评估将 `Tasks::admit` 返回值收紧为 `PendingAdmission` → `GateStep`（`Ready` / `Confirm` / `ResolveLaunch` / `ResolveForeground`），让 `Admission` 仅能由 `ictl-tasks` 在确认门禁通过后构造，从而在编译期杜绝 `UninstallApp`（`Check::Always`）等请求被 `!task.scoped()` 或漏调 `scope_gate` 绕开。

---

### 阶段 4：协议、彻底删除 0.3.x 兼容、供应链裁剪、其余质量与 CI/测试彻底化

- **PR-4A：IPC 强类型扁平信封**
  - 目的：**类型安全与元数据单一事实源**（消除客户端与服务端各自维护 9 个字符串键 `insert`/`remove` 的不一致风险；非性能优化）。硬约束：**线上 JSON 格式逐字节兼容**（不带 `lang` 的旧客户端按中文处理），配新旧双向 golden 测试。
- **PR-4B：彻底删除 0.3.x 降级写入与无过期 `v1`/`v2` cookie，保留升级单向安全迁移（按 D26）**
  - 拆分 `ictl-viewer/src/auth.rs` 中 Bearer 内部会话标识（`Who::session` / `knows()`）与浏览器 cookie，随后**彻底删除无过期静态 `v1`/`v2` cookie 代码**，仅保留带 30 天服务端过期的 `v3` cookie；
  - `crates/ictl-unlock`：**只删降级写入**（不再写/维护 `logs/UNLOCK-DISABLED` 影子文件）；**保留升级读入为一次性迁移**（无 `ictl-shadow v2` 标记的旧影子转成 `LEGACY` 后删掉，迁移失败仍按全部设备停用处理守住 #25 不变量；本版写过的 `v2` 影子确认记录齐全后直接删除，并重写 `settled()` 防止残留旧 `v2` 影子导致永久停用）；
  - `crates/ictl-daemon/src/core/persist.rs`：**只删旧字段写入**（不再双写 `screen`/`screen_udid`、`last_resign`、`detached_wda`/`detached_wdas` 等旧格式）；**读取保留加载期单向迁移**（serde 读入后立即转为新字段，确保后台 WDA 接管与既有状态不丢）；
  - **专项验收**：使用 0.3.x 及更早版本真实格式的 `state.json`、`UNLOCK-DISABLED` 做 fixture 编写单测，证明升级后停用状态与后台 WDA 接管均不丢失；再做变异测试：删掉迁移这一步，必须有具名测试变红；`CHANGELOG` 写明「不再支持降级回 0.3.x，从旧版本直接升级仍然安全」。
- **PR-4C：Q4 `vendor/apple-codesign` 彻底裁剪（按 D25）**
  - 优先用纯增量 `#[cfg(feature = "remote-signing")]` 门控并由 `plume_core` 关闭（默认开启保原语义）；**若实作中遇到须改语义则先停下，向用户报告「维持现状」与「新建自维护 `apple-codesign` fork」两个选项由用户拍板（新建 GitHub 仓库为对外操作，须用户批准）**；确认 `Cargo.lock` 真正移除 `spake2`/`curve25519-dalek` 并删除 `.cargo/audit.toml` 豁免；macOS CI 通过；更新 `THIRD_PARTY.md`。
- **PR-4D：其余性能与清洁项**
  - `ictl-ax/src/session.rs:482-488`：`pushes.receiver_count() > 0` 跳过生产路径无用的多 MB `treeDump` 转换，并 `LazyLock` 预编码 `"processDataFromHost:"`；
  - `ictl-video`：核实后修 `transcode.rs:440` 上报真实 SPS 编码像素尺寸与 `ffmpeg` `fps=30` 扣帧问题；
  - `ictl-viewer`（PR-4D-4）：
    - 落地：`video.js` 抽出纯函数零拷贝游标分帧模块 `web/js/video-framer.js`（64 KiB 初始缓冲、`copyWithin` 原地紧缩、倍增扩容、`> 512 KiB` 排空后回缩、`subarray()` 零拷贝与 16 MiB 超长帧头即时拦截，网页端与 Node 测试共用同一份源码）；`demo.js` 删除顶层无条件 20 Hz `setInterval`，改为 `syncDemoSwTimer()` 仅在演示模式秒表计时可见时按需启停（实机模式 0 次空转唤醒）；
    - **放弃 3a（`/api/events` 预渲染 `operate`/`view` 两份 JSON）**：核查 `events.rs:631-643`（`personalize_event`）与 `stream.rs:154` 注入的是 `{"name": token_name, "role": role}`，且前端 `web/js/info.js:7` 实际渲染 `S.login.name`（支持任意多命名令牌），全局无法只预渲染 `operate`/`view` 两份；且 `info` 仅 `406 B`、经去重仅在变更时发送，Release 实测当前 `from_str + to_string` 仅 **`1.73 µs / 订阅者`**（10 订阅者 `17.30 µs`，47 次分配），收益微乎其微、零必要增加维护面，双 Agent 复审决定放弃；
    - **放弃 3d（`Auth::tokens()` 改 `spawn_blocking`）**：Release + 4-worker Tokio 实测为全面负优化——稳态单线程 `tokens()`（`Mutex + stat`，50k 次）均值仅 **`1.80 µs`**（p50 `1.79 µs` / p99 `1.87 µs`），完整 `check(cookie)` **`3.06 µs`**，仅令牌文件变化时的热重载（1 / 5 / 20 个令牌）为 `6.10 / 9.24 / 23.30 µs`；而 `spawn_blocking(noop)` 仅调度开销（10k 次）即均值 **`4.90 µs`**（p99 `8.40 µs`，为内联 `stat` 的 2.7 倍），`spawn_blocking(tokens())` 达 **`7.60 µs`**（慢 4.2 倍）；16 并发任务（16k 次）内联 **`52.0 ms`**（mean `49.90 µs` / p50 `30.25 µs`）亦快于 `spawn_blocking` **`56.2 ms`**（mean `54.93 µs` / p50 `54.12 µs`），且改异步会传染整条鉴权调用链，双 Agent 复审决定维持现状；
  - `ictl-daemon`：`screen_stream` 加 30 s 无进展写超时（清洁项）；`adopt`/`hidmark`/`lease`/`maintenance` 统一使用 `ictl-fs` 原子原语与 `symlink_metadata`。
- **PR-4E：CI 与测试彻底化 + 卫生清理**
  - `.github/workflows/ci.yml` 增加默认特性 `cargo clippy`；Linux CI 安装 `ffmpeg` 并用环境变量开关禁止视频单测静默跳过（macOS runner 保持原逻辑）；`docs.yml` `pull_request.paths` 补 `Cargo.toml`；
  - 修复 `docs/dev/regression-cases.md` 第 178、216 行已删测试名（`chunked_bodies_decode`/`streams_are_chunked`），不放宽脚本正则避免误报；
  - 清理 `.gitleaksignore:7-9`、修复 `.github/dependabot.yml:13-15`（去过期 `rsa >= 0.10.0` 规则、补 `jktcp`）、`ictl-sign/Cargo.toml` 锁 `getrandom` 并加注释说明原因、删 `vendor/omnisette` 3 个未用 macOS 依赖（**必须经 macOS CI 验证**）、删 `ictl-ui::field_values`、`ictl-device` 两处测试构造器加 `test-hooks` 门控、收紧 workspace `tokio` features；
  - 将 60+ 非 RAII `/tmp/` 目录与 8 个裸 `/tmp/*.sock` 迁至 `tempfile::TempDir`；重写 `tests/viewer/{lan,zoom,lowbandwidth}.test.mjs` 脆弱正则断言为真实行为测试；为 `feed_settle`/`resign`/`forward`/`kept`/`envfmt`/`packaging/release.py` 补核心行为单测；核实后清理 `auth.rs` 4.4 s 睡眠与 `tasks/tests.rs` 14 处裸 `sleep`（**这两项实施前先核实，不成立就删掉**）。

---

### 阶段 5：自维护 Fork 协同加固与协议整合

#### 5A：基础加固批（`jktcp v0.1.8-3` + `idevice v0.1.68-7` → 两台真机全量回归）
1. **`Derrors/jktcp` → `v0.1.8-3`**（PR 带 `-R Derrors/jktcp`）：
   - 暴露 `AdapterHandle::is_closed(&self) -> bool`（不增 `close_with_timeout`）；
   - `TcpPacket::parse`（`data_offset >= 20 && options_end <= packet.len()`）与 `Ipv4Packet::{parse,from_reader}`（`ihl >= 20 && total_length >= ihl && total_length <= packet.len()`）边界校验 + 单测；
   - `bind_udp(0)` 尝试上限、写错时立即 `fail_all`；
   - 部分分片 ACK 推进（须先补能构造重传队列的包级单测）；
   - **本批最后一个提交**：`StreamHandle::poll_shutdown` 真实半关闭（实现 `FIN_WAIT_1`/`FIN_WAIT_2` 状态与“shutdown 后仍可读”单测，不复用 `Close`；并在真机回归专门验 Wi-Fi WDA 的 hyper 路径；若测试撑不住则单独砍掉不拖 tag）。
2. **`Derrors/idevice` → `v0.1.68-7`**（PR 带 `-R Derrors/idevice`）：
   - `UsbmuxdConnection::read_plist` 包长上限（如 16 MiB）+ `read_exact_growing`；
   - `Idevice::send_plist` / `send_bplist` 合并 4 字节长度头与正文单次 `write_all`；
   - `Http2Client` 将 `[0u8; 16384]` 移到堆上（缩小上层 async Future 体积）；
   - `send_file_transfer` 走内部 `&[u8]` 借用消拷贝（**不改公开 `Http2Client::send(Vec<u8>)` 签名**，若超 20–30 行或遇所有权麻烦则放弃）；
   - `RemoteServerClient::spawn_reader` 传值消除无条件双 `clone()`；**仅对“未请求推送”队列加上限，满时丢最旧并计数记日志，永不对 reader 施加背压以防与应答等待死锁**；
   - `UniversalHidServiceClient::default_timestamp` 改为“首次 `SystemTime` + `Instant` 经过时间”锚定单调时钟（既防重启回跳又防 NTP 回拨）。
3. **`iphone-control` 接入**：
   - 更新根 `Cargo.toml` 的 `[patch.crates-io]` 中 `idevice` / `jktcp` 两个 tag，在 `Cargo.lock` 中只手工更新 `idevice` 与 `jktcp` 两行 `source` 后跑 `cargo metadata --locked` 校验（**不要跑 `cargo update -p`**，避免误动仅 Windows 使用的 `windows-sys`；除非 fork 自身改了依赖）；
   - 在 `Tunnel::is_closed()` / `Daemon::ensure_tunnel()` 接入 `AdapterHandle::is_closed()`，并清理 `crates/ictl-wda/src/runner.rs:51-53` 过期绕行注释。

#### 5B：协议整合与真机实验批（独立评估，必要时单独发 tag + 两台真机全回归）
1. **HEVC RTP 对比与整合**：先输出 `ictl-device/src/media.rs` 与 `idevice/display_stream/hevc.rs` 的 RFC 7798 逐项功能对比报告（AP/FU、丢包、参数集、首帧关键帧保持），再决定合入 `Derrors/idevice` 还是删重改用 `idevice` 现有实现；
2. **DTX 对比与整合**：先对比 `ictl-ax/src/dtx.rs` 与 `idevice/dvt/message.rs` 再定 raw-channel 方案；
3. **热连接复用**：直接利用 `idevice v0.1.68-6` 已有的 `LockdownClient::start_service_stream`（`lockdown.rs:388`）在 `iphone-control` 接线（不动 fork）；
4. **Wi-Fi MTU 实验**：真机对比 `1280` vs `4096`/`8192` 的稳定性和吞吐，有数据再决定是否修改默认值。

---

### 阶段 6：纯文档、VitePress 官网（中英文）、Skill 与 SVG 架构图全量同步

> 放在架构分层、功能与安全定型后统一执行，本阶段只改文档与图示，不碰代码。

- **架构文档与图示**：随阶段 2/3 重构全面更新 `docs/architecture.md`、`docs/images/arch-crate-deps-{light,dark}.svg`、`arch-system-*.svg`、`arch-state-machine-*.svg`（补 `ClaimedElsewhere`/`NeedsSelection`/`LINK_RETRY`）、`task-state-machine-*.svg`（`TakenOver` → `Takeover`）、`arch-video-pipeline-*.svg`（修正 `K 帧补刷`）、`ios27-native-pipeline-*.svg`（18 → 18 + 6）、`website/public/diagrams/setup-flow-*.svg`（去英文全角括号、补 Wi-Fi 步）。
- **官网与用户文档事实对齐**：修 `website/{,en/}guide/mcp-clients.md` 与 `deploy/macos.md`（补 `mcp --local` 与 `IPHONE_CONTROL_LANG`）；对齐 `website/{,en/}guide/security.md` 与 `SECURITY.md`；同步 `v0.4.1` Codex 隔离与 PR-4 结论至 `remote.md`/`cli.md`/`faq.md`/`task-control.md`；补齐 frontmatter 与正文缺口（`getting-started.md` + README/`cli.md` Wi-Fi 步骤、`mcp-clients.md` 插件、`faq.md` Wi-Fi 排障）；同步 `tools.md`（`kind`/`id`/`match`、`incomplete_reason`、`seconds + hold <= 10`）、`notifications.md` & `env.example`（`wifi-identity`/`wifi-offline` 及英文注释）、`backup.md`（多实例目录）、`what-is-iphone-control.md`（2026-12 macOS 记录）、`macos.md`（`ICTL_WIFI_DISCOVERY` 差异）、Homebrew/Debian 包描述、`skills/.../troubleshooting-and-dev.md:10`（HID 仅 iOS 27+）；清理 `website/en/` 残留中文；更新 `multi-instance-plan.md`（`--viewer-port` → `--port`）、`review-and-refactor-plan-2026-12.md`（已完结）、`release-updates.md:42`（去 `curl | sh`）；归档 `review-and-refactor-plan-2026-11.md` 与 `terminal-navigation-verification.md` + `terminal-menu-usb.png` 到 `docs/dev/archive/`。

---

## 四、明确不做清单、验收纪律与用户已拍板决议

### 4.1 明确不做（经双 Agent 核验属于误判、有害退化或过度碎片化）
- `B1-2`（离线走 `drain_old` 会让失败安装阻断切设备）；
- `B1-3` 的 `Viewer::drop` 代次校验（全局弱网计数靠延迟 drop 把新设备从低码率恢复全码率，加代次校验反而会卡死在低码率）；
- `B1-5(2)`（`Daemon::shutdown` 的 `std::mem::forget(lease)` 见 `multi-instance-plan` 10.5 有意设计）；
- `B1-8(5)`（启动 bind 前后的 `umask(0o077)` 保护 `/tmp` 下 socket 权限）；
- `ictl-ffmpeg` 独立 crate（`ictl-video` 依赖极轻无倒挂，200 行拆 crate 过度碎片化）；
- 把 `plume_core` 的 `spawn_blocking + block_on` 改独立 `LocalSet` 线程（Tokio 推荐模式，换线程无新不变量收益）；
- `jktcp` `SendUdp` 批量 flush（无实测收益、有乱序风险）；
- `idevice` `Http2Client` `recv_buf` `drain`（16 KB `tmp` 下为线性非 O(N²)）与把 `default_timestamp` 改成从 0 起步的纯 `Instant`（重启必回跳）；
- `ictl-daemon` 内部状态机模块（`core`/`supervise`/`switch`/`tools`）强拆多 crate 或给 35k 行滥加 getter/setter；
- `ictl-viewer` 4D-3a（`/api/events` 全局预渲染 `operate`/`view` 两份 JSON：`personalize_event` 含任意多命名令牌的 `login.name`，且 `info` 变更频次低、Release 实测仅 `1.73 µs / 订阅者`）与 4D-3d（`Auth::tokens()` 改 `spawn_blocking`：Release 实测内联 `stat` 均值 `1.80 µs`、`spawn_blocking` 达 `7.60 µs` 且 16 并发 `52.0 ms` vs `56.2 ms` 为负优化）。

### 4.2 验收与治理约束
- **双 Agent 分工**：一方开发、补测并提 PR，另一方独立评审与合并。
- **变异测试**：每个修复/加固 PR 必须确保改坏核心不变量时有具名单测变红，重点钉住调用接线处。
- **工具链核对**：Docker `ictl-rust:bookworm`（1.89，可写 `HOME`）跑 `cargo test`；推送前用 Rust `1.99.1` 跑 `clippy --all-targets`（分别验默认特性与 `--all-features`）、逐包 `-p` 跑 `cargo fmt --check`、`cargo audit`、`cargo doc -D warnings`。
- **真机验收不以 CI 绿替代**：凡涉及真机验收项（`PDUIApp` 类型、HID 左右横屏、Wi-Fi 息屏恢复、隐私弹窗不刷列表、两台真机全量回归 `run.py` + `scenarios.py --lock --url`、Wi-Fi WDA hyper 半关闭回归、以及上一轮遗留的 iPad `settle` 与 macOS 拔线切 Wi-Fi 复测），PR 中写清测法并由用户配合执行。
- **公开安全约束**：文档、测试与 PR 严禁出现真实设备 UDID。

### 4.3 用户已拍板决议与执行期审批红线（2026-12-09）
**已拍板（阶段 0 写入 ADR D24–D26）**：
1. 批准新建纯值类型叶 crate `ictl-types` 并取代 D22（[D24](../../decisions.md#d24新建纯值类型叶-crate-ictl-types从-ictl-daemon-拆出-ictl-tasks-与-ictl-imaging取代-d222026-12-09)）；
2. **本次改造直接彻底删除** 0.3.x 降级写入兼容代码与无过期 `v1`/`v2` cookie，不留过渡期 `compat` 模块，同时保留加载期/一次性安全升级迁移（[D26](../../decisions.md#d26彻底删除-03x-降级写入兼容代码与无过期-v1v2-控制台-cookie同时保留升级单向安全迁移2026-12-09)）；
3. 自维护 fork（`Derrors/idevice`、`Derrors/jktcp`，必要时含 `apple-codesign`）直接为本项目服务，**不向上游提 PR**（[D25](../../decisions.md#d25自维护-forkidevicejktcp-及按需-apple-codesign服务本项目不向上游提-pr并裁剪-vendorapple-codesign2026-12-09)）；
4. **Q3 红线：不允许登录用户的真实 AI 账号**（仅允许本机假模型 + 探针验证）；
5. 批准按阶段 0 → 阶段 6 启动实施。

**执行期仍须先报用户批准的操作**：
- 新建任何 GitHub 自维护 fork 仓库（如 PR-4C 若遇须改语义时是否新建 `apple-codesign` fork）；
- 给 `Derrors/jktcp` / `Derrors/idevice`（及可能的新 fork）创建不可逆的 `v*` tag；
- 任何新版本号决定与正式发版操作；
- 涉及用户真机解锁密码、iPad 重签手输密码或手动旋转/断网的真机验收项。

---

## 五、双 Agent 交叉评审演进记录（2026-12-09）

> 本方案历经开发会话与评审会话共三轮只读源码核验与架构辩论，所有分歧均已对照实际源码达成一致：

- **第一轮（真伪核验与缺陷收敛）**：推翻原 4 项 P0（`Pipe::poll_read`、`select_from` 跳 `drain_old` 撤回；`Lane::Web` 与死隧道降 P1）；精确核实 macOS keepalive 为 ~10.5 分钟（已设 `TCP_KEEPALIVE = 30`，缺 `KEEPINTVL`/`KEEPCNT`）；补充发现 `state.json` 需禁回写/备份 `.corrupt`、`event_end` 平方扫描、`plume_core` 三处新 panic、Bearer `Who::session` 复用 `v2` 隐藏坑、回归清单实为第 178/216 行两个已删测试名。
- **第二轮（按“不计成本、彻底清债、不做有害设计”全面升级架构）**：
  - 确立“先修缺陷、再搬代码，绝不混 PR”与“fork 私有分叉即技术债”两条铁律；
  - 确认 `ictl-types` 有 3 个消费方并合并双份 `ScreenSize`，确立 `ictl-host` 的客观依赖削减判据，排除非倒挂的 `ictl-ffmpeg` 过度碎片化，同意拆 `ictl-tasks` 与 `ictl-imaging` 并将 `clap` 改 `cli` feature；
  - 挖出 **B1-7(2) 的隐藏并发陷阱**（`admission.rs:70-84` `Handoff` 与 `SwitchGuard` 共用 `closed: bool` 会提前 `reopen()`），确立“先改计数/令牌闸门再放开 `select_latch`”的前置顺序；
  - 推翻 `B1-3` 加代次校验（会令新设备永久卡在低码率）与 `plume` 换 `LocalSet` 线程（非 hack）；
  - 确认 `Hold`/`QUEUE = 8` 真实失配、IPC 强类型信封价值为类型安全（配双向 golden 测试）、`idevice` `spawn_reader` 推送队列须丢最旧而非背压 reader 防死锁、`jktcp` `poll_shutdown` 按完整 `FIN_WAIT_1/2` 单独验收；
  - Q4 在纯增量 `cfg` 约束下转为赞成裁剪，清掉 ~50 个重复大版本依赖与 `RUSTSEC-2026-0620` 豁免。
- **用户拍板定稿（2026-12-09）**：批准 `ictl-types` 取代 D22（D24）；要求本次直接彻底删除 0.3.x 兼容与 `v1`/`v2` cookie（D26）；明确自维护 fork（含必要时 `apple-codesign`）直接服务本项目、不向上游提 PR（D25）；严禁 Q3 登录用户真实 AI 账号；批准按阶段 0 → 阶段 6 启动实施。
