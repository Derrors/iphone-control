# 任务控制：多个调用方共用一台手机

> **状态**：阶段一至阶段四核心能力均已落地（见[落地进度](#4-落地进度)）；下文记录当前线上架构、协议设计、安全边界与剩余演进项。背景决策见 [D17](decisions.md#d17任务和租约放进守护进程2026-11-12) 与 [#50](https://github.com/Derrors/iphone-control/issues/50)。

## 1. 要解决的问题

一台手机同一时间只能有一个操控者（[D11](decisions.md#d11接多台设备时同一时间只控制一台)），想用它的却很多：控制台里的 AI 任务、外部 Agent 平台、看着页面的人、命令行、定时任务。必须做到：

1. **独占**：同一时刻只有一方在操作手机，由守护进程**强制**执行，不靠各方自觉。
2. **归属**：每个动作都能追到是哪个任务、哪个调用方做的，基于哪次观察。
3. **监管**：暂停、接管、确认、取消在执行点生效，任何客户端都绕不过去。
4. **出错就停**：调用方断开、设备切换、服务重启时，任务立即停止，绝不无人看管继续操作。

## 2. 核心架构

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/task-control-arch-dark.svg">
    <img src="images/task-control-arch-light.svg" alt="AI 任务控制面与数据面分离架构：本机通过 Unix Socket 与 SO_PEERCRED 进程树校验隔离，跨主机通过 Viewer HTTPS 令牌与 Task Token 物理分离，所有监管在守护进程执行点强制生效" width="100%">
  </picture>
</p>

### 2.1 原则：监管和执行在同一个地方

守护进程本来就是唯一持有手机的进程（[D2](decisions.md#d2守护进程独占设备mcp-是薄客户端)），所有动作都在它那里排队拿锁。监管直接放在这里：每个动作经过准入检查（有没有租约、任务处于什么状态、设备对不对、App 范围允不允许）才执行。控制台、命令行、MCP 都是客户端，谁都不能自己决定「现在可以操作」。

### 2.2 核心概念

| 概念 | 含义 |
|---|---|
| 主体（principal） | 调用方：人、外部平台、内建 runner（Claude Code / Codex） |
| 租约（lease） | 谁正在占用哪台设备；接管时转给人，交还时还给任务 |
| 任务（task） | 一件事从开始到结束的全过程，归属某个主体并绑定开任务时的设备 UDID |
| 步骤（step） | 一次动作（提出、准入、执行、结果），归在对应任务名下并落盘 |
| 确认（approval） | 一个待决定的敏感步骤或 App 越界操作，独立编号与审批 |

### 2.3 状态机

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/task-state-machine-dark.svg">
    <img src="images/task-state-machine-light.svg" alt="AI 任务状态机与终态流转：Running、Paused、Takeover、Waiting 四态与 completed、failed、cancelled、rejected、abandoned、interrupted 六个终态" width="100%">
  </picture>
</p>

每次状态变化都追加写入 `tasks/<id>.jsonl`。守护进程重启后，未完结的任务自动补记为 `interrupted`，不会悄悄消失，审计记录保留。

### 2.4 租约：连接即存活证明

开任务的调用方保持一条连接（本机为 Unix socket，跨主机为 `POST /api/agent/tasks/open` 的 HTTP 事件流），这条连接就是租约。连接断了（进程退出、崩溃、被杀），任务立即转 `abandoned`，之后该任务口令发来的任何动作一律拒绝。不依赖心跳，因此没有心跳超时的误判。

### 2.5 口令与执行/控制分离

- **执行方（actor）**：持有任务口令（`IPHONE_CONTROL_TASK_TOKEN` / `Iphone-Control-Task-Token`），凭它操作手机、报告步骤、请求确认与结束任务。
- **控制方（controller）**：本机通过进程树校验（`SO_PEERCRED` + Linux `/proc` / macOS `libproc`，见 [5.6](#56-执行方不能控制自己的任务25-的落地版)）识别人与宿主；跨主机则持有控制台的 `operate` 登录令牌，实现**物理上的执行/控制分离**（见 [7.6](#76-命名令牌只读权限与跨主机开任务)）。
- **边界说明**：同一系统用户下，进程能读彼此的文件与环境，本机进程校验防的是 Agent 用自己的 Shell 自批/恢复，并非操作系统级隔离；需要严格安全边界时，须将 Agent 放入独立 uid 或沙箱，或跨主机运行。

### 2.6 敏感动作：范围拦截 + 无条件高危门禁 + 启发式按钮检查 + 主动确认

仅靠点击坐标无法识别所有敏感操作。守护进程在任务执行点叠加四道把关：① 通过 **App 白名单（`--app`）**划定任务范围，动作前查询前台 App（iOS 27+ 经 `remoteAXService`，iOS 17–26 经 WDA），越界立即挂起等待人工确认；② 任务内卸载 App（`UninstallApp`）无论是否限定范围一律强制确认；③ 任务内执行任意网页脚本（`WebEval`，[D31](decisions.md#d31ai-任务内-webeval-强制人工确认门禁与编译期-witness-收口2026-12-26)）无论是否限定范围一律先定位唯一页面并挂起等待单次人工确认（展示所属 App、越界提示、页面标题/URL 与表达式摘要，获批后复核页面身份防漂移）；④ 默认开启 **`IPHONE_CONTROL_GUARD_SENSITIVE`**，在点击、按名点击、长按、触摸按下、滑动/拖拽起点与连点序列前检查实时元素树，命中疑似支付/购买、删除/清空、发送/发布高危按钮（或无法读树核验目标）时自动挂起等待人工确认。由于控件文案识别属启发式分类（纯图形无文字按钮、非常规文案或隐私设置修改仍可能漏判），范围内的高风险操作继续由 `iphone_confirm` 主动确认互补把关。

### 2.7 观察版本与子步骤

- **重新观察（`recheck`）**：人工接管并操作手机、或交还控制后，守护进程标记「需要重新观察」，要求 Agent 先成功截图、读元素或 `wait_for` 一次，才放行下一个动作，避免动作落在旧画面上。
- **子步骤检查**：`iphone_batch` 这类批量请求在**每一步之间**重新检查暂停、接管与任务终态，而非把整批当成不可中断的一步。

### 2.8 设备绑定、统一接口与兼容

- **设备绑定**：开任务时绑定设备 UDID，任务期间禁止切设备；拔线后任务请求因找不到该设备被拒，插回同一台可继续，切到另一台则记为 `interrupted`。
- **统一接口**：控制台内建 Runner、CLI `task run` 与外部平台共用同一套控制面协议（本机 Unix socket，远端经控制台 HTTPS 代理）。
- **向后兼容**：无任务运行时，普通 MCP/CLI 调用与历史行为完全一致；有任务运行时，其他客户端可读屏幕，动作请求被拒并说明占用任务。

## 3. 演进背景（2026-11-12 重构前 vs 现在）

在 `v0.2.2` 之前，AI 任务逻辑全部放在 `viewer` 进程内，通过临时 gate socket 询问是否放行，导致普通 MCP / CLI 可绕过监管、任务不落盘、无租约模型且外部平台无法接入。将任务状态机、连接租约、App 范围校验、JSONL 持久化下沉到守护进程并进一步独立为零设备依赖的 `ictl-tasks` crate（[D24](decisions.md#d24新建纯值类型叶-crate-ictl-types从-ictl-daemon-拆出-ictl-tasks-与-ictl-imaging取代-d222026-12-09)）后，上述 11 项结构性差距已全部在阶段一至阶段四中解决。

## 4. 落地进度

| 阶段 | 内容 | 状态 |
|---|---|---|
| 一 | 任务状态机与连接租约下沉至守护进程：控制面请求、准入、落盘、设备绑定、接管后重观察、批处理子步骤检查；内建 Runner 与 MCP 切到守护进程；`iphone-control task` 命令 | 已完成 |
| 二 | 控制台自动接管运行中的任务（刷新重连、外部创建的任务）；CLI 查看任务事件 | 已完成 |
| 三 | 任务范围（App 白名单）与越界确认（[5.5](#55-任务范围与高危操作确认)）；防 Agent 自控（本机 `SO_PEERCRED` + `/proc` + macOS `libproc`，[5.6](#56-执行方不能控制自己的任务25-的落地版)） | 已完成 |
| 四 | 局域网 HTTPS 控制台、控制台独立后台服务（[7.3](#73-https-与同端口分流)）、同端口 Streamable HTTP `/mcp`（[7.4](#74-http-mcpmcp)）、全局令牌登录（[7.5](#75-登录认证与限速)）、命名/只读令牌与跨主机开任务（[7.6](#76-命名令牌只读权限与跨主机开任务)）、远端 stdio 桥接与 `task --url`（[7.7](#77-远端-stdio-转接与-task---url)） | 已完成 |
| 演进 | 更细粒度令牌权限（如「仅允许开任务」）、多设备并发租约 | 按需评估 |

## 5. 守护进程侧详细设计

### 5.1 控制接口请求

均为 Unix socket 上的 JSON 行请求，任务口令通过请求键 `task` 传递（与 `lang`、`expect_udid` 同级）：

| 请求 | 发送方 | 作用 |
|---|---|---|
| `task_open { title, owner, apps? }` | 任务发起方 | 绑定当前设备并创建任务；首行回 `{id, token}`，随后同一连接作为租约持续推送事件，断连即 `abandoned` |
| `task_events { id }` | 任意客户端 | 先回放已有事件，再持续推送新事件，任务结束关闭连接 |
| `task_list` | 任意客户端 | 返回最近任务（含进行中） |
| `task_control { id, action, step?, approve?, for_pid?, text? }` | 人 / 平台 | 执行 `pause`、`resume`、`takeover`、`handback`、`stop`、`confirm`，以及 `say`（带 `text`，给 Agent 补充指令，见 [5.7](#57-运行中补充指令say)） |
| `task_agent` | 宿主进程 | 启动 Agent 前声明自身 PID（`SO_PEERCRED` 核验），使其子孙进程发来的控制请求被拦截 |
| `task_check { token }` | 控制台 | 校验远端 `/mcp` 或 `/tasks/finish` 携带的任务口令是否属于进行中任务 |
| `task_step { tool, args, steer? }` | 执行方（带口令） | 声明工具调用开始：非 `Running` 时挂起等待，通过后登记步骤号；有待投递的 `say` 时按 [5.7](#57-运行中补充指令say) 处理 |
| `task_step_done { step, ok, ms, text, steer? }` | 执行方 | 回报工具调用耗时与结果；`steer` 时带回工具执行期间用户补充的话（[5.7](#57-运行中补充指令say)） |
| `task_confirm { action, detail }` | 执行方 | 挂起等待人工确认 |
| `task_note { text }` | 执行方 / 宿主 | 附加 Agent 说明文本到下一步 |
| `task_finish { ok, summary }` | 执行方 / 宿主 | 结束任务并写入总结 |

### 5.2 两段式准入规则（`Daemon::handle`）

有进行中任务时：

1. **排队前（`Tasks::admit`）**：
   - 带当前任务口令：非 `Running` 则挂起等待（调用方断连立即取消，等完重算排队时间）；固定路由到任务绑定的 UDID，禁止切设备；若标记了「需重新观察」则拒绝非观察类动作。
   - 不带口令：查看类（截图、读元素、状态、列 App）放行；动作类仅在 `Takeover` 下放行，并置上「需重新观察」（抬起手指始终放行）；切换设备与手动重签一律拒绝。
   - 带已结束或不存在任务的口令：一律拒绝并提示「任务已结束，停下来」。
2. **拿锁后二次核验（`Tasks::still`）**：排队期间人可能刚暂停或交还控制，拿到设备锁后再检查一次；遇暂停/接管/等确认则释放设备锁继续等，用户在交还后的动作则直接拒绝。「需重新观察」仅在一次观察成功完成后清除。

### 5.3 审计落盘与异步回放（`ictl-tasks/src/store.rs`）

每个任务写入 `tasks/<id>.jsonl`，最多保留最近 50 个任务。单任务设事件上限（**16,384 条或 16 MiB**，含首条 `task`）：满额后停写普通事件，但始终放行首条 `task` 与终态 `done`，防止重启误判已完成任务为 `interrupted` 或慢消费者漏收 `done`。事件回放采用「持锁拍下序号与文件字节长度 → 放锁经 `spawn_blocking` 读取精确前缀」，绝不阻塞守护进程主循环。

### 5.4 外部平台命令行（`iphone-control task run`）

`iphone-control task run --title … [--app …] -- <命令>` 创建任务、持有连接租约，并在独立进程组中带着 `IPHONE_CONTROL_TASK_TOKEN` 与 `IPHONE_CONTROL_TASK_ID` 启动命令。命令内拉起的 `iphone-control mcp` 自动加入该任务；命令退出则任务结束（结果取退出码），或由命令内部调用 `task finish [--failed] <总结>` 主动收尾（之后给 5 秒宽限退出）；若任务在别处被停止，则直接终止整个进程组。

### 5.5 任务范围与高危操作确认

开任务时可传 `apps`（App 名称或 Bundle ID，`--app` 可重复，控制台通过 Agent 旁的 App 选择器传入），创建时即解析为 Bundle ID，名称无效直接报错拒绝。任务内（`Admission::Actor`）的动作在执行前均经过 `tasks::scope_check`：有范围限制的任务按白名单检查越界；不可逆的卸载操作（`UninstallApp`）与执行任意网页脚本（`WebEval`）无论任务是否限定范围，一律先询问人工确认：

| 操作类别 | 检查目标 |
|---|---|
| 启动 App | 有范围限制时检查目标 App 的 Bundle ID |
| 打开链接 | **危险与混淆协议全模式硬拒绝**：`javascript`、`data`、`file`、`blob`、`vbscript`、`shortcuts`、`workflow`、`itms-services` 及冒号前含 ASCII 控制字符/空白或违反 RFC 3986 语法的混淆链接在无锁预检、任务门禁与 `open_url` 入口均直接硬拒绝（零弹窗、不解锁手机、返回 `Delivery::NotSent` + `FailureStage::Preflight`；App Store 的 `itms-apps` / `itms-appss` 不误伤）。**敏感系统/通信协议任务内无条件单次确认**：`tel`、`telprompt`、`sms`、`facetime`、`facetime-audio`、`mailto`、`prefs`、`app-prefs` 在 AI 任务内无论是否限定 `--app` 一律单次人工确认，批准仅放行本次、绝不扩充白名单。其余链接在有范围限制时：`http(s)` 视作 Safari，普通自定义 scheme 一律询问且不扩充白名单 |
| 点击、按名点、长按、滑动、输入、触控 | 有范围限制时检查当前前台 App（iOS 27+ 经 `remoteAXService`，iOS 17–26 经 WDA `activeAppInfo`） |
| 网页 JS（`WebEval`） | **任务内无论有无范围限制，一律先定位唯一页面并询问单次人工确认**（释放 `self.web`、`self.inner` 与准入 `Pass` 后展示宿主 App、越界提示、页面标题/URL 与表达式摘要；目标缺失或歧义直接报错不白弹窗；获批后复跑 `preflight_task_check` 与重新选页并核对 `app_id`、`id`、`host_bundle`、`url` 未漂移再执行；同意不扩充 `--app` 白名单；非任务调用照常直接执行，见 [D31](decisions.md#d31ai-任务内-webeval-强制人工确认门禁与编译期-witness-收口2026-12-26)） |
| 卸载 App | **任务内无论有无范围限制，一律先询问人工确认**（不可逆删除 App 数据；非任务调用照旧由客户端确认） |
| 安装 App | 有范围限制的任务内不受白名单豁免，一律先询问（无范围任务保持不额外拦截） |
| 按键、结束 App、看屏幕 | 不检查（允许被拒后退回允许范围内的 App） |

- 主屏幕（`com.apple.springboard`，含锁屏与通知中心）始终在允许范围内。
- **敏感 App 与凭据隐私守卫（`IPHONE_CONTROL_PRIVACY_GUARD`，默认开启）**：覆盖 AI 任务与普通非豁免独立 MCP（人工接管 `Takeover` 与控制台 `watched` / 经校验的 4 个只读 `effective_background` 轮询豁免；AI 任务绝不认 `watched`/`background` 豁免），经编译期不可伪造的 `PrivacyPermit` / `ApprovedPrivacy` Witness 收口：① 命中默认受保护 App（Apple 钱包/密码、主流密码管理器、2FA 验证器、银行/支付，不含微信）或 `IPHONE_CONTROL_PROTECTED_APPS`（且不在精确匹配的 `IPHONE_CONTROL_UNPROTECT_APPS` 中）时，普通 MCP 直接硬拒绝（`Delivery::NotSent` + `FailureStage::Preflight`），AI 任务挂起人工确认并在内存中记入本次任务 `protected_approved`（不落盘、不跨任务继承；`--app` 有范围任务写操作与 `ScopeGate` 合并为单次确认弹窗，只读确认绝不扩充 `task.scope`；`WebEval` / `UninstallApp` / `AppLogs` / `CrashReports` 不写入 `protected_approved`；`PressButton`/`TerminateApp`/`Touch(Up)`/`Status`/`ForegroundApp` 保持逃生豁免）；② `capture_thumb` 绝不将受保护或未知前台帧写入共享 `g.cache.screenshot`；③ 截图在 `apply_overlays` 之前对 OTP 通知横幅、受保护 App 通知横幅与多任务切换页卡片施加中性灰 RGB8 遮罩；④ 全量受约束输出与查找入口（`list_elements`/`element_at`/`scroll_collect`/`wait_for`/`tap_element`/`alert_check`/`settle`/`app_logs`/`crash_reports`，含 `blockers[i].name`）在过滤/匹配前执行上下文 OTP 脱敏（`[OTP_REDACTED]`）；⑤ `TypeText`/`ReplaceText` 经专用 `focused_input_for_privacy_guard` 识别 `SecureTextField` / 密码框 / 验证码框（含 `#503` 跨进程 sheet），普通 MCP 硬拒绝，AI 任务发零明文确认并压制读回/回车报错中的原文回显（`Tasks::auto_step` 同步脱敏非空输入文本；开启 `IPHONE_CONTROL_SKIP_KEYBOARD_CHECK=1` 时跳过字段级探测但仍拦受保护 App）。
- **高危按钮门禁（`IPHONE_CONTROL_GUARD_SENSITIVE`，默认开启）**：在任务执行点击（`Tap` / `TapElement` / `TapSequence`）、长按（`LongPress`）、触摸按下（`Touch::Down`）及滑动/拖拽起点（`Swipe`）前，守护进程结合实时元素树与 `ictl_tasks::sensitive` 分类器检查命中目标；若匹配支付/购买、删除/清空、发送/发布类高危按钮（或此时无法读树核验），释放设备锁挂起等待人工确认，确认后绑定目标指纹放行，防止确认与执行间页面漂移（TOCTOU）。该检查为启发式兜底，纯图形无标签按钮等场景仍需配合 `iphone_confirm`。
- 越界、命中敏感按钮、触发卸载确认或网页 JS 确认时进入 `Waiting`：越界同意后该 App 加入本任务白名单（卸载、安装、网页 JS 与敏感按钮确认均不修改白名单）；拒绝仅拒该步而不终止任务，让 Agent 退回范围内或改用其他办法继续。查不到前台 App 时拒绝盲点。等待确认期间不持设备锁、Web Inspector 锁或准入 `Pass`，允许人随时接管。
- 确认（含 `iphone_confirm`）默认设 **120 秒 fail-closed 超时**（`IPHONE_CONTROL_CONFIRM_TIMEOUT_SECS`，正整数夹紧 `15..=3600`，设为 `0` 恢复无限等待）：第 30 秒无人答复时，配置了 Bark / Telegram 的话推送一次「AI 任务在等你确认」（只含任务标题与要做的事，不含详情；若超时配置为 `<= 30s` 则优先超时不发过期推送）；用户点击「接管（`Takeover`）」期间冻结倒计时与未答提醒并在交还后继续计时；超时后自动拒绝该步（记 `confirm_timeout` 与 `step(rejected)` 事件、控制台自动关闭确认卡片）并恢复 `Running`，不终止整个任务（`iphone_confirm` 超时亦不置 `rejected` 终态）。
- 任务记录里的密码：`iphone_type_text`（含 `iphone_batch` 里的这一步）带 `secret: true` 时，MCP 服务上报步骤前把 `text` 换成 `••••••`，结果摘要里出现的原文同样替换，`tasks/<id>.jsonl` 与控制台（包括只读令牌）都看不到原文；手机照常输入原文。

### 5.6 执行方不能控制自己的任务（2.5 的落地版）

`pause`、`resume`、`takeover`、`handback`、`confirm`、`say` 只能由人或控制方执行；仅 `stop` 允许 Agent 自行放弃。守护进程拦截以下两类控制请求：

1. **携带任务口令的控制请求**：Agent 环境自带 `IPHONE_CONTROL_TASK_TOKEN`，在自己环境运行 `iphone-control task …` 即被拒。
2. **来自 Agent 进程树的控制请求**：宿主进程（控制台、`task run`）启动 Agent 前先发 `task_agent` 登记自身 PID（经 `SO_PEERCRED` 校验）。此后任何来自其子孙进程的控制请求均被拒绝（宿主自身发出的放行）。对发往本机控制台 HTTP API 的控制请求，控制台在 Linux 通过 `/proc/net/tcp` + `/proc/*/fd`、在 macOS 通过 `libproc`（`proc_listpids` / `proc_pidfdinfo`，#215）反查源 PID，随 `for_pid` 交由守护进程统一裁决。

所有成功的控制操作均记录 `control` 事件 `{action, by, step?, approve?}`，`by` 标明 `viewer:<令牌名>`（局域网附带 IP）、`cli` 或 `owner`（`say` 记成 `note` 事件，见 5.7）。

### 5.7 运行中补充指令（`say`）

任务进行中，用户可以给 Agent 补一句话（「不用这个账号，用第二个」「跳过领券页」），不用停掉任务重开，也不用改 Agent CLI（#146）：

- **入口**：控制台在任务进行中把底部输入框变成补充框；命令行 `iphone-control task say <id> <话>`；HTTP `POST /api/agent/tasks/<id>/say`，`{"text": …}`（要 `operate` 令牌和同样的安全头检查）。三者都落到 `task_control { action: "say", text }`，和其他控制操作一样，带任务口令或来自 Agent 进程树的请求被拒绝。
- **守护进程**：每条话进待投递队列，记 `note` 事件 `{id, text, by, status: "pending"}`；送到后记 `{id, status: "delivered", how, step?}`；任务结束时还没送到的记 `{id, status: "undelivered"}`（在 `done` 之前；守护进程重启时补记）。不能为空，单条最多 2000 字，同时最多 20 条待投递。
- **投递**：等到任务下一次能执行（暂停、接管、等确认期间发的，恢复后投递）：
  - 马上就能返回的只看屏幕的工具（截图、读元素、状态、列 App 等；不含最多等 30 秒的 `wait_for`）照常执行；客户端声明 `steer`（MCP 都会）时，`task_step` 的回答变成 `{"step", "said": […]}`，MCP 把这些话作为工具结果的第一段放在最前面，带上「用户在任务进行中补充」的标题，和屏幕上读到的文字分开。旧客户端不声明 `steer`，话留到下一个动作。
  - 工具执行期间才说的话，客户端在 `task_step_done` 里声明 `steer`（MCP 都会）时随这个工具的结果一起带回（回答是 `{"step", "said"}`，记 `attached` 到这一步），比等 Agent 下一次调用省一轮；任务这时被暂停或接管、调用方已离开时不带，留给下一步。旧客户端照旧收到 `ok`。
  - 会动手机的工具（点击、输入、批量等，认不出的工具也算）在执行之前被拒绝（`Delivery::NotSent`），拒绝文字里就是用户的话，记为已送达（`how: "refused"`）。不经 `task_step` 直接带口令的动作在准入和拿锁后的复核里同样处理，所以批量中途收到的话会让剩下的步骤停下。这样「别点账号 A」不会在 Agent 看到之前被下一次点击抢先。
  - 话只在确定要把回答交给调用方的地方取走、记成已送达：拿锁后的复核（`Tasks::still`）只报 `Said`，按名字点击边滑边找、`scroll_collect` 中途问「还能不能继续」时据此停下但不取走，话留给下一步；调用方已经断开时也不取走；暂停、接管与拿锁之间的竞争按拿锁后的状态重新判断。
  - Agent 调 `iphone_confirm` 之前用户已经说了话时，这个确认不弹出（可能已经过时，例如「别买 A，改买 B」），直接把话交给 Agent，不算用户拒绝；确认框已经弹出后才说的，等用户回答，下一个动作再拦下。超出范围的询问同样处理。
- **兼容**：不新增 MCP 工具，没有待投递的话时工具结果和以前一样（D10）；`task_step` 的回答只在有话要带时才变，旧客户端照旧读步骤号。旧守护进程把 `say` 当成「现在不能 say」明确拒绝，不会悄悄丢掉。

## 6. 相比理想目标架构的已知取舍

| 维度 | 当前实现 | 取舍说明 |
|---|---|---|
| 本机口令隔离 | 通过口令 + 进程树（`SO_PEERCRED` / `/proc` / `libproc`）拦住常见自控；跨主机已用登录令牌与任务口令彻底分离 | 同 uid 下并非内核安全边界；需强隔离请分 uid / 沙箱或跨主机运行 |
| 内建 Runner 工具隔离 | Codex（≥ 0.160.0，[D23](decisions.md#d23控制台交给-codex-的任务只留手机工具不读用户的-codex-配置2026-12-08)）不读 `~/.codex/config.toml` 并关闭命令/文件/网页/浏览器/账号 App/插件/hooks/技能/子代理，模型由 `IPHONE_CONTROL_CODEX_*` 配置；Claude Code（[D27](decisions.md#d27控制台交给-claude-code-的任务禁用用户插件-hooks技能命令与自动记忆同时保留用户的登录与服务商配置2026-12-10)）禁用内建工具、用户 MCP、用户与插件 hooks、技能/斜杠命令与自动记忆，同时保留登录与自定义服务商配置 | `~/.claude/CLAUDE.md` 与 `~/.codex/AGENTS.md` 仍可能被读取；未启用会切断 OAuth / 自定义服务商或清空 `--mcp-config` 的 `--bare` / `--safe-mode` / `--restricted` |
| 细粒度动作策略 | 强制拦截 App 越界、任务内无条件确认 `UninstallApp` 与 `WebEval`（无论有无 `--app`）及 `IPHONE_CONTROL_GUARD_SENSITIVE`（默认开启）命中的支付/删除/发送高危按钮；其余未命中启发式分类的敏感操作（如无文字图标、隐私设置等）继续依赖 `iphone_confirm` | 兼顾高风险按钮与任意网页脚本执行点硬拦截，同时减少普通交互误拦，并与 `iphone_confirm` 互补 |
| 观察版本 | 简化为 `recheck` 标志（人工接管或外部动过手机后置位，成功读屏清零） | 覆盖了最关键的人机交替冲突，无需给每次工具调用增加版本参数 |
| 事件断点续传 | 重连时从精确前缀重放完整文本事件 | 任务事件均为短 JSON 文本，全量重放代价极低 |
| 断线行为 | 拔线时不中断任务（动作因找不到目标设备失败，插回同机可继续）；切到另一台才 `interrupted` | 容忍数据线短暂抖动 |

## 7. 远程控制面与局域网访问

### 7.1 设计目标与演进

`iphone-control viewer` 既是浏览器控制台，也是跨主机 HTTP 控制面与 Streamable HTTP MCP 网关，复用同一端口（默认 `8200`）与同一套认证、安全检查，且可作为独立用户服务运行（`iphone-control service viewer install`，自更新时自动暂停并在升级后拉起）。

> 演进注：2026-11-13 第一版 `--lan` 曾临时以无登录 HTTP 落地并很快在同日补齐 HTTPS（7.3）、全局令牌登录（7.5）与命名/只读令牌（7.6）；v0.3.0（#209）将底层手写 HTTP/1.1 迁移至 `hyper`，统一支持分块传输与严格帧头检查。

### 7.2 局域网网络边界（`viewer --lan`）

- **显式开启**：默认仅监听 `127.0.0.1`；指定 `--lan`（或 `IPHONE_CONTROL_VIEWER_LAN=1`）才监听所有 IPv4 网卡。
- **来源地址白名单**：仅接受回环、私网（`10/8`、`172.16/12`、`192.168/16`）、链路本地（`169.254/16`）与 CGNAT（`100.64/10`，Tailscale）来源连接，公网直连直接断开。
- **反 DNS Rebinding 与 CSRF**：`Host` 仅放行回环名、主机名 / `.local`、动态刷新的本机网卡 IPv4（15 秒 TTL + 未命中时 2 秒限频刷新，DHCP 续租换址不会永久 403）及 `--lan-host` 白名单；带 Cookie 的写操作强制校验 `Origin` 属于本控制台自身；只读接口检查 `Sec-Fetch-Site`。

### 7.3 HTTPS 与同端口分流

- **按首字节分流**：同一端口窥视连接首字节，`0x16`（TLS ClientHello）走 `tokio-rustls`（握手限时 10 秒），其余走明文 HTTP。本机回环明文照常服务；局域网明文返回 `307` 重定向至 `https://<合法 Host>:<端口><路径>`（不用 308 以免切换 `--tls off` 后被浏览器缓存锁死）。
- **默认策略**：`--tls auto` 在启用 `--lan` 或提供自定义证书时自动开启 HTTPS（使局域网浏览器处于安全上下文，从而启用 WebCodecs HEVC / H.264 画面并加密令牌）；也可设 `--tls on|off`。
- **证书管理**：支持用户自定义 PEM（`--tls-cert` / `--tls-key`，如 `mkcert`、`tailscale cert`），默认自动生成 ECDSA P-256 自签证书（800 天，存 `viewer-tls/`，私钥 `0600`），SAN 覆盖回环、主机名、`.local`、本机 IP 与 `--lan-host`，启动与 `service status` 均打印 SHA-256 指纹供首次核对；本机新增 IP 或剩余不足 30 天时自动轮换（序列号取时间戳防 Firefox 冲突）。
- **实时状态推送（`/api/events`）**：控制台页面通过 `GET /api/events` SSE 长连接接收守护进程快照、设备切换、任务列表与编码器就绪状态更新，取代旧版定时轮询；启动后台编码器探测完成后经该推送通知页面自动从 MJPEG 升回 H.264。

### 7.4 HTTP MCP（`/mcp`）

- **协议与传输**：在控制台同端口提供 Streamable HTTP（基于 `rmcp`，`http_service` 配置 **6 小时**会话保活），工具集与 stdio `iphone-control mcp` 共享同一个 `McpServer`，无任何功能差异（[D10](decisions.md#d10与-toolkit-工具接口一致)）。底层由 `hyper` 解析请求与分块输出 SSE，POST 支持 `Content-Length` 与 `Transfer-Encoding: chunked`（上限 **1 MiB**，同时携带两者或重复 `Content-Length` 拒绝以防走私）。
- **按请求绑定任务**：HTTP 单进程服务多客户端，因此通过请求头 `Iphone-Control-Task-Token` 按请求绑定任务（`protocol::as_task` / `in_task`），带口令即自动暴露 `iphone_confirm` 并记录步骤。
- **跨会话设备切换护栏（`/mcp`）**：非任务调用在鉴权通过后由控制台向请求注入令牌的域分隔 SHA-256 指纹（`ictl_mcp::Principal`，`ictl-mcp` 始终不接触令牌明文与鉴权细节），按主体记住最后观察/操作的设备并仅在变更时以 `0600` 原子写入该实例独立的 `<data_dir>/mcp-devices.json`（上限 256 条，启动及令牌轮换/删除热重载时自动清理孤儿指纹）。无论是 `mcp --url` 桥接还是第三方直连 HTTP MCP 客户端，在 6 小时会话过期或控制台重启 404 重建新会话时，新会话都会快照继承该主体的设备记忆（各活跃会话仍持有独立信念、互不覆盖）：若受控设备已切换，首次设备操作直接返回 `delivery=not_sent`、`stage=preflight` 并列出新旧设备名与可操作的重绑指引（`iphone_status` / `iphone_screenshot` / `iphone_list_elements` / `iphone_select_device`）。
- **开关**：`--mcp on|off`（`IPHONE_CONTROL_VIEWER_MCP`，默认开启）。

### 7.5 登录认证与限速

- **全量强制认证（含本机）**：所有 HTTP 访问（页面、API、画面、SSE、`/mcp`）都必须认证，本机回环也不例外——因为本机运行 frp / nginx / cloudflared 时，公网访客对控制台而言同样来自 `127.0.0.1`。
- **认证形式**：
  - 浏览器：点击 `viewer token` 生成的一次性跳转链接（`/?token=…` → 303 重定向清除地址栏）或登录页 `POST /login`，签发 `HttpOnly; SameSite=Lax`（HTTPS 加 `Secure`）30 天 Cookie `ictl_viewer_<端口>`，格式为 `<签发时间戳>.<HMAC-SHA256>`（v3），服务端强制校验 30 天有效期，不泄露原令牌且轮换后立即失效（历史无过期的 v1/v2 Cookie 已按 [D26](decisions.md#d26彻底删除-03x-降级写入兼容代码与无过期-v1v2-控制台-cookie同时保留升级单向安全迁移2026-12-09) 移除，旧会话重新登录一次即可）。
  - 程序 / API：`Authorization: Bearer <令牌>`（`/mcp` 的 401 附带 `WWW-Authenticate: Bearer`）。
  - 所有令牌与 Cookie 均采用常量时间比较。
- **抗暴力破解且防 DoS**：全局错误限速为每分钟 20 次；超限后仅对**错误令牌**返回 `429`，**正确令牌与已登录会话始终放行**，防止恶意刷错锁死正常用户。

### 7.6 命名令牌、只读权限与跨主机开任务

- **命名令牌（`viewer-tokens.json`，0600）**：
  - `owner` 为首个默认可操作令牌，支持 `viewer token add <名字> [--read-only]`、`list`、`show <名字> [--new]`、`remove <名字>`（最后一个可操作令牌禁止删除）。
  - 每次校验前检查文件 `mtime` 热重载：增删与轮换立即生效无需重启，被吊销令牌的活跃流（画面、SSE、`/mcp`、任务租约）5 秒内自动切断。
  - **只读令牌（`view`）**：仅放行 `GET`（不含 `/mcp`，含 `GET /api/agent/tasks/<id>/export` 导出已完成任务的强制脱敏离线 HTML 审计报告）与 `POST /api/video/ack`，其余一律 `403`；读元素/查弹窗时不会触发自动解锁；前端根据 `/api/info` 的 `login.role` 自动隐藏全部操作入口（保留已完成任务的只读「导出报告」按钮）。
- **跨主机开任务与物理隔离**：
  - `POST /api/agent/tasks/open`（需 `operate` 令牌，`{title, owner?, apps?}`）：控制台向守护进程 `task_open`，首条 SSE 事件 `opened` 返回 `{id, token}`，随后转发任务事件（每 15 秒发注释保活防代理掐断）；**该 HTTP 响应流即连接租约**。
  - 平台保留登录令牌用于 `POST /api/agent/tasks/<id>/<动作>`，仅将任务口令下发给远端 Agent；控制台仅对 `/mcp` 与 `POST /api/agent/tasks/finish` 接受 `Iphone-Control-Task-Token`，其余控制接口一律拒绝，实现跨主机下的彻底执行/控制分离。
  - `task run --url <控制台> [--ca <PEM>]` 从 `IPHONE_CONTROL_VIEWER_TOKEN` 读取登录令牌并在启动子命令前将其从环境剥离，仅向命令注入 `IPHONE_CONTROL_TASK_TOKEN`、`IPHONE_CONTROL_TASK_ID`、`IPHONE_CONTROL_URL`、`IPHONE_CONTROL_MCP_URL`（及 `IPHONE_CONTROL_CA`）。

### 7.7 远端 stdio 转接与 `task --url`

- **`iphone-control mcp --url <控制台> [--ca <PEM>]`**：在 JSON-RPC 层将本地 stdio 桥接到远端 `/mcp`（Streamable HTTP），独立管理 `Mcp-Session-Id` 与协议版本；普通请求并发转发，通知与服务端回复有序发送，HTTP 故障转回标准 JSON-RPC 错误避免客户端挂死，遇远端会话过期或控制台重启返回 HTTP `404` 时自动单飞重新握手并重放当前请求（不重放非幂等已发送动作；若远端为不带 `X-Iphone-Control-Session-Guard: 1` 的旧版控制台且本会话此前已有设备交互，则重建后拒绝透明重放改屏/设备绑定工具，返回 `delivery=not_sent`、`stage=preflight` 要求先读屏确认），stdin 关闭时发送 `DELETE` 清理会话。有 `IPHONE_CONTROL_TASK_TOKEN` 时仅携带任务口令，否则携带 `IPHONE_CONTROL_VIEWER_TOKEN`。
- **`task … --url`**：`--url` 与 `--ca` 作用于所有 `task` 子命令（自动回退读取 `IPHONE_CONTROL_URL` / `IPHONE_CONTROL_CA`），使远程控制与事件订阅体验与本机保持一致。
