use super::*;

/// 服务说明（发给客户端的 instructions）：toolkit 的那段，加上自动解锁范围、多设备的说明
pub fn instructions() -> &'static str {
    ictl_l10n::tr!(
        "控制一台通过 USB 或 Wi-Fi 连接的真实 iPhone(或 iPad)。坐标单位是点(pt),与 iphone_screenshot 图像像素一致。\
操作前先用 iphone_screenshot 或 iphone_list_elements 看清屏幕;能按名字点就优先用 iphone_tap_element。\
游戏、地图等界面没有元素树,只能看截图按坐标操作;小图标、小字看不清时用 iphone_screenshot 的区域放大。\
配置了锁屏密码时,截图、读元素和操作类工具会先自动解锁(iphone_status、列 App、列设备、切换设备和开发者工具不会,按 lock 键也不会)。每次操作后再截图确认结果。\
涉及付款、删除、发送消息、修改账号或隐私设置的操作,先向用户确认。\
省时间:操作类工具可带 then=elements 或 then=screenshot,等界面稳定后顺带返回操作后的界面,不用再单独调一次;\
几步确定的连续操作(按键、逐级点菜单、填表)用 iphone_batch 一次发完;等页面加载用 iphone_wait_for,不要反复截图。\
接着多台 iPhone/iPad 时同一时间只控制一台:用 iphone_list_devices 查看,iphone_select_device 切换。",
        "Controls a real iPhone (or iPad) connected over USB or Wi-Fi. Coordinates are in points (pt), the same as the pixels of an iphone_screenshot image. Before acting, look at the screen with iphone_screenshot or iphone_list_elements; prefer iphone_tap_element whenever the target has text. Games, maps and similar screens have no element tree: work from screenshots and coordinates, and zoom into small icons or text with an iphone_screenshot region. If a passcode is configured, screenshots, reading elements and the action tools unlock the phone first (iphone_status, listing apps or devices, switching devices and the developer tools don't, nor does pressing lock). Check the result with a screenshot after each action. Ask the user before anything that pays, deletes, sends a message, or changes account or privacy settings. Save time: action tools accept then=elements or then=screenshot to return the screen once it has settled, without a separate call; send a few predictable steps in a row (keys, menu levels, forms) as one iphone_batch; wait for a page with iphone_wait_for instead of repeated screenshots. With several iPhones/iPads connected only one is controlled at a time: see them with iphone_list_devices, switch with iphone_select_device."
    )
}

pub(crate) fn num(desc: &str) -> Value {
    json!({"type": "number", "description": desc})
}

pub(crate) fn schema(props: Value, required: &[&str]) -> Map<String, Value> {
    let v = json!({"type": "object", "properties": props, "required": required});
    v.as_object().cloned().unwrap_or_default()
}

/// 操作后顺带返回界面时最多列多少个元素（每步都带太多会占满上下文）
pub const THEN_LIMIT: usize = 80;
/// 顺带返回界面前等界面稳定的上限
pub const THEN_SETTLE_MS: u64 = 1500;
/// 动作后 expect 断言等待上限的默认值（毫秒）
pub const EXPECT_TIMEOUT_MS: u64 = 3000;
/// 一次批量最多几步（按展开后的全部节点总数计费）
pub const BATCH_MAX_STEPS: usize = 20;
/// 批量 `when` 分支最大嵌套深度（顶层为 1，分支内递增，超过 3 预检拒绝）
pub const BATCH_MAX_DEPTH: usize = 3;
/// 单次批量最多声明的 `read_field` 变量个数
pub const BATCH_MAX_VARS: usize = 16;
/// 单个批量变量值的最大字符数（超出硬拒中止，绝不静默截断）
pub const BATCH_MAX_VAR_CHARS: usize = 1024;
/// reuse_elements 时按名字点击或只读查询复用多旧的元素树（毫秒）
pub const BATCH_REUSE_MS: u64 = 10_000;
/// 批量里能用的工具：改变界面的操作、屏幕标注、等待、结构化流控与字段提取；看界面用 then
pub const BATCH_TOOLS: [&str; 17] = [
    "iphone_tap",
    "iphone_tap_element",
    "iphone_long_press",
    "iphone_swipe",
    "iphone_pinch",
    "iphone_type_text",
    "iphone_fill_secret",
    "iphone_press_button",
    "iphone_launch_app",
    "iphone_terminate_app",
    "iphone_open_url",
    "iphone_wait_for",
    "iphone_annotate",
    "wait",
    "assert",
    "when",
    "read_field",
];

/// 操作类工具共有的可选参数：操作后顺带返回界面
pub(crate) fn then_props() -> Value {
    json!({
        "then": {"type": "string", "enum": ["none", "elements", "screenshot"], "default": "none",
                 "description": ictl_l10n::tr!("操作后等界面稳定,再顺带返回界面:elements=元素列表(最多 80 个),screenshot=截图。省一次单独的调用。操作前看过界面(截图、读元素)时,还会说明和操作前相比界面变没变;没变说明操作可能没生效", "After the action, wait for the screen to settle and return it: elements = element list (up to 80), screenshot = screenshot. Saves a separate call. If the screen was looked at before the action (screenshot, element list), it also says whether the screen changed since; no change means the action may not have taken effect")},
        "then_filter": {"type": "string", "default": "", "description": ictl_l10n::tr!("then=elements 时只列包含这段文字的元素", "With then=elements: only list elements containing this text")},
        "then_region": {"type": "array", "items": {"type": "number"}, "minItems": 4, "maxItems": 4,
                        "description": ictl_l10n::tr!("then=screenshot 时只返回这块区域的放大图 [x, y, width, height](点),例如游戏棋盘", "With then=screenshot: only return this region, enlarged, as [x, y, width, height] (points), e.g. a game board")},
        "then_settle": {"type": "number", "default": 1.5,
                        "description": ictl_l10n::tr!("顺带返回界面前最多等几秒让界面稳定(不超过 10)。游戏、地图按画面是否静止判断,消除连锁等长动画可调大,画面一静止就返回", "Maximum seconds to wait for the screen to settle before returning it (up to 10). Games and maps are judged by whether the picture is still; raise it for long animations such as chain reactions, it returns as soon as the picture is still")},
        "expect_screen_gen": {"type": "integer", "minimum": 1,
                              "description": ictl_l10n::tr!("期望的当前界面观测代次(来自上一次截图/读元素/动作返回的 screen_gen)。若执行前屏幕已变化则拒绝发送操作并返回 stale_screen,防止点到过时坐标", "Expected screen observation generation (from the previous screenshot, element list, or action's screen_gen). If the screen changed before dispatch, the action is not sent and returns stale_screen")},
        "expect_text": {"type": "string",
                        "description": ictl_l10n::tr!("动作成功后断言屏幕上出现这段文字(不含输入框内刚输入的文本);超时未出现则报错但保留真实 delivery 状态", "Assert that this text appears on screen after the action (excluding text inside an editable field); fails if not seen before expect_timeout while preserving the true delivery status")},
        "expect_disappeared": {"type": "string",
                               "description": ictl_l10n::tr!("动作成功后断言这段文字从屏幕上消失(要求完整无遮挡的元素树);若与 expect_text 同时提供,先等消失再等出现,共享 expect_timeout", "Assert that this text disappears from the visible screen after the action (requires a complete, uncovered element tree); when combined with expect_text, checks disappearance first within the shared expect_timeout")},
        "expect_timeout": {"type": "number", "default": 3.0, "minimum": 0.0, "maximum": 30.0,
                           "description": ictl_l10n::tr!("等待 expect_text / expect_disappeared 成立的上限秒数(0 到 30,默认 3 秒;0 表示单次快照判定)", "Maximum seconds to wait for expect_text / expect_disappeared (0 to 30, default 3; 0 checks a single snapshot)")}
    })
}

/// 在参数 schema 里加上 then / then_filter
pub(crate) fn with_then(props: Value) -> Value {
    let mut p = props;
    if let (Some(o), Value::Object(extra)) = (p.as_object_mut(), then_props()) {
        o.extend(extra);
    }
    p
}

/// 操作类工具描述的共同结尾：返回什么、then 能做什么、自动解锁。
/// `alert`：不带 then 时会不会查系统弹窗（见 [`wants_alert_check`]）
pub(crate) fn action_desc(body: &str, example: &str, alert: bool) -> String {
    let mut s = ictl_l10n::trf!(
        "{body}\n\n返回:一行结果文字,例如「{example}」。",
        "{body}\n\nReturns: one line of result text, e.g. “{example}”."
    );
    if alert {
        s += ictl_l10n::tr!(
            "不带 then 时,如果系统弹窗挡着屏幕,结果里会提醒(这时操作落在了弹窗上)。",
            " Without then, the result warns if a system alert covers the screen (the action then landed on the alert)."
        );
    }
    s += ictl_l10n::tr!(
        "传 then=elements 或 then=screenshot 会等界面稳定后附上操作后的元素列表或截图,省一次单独的调用。\
配置了锁屏密码时会先自动解锁。",
        " With then=elements or then=screenshot it waits for the screen to settle and attaches the element list or screenshot after the action, saving a separate call. If a passcode is configured, the phone is unlocked first."
    );
    s
}

/// 只看不改的工具
pub(crate) fn looking(title: &str) -> ToolAnnotations {
    ToolAnnotations::with_title(title).read_only(true).open_world(false)
}

/// 改变手机状态的工具。open_world：点击、输入可能经 App 触达外部（发消息、下单），所以都标 true
pub(crate) fn acting(title: &str, destructive: bool, idempotent: bool) -> ToolAnnotations {
    ToolAnnotations::with_title(title).read_only(false).destructive(destructive).idempotent(idempotent).open_world(true)
}

/// Names of the developer tools, listed only with [`dev_tools_enabled`]
pub const DEV_TOOLS: [&str; 8] = [
    "iphone_app_logs",
    "iphone_crash_reports",
    "iphone_install_app",
    "iphone_uninstall_app",
    "iphone_web_targets",
    "iphone_web_eval",
    "iphone_pull",
    "iphone_push",
];

/// `IPHONE_CONTROL_DEV_TOOLS=1` (or true/yes/on) adds the developer tools; off by default, so agents that don't
/// need them don't pay for their descriptions
pub fn dev_tools_enabled() -> bool {
    std::env::var(ictl_protocol::env::DEV_TOOLS)
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// The tools this server lists: the 22 standard ones, plus the developer tools when switched on
pub fn tools() -> Vec<Tool> {
    tools_with(dev_tools_enabled())
}

pub fn tools_with(dev: bool) -> Vec<Tool> {
    let mut v = standard_tools();
    if dev {
        v.extend(dev_tools());
    }
    v
}

/// [`task::CONFIRM_TOOL`], listed only while working for a task (see [`task`])
pub fn confirm_tool() -> Tool {
    Tool::new(
        task::CONFIRM_TOOL,
        ictl_l10n::tr!(
            "请用户确认一步操作(在控制台页面或发起任务的地方),一直等到用户回答。\n\n何时用:付款、购买、下单、转账;删除或清空数据;发送消息、邮件、评论、帖子;\
修改账号、密码、隐私或安全设置;其他不可撤销的操作。在真正点下那一步之前调用。\n\n\
返回:用户同意时是普通结果,接着执行;用户拒绝时是错误结果,这时不要执行这一步,也不要换个方式绕过,停下来说明情况。",
            "Ask the user to confirm one action (on the control page or wherever the task was started), and wait for the answer.\n\nWhen to use: payments, purchases, orders, transfers; deleting or clearing data; sending messages, emails, comments, posts; changing account, password, privacy or security settings; anything else that can't be undone. Call it right before the step that does it.\n\nReturns: a normal result when the user approves, then go ahead; an error when the user rejects, then don't do that step or work around it: stop and explain."
        )
        .to_owned(),
        schema(
            json!({
                "action": {"type": "string", "description": ictl_l10n::tr!("要做的事,一句话,例如「发送消息」「删除照片」", "what is about to happen, in a few words, e.g. “Send message”, “Delete photo”")},
                "detail": {"type": "string", "description": ictl_l10n::tr!("具体内容:发给谁、发什么、删哪几项、付多少钱", "the specifics: to whom, what, which items, how much")}
            }),
            &["action", "detail"],
        ),
    )
    .with_annotations(ToolAnnotations::with_title(ictl_l10n::tr!("请用户确认", "Ask the user")).read_only(true).open_world(false))
}

pub(crate) fn dev_tools() -> Vec<Tool> {
    let t = |name: &'static str, desc: &str, s: Map<String, Value>, a: ToolAnnotations| {
        Tool::new(name, desc.to_owned(), s).with_annotations(a)
    };
    vec![
        t(
            "iphone_app_logs",
            ictl_l10n::tr!(
                "读手机的系统日志(os_log,默认、Error、Fault 级别;Debug、Info 不记录,记录它们会拖慢手机),可按 App 或进程、关键词、时间或增量游标 after_seq 筛选,每行:多少秒前、进程[pid]、级别、子系统、内容;同时返回结构化游标字段 cursor/more/dropped/cursor_reset/started_now。\n\n\
何时用:App 崩溃、报错、请求失败、界面没反应时,不靠截图找原因。第一次调用才开始记录(之前的拿不到):先调一次,复现问题,再用返回的 cursor 传 after_seq 连续翻页(不漏行、不重行)。\
记录在 15 分钟没有调用后自动停止。只读。",
                "Read the phone's system log (os_log, default, Error and Fault levels; Debug and Info aren't recorded, since streaming them slows the phone down), filtered by app or process, keyword, time window, or incremental cursor after_seq; one line per entry: seconds ago, process[pid], level, subsystem, message, alongside structured cursor/more/dropped/cursor_reset/started_now fields.\n\nWhen to use: when an app crashes, shows an error, a request fails or the UI doesn't respond, to find the cause without screenshots. Recording starts with the first call (earlier lines aren't available): call it once, reproduce the problem, then pass the returned cursor as after_seq to paginate cleanly without duplicates or gaps. Recording stops by itself after 15 minutes without a call. Read-only."
            ),
            schema(
                json!({
                    "process": {"type": "string", "default": "", "description": ictl_l10n::tr!("App 的显示名或 Bundle ID,或进程名(如 SpringBoard);空为全部", "app display name or bundle ID, or a process name (e.g. SpringBoard); empty for all")},
                    "grep": {"type": "string", "default": "", "description": ictl_l10n::tr!("只要内容或子系统包含这段文字的行(不分大小写)", "only lines whose message or subsystem contains this text (case-insensitive)")},
                    "since": {"type": "integer", "default": 60, "description": ictl_l10n::tr!("只看最近多少秒,最多 3600;传 after_seq 且省略本参数时不按时间截断", "only the last this many seconds, at most 3600; omitted with after_seq disables the time cutoff")},
                    "limit": {"type": "integer", "default": 100, "description": ictl_l10n::tr!("最多返回多少行(窗口模式取最新,after_seq 模式按正序翻页),1 到 1000", "at most this many lines (newest in window mode, oldest-first pagination with after_seq), 1 to 1000")},
                    "errors_only": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("只看 Error 和 Fault 级别", "only Error and Fault levels")},
                    "after_seq": {"type": "integer", "minimum": 0, "description": ictl_l10n::tr!("只返回序号严格大于该值的增量日志(正序分页,配合返回的 cursor/more/dropped)", "only return entries with seq strictly greater than this cursor (oldest-first pagination using returned cursor/more/dropped)")}
                }),
                &[],
            ),
            looking(ictl_l10n::tr!("读日志", "Read logs")),
        ),
        t(
            "iphone_crash_reports",
            ictl_l10n::tr!(
                "列出手机上的崩溃报告(新的在前,最多 50 个),或用 name 读取其中一份(.ips,开头是异常类型、崩溃的线程和 App 版本)。\n\n\
何时用:App 闪退后找原因。只读。",
                "List the crash reports on the phone (newest first, at most 50), or read one with name (.ips; the start has the exception type, the crashed thread and the app version).\n\nWhen to use: to find out why an app quit unexpectedly. Read-only."
            ),
            schema(
                json!({
                    "filter": {"type": "string", "default": "", "description": ictl_l10n::tr!("只列文件名包含这段文字的(如进程名)", "only list file names containing this text (e.g. the process name)")},
                    "name": {"type": "string", "default": "", "description": ictl_l10n::tr!("要读取的报告文件名(来自列表);给了就返回内容", "file name of the report to read (from the list); if given, returns its content")}
                }),
                &[],
            ),
            looking(ictl_l10n::tr!("崩溃报告", "Crash reports")),
        ),
        t(
            "iphone_install_app",
            ictl_l10n::tr!(
                "安装签好名的 .ipa 或 .app(覆盖已装的同一 App)。path 是运行守护进程的机器上的路径。\
大的包要一两分钟。",
                "Install a signed .ipa or .app (replacing the same app if installed). path is on the machine that runs the daemon. Large packages take a minute or two."
            ),
            schema(
                json!({"path": {"type": "string", "description": ictl_l10n::tr!(".ipa 文件或 .app 目录的路径", "path of the .ipa file or .app directory")}}),
                &["path"],
            ),
            acting(ictl_l10n::tr!("安装 App", "Install app"), true, true),
        ),
        t(
            "iphone_uninstall_app",
            ictl_l10n::tr!(
                "卸载 App,连同它的数据。不会卸载 WebDriverAgent(iphone-control 靠它控制手机)。卸载前先问用户。",
                "Uninstall an app, together with its data. Refuses to remove WebDriverAgent, which iphone-control needs to control the phone. Ask the user before uninstalling."
            ),
            schema(
                json!({"app": {"type": "string", "description": ictl_l10n::tr!("Bundle ID 或显示名", "bundle ID or display name")}}),
                &["app"],
            ),
            acting(ictl_l10n::tr!("卸载 App", "Uninstall app"), true, true),
        ),
        t(
            "iphone_web_targets",
            ictl_l10n::tr!(
                "列出可检查的网页和 WebView(Web Inspector):Safari 标签页、App 里可检查的 WebView(Capacitor、Cordova、React Native 等的调试构建)。每行:id、类型、所属 App、标题和网址。\n\n\
何时用:页面内容在网页里时,用 iphone_web_eval 直接读 DOM,比截图和元素树快、省 token、也更准。需要手机上 设置 → Safari → 高级 → 网页检查器 打开。只读。",
                "List inspectable web pages and WebViews (Web Inspector): Safari tabs and inspectable WebViews in apps (debug builds of Capacitor, Cordova, React Native and similar). One line each: id, type, app, title and URL.\n\nWhen to use: when the content is a web page, read the DOM with iphone_web_eval instead; that is faster, cheaper in tokens and more accurate than screenshots or the element tree. Needs Settings → Safari → Advanced → Web Inspector on. Read-only."
            ),
            schema(json!({}), &[]),
            looking(ictl_l10n::tr!("列出网页", "List web pages")),
        ),
        t(
            "iphone_web_eval",
            ictl_l10n::tr!(
                "在网页或 WebView 里执行 JavaScript,返回结果的 JSON(Promise 会等它完成)。例如 document.title、\
[...document.querySelectorAll('button')].map(b => b.innerText)、document.querySelector('#email').value = 'a@b.c'。\n\n\
何时用:读网页内容、表单状态、控制台变量,或直接操作页面。只取需要的部分,结果超过 5 万字会被截断。\
脚本能改页面(提交表单、发请求),和点击一样要小心。",
                "Run JavaScript in a web page or WebView and return the result as JSON (a promise is awaited). For example document.title, [...document.querySelectorAll('button')].map(b => b.innerText), document.querySelector('#email').value = 'a@b.c'.\n\nWhen to use: to read page content, form state or JavaScript variables, or to act on the page directly. Select just what you need; results over 50,000 characters are cut. A script can change the page (submit forms, send requests), so take the same care as with taps."
            ),
            schema(
                json!({
                    "expression": {"type": "string", "description": ictl_l10n::tr!("要执行的 JavaScript 表达式", "the JavaScript expression to run")},
                    "target": {"type": "string", "default": "", "description": ictl_l10n::tr!("iphone_web_targets 列出的 id,或网址、标题里的一段文字;只有一个页面时可以不填", "an id from iphone_web_targets, or text in the page's URL or title; may be left out when there is only one page")},
                    "timeout": {"type": "number", "default": 10, "description": ictl_l10n::tr!("最多等多少秒,最多 60", "maximum seconds to wait, at most 60")}
                }),
                &["expression"],
            ),
            acting(ictl_l10n::tr!("执行 JavaScript", "Run JavaScript"), true, false),
        ),
        t(
            "iphone_pull",
            ictl_l10n::tr!(
                "经 AFC 从手机 Media 目录（/var/mobile/Media）拉取单个普通文件到本机沙箱目录 <data_dir>/files/ 内。\n\n\
何时用：把手机上的测试产物、导出文件或照片拉回本机。单文件上限 256 MiB，流式传输并校验 SHA-256，支持 USB 与 Wi-Fi。\n\n\
安全约束：宿主落盘路径无条件限定在 <data_dir>/files/ 沙箱内（禁止绝对路径、.. 与符号链接逃逸）；AI 任务内拉取 /DCIM 或 /PhotoData 相册文件一律需要人工确认。",
                "Pull a single regular file from the device's Media directory (/var/mobile/Media) over AFC into the host sandbox <data_dir>/files/.\n\nWhen to use: fetch exported test files, logs, or media from the phone. Streams in 256 KiB chunks up to 256 MiB with SHA-256 verification over USB or Wi-Fi.\n\nSecurity: host destination is unconditionally jailed inside <data_dir>/files/ (rejecting absolute paths, .., and symlinks); inside an AI task, pulling from /DCIM or /PhotoData always requires human confirmation."
            ),
            schema(
                json!({
                    "remote_path": {"type": "string", "description": ictl_l10n::tr!("设备 /var/mobile/Media 下的 POSIX 文件路径（如 /Downloads/test.json 或 /DCIM/100APPLE/IMG_0001.JPG）", "POSIX file path under /var/mobile/Media on the device (e.g. /Downloads/test.json or /DCIM/100APPLE/IMG_0001.JPG)")},
                    "local_path": {"type": "string", "description": ictl_l10n::tr!("可选：<data_dir>/files/ 内的相对保存路径；省略时保存到 pull/<远端文件名>", "Optional: relative destination inside <data_dir>/files/; defaults to pull/<remote_basename>")}
                }),
                &["remote_path"],
            ),
            looking(ictl_l10n::tr!("拉取设备文件", "Pull file from device")),
        ),
        t(
            "iphone_push",
            ictl_l10n::tr!(
                "经 AFC 将本机沙箱目录 <data_dir>/files/ 内的单个普通文件推送到手机白名单 Media 目录。\n\n\
何时用：把测试数据、配置或媒体文件传到手机供 App 使用。单文件上限 256 MiB，流式传输并校验 SHA-256，支持 USB 与 Wi-Fi。\n\n\
安全约束：仅允许读取 <data_dir>/files/ 内的普通文件（拒绝绝对路径、.. 与符号链接）；远端仅允许写入白名单目录（/Downloads/、/PublicStaging/、/DCIM/、/Books/、/Documents/、/Recordings/）；AI 任务内一律需要人工确认。",
                "Push a single regular file from the host sandbox <data_dir>/files/ to an allowlisted Media directory on the device over AFC.\n\nWhen to use: send test fixtures, documents, or media to the phone. Streams in 256 KiB chunks up to 256 MiB with SHA-256 verification over USB or Wi-Fi.\n\nSecurity: only reads regular files inside <data_dir>/files/ (rejecting absolute paths, .., and symlinks); remote destination must be inside an allowlisted directory (/Downloads/, /PublicStaging/, /DCIM/, /Books/, /Documents/, /Recordings/); always requires human confirmation inside an AI task."
            ),
            schema(
                json!({
                    "local_path": {"type": "string", "description": ictl_l10n::tr!("<data_dir>/files/ 内的相对源文件路径（如 fixtures/sample.json）", "Relative source file path inside <data_dir>/files/ (e.g. fixtures/sample.json)")},
                    "remote_path": {"type": "string", "description": ictl_l10n::tr!("设备白名单目录下的目标文件路径（如 /Downloads/sample.json）", "Target file path under an allowlisted device directory (e.g. /Downloads/sample.json)")}
                }),
                &["local_path", "remote_path"],
            ),
            acting(ictl_l10n::tr!("推送文件到设备", "Push file to device"), true, false),
        ),
    ]
}

/// 21 个工具的定义（toolkit 的 13 个 + iphone_pinch、iphone_annotate、iphone_wait_for、iphone_wait_auth、iphone_batch、iphone_list_devices、iphone_select_device、iphone_scroll_collect）。
/// 描述可以改写，但工具名、参数、默认返回不改（docs/decisions.md D10）
pub(crate) fn standard_tools() -> Vec<Tool> {
    let t = |name: &'static str, desc: String, s: Map<String, Value>, a: ToolAnnotations| {
        Tool::new(name, desc, s).with_annotations(a)
    };
    let app = || {
        json!({"app": {"type": "string",
            "description": ictl_l10n::tr!("Bundle ID(如 com.apple.Preferences)或显示名(如「设置」「微信」)", "Bundle ID (e.g. com.apple.Preferences) or display name (e.g. “Settings”)")}})
    };
    vec![
        t(
            "iphone_status",
            ictl_l10n::tr!("查看手机和服务的状态:控制后端(iOS 27+ 原生或 WDA)是否就绪、是否锁屏、能否自动解锁、当前前台 App 的 Bundle ID、\
屏幕尺寸(点)、守护进程状态。\n\n何时用:开始操作前确认手机可用;操作报错、怀疑连接异常或手机锁屏时排查。\
后端未就绪或 WDA 不可用时会说明原因与受影响功能。只读,不改变手机状态。", "Show the state of the phone and the service: whether the control backend (iOS 27+ native or WDA) is ready, whether the phone is locked and can be auto-unlocked, the bundle ID of the foreground app, the screen size (points) and the daemon state.\n\nWhen to use: to check that the phone is usable before starting; to investigate when actions fail or the backend or lock screen seem to be in the way. When not ready or when WDA is unavailable it says why and which features are affected. Read-only, doesn't change the phone.")
                .into(),
            schema(json!({}), &[]),
            looking(ictl_l10n::tr!("查看状态", "Show status")),
        ),
        t(
            "iphone_screenshot",
            ictl_l10n::tr!("截取当前屏幕,返回 JPEG 图像和一行说明。图像已缩放到点尺寸,图中像素坐标可直接用于 iphone_tap、iphone_swipe。\n\n\
看不清小图标、小字时,传 x/y/width/height(点,四个要一起给)放大这块区域:从原始高清截图裁剪,小区域再额外放大。\
返回文字里有放大倍数,图中坐标换算回屏幕点:x + 像素/倍数。需要更准地读坐标或核对上次点击位置时,可传 grid=true(叠加点坐标网格与边缘刻度,不改变图像尺寸与换算式)或 mark_last_tap=true(用空心红十字标出上次点击/长按落点,不遮挡中心像素)。\n\n\
何时用:游戏、地图、图片等没有元素树的界面,或要确认画面效果时。只想知道有哪些按钮、文字,iphone_list_elements 更快更省上下文。\
操作后要看结果时,优先给操作工具带 then=screenshot。WDA 不可用时改用 CoreDevice 截图(iOS 27 起,说明里注明「HID」)。\
只读:不改变界面,但配置了锁屏密码时会先解锁。", "Capture the current screen and return a JPEG image plus a line of explanation. The image is scaled to points, so its pixel coordinates can be used directly with iphone_tap and iphone_swipe.\n\nTo read small icons or text, pass x/y/width/height (points, all four together) to zoom into that region: it is cropped from the full-resolution capture, and small regions are enlarged further. The text gives the zoom factor; convert image coordinates back to screen points with x + pixel / factor. For easier coordinate reading or checking where the last tap landed, pass grid=true (draws a point-coordinate grid with edge ticks without changing image size or coordinate math) or mark_last_tap=true (draws a hollow red crosshair at the last tap/long-press point without covering its center pixel).\n\nWhen to use: screens without an element tree (games, maps, images), or to check how something looks. To find out which buttons and texts are there, iphone_list_elements is faster and uses less context. To see the result of an action, prefer then=screenshot on the action tool. If WDA is unavailable it uses a CoreDevice screenshot instead (iOS 27+, marked “HID”). Read-only: doesn't change the screen, but unlocks the phone first if a passcode is configured.")
                .into(),
            schema(
                json!({
                    "x": num(ictl_l10n::tr!("区域左上角 x(点)", "left edge x of the region (points)")),
                    "y": num(ictl_l10n::tr!("区域左上角 y(点)", "top edge y of the region (points)")),
                    "width": num(ictl_l10n::tr!("区域宽(点)", "region width (points)")),
                    "height": num(ictl_l10n::tr!("区域高(点)", "region height (points)")),
                    "grid": {"type": "boolean", "default": false,
                        "description": ictl_l10n::tr!("在画幅内部叠加半透明点坐标网格线和边缘 pt 刻度数字(整屏和区域放大都支持,不改变输出尺寸与坐标换算式)", "Draw semi-transparent point-coordinate grid lines and edge pt tick labels inside the image (works for both full-screen and region zoom without changing output dimensions or coordinate math)")},
                    "mark_last_tap": {"type": "boolean", "default": false,
                        "description": ictl_l10n::tr!("若上次点击/长按之后界面没有再被操作改变,且落点在当前画幅内,用空心红十字标出(中心像素保持原色)并在说明里附注坐标", "When no later action has changed the screen since the last tap or long press and its point falls within the rendered screen or region, mark it with a hollow red crosshair (center pixel preserved) and note its coordinates in the caption")}
                }),
                &[],
            ),
            looking(ictl_l10n::tr!("截图", "Screenshot")),
        ),
        t(
            "iphone_list_elements",
            ictl_l10n::tr!("列出屏幕上带文字的界面元素,每行一个:类型、标签、名字、值、中心点坐标、尺寸(点)。\n\n\
何时用:找按钮、输入框、列表项的文字和位置,比截图快、省上下文;找到后用 iphone_tap_element 按文字点。\
游戏、地图等没有元素树的界面这里是空的(或标有 sparse_tree: true),改用 iphone_screenshot(可开 grid=true)按坐标操作。\n\n\
注意:按坐标判断是否在屏幕内,被弹窗遮住的元素也可能列出来,不确定时截图核对。\
只读:不改变界面,但配置了锁屏密码时会先解锁。", "List the UI elements on screen that carry text, one per line: type, label, name, value, center point and size (points).\n\nWhen to use: to find buttons, text fields and list items with their text and position; faster than a screenshot and uses less context. Then tap one by its text with iphone_tap_element. Games, maps and other screens without an element tree return almost nothing here (and flag sparse_tree: true); switch to iphone_screenshot (optionally with grid=true) and tap by coordinates.\n\nNote: visibility is judged by position, so elements hidden behind an alert can still be listed; check with a screenshot when in doubt. Read-only: doesn't change the screen, but unlocks the phone first if a passcode is configured.")
                .into(),
            schema(
                json!({
                    "filter": {"type": "string", "default": "",
                        "description": ictl_l10n::tr!("只返回类型/标签/名字/值里包含这段文字的元素(不区分大小写),例如 SearchField、Button、登录", "Only return elements whose type/label/name/value contains this text (case-insensitive), e.g. SearchField, Button, Login")},
                    "limit": {"type": "integer", "default": 150, "description": ictl_l10n::tr!("最多列几个,结构化结果包含匹配总数和截断标记", "Maximum number of elements to return; structured output reports the count and whether it was truncated")}
                }),
                &[],
            ),
            looking(ictl_l10n::tr!("列出界面元素", "List UI elements")),
        )
        .with_raw_output_schema(std::sync::Arc::new(elements_output_schema())),
        t(
            "iphone_scroll_collect",
            ictl_l10n::tr!("收集连续几屏里可见的文字行，合并相邻屏的重叠内容。可用 until 找到文字就停在当前屏。只滑动，不点击。返回 rows、scrolls、stop_reason，以及找到时当前屏上的 matched。",
                "Collect visible text rows across overlapping viewports. Use until to stop with a matching element on screen. Only scrolls, never taps. Returns rows, scrolls, stop_reason and the matched element on the final viewport.").into(),
            schema(json!({
                "scroll": {"type": "string", "enum": ["down", "up"], "default": "down", "description": ictl_l10n::tr!("往下或往上找", "look further down or up the list")},
                "until": {"type": "string", "description": ictl_l10n::tr!("可见元素的文字、标识或值包含这段文字时停止，不区分大小写", "stop at a visible label, name or value containing this text, case-insensitive")},
                "filter": {"type": "string", "description": ictl_l10n::tr!("只收集类型或文字包含它的行。与 until 独立", "collect rows whose type or text contains this string, independent of until")},
                "limit": {"type": "integer", "minimum": 1, "maximum": protocol::MAX_SCROLL_ROWS, "default": protocol::MAX_SCROLL_ROWS, "description": ictl_l10n::tr!("最多收集几行", "stop after collecting this many rows")},
                "max_scrolls": {"type": "integer", "minimum": 1, "maximum": protocol::MAX_SEARCH_SCROLLS, "default": 8, "description": ictl_l10n::tr!("最多滚动几次", "maximum number of scrolls")},
                "x": {"type": "number", "minimum": 0, "description": ictl_l10n::tr!("在哪个横坐标上下滑（点），默认屏幕正中。iPad 分栏界面（设置、邮件）只滚动手指所在的那一栏：要滚左栏，给左栏里的横坐标", "where to swipe across, in points from the left; the middle of the screen by default. An iPad split view (Settings, Mail) scrolls only the column swiped in: for the sidebar, an x inside it")}
            }), &[]),
            acting(ictl_l10n::tr!("滚动收集文字", "Scroll and collect text"), false, false),
        ),
        t(
            "iphone_tap",
            action_desc(
                ictl_l10n::tr!("点击屏幕上的一个坐标(单位是点,与 iphone_screenshot 全屏图的像素一致,左上角为原点)。\n\n\
何时用:目标没有文字(图标、图片)、在游戏或地图里,或 iphone_list_elements 里找不到它时。\
带文字的按钮、列表项优先用 iphone_tap_element,界面布局变了也点得准。按住用 iphone_long_press,滚动用 iphone_swipe。\n\n\
行为:单指按下约 0.05 秒后抬起,点一次(count 大于 1 时在同一点连点)。不检查坐标上是什么,点之前先截图确认位置。\
WDA 不可用时改用 CoreDevice HID(iOS 27 起;结果里注明「经 HID」)。", "Tap a point on the screen (in points, the same as the pixels of a full-screen iphone_screenshot, origin at the top left).\n\nWhen to use: the target has no text (icon, image), is in a game or map, or can't be found with iphone_list_elements. For buttons and list items with text prefer iphone_tap_element, which keeps working when the layout changes. Use iphone_long_press to hold and iphone_swipe to scroll.\n\nBehavior: one finger down for about 0.05 s, then up; a single tap (several at the same point with count above 1). It doesn't check what is at that point, so look at a screenshot first. If WDA is unavailable it uses CoreDevice HID instead (iOS 27+; the result says “via HID”)."),
                ictl_l10n::tr!("已点击 (120,300)", "Tapped (120,300)"),
                true,
            ),
            schema(
                with_then(json!({
                    "x": num(ictl_l10n::tr!("x(点)", "x (points)")),
                    "y": num(ictl_l10n::tr!("y(点)", "y (points)")),
                    "count": {"type": "integer", "default": 1, "minimum": 1, "maximum": MAX_TAP_COUNT,
                        "description": ictl_l10n::tr!("在这一点连点几下,一个手势里点完(每下间隔约 0.1 秒):2 是双击;也用于要在短时间内连点几下的入口。分开调用赶不上这类时间窗", "how many times to tap this point, all in one gesture (about 0.1 s apart): 2 is a double tap; also for entries that need several taps in a short time, which separate calls are too slow for")}
                })),
                &["x", "y"],
            ),
            acting(ictl_l10n::tr!("点击坐标", "Tap point"), true, false),
        ),
        t(
            "iphone_tap_element",
            action_desc(
                ictl_l10n::tr!("按文字点击界面元素:先找标签/名字与 text 完全相同的,找不到再找包含 text 的。\
中心被悬浮栏、键盘等盖住时改点没被盖住的部分,整个被盖住就不点。\n\n\
何时用:按钮、列表项、标签页等带文字的元素,优先用它而不是按坐标点。不确定文字怎么写时先 iphone_list_elements。\
没有文字的图标、游戏、地图用 iphone_tap。\n\n\
行为:没找到、index 超出匹配个数或整个被盖住时不点,返回原因(不算出错;在 iphone_batch 里会让批量停下)。", "Tap a UI element by its text: first an exact match of label or name with text, otherwise one that contains text. If its center is covered by a floating bar, the keyboard or similar, it taps an uncovered part; if it is completely covered, it doesn't tap.\n\nWhen to use: buttons, list items, tabs and other elements with text; prefer this over coordinates. If unsure how the text is written, use iphone_list_elements first. For icons without text, games and maps use iphone_tap.\n\nBehavior: when nothing matches, index is beyond the number of matches, or the element is completely covered, it doesn't tap and says why (not an error; inside iphone_batch it stops the batch)."),
                ictl_l10n::tr!("已点击 Button \"通用\"", "Tapped Button \"General\""),
                true,
            ),
            schema(
                with_then(json!({
                    "text": {"type": "string", "description": ictl_l10n::tr!("元素的文字(标签或名字),默认先精确匹配再按包含匹配;已给 kind 或 id 时可传空字符串", "the element's text (label or name); exact match first then substring by default; may be empty if kind or id is given")},
                    "kind": {"type": "string", "description": ictl_l10n::tr!("限定控件类型(如 Button、TextField、SearchField、Cell、Switch,不区分大小写);同屏有多个同名元素时用", "restrict to this element type (e.g. Button, TextField, SearchField, Cell, Switch; case-insensitive), useful when several elements share the same text")},
                    "id": {"type": "string", "description": ictl_l10n::tr!("限定无障碍标识(元素列表里 id=\"...\" 的精确值)", "restrict to this exact accessibility identifier (the id=\"...\" shown by iphone_list_elements)")},
                    "match": {"type": "string", "enum": ["auto", "exact", "contains"], "default": "auto",
                        "description": ictl_l10n::tr!("text 的匹配方式:auto=先精确再包含(默认),exact=仅精确匹配标签或名字,contains=仅按包含匹配", "how text is matched: auto = exact first then substring (default), exact = exact label or name only, contains = substring match only")},
                    "within": {"type": "string", "description": ictl_l10n::tr!("限定在指定行或容器中，优先精确匹配。只点 Alice 行请用 within=\"Alice\", match=\"exact\"", "restrict to a row or container, preferring an exact match. To exclude Alice Chen use within=\"Alice\", match=\"exact\"")},
                    "within_kind": {"type": "string", "description": ictl_l10n::tr!("把匹配限定在这类容器内(如 Alert、Sheet、Cell、TabBar、NavigationBar,不区分大小写);可单独用或与 within 组合", "restrict matching to containers of this type (e.g. Alert, Sheet, Cell, TabBar, NavigationBar; case-insensitive); usable alone or with within")},
                    "index": {"type": "integer", "default": 0,
                        "description": ictl_l10n::tr!("匹配到多个时点第几个(从 0 开始,顺序同 iphone_list_elements)", "which match to tap if there are several (from 0, same order as iphone_list_elements)")},
                    "scroll": {"type": "string", "enum": ["down", "up"],
                        "description": ictl_l10n::tr!("当前屏幕上没有时边滑边找:down 往下找(看下面的内容),up 往上找。每次慢滑约三分之一屏、不带惯性,找到文字完全相同的就点(当前屏只有包含它的不算,接着滑;滑完都没有完全相同的才点包含它的),滑到底(界面不再变)或滑满 max_scrolls 次还没有就停下说明。用于长列表、设置页里不在当前屏的项;不给就只在当前屏幕上找", "If it isn't on the current screen, scroll and look again: down looks further down (the content below), up further up. Each scroll is a slow third of the screen without momentum; it taps as soon as the exact text is found (a row that only contains it doesn't stop the search; if no exact match turns up, one that contains it is tapped), and stops and says so at the end of the list (the screen no longer changes) or after max_scrolls. For items of long lists and settings pages that are off screen; without it only the current screen is searched")},
                    "max_scrolls": {"type": "integer", "default": 8, "minimum": 1, "maximum": ictl_protocol::MAX_SEARCH_SCROLLS,
                        "description": ictl_l10n::tr!("带 scroll 时最多滑几次,默认 8", "with scroll: at most this many scrolls, default 8")},
                    "method": {"type": "string", "enum": ["auto", "hid", "ax"], "default": "auto",
                        "description": ictl_l10n::tr!("触发方式:auto=默认坐标点击(双栈透明工作),hid=显式坐标点击,ax=iOS 27+ 原生无障碍 Press 动作(不走模拟触屏;WDA 设备传 ax 会预检拒绝)", "Trigger method: auto = default coordinate tap (works on both Native and WDA), hid = explicit coordinate tap, ax = iOS 27+ Native accessibility perform-press action (rejected at preflight on WDA devices)")}
                })),
                &["text"],
            ),
            acting(ictl_l10n::tr!("按文字点击", "Tap by text"), true, false),
        ),
        t(
            "iphone_long_press",
            action_desc(
                ictl_l10n::tr!("在屏幕坐标(点)上单指按住 seconds 秒再抬起,手指不移动。\n\n\
何时用:要长按才出现的操作,例如主屏图标的快捷菜单、消息或图片的上下文菜单、选中文字。\
普通点击用 iphone_tap 或 iphone_tap_element;要移动手指(滚动、拖滑块)用 iphone_swipe。\n\n\
行为:只按一次。按得太短(不到约 0.5 秒)系统可能当成普通点击。长按弹出的菜单不会自己消失,\
下一步先看屏幕(或直接带 then=screenshot)。", "Hold one finger still at a screen point (points) for seconds, then lift.\n\nWhen to use: actions that need a long press, such as home-screen quick actions, context menus on messages or images, or selecting text. For normal taps use iphone_tap or iphone_tap_element; to move the finger (scroll, drag a slider) use iphone_swipe.\n\nBehavior: a single press. Too short a press (under about 0.5 s) may count as a normal tap. Menus opened by a long press stay open, so look at the screen next (or pass then=screenshot)."),
                ictl_l10n::tr!("已长按 (200,400) 1 秒", "Long-pressed (200,400) for 1 s"),
                true,
            ),
            schema(
                with_then(json!({
                    "x": num(ictl_l10n::tr!("x(点)", "x (points)")),
                    "y": num(ictl_l10n::tr!("y(点)", "y (points)")),
                    "seconds": {"type": "number", "default": 1.0, "description": ictl_l10n::tr!("按住几秒,默认 1", "seconds to hold, default 1")}
                })),
                &["x", "y"],
            ),
            acting(ictl_l10n::tr!("长按", "Long press"), true, false),
        ),
        t(
            "iphone_swipe",
            action_desc(
                ictl_l10n::tr!("单指从 (from_x, from_y) 按下,用 seconds 秒移到 (to_x, to_y) 后抬起(坐标单位是点)。\n\n\
何时用:滚动列表或页面、左右翻页、拖动滑块。向上滑看下面的内容:from_y 大、to_y 小(例如 y 从 700 滑到 300);\
向左滑看右边的内容:from_x 大、to_x 小。点击用 iphone_tap,原地按住用 iphone_long_press。\n\n\
行为:seconds 越小滑得越快,快滑会带惯性多滚一段;要精确移动(滑块)把 seconds 调到 1 秒左右。\
滑完会等列表停止滚动(最多 2.5 秒)再返回,还在滚就在结果里说明。WDA 不可用时改用 CoreDevice HID(iOS 27 起)。", "One finger down at (from_x, from_y), moving to (to_x, to_y) over seconds, then up (coordinates in points).\n\nWhen to use: scroll a list or page, page left or right, drag a slider. To see content further down, swipe up: from_y large, to_y small (e.g. y from 700 to 300); to see content to the right, swipe left: from_x large, to_x small. Use iphone_tap to tap and iphone_long_press to hold in place.\n\nBehavior: the smaller seconds, the faster the swipe; a fast swipe keeps scrolling with momentum. For precise moves (sliders) use about 1 second. It waits until the list stops scrolling (up to 2.5 s) before returning and says so if it is still moving. If WDA is unavailable it uses CoreDevice HID instead (iOS 27+)."),
                ictl_l10n::tr!("已滑动 (215,700) → (215,300)", "Swiped (215,700) → (215,300)"),
                true,
            ),
            schema(
                with_then(json!({
                    "from_x": num(ictl_l10n::tr!("起点 x(点)", "start x (points)")),
                    "from_y": num(ictl_l10n::tr!("起点 y(点)", "start y (points)")),
                    "to_x": num(ictl_l10n::tr!("终点 x(点)", "end x (points)")),
                    "to_y": num(ictl_l10n::tr!("终点 y(点)", "end y (points)")),
                    "seconds": {"type": "number", "default": 0.3, "description": ictl_l10n::tr!("滑动用时(秒),默认 0.3;越小越快、惯性越大", "swipe duration (seconds), default 0.3; smaller is faster with more momentum")},
                    "hold": {"type": "number", "default": 0, "minimum": 0, "description": ictl_l10n::tr!("先在起点按住几秒再移动,默认 0(普通滑动)。拖动要先长按才拿得起来的东西时用,例如主屏幕图标、可排序的列表项、文件:hold 0.6~1,seconds 0.7 左右。少于 0.5 秒通常拿不起来,只会滑动或翻页", "seconds to hold still at the start before moving, default 0 (a plain swipe). For dragging things that have to be long-pressed before they can be picked up, such as home-screen icons, reorderable list rows or files: hold 0.6-1, seconds about 0.7. Under 0.5 s usually doesn't pick anything up and just swipes or pages")}
                })),
                &["from_x", "from_y", "to_x", "to_y"],
            ),
            acting(ictl_l10n::tr!("滑动", "Swipe"), false, false),
        ),
        t(
            "iphone_pinch",
            action_desc(
                ictl_l10n::tr!("以屏幕坐标 (x, y) 为中心执行双指缩放与/或顺时针旋转手势（坐标单位是点）。\n\n\
何时用：地图、相册、网页或画布里的双指放大/缩小/旋转。scale > 1 放大（两指外扩），scale < 1 缩小（两指收拢），rotation_deg 为顺时针旋转角度（正数顺时针、负数逆时针，可与 scale 组合使用）。\n\n\
行为：自动按屏幕边界计算安全旋转半径，中心过贴边或既不缩放也不旋转时预检拒绝（不发送触摸）。iOS 27+ 走 CoreDevice 多点触控 HID，iOS 17–26 走 WDA W3C 双指手势。", "Perform a two-finger pinch zoom and/or clockwise rotation centered at (x, y) in screen points.\n\nWhen to use: zooming or rotating maps, photos, web pages, or canvases. scale > 1 zooms in (spreads fingers apart), scale < 1 zooms out (pinches inward), and rotation_deg rotates clockwise (positive clockwise, negative counter-clockwise; combinable with scale).\n\nBehavior: computes an adaptive safe radius within screen margins; rejects centers too close to the screen edge or no-op parameters at preflight without sending touch input. Uses CoreDevice multi-touch HID on iOS 27+ and WDA W3C two-finger actions on iOS 17-26."),
                ictl_l10n::tr!("已双指操作 (215,466) 缩放 2x", "Pinched (215,466) scale 2x"),
                true,
            ),
            schema(
                with_then(json!({
                    "x": num(ictl_l10n::tr!("双指中心 x（点）", "pinch center x (points)")),
                    "y": num(ictl_l10n::tr!("双指中心 y（点）", "pinch center y (points)")),
                    "scale": {"type": "number", "default": 1.0, "minimum": ictl_protocol::PINCH_MIN_SCALE, "maximum": ictl_protocol::PINCH_MAX_SCALE,
                        "description": ictl_l10n::tr!("缩放倍率（0.1 到 10.0，默认 1.0）：>1 放大，<1 缩小", "zoom scale (0.1 to 10.0, default 1.0): >1 zooms in, <1 zooms out")},
                    "rotation_deg": {"type": "number", "default": 0.0, "minimum": -ictl_protocol::PINCH_MAX_ROTATION_DEG, "maximum": ictl_protocol::PINCH_MAX_ROTATION_DEG,
                        "description": ictl_l10n::tr!("顺时针旋转角度（-360 到 360，默认 0）", "clockwise rotation in degrees (-360 to 360, default 0)")},
                    "seconds": {"type": "number", "default": 0.35, "minimum": 0.1, "maximum": 10.0,
                        "description": ictl_l10n::tr!("手势时长（秒，0.1 到 10，默认 0.35）", "gesture duration (seconds, 0.1 to 10, default 0.35)")}
                })),
                &["x", "y"],
            ),
            acting(ictl_l10n::tr!("双指缩放/旋转", "Pinch / rotate"), false, false),
        ),
        t(
            "iphone_type_text",
            action_desc(
                ictl_l10n::tr!("在当前获得焦点的输入框里输入文字(支持中文),默认从光标处输入。replace=true 替换当前聚焦的普通输入框的全文(text 为空时清空),读回全文一致才按回车。submit=true 时末尾按回车。\n\n\
何时用:搜索框、表单、聊天框等。要先点中输入框让键盘弹出;屏幕上没有键盘时报错,什么都不输。\
回车可能会发送消息或提交表单,发送前先向用户确认。\n\n\
行为:输完会读回输入框核对,少了结尾几个字会自动补上;对不上就报错,也不按回车。\
iOS 27+ 原生控制经剪贴板粘贴,守护进程自动点「允许粘贴」并在核对后立即还原剪贴板;WDA 设备不可用时回退 HID(iOS 27+):美式英文和符号直接按键,中文等经剪贴板粘贴(需手动点「允许粘贴」,45 秒后还原)。", "Type text into the focused text field (any language, including Chinese) at the cursor by default. replace=true replaces the contents of a readable focused field (empty text empties it), and presses Return only once the field reads back as exactly the text. With submit=true it presses Return at the end.\n\nWhen to use: search boxes, forms, chat fields. Tap the field first so the keyboard comes up; with no keyboard on screen it fails and types nothing. Return may send a message or submit a form, so ask the user before sending.\n\nBehavior: it reads the field back afterwards; dropped trailing characters are typed again. If it still doesn't match, it reports an error and doesn't press Return. Under iOS 27+ native control, text is pasted through the pasteboard while the daemon taps “Allow Paste” and restores the pasteboard immediately after verification; on WDA devices when WDA is unavailable it falls back to HID (iOS 27+): US-keyboard ASCII is typed as keys, other text is pasted (tap “Allow Paste” manually; pasteboard restored after 45 s)."),
                ictl_l10n::tr!("已输入 4 个字符,并按了回车", "Typed 4 characters and pressed Return"),
                true,
            ),
            schema(
                with_then(json!({
                    "text": {"type": "string", "description": ictl_l10n::tr!("要输入的文字", "the text to type")},
                    "replace": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("替换当前聚焦输入框的全文,text 为空时清空输入框。仅普通可读输入框(不含密码框);经 WDA 时先清空再输入,失败时原来的文字已删掉;默认在光标处输入", "replace all text in the focused field; with empty text, empty it. Readable fields only (not password fields); through WDA the field is emptied first, so after a failure the old text is gone; defaults to typing at the cursor")},
                    "submit": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("输完后按回车(搜索、发送、提交)", "press Return afterwards (search, send, submit)")},
                    "secret": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("输入密码、验证码、支付密码等不该留下记录的内容时设为 true:照常输入,但任务记录和控制台里只显示 ••••••", "true for a password, a verification code or anything else that shouldn't be kept on record: it is typed as usual, but the task's log and the viewer show only ••••••")}
                })),
                &["text"],
            ),
            acting(ictl_l10n::tr!("输入文字", "Type text"), false, false),
        ),
        t(
            "iphone_fill_secret",
            action_desc(
                ictl_l10n::tr!(
                    "向当前已获焦的 iOS 系统掩码密码框（SecureTextField）填入宿主机环境变量中的不透明密钥句柄（格式 env://ICTL_SECRET_<NAME>），密钥明文全程不进入模型上下文、协议线缆或任务审计日志。\n\n\
何时用:需要填写宿主机预先配置好的密码、口令或 API Token，且不想把明文暴露给 AI 模型时。需先由人在守护进程配置中显式开启 IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1，并在宿主机守护进程环境设置对应的 ICTL_SECRET_<NAME> 变量。\n\n\
行为:仅允许填入真实已获焦且启用的 SecureTextField（普通输入框即使写着「密码」也硬拒绝，绝不盲输）；AI 任务内默认会发起零明文人工确认（只展示前台 App 与句柄名）；iOS 27+ 原生粘贴后立即强制清理设备剪贴板与内存缓冲，绝不读回密码框内容。",
                    "Fill a focused iOS system-masked password field (SecureTextField) using an opaque host secret handle (format env://ICTL_SECRET_<NAME>) resolved locally by the daemon so plaintext never enters LLM context, wire payloads, or task audit logs.\n\nWhen to use: entering a pre-configured host password or secret token without exposing plaintext to the model. Requires the operator to opt in with IPHONE_CONTROL_ALLOW_SECRET_HANDLES=1 and define the corresponding ICTL_SECRET_<NAME> variable in the daemon environment.\n\nBehavior: strictly requires a live, focused, enabled SecureTextField (plain text fields labeled “Password” are refused and blind typing is forbidden); inside AI tasks this asks for zero-plaintext human confirmation showing only the foreground app and handle; on iOS 27+ native control the device pasteboard and host memory are scrubbed immediately without reading back the field."
                ),
                ictl_l10n::tr!(
                    "已向密码框填入密钥句柄 env://ICTL_SECRET_DEMO",
                    "Filled secret handle env://ICTL_SECRET_DEMO into password field"
                ),
                true,
            ),
            schema(
                with_then(json!({
                    "handle": {"type": "string", "description": ictl_l10n::tr!("不透明密钥句柄，仅支持精确小写前缀与大写变量名格式 env://ICTL_SECRET_<NAME>（总长 ≤ 128，仅 [A-Z0-9_]）", "opaque secret handle; must use exact lowercase env://ICTL_SECRET_<NAME> format (<= 128 chars, [A-Z0-9_] only)")},
                    "submit": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("填入后按回车提交（默认 false）", "press Return after filling (default false)")}
                })),
                &["handle"],
            ),
            acting(ictl_l10n::tr!("填入密钥句柄", "Fill secret handle"), false, false),
        ),
        t(
            "iphone_press_button",
            action_desc(
                ictl_l10n::tr!("按硬件键:home(回主屏幕)、volume_up、volume_down、lock(锁屏)。\n\n\
何时用:离开当前 App 回主屏幕用 home(App 留在后台,要彻底关掉用 iphone_terminate_app);调音量;锁屏。\
锁屏后配置了密码的话,下一个操作会先自动解锁。\n\n\
行为:系统弹窗挡着时按 home 不会生效,这时不按,并提示先点弹窗上的按钮。按 home 会等主屏真的到前台再返回。", "Press a hardware button: home (go to the home screen), volume_up, volume_down, lock (lock the screen).\n\nWhen to use: leave the current app with home (the app stays in the background; use iphone_terminate_app to quit it); change the volume; lock the phone. After locking, if a passcode is configured, the next action unlocks first.\n\nBehavior: while a system alert covers the screen home has no effect, so it isn't pressed and the result says to tap a button on the alert first. home waits until the home screen is really in front before returning."),
                ictl_l10n::tr!("已按 home", "Pressed home"),
                false,
            ),
            schema(
                with_then(json!({"button": {"type": "string", "enum": ["home", "volume_up", "volume_down", "lock"],
                    "description": ictl_l10n::tr!("home、volume_up、volume_down 或 lock", "home, volume_up, volume_down or lock")}})),
                &["button"],
            ),
            acting(ictl_l10n::tr!("按硬件键", "Press button"), false, false),
        ),
        t(
            "iphone_list_apps",
            ictl_l10n::tr!("列出已安装的 App,每行一个:显示名和 Bundle ID。\n\n\
何时用:iphone_launch_app、iphone_terminate_app 报「找不到名为…的 App」时,查准确的名字或 Bundle ID。\
默认只列用户装的 App;设置、相机等系统 App 要 include_system=true(要多花几秒)。结果有缓存。只读。", "List installed apps, one per line: display name and bundle ID.\n\nWhen to use: when iphone_launch_app or iphone_terminate_app report “No app named …”, to look up the exact name or bundle ID. By default only user-installed apps; system apps such as Settings or Camera need include_system=true (takes a few seconds longer). Results are cached. Read-only.")
                .into(),
            schema(
                json!({"include_system": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("同时列出系统 App", "also list system apps")}}),
                &[],
            ),
            looking(ictl_l10n::tr!("列出 App", "List apps")),
        ),
        t(
            "iphone_launch_app",
            action_desc(
                ictl_l10n::tr!("启动 App 并切到前台。app 是显示名时按已安装的 App 查找,找不到会报错,提示用 iphone_list_apps 查看。\n\n\
何时用:打开某个 App。要直接进网页或 App 里的某个页面用 iphone_open_url。\
想从首页重新开始(而不是回到上次的页面),先用 iphone_terminate_app 结束它再启动。\n\n\
行为:App 已在后台运行时只切回前台,停在上次的页面;没在运行就冷启动。等 App 真的到前台才返回(最多约 8 秒);\
被系统弹窗(如权限请求)挡住或启动慢时,结果里会说明。", "Launch an app and bring it to the foreground. A display name is looked up among the installed apps; if not found it fails and suggests iphone_list_apps.\n\nWhen to use: to open an app. To go straight to a web page or a screen inside an app, use iphone_open_url. To start from the app's first screen (instead of where it was), quit it with iphone_terminate_app first.\n\nBehavior: an app already running in the background is only brought back to the front, on the screen it was on; otherwise it cold-starts. It returns once the app is really in front (up to about 8 s); if a system alert (such as a permission prompt) blocks it or it starts slowly, the result says so."),
                ictl_l10n::tr!("已启动 com.apple.Preferences", "Launched com.apple.Preferences"),
                true,
            ),
            schema(with_then(app()), &["app"]),
            acting(ictl_l10n::tr!("启动 App", "Launch app"), false, true),
        ),
        t(
            "iphone_terminate_app",
            action_desc(
                ictl_l10n::tr!("强制结束 App 进程,相当于在多任务界面里把它划掉。app 是显示名时按已安装的 App 查找,找不到会报错。\n\n\
何时用:App 卡住或状态不对,或者想让下次 iphone_launch_app 从首页冷启动。只想离开 App 用 iphone_press_button 按 home,App 留在后台。\n\n\
行为:App 里没保存的输入、正在播放的内容会丢失。App 本来没在运行也不报错。结束的是前台 App 时会回到主屏幕。", "Force-quit an app, like swiping it away in the app switcher. A display name is looked up among the installed apps; if not found it fails.\n\nWhen to use: the app is stuck or in a wrong state, or the next iphone_launch_app should cold-start it on its first screen. To just leave the app, press home with iphone_press_button; the app stays in the background.\n\nBehavior: unsaved input and anything playing is lost. No error if the app wasn't running. Quitting the foreground app returns to the home screen."),
                ictl_l10n::tr!("已结束 com.apple.Preferences", "Terminated com.apple.Preferences"),
                false,
            ),
            schema(with_then(app()), &["app"]),
            acting(ictl_l10n::tr!("结束 App", "Quit app"), true, true),
        ),
        t(
            "iphone_open_url",
            action_desc(
                ictl_l10n::tr!("用系统默认方式打开网址或 URL Scheme:http/https 网页在 Safari 打开,URL Scheme 打开对应的 App。\n\n\
何时用:直接进入某个网页或 App 里的某个页面,比启动 App 再一级级点快。只想打开 App 用 iphone_launch_app。\n\n\
行为:有的 URL Scheme 系统会先弹窗问要不要打开,带 then=screenshot 确认。", "Open a web address or URL scheme the way the system does: http/https pages open in the default browser, URL schemes open their app.\n\nWhen to use: to go straight to a web page or a screen inside an app, faster than launching the app and tapping through. To just open an app use iphone_launch_app.\n\nBehavior: for some URL schemes the system first asks whether to open them; check with then=screenshot."),
                ictl_l10n::tr!("已打开 https://example.com", "Opened https://example.com"),
                true,
            ),
            schema(
                with_then(json!({"url": {"type": "string", "description": ictl_l10n::tr!("完整网址(含 https://)或 URL Scheme", "full address (including https://) or URL scheme")}})),
                &["url"],
            ),
            acting(ictl_l10n::tr!("打开链接", "Open URL"), false, false),
        ),
        t(
            "iphone_wait_for",
            ictl_l10n::tr!("等含指定文字的元素出现或消失。默认等出现；state=disappeared 时等当前界面没有匹配项。超时报错。\n\n\
何时用:操作后要等加载时代替反复截图轮询,每 0.3 秒查一次,不占上下文。输入框里的字不算(刚输入的搜索词不会被当成结果)。\
只读:不改变界面,但配置了锁屏密码时会先解锁。", "Wait for visible UI text to appear (the default), or use state=disappeared to wait for a screen without a match. Returns an error on timeout.\n\nWhen to use: after an action, to wait for loading instead of polling with screenshots; it checks every 0.3 s and uses no context meanwhile. Text inside input fields doesn't count (a search term just typed isn't taken for a result). Read-only: doesn't change the screen, but unlocks the phone first if a passcode is configured.")
                .into(),
            schema(
                json!({
                    "text": {"type": "string", "description": ictl_l10n::tr!("要等的文字,元素的标签/名字/值包含它就算出现;已给 kind 或 id 时可传空字符串", "the text to wait for; it counts as appeared when an element's label/name/value contains it; may be empty if kind or id is given")},
                    "kind": {"type": "string", "description": ictl_l10n::tr!("限定控件类型(如 Button、StaticText、Alert,不区分大小写)", "restrict to this element type (e.g. Button, StaticText, Alert; case-insensitive)")},
                    "id": {"type": "string", "description": ictl_l10n::tr!("限定无障碍标识(精确值)", "restrict to this exact accessibility identifier")},
                    "match": {"type": "string", "enum": ["auto", "exact", "contains"], "default": "auto",
                        "description": ictl_l10n::tr!("text 的匹配方式:auto=先精确再包含(默认),exact=仅精确匹配,contains=仅包含匹配", "how text is matched: auto (default), exact, or contains")},
                    "within": {"type": "string", "description": ictl_l10n::tr!("限定在指定行或容器中，优先精确匹配。match=exact 禁用作用域子串匹配", "restrict to a row or container, preferring an exact match. match=exact disables scope substring fallback")},
                    "within_kind": {"type": "string", "description": ictl_l10n::tr!("把匹配限定在这类容器内(如 Alert、Sheet、Cell、TabBar,不区分大小写)", "restrict matching to containers of this type (e.g. Alert, Sheet, Cell, TabBar; case-insensitive)")},
                    "timeout": {"type": "number", "default": 5, "description": ictl_l10n::tr!("最多等几秒(不超过 30)", "maximum seconds to wait (up to 30)")},
                    "state": {"type": "string", "enum": ["appeared", "disappeared"], "default": "appeared", "description": ictl_l10n::tr!("等文字出现或从当前界面消失", "wait for the text to appear or disappear from the visible screen")}
                }),
                &["text"],
            ),
            looking(ictl_l10n::tr!("等文字出现", "Wait for text")),
        ),
        t(
            "iphone_wait_auth",
            ictl_l10n::tr!("暂停自动化并通知用户直接在手机上完成人工认证（Face ID、Touch ID、密码、短信验证码、图形验证码、登录等），等待认证完成后自动继续。超时报错。\n\n\
何时用:遇到生物识别弹窗、密码/验证码输入、银行或账号登录等必须由人介入的步骤时调用，不要尝试反复点击或自行输入密码。\n\n\
行为:只读等待，不向手机发送触摸或输入；原生控制下若当前无人看画面会先释放空闲 HID 会话以便系统正常弹出软键盘与 Face ID；通知经脱敏后推送（最多 120 字）；等待期间用户可随时接管（takeover）或发补充指令（say）；完成后返回最新 screen_gen。", "Pause automation and notify a human to complete an interactive authentication step (Face ID, Touch ID, password, SMS/2FA code, CAPTCHA, sign-in) directly on the phone, resuming automatically once done. Returns an error on timeout.\n\nWhen to use: call this whenever biometric prompts, password/OTP entry, or sign-in screens require human input instead of retrying taps or attempting to type secrets.\n\nBehavior: read-only wait that sends no touches or keystrokes; under native control with no active screen viewer it closes any idle HID session so iOS displays the software keyboard and Face ID normally; sends a redacted notification (up to 120 chars); tolerates human takeover/pause and wakes immediately on stop or user messages; returns the updated screen_gen when finished.")
                .into(),
            schema(
                json!({
                    "reason": {"type": "string", "description": ictl_l10n::tr!("需要人工认证的原因说明（必填，非空，最多 200 字符；严禁包含密码、验证码等明文敏感信息）", "Short explanation of the authentication step needed (required, non-empty, up to 200 chars; never include plaintext passwords or codes)")},
                    "timeout": {"type": "number", "default": 120, "description": ictl_l10n::tr!("最多等待多少秒（默认 120，范围 10 到 600）", "Maximum seconds to wait (default 120, range 10 to 600)")},
                    "expect_text": {"type": "string", "description": ictl_l10n::tr!("可选：认证完成后页面预期出现的文字；提供后匹配到即立刻结束等待（非空）", "Optional: visible text expected on screen once authentication succeeds; returns immediately when matched (non-empty)")}
                }),
                &["reason"],
            ),
            looking(ictl_l10n::tr!("等待人工认证", "Wait for authentication")),
        ),
        t(
            "iphone_annotate",
            ictl_l10n::tr!(
                "在 Web 控制台的实时画面上绘制临时视觉标注（方框 box、目标点 point、指示箭头 arrow，或 clear 清除所有标注），不向手机发送任何触屏或按键事件。\n\n\
何时用：处于 guide（引导标注）模式、或需要向人工展示下一步点击/滑动位置时，高亮框出目标并附上简短中文/英文说明；用户可直接点击画面亲自操作手机。\n\n\
行为：仅覆盖在控制台画面上（pointer-events: none 不挡人工点击），ttl_ms 后自动淡出（默认 4000 ms，范围 500～30000 ms），label 最多 120 字且入账/广播前自动脱敏验证码等敏感文本。read_only 模式下被拒绝。",
                "Draw a temporary visual annotation overlay on the web viewer's live screen (box, point, arrow, or clear) without sending any touch or input to the phone.\n\nWhen to use: in guide mode or whenever you want to visually highlight where a human should tap or swipe next while they control the phone directly.\n\nBehavior: click-through overlay (pointer-events: none) that auto-fades after ttl_ms (default 4000 ms, range 500..=30000 ms); label up to 120 chars and redacted before broadcast/logging. Refused in read_only mode."
            )
            .into(),
            schema(
                json!({
                    "kind": {"type": "string", "enum": ["box", "point", "arrow", "clear"], "description": ictl_l10n::tr!("标注类型：box（矩形框，需 x/y/width/height）、point（目标点，需 x/y）、arrow（箭头，需 x/y/x2/y2）、clear（清除当前设备所有标注）", "Annotation kind: box (requires x/y/width/height), point (requires x/y), arrow (requires x/y/x2/y2), or clear")},
                    "x": num(ictl_l10n::tr!("起点或左上角横坐标（点 pt）", "X coordinate (top-left for box, start for arrow, center for point) in points")),
                    "y": num(ictl_l10n::tr!("起点或左上角纵坐标（点 pt）", "Y coordinate (top-left for box, start for arrow, center for point) in points")),
                    "width": num(ictl_l10n::tr!("矩形框宽度（点 pt，非负；kind=box 时必填）", "Box width in points (non-negative; required for kind=box)")),
                    "height": num(ictl_l10n::tr!("矩形框高度（点 pt，非负；kind=box 时必填）", "Box height in points (non-negative; required for kind=box)")),
                    "x2": num(ictl_l10n::tr!("箭头终点横坐标（点 pt；kind=arrow 时必填）", "Arrow end X coordinate in points (required for kind=arrow)")),
                    "y2": num(ictl_l10n::tr!("箭头终点纵坐标（点 pt；kind=arrow 时必填）", "Arrow end Y coordinate in points (required for kind=arrow)")),
                    "label": {"type": "string", "description": ictl_l10n::tr!("可选提示文字（最多 120 字；广播前自动脱敏验证码等敏感文本）", "Optional short callout text (max 120 chars; redacted before broadcast/logging)")},
                    "ttl_ms": {"type": "integer", "default": 4000, "minimum": 500, "maximum": 30000, "description": ictl_l10n::tr!("显示时长（毫秒，默认 4000，范围 500～30000）", "Display duration in milliseconds (default 4000, clamped to 500..=30000)")},
                    "expect_screen_gen": {"type": "integer", "minimum": 1, "description": ictl_l10n::tr!("期望的当前界面观测代次(来自上一次截图/读元素/动作返回的 screen_gen)。若执行前屏幕已变化则拒绝发送标注并返回 stale_screen", "Expected screen observation generation (from the previous screenshot, element list, or action's screen_gen). If the screen changed before dispatch, the annotation is not sent and returns stale_screen")}
                }),
                &["kind"],
            ),
            looking(ictl_l10n::tr!("屏幕标注", "Annotate screen")),
        ),
        t(
            "iphone_list_devices",
            ictl_l10n::tr!("列出经 USB 或 Wi-Fi 连接的全部 iPhone/iPad,每行一台:设备名、型号、iOS 版本、UDID,标出正在控制哪台、有没有设自动解锁密码。\n\n\
何时用:接着多台设备、要确认操作落在哪台,或切换前查设备名和 UDID。同一时间只控制一台,其他工具都作用在正在控制的那台上。只读。", "List all iPhones/iPads connected over USB or Wi-Fi, one per line: device name, model, iOS version, UDID; marks the one being controlled and whether it has an auto-unlock passcode.\n\nWhen to use: with several devices connected, to check which one actions go to, or to look up names and UDIDs before switching. Only one device is controlled at a time; all other tools act on it. Read-only.")
                .into(),
            schema(json!({
                "links": {"type": "boolean", "default": false, "description": ictl_l10n::tr!("包含各设备的连接线路（USB、Wi-Fi）", "Include each device's USB and Wi-Fi connections")}
            }), &[]),
            looking(ictl_l10n::tr!("列出设备", "List devices")),
        ),
        t(
            "iphone_select_device",
            ictl_l10n::tr!("改为控制另一台设备,之后所有工具都作用在它上面,守护进程重启后还记得。device 是 UDID 或设备名(设备名包含这段文字且只有一台也行;已配对或历史已知的离线设备也可按 UDID 预选,上线后自动接管),\
auto 表示取消选定、改回自动选(正在控制的那台断开才换)。\n\n\
何时用:接着多台设备、要操作的不是正在控制的那台。先用 iphone_list_devices 看有哪几台。\n\n\
行为:切换后先用 iphone_status 确认就绪:iOS 27+ 原生控制或接管后台 WDA 仅需几秒,WDA 冷启动约 10~60 秒;\
若 iOS 17~26 设备从未安装 WDA,需请用户运行 iphone-control setup。\
自动解锁按设备分开存密码,新设备没设就不会自动解锁。设了 IPHONE_UDID 时不能切换。\n\n\
返回:一行结果文字,例如「已切换到 Derrors 的 iPad(iPad11,1 iOS 26.6.1,00008020-…)」。", "Control another device from now on: all tools act on it, and the daemon remembers it across restarts. device is a UDID or device name (part of the name works if only one device matches; a known/paired offline device can also be pre-selected by UDID and will take over once online); auto clears the selection and goes back to automatic (switches only when the controlled device disconnects).\n\nWhen to use: with several devices connected, when the one to operate isn't the one being controlled. Look at them with iphone_list_devices first.\n\nBehavior: check readiness with iphone_status after switching: iOS 27+ native control or re-attaching a running background WDA takes a few seconds, while a cold WDA start takes 10-60 s. If an iOS 17-26 device has never had WDA installed, ask the user to run iphone-control setup. Auto-unlock passcodes are stored per device, so a new device without one isn't auto-unlocked. Not possible while IPHONE_UDID is set.\n\nReturns: one line of result text, e.g. “Switched to Derrors's iPad (iPad11,1 iOS 26.6.1, 00008020-…)”.")
                .into(),
            schema(
                json!({"device": {"type": "string", "description": ictl_l10n::tr!("UDID、设备名,或 auto(改回自动选)", "UDID, device name, or auto (back to automatic)")}}),
                &["device"],
            ),
            ToolAnnotations::with_title(ictl_l10n::tr!("切换设备", "Switch device")).read_only(false).destructive(false).idempotent(true).open_world(false),
        ),
        t(
            "iphone_batch",
            action_desc(
                ictl_l10n::tr!("按顺序执行结构化批量步骤,一次调用完成(展开后总节点数最多 20 步,when 最大嵌套 3 层,无循环),某一步出错就停下,说明停在第几步、后面几步没执行。\n\n\
steps 每项是 {\"tool\": 工具名, 其余是该工具的参数},可用:iphone_tap、iphone_tap_element、iphone_long_press、\
iphone_swipe、iphone_pinch、iphone_type_text、iphone_fill_secret、iphone_press_button、iphone_launch_app、iphone_terminate_app、iphone_open_url、\
iphone_wait_for、iphone_annotate,以及四种批量专用步骤:\n\
- wait:{\"tool\": \"wait\", \"seconds\": 秒数}(0 到 5)\n\
- assert:按选择器(text/kind/id/match/within/within_kind/index)断言 state(\"present\" 默认 | \"absent\"),可选 timeout(0 到 10 秒,默认 0 即时查树;>0 走等待);不成立立刻中止(assertion_failed)\n\
- when:按选择器即时判断 state(\"present\" 默认 | \"absent\"),命中执行 then_steps(必填非空),否则执行可选 else_steps(非空),未走分支计入 skipped_steps\n\
- read_field:按选择器提取字段 field(\"value_or_label\" 默认 | \"value\" | \"label\" | \"id\" | \"kind\" | \"x\" | \"y\" | \"width\" | \"height\" | \"center_x\" | \"center_y\")写入变量 into(最多 16 个变量,单值 ≤ 1024 字符;命中 SecureTextField 读取 value/value_or_label 硬拒防泄密;required=false 未命中时取 default),提取结果返回在 structuredContent.batch.vars,后续步骤参数可用 {{var}} 引用(数值参数仅允许精确单占位符 \"{{cx}}\")\n\n\
iphone_tap_element 没点到也会停下。执行前先静态校验全部步骤、配额与 {{var}} 声明,有错一步都不执行。\n\n\
何时用:多步连续操作、顺手处理偶发弹窗(when)、提取文本/坐标立即填入下一步(read_field + {{var}})或途中状态校验(assert),大幅减少往返。\
then 在全部做完(或停下)后返回一次界面。", "Run a structured batch of steps in order in one call (up to 20 expanded nodes total, max nesting depth 3 for when, no loops); stops at the first error and reports which step stopped and how many were skipped.\n\nEach item of steps is {\"tool\": tool name, plus that tool's parameters}; allowed: iphone_tap, iphone_tap_element, iphone_long_press, iphone_swipe, iphone_pinch, iphone_type_text, iphone_fill_secret, iphone_press_button, iphone_launch_app, iphone_terminate_app, iphone_open_url, iphone_wait_for, iphone_annotate, plus four batch-only primitives:\n- wait: {\"tool\": \"wait\", \"seconds\": n} (0 to 5)\n- assert: selector (text/kind/id/match/within/within_kind/index) + state (\"present\" default | \"absent\") + optional timeout (0 to 10 s, default 0 instant lookup; >0 waits); stops immediately on failure (assertion_failed)\n- when: instant selector check with state (\"present\" default | \"absent\"), running then_steps (required, non-empty) or optional else_steps (non-empty); unchosen branch nodes count in skipped_steps\n- read_field: extract field (\"value_or_label\" default | \"value\" | \"label\" | \"id\" | \"kind\" | \"x\" | \"y\" | \"width\" | \"height\" | \"center_x\" | \"center_y\") into variable `into` (up to 16 vars, <= 1024 chars each; reading value/value_or_label from SecureTextField is hard-refused; required=false falls back to default). Bound variables return in structuredContent.batch.vars and can be interpolated in later steps via {{var}} (numeric fields allow only an exact single placeholder \"{{cx}}\").\n\nAn iphone_tap_element that taps nothing also stops it. All steps, quotas, and {{var}} declarations are statically validated first; if anything is invalid, no step runs.\n\nWhen to use: multi-step flows, dismissing occasional banners/dialogs (when), extracting text/coordinates for a later step (read_field + {{var}}), or asserting state mid-flow (assert). then returns the screen once after the last step (or where it stopped)."),
                ictl_l10n::tr!("1. iphone_launch_app → 已启动 com.apple.Preferences(每步一行)", "1. iphone_launch_app → Launched com.apple.Preferences (one line per step)"),
                true,
            ),
            schema(
                with_then(json!({
                    "steps": {"type": "array", "items": {"type": "object"},
                        "description": ictl_l10n::tr!("要执行的步骤,展开后总节点数 1 到 20 个(when 最多嵌套 3 层),支持动作、wait、assert、when、read_field 与 {{var}} 插值,例如 [{\"tool\": \"when\", \"text\": \"跳过\", \"then_steps\": [{\"tool\": \"iphone_tap_element\", \"text\": \"跳过\"}]}]", "Steps to run, 1 to 20 expanded nodes total (when nested up to depth 3), supporting actions, wait, assert, when, read_field, and {{var}} interpolation, e.g. [{\"tool\": \"when\", \"text\": \"Skip\", \"then_steps\": [{\"tool\": \"iphone_tap_element\", \"text\": \"Skip\"}]}]")},
                    "reuse_elements": {"type": "boolean", "default": false,
                        "description": ictl_l10n::tr!("这批操作不改变界面布局时(例如在同一个键盘上连按,或 when/assert/read_field 连续只读查树与紧接的非作用域点击)设为 true:复用最近读到的元素树,每步省 0.3~0.8 秒。带作用域的点击仍会重读。会跳转页面的不要用,否则可能点到旧位置", "Set to true when the steps don't change the layout (e.g. pressing keys on the same keypad, or consecutive read-only when/assert/read_field checks and an immediately following unscoped tap): reuses the most recent element tree, saving 0.3-0.8 s per step. Scoped taps always read a fresh screen. Don't use it for steps that navigate, or it may tap where things used to be")},
                    "one_gesture": {"type": "boolean", "default": false,
                        "description": ictl_l10n::tr!("仅当步骤全是顶层静态纯坐标 iphone_tap(不含 assert/when/read_field 或 {{var}} 插值)时可设为 true:这些点在一个手势里依次点完(每个点一根手指,间隔约 0.04 秒),中间不等界面空闲。用于在同一个键盘上连按,例如输入框不接受 iphone_type_text 时逐个点数字键:7 个键约 1.9 秒,分开点约 3.6 秒。点的过程中不看界面,中途跳了页面后面的点也照样点下去;点完截图或读元素核对", "Only when every step is a top-level static coordinate iphone_tap (no assert/when/read_field or {{var}} interpolation): set to true to tap the points one after another in a single gesture (one finger per point, about 0.04 s apart) without waiting for the interface in between. For pressing keys on the same keyboard, e.g. digit keys one by one when a field doesn't take iphone_type_text: 7 keys in about 1.9 s instead of about 3.6 s. Nothing is checked while it taps, so if a tap navigates, the remaining points still land; check the result with a screenshot or elements afterwards")},
                    "stop_on_app_change": {"type": "boolean", "default": false,
                        "description": ictl_l10n::tr!("设为 true 时,批量开始前记录当前前台 App 的 Bundle ID,后续每步执行前核对前台 App 是否意外改变(如误点广告跳走或 App 闪退回桌面);若意外改变则立刻中止剩余步骤并按 then 返回当前界面。步骤里显式切换 App(iphone_launch_app、iphone_open_url、iphone_terminate_app 或按 home)成功后会自动刷新基线。不能与 one_gesture 同时使用", "When true, records the foreground app's bundle ID before starting and checks before each subsequent step that it hasn't changed unexpectedly (e.g. an ad redirect or app crash); if it changed, stops the remaining steps immediately and attaches the current screen per then. Explicit app-switching steps (iphone_launch_app, iphone_open_url, iphone_terminate_app, or pressing home) refresh the baseline on success. Cannot be combined with one_gesture")}
                })),
                &["steps"],
            ),
            acting(ictl_l10n::tr!("批量操作", "Batch"), true, false),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iphone_app_logs_since_schema_is_integer() {
        let tool = dev_tools().into_iter().find(|t| t.name == "iphone_app_logs").expect("iphone_app_logs tool");
        let props = tool.input_schema.get("properties").and_then(Value::as_object).expect("properties");
        assert_eq!(props["since"]["type"], "integer");
        assert_eq!(props["limit"]["type"], "integer");
        assert_eq!(props["after_seq"]["type"], "integer");
        assert_eq!(props["after_seq"]["minimum"], 0);
        // Intentionally omits `outputSchema` (like `iphone_element_at` / `iphone_scroll_collect`) for old-daemon compat.
        assert!(tool.output_schema.is_none());
    }
}
