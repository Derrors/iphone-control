# 阶段 5B 协议对比报告：HEVC RTP 与 DTX

> **文档性质**：阶段 5B 决策前只读技术对比报告（承接 [review-and-refactor-plan-2026-12-v2.md](review-and-refactor-plan-2026-12-v2.md) 第 5B 节）。本报告仅做源码逐项核验与候选方案拆解，**不修改代码、不动 fork、不替用户拍板**。
>
> **代码基线（2026-12-11）**：
> - `iphone-control`：`main @ 77da036`（PR `#364`，已接入 `v0.1.68-7` / `v0.1.8-3`）
>   - `crates/ictl-device/src/media.rs`（2,163 行：其中 `VideoPipeline` / `Assembler` / HEVC 解析与辅助函数 1,126 行，单测 730 行）
>   - `crates/ictl-ax/src/dtx.rs`（328 行：实现 214 行，单测 114 行；关联 `crates/ictl-ax/src/session.rs`、`crates/ictl-ax/src/archive.rs`）
> - `Derrors/idevice`：`v0.1.68-7`（`master @ 101ffc4`）
>   - `idevice/src/services/core_device/display_stream/hevc.rs`（316 行：实现 280 行，单测 36 行；关联同目录 `rtp.rs` 135 行、`rtcp.rs` 375 行，以及 `tools/src/screencapture.rs` 159 行）
>   - `idevice/src/services/dvt/message.rs`（1,051 行：实现 927 行，单测 124 行；关联 `remote_server.rs`）
>
> **治理约束（[D25](../../decisions.md#d25自维护-forkidevicejktcp-及按需-apple-codesign服务本项目不向上游提-pr并裁剪-vendorapple-codesign2026-12-09)）**：自维护 fork 直接服务本项目、不向上游提 PR，但仍严控无序分叉并将全部 fork 改动登记在 `THIRD_PARTY.md`；给 `Derrors/idevice` 新打 `v*` tag 前须用户批准（`v*` tag 受 ruleset 保护，不可挪动或删除），换 tag 后须执行两台真机全量回归。
>
> **不在本报告变更范围内**：阶段 5B 其余两项（利用 `LockdownClient::start_service_stream` 做热连接复用接线、Wi-Fi MTU `1280` vs `4096`/`8192` 真机实验）待本报告评审与用户决策后另行安排。

---

## 一、HEVC RTP 对比：`ictl-device/src/media.rs` vs `idevice/display_stream/hevc.rs`

### 1.1 抽象定位与演进背景

两套实现面向的**下游消费者与抽象层不同**：

- **`idevice::core_device::HevcDepacketizer`（`display_stream/hevc.rs`，316 行）**：面向**连续 Annex-B 字节流**（例如 `tools/src/screencapture.rs` 喂给 `ffplay -` 或落盘 `.h265`）。公开接口仅有 `new()`、`push(seq, timestamp, payload)`、`take_output() -> Vec<u8>`、`has_parameter_sets() -> bool`（`hevc.rs:64-270`）。不接收 RTP `marker` 位，不输出帧边界、`key` 标志、RTCP `ack_ts` 或丢帧/补关键帧信号，也不区分是否有订阅者。
- **`ictl-device` `VideoPipeline + Assembler`（`media.rs:189-1314`）**：面向**帧粒度广播与 RTCP 闭环**，同时服务三条下游链路：
  1. 控制台 WebCodecs HEVC 直通（`ictl-daemon/src/screen.rs:636-643` 要求每个关键帧带齐 `[VPS, SPS, PPS]` 且 `hevc_codec(sps)` 合法）；
  2. 不支持 HEVC 浏览器的 FFmpeg H.264 转码（`ictl-video`）；
  3. 原生模式 60 fps HEVC 画面判稳（`ictl-daemon/src/tools/feed_settle.rs`）。
  接口为 `push_at(seq, timestamp, marker, payload, watched, now) -> Vec<CompletedFrame>`、`flush_expired(now)`、`take_keyframe_wanted()`，在单层内同步维护重排、解包、帧装配、RTCP `frame_ack` 时机与 `PLI/FIR` 关键帧请求触发。

> **历史事实**：`media.rs` 在 `#42`（`112d103`）最初确实直接包装了 `idevice::HevcDepacketizer`，但在 `#277`（`40b0879`）被替换为单层 `VideoPipeline`——直接原因是 `HevcDepacketizer` 在内部重排时丢弃了每个 RTP 包的 `marker` 与对应 `timestamp`，导致跨帧乱序时相邻帧合并、RTCP `frame_ack` 丢失或错位，且无订阅者时仍持续拷贝整帧字节。

### 1.2 RFC 7798 逐项功能对比总表

| 维度（RFC 7798 / H.265） | `ictl-device/src/media.rs`（`VideoPipeline` + `Assembler`） | `idevice/display_stream/hevc.rs`（`HevcDepacketizer`） |
|---|---|---|
| **单 NAL 包（§4.4.1，type 0..=47）** | 校验 `len >= 2`；重置 `fu_active` 后直写当前帧缓冲（`media.rs:663, 712-715`） | 校验 `len >= 2`；重置 `fu_active` 后直接输出到 `out`（`hevc.rs:126-136`） |
| **聚合包 AP（§4.4.2，type 48）** | 零分配 `ApNals` 迭代器（`checked_add`，返回 `Result<&[u8], ()>`）；容错方取截断前完整 NAL，严格方（`is_param_only_payload`）拒截断与空 AP（`media.rs:668-673, 749-778, 1252-1266`） | 循环 `off + 2 <= len`、`payload.get(off..off + size)`（未用 `checked_add`）；截断静默 `break`，`size == 0` 落入 `emit_nal` 再丢弃（`hevc.rs:142-154`） |
| **分片单元 FU（§4.4.3，type 49）** | 按规范重建 2 字节 NAL 头；复用 `fu_buffer` 容量；`MAX_FRAME_BYTES`（8 MiB）上限；**时间戳切换必 `reset_fu()`**；`marker && fu_active` 弃残帧并请求关键帧；孤立续片标整帧损坏并请求关键帧（`media.rs:597-598, 624-630, 674-711`） | 按规范重建 2 字节 NAL 头；`mem::take` 每次释容量；**`fu_buffer` 无大小上限**；**时间戳切换未 `reset_fu()`（潜在跨帧拼接缺陷）**；孤立续片仅静默返回、不弃残帧也不告警（`hevc.rs:113-120, 160-193`） |
| **PACI（§4.4.4，type 50）与 DONL/DOND** | 均不支持（非交错模式 `sprop-max-don-diff = 0`，匹配 CoreDevice 协商结果） | 均不支持（同左，`hevc.rs:140-141` 有注释说明） |
| **RTP `marker` 与 AU 边界** | 同时支持 `marker`（即时出帧 + `ack_ts: Some(ts)`）与时间戳切换兜底（`ack_ts: None`）；帧本身为独立 AU，不插合成 `AUD`（`media.rs:597-606, 624-637`） | **不接收 `marker`**；仅在 `prev_ts != ts` 时向字节流插入 3 字节合成 `AUD`（`[0x46, 0x01, 0x50]`），帧结束至少滞后一帧且无 `ack_ts`（`hevc.rs:26, 113-117`） |
| **乱序重排与 16 位序号回绕（RFC 1982）** | `BTreeMap<u16, ReorderPacket>`，上限 128；模 16 位 `seq_less_than` 与 `min_by_key(wrapping_sub)` 跳洞；**顺序热路径零拷贝直出**；重复序号保留先到包（`entry().or_insert_with`）（`media.rs:190-204, 382-410`） | `BTreeMap<u16, (u32, Vec<u8>)>`，上限 128；模 16 位 `seq_less_than` 与 `min_by_key(wrapping_sub)` 跳洞（`69735c0` 已修）；**每包均 `to_vec()` + `BTreeMap` 插删**；重复序号 `insert` 覆盖（`hevc.rs:28, 75-102, 276-279`） |
| **丢包跳洞与残帧抑制** | 跳洞时 `abort_current()` + `reset_fu()` + `skip_corrupt_ts = Some(earliest_ts)` + `keyframe_wanted = true`；同时按 H.265 §7.3.6.1 校验 `first_slice_segment_in_pic_flag`，绝不广播或 ACK 缺首片残帧（`media.rs:395-409, 589-595, 1058-1064`） | 跳洞仅 `reset_fu()` + 推进 `next_seq`；**不抑制 `earliest` 帧剩余切片，不查 `first_slice_segment_in_pic_flag`**，不输出丢包信号（`hevc.rs:95-101`） |
| **迟到包（`seq < next_seq`）** | 不盲丢：同时间戳参数包直接补全暂存首帧；否则在缺少合法参数集时抢救参数集供后续关键帧使用（`media.rs:357-376`） | 一律直接 `return` 丢弃（`hevc.rs:75-79`） |
| **VPS/SPS/PPS 保存与重发** | 存 `[Option<Vec<u8>>; 3]` + `param_ts`；**强制三者齐备且 `hevc_codec(sps)` 合法**；帧级 `prepend_params` 一次前置，天然防多切片 IRAP 伪 AU 切分、支持连续关键帧独立补发、按时间戳隔离防新配置误套旧暂存帧（`media.rs:728-817, 1025-1135`） | 存 `vps`/`sps`/`pps` 与布尔 `params_emitted_since_irap`；防多切片 IRAP 切片间插参数集，但存在**三处缺陷**（见 1.3.3）：单参数集即压制缺失项补发、不校三者齐备/合法性、连续两个关键帧时第二个漏补参数集（`hevc.rs:55-58, 203-249`） |
| **首帧关键帧处理** | 两级保护：1）同步前对中段切片/FU 续片/缺 VPS 的 SPS+PPS 预缓冲（最多 150 ms / 128 包）；2）同步后缺参数集的首个 IDR 暂存（最多 8 包 / 150 ms），同时间戳迟到或后到参数集可立即补全；超时或被新完整关键帧取代则不 ACK 旧帧并触发 PLI/FIR（`media.rs:220-248, 312-355, 418-578`） | **无保护**：首包即锁 `next_seq`，首帧乱序必永久丢失先序包并输出不可解首帧（`hevc.rs:69-71`） |
| **错误恢复与内存保护** | 全链路闭环：溢帧/溢 FU（8 MiB）、孤立 FU、带 marker 残 FU、缺首片、跳洞、缺参数集关键帧、首帧超时均**不发 RTCP `frame_ack` 并置 `keyframe_wanted`**（经 `KEYFRAME_EVERY = 300 ms` 限频发 PLI/FIR）（`media.rs:134-184, 589-722`） | 被动尽最大努力跳过损坏输入继续向字节流输出；无 `fu_buffer`/`out` 上限；无丢帧或关键帧需求回调，无法联动 RTCP `frame_ack` 扣留与 PLI/FIR（`hevc.rs:125-265`） |
| **未订阅开销（`watched = false`）** | 照常解包记参数集与发 `frame_ack`，**不复制整帧、不分配 `ScreenFrame`**（`media.rs:133, 1115-1118, 1137-1140`） | 始终拷贝全部 NAL 到 `out: Vec<u8>` |
| **单元测试覆盖** | **16 个单测**（含 4 种打包布局 × 130 种首帧排列穷举，~730 行） | **1 个单测**（仅测单 NAL 16 位回绕跳洞，31 行） |

### 1.3 分项深度分析

#### 1.3.1 AP / FU 分片重组（RFC 7798 §4.4.2–§4.4.3）

1. **聚合包 AP（type 48）**：
   - 两边均假设非交错模式（无 DONL/DOND 字段），跳过 2 字节 AP 头后按 16 位大端长度切分内嵌 NAL。
   - `media.rs:749-778` 抽象出零分配迭代器 `ApNals`（用 `checked_add` 防整数溢出），在截断时先产出前面完整 NAL 再产出单一终结 `Err(())`：解包路径用 `.map_while(Result::ok)` 容错消费，而 `is_param_only_payload`（`media.rs:1252-1266`）遇到 `Err(())` 或空 AP（`count == 0`）严格返回 `false`。
   - `hevc.rs:142-154` 使用未检查的 `off + size`（64 位无风险、32 位极端值理论可溢），遇截断静默 `break`，对 `size == 0` 依赖 `emit_nal` 的 `nal.len() < 2` 兜底。
2. **分片单元 FU（type 49）**：
   - 两者对原始 2 字节 NAL 头的重建一致：`b0 = (payload[0] & 0x81) | (fu_type << 1)`、`b1 = payload[1]`（保留 `F`、`LayerId`、`TID`，仅用 `FuType` 替换 6 位类型域）。
   - **`hevc.rs` 存在跨时间戳 FU 残留缺陷**：`hevc.rs:113-120` 在 `prev_ts != ts` 时写入 `AUD` 后直接进入 `process_payload`，**未调用 `self.reset_fu()`**。若帧 N 因缺 `E=1` 停留在 `fu_active = true`，紧接着帧 N+1 若出现孤立 `S=0` FU 续片（未触发 128 包跳洞，例如发送端截断或邻近序号衔接），`hevc.rs:181-182` 会把两帧碎片拼成同一个损坏的 NAL。`media.rs:597-598` 在时间戳切换时强制 `reset_fu()`，并在 `marker && fu_active` 时直接中止残帧、扣留 ACK 并请求关键帧（`media.rs:624-630`）。
   - **内存边界**：`hevc.rs:181-182` 对 `fu_buffer` 无上限；`media.rs:692-697` 以 `MAX_FRAME_BYTES = 8 MiB` 限制 `fu_buffer` 和 `asm.current`。
   - **孤立续片（`S=0` 且 `!fu_active`）**：`hevc.rs:184-185` 静默丢单包，同帧其余切片仍照常吐出；`media.rs:699-705` 立即中止当前帧并置 `skip_corrupt_ts = Some(timestamp)` 与 `keyframe_wanted = true`。
   - **双方共同未做校验的 RFC 7798 细枝**：均未校验 `F` 禁零位、`nuh_temporal_id_plus1 != 0`、`S=1 && E=1` 禁止组合（RFC 7798 §4.4.3 规定两者不得同时置 1）、同一 FU 跨片 `fu_type` 一致性，以及 `RtpPacket.payload_type == 100` 过滤；此外 `media.rs:713` 在**同时间戳**下未闭合 FU 后紧跟单 NAL 时仅 `reset_fu()` 未标 `skip_corrupt_ts`（若缺片在尾片则同帧可能缺少一个切片，不过一般仍会被序号跳洞拦截）。

#### 1.3.2 丢包、乱序重排与 16 位序号回绕（RFC 1982）

- **一致之处**：均采用 `MAX_REORDER_BUFFER = 128` 与 RFC 1982 模 16 位比较 `seq_less_than`（`b.wrapping_sub(a)` 在 `(0, 0x8000)` 区间），跳洞均按 `k.wrapping_sub(next)` 取模意义下最早缓冲包而非 `BTreeMap` 数值最小键（修复 `65535 -> 0` 回绕问题）。
- **关键分歧**：
  1. **顺序到达零拷贝**：`media.rs:382-389` 在 `seq == next` 时直接借用 `&[u8]` 解包，不分配也不碰 `BTreeMap`；`hevc.rs:81-82` 每包均 `payload.to_vec()` 插入再立刻移除。
  2. **跳洞后残帧清理**：`hevc.rs:95-100` 跳洞后直接把 `earliest` 帧的后半段切片送给解码器；`media.rs:399-406, 589-595` 认定 `earliest_ts` 可能丢了首片，将整个 `earliest_ts` 标入 `skip_corrupt_ts`，直到连续序号跨过时间戳边界确认完整新帧才恢复输出与 RTCP ACK。
  3. **首片标志校验**：`media.rs:1045, 1058-1064, 1176-1217` 检查 ITU-T H.265 §7.3.6.1 `first_slice_segment_in_pic_flag`（VCL NAL 第 2 字节最高位），拦截首片丢失的残帧；`hevc.rs` 不检查。
  4. **共同局限**：流中途丢包均需等 `reorder.len() > 128` 才跳洞，均无流中途墙钟超时机制（仅 `media.rs` 对启动阶段有 `150 ms` 墙钟超时 `flush_expired`）。在静止画面尾包丢包且无后续新包到达时，两者都可能滞留等待新包或心跳触发（对 `iphone-control` 而言，若新订阅者请求关键帧或画面变动，新包会推动跳洞）。

#### 1.3.3 VPS / SPS / PPS 参数集的保存与重发

- **`idevice/display_stream/hevc.rs` 的三处边界缺陷**：
  1. **单参数集误压制补发（`hevc.rs:203-215`）**：收到任意一个参数集（如仅收到 `SPS` 或 `PPS`，缺失 `VPS`）即设 `params_emitted_since_irap = true`，导致随后的 `is_irap(t) && !self.params_emitted_since_irap` 为假，已缓存的其余参数集（如 `VPS`）不会被补发。
  2. **不校验完整性与 SPS 合法性（`hevc.rs:229-238`）**：直接 `[self.vps, self.sps, self.pps].into_iter().flatten()`，即使只有 0/1/2 个参数集或 SPS 损坏，仍照常向输出流写入 IRAP；`has_parameter_sets()` 仅作为外部查询方法，未用于门控输出。
  3. **连续两个关键帧漏补参数集（`hevc.rs:245-247`）**：仅当遇到非 IRAP VCL（P/B 切片）时才将 `params_emitted_since_irap` 复位为 `false`。在静止屏幕连续收到两次 PLI/FIR 补发关键帧（中间没有 P/B 帧）时，第二个仅含 IDR 切片的关键帧不会前置 VPS/SPS/PPS，导致此时接入的新订阅者无法起解。
  - *(正面设计：`hevc.rs:219-228` 通过该标志避免在同一个多切片 IRAP 的各切片之间反复插入参数集造成 H.265 伪 AU 切分。)*
- **`ictl-device/src/media.rs` 的处理**：
  - 以帧为粒度收集完毕后再执行 `prepend_params`（`media.rs:805-817`），滤除帧内可能不完整的 32..=34 NAL，一次性在帧首按 `[VPS, SPS, PPS]` 顺序前置——天然避免多切片 IRAP 切片间插参数集，同时每个关键帧独立验证，连续关键帧均携带完整配置。
  - `params_complete_and_valid`（`media.rs:800-802`）强校验三者齐全且 `hevc_codec(sps).is_some()`（剥离防竞争字节并解析 `profile_tier_level`），与下游 `ictl-daemon/src/screen.rs:636-643` WebCodecs 准入条件严格一致。
  - `abort_current`（`media.rs:961-974`）在弃残帧时仍抢救已见到的参数集；`PendingStartupKey` 记录 `param_ts` 严格按时间戳隔离，防止新分辨率/Profile 关键帧的参数集回溯套到旧暂存帧（`media.rs:361-368, 614-622`）。

#### 1.3.4 首帧关键帧的处理

Apple CoreDevice 屏幕流配置为 `KeyFrameInterval = 0`（`media.rs:10`）：只在流开头自动发一个关键帧，之后全部靠 PLI/FIR 按需请求；且手机按请求补发的关键帧只带 IDR 切片、不带 VPS/SPS/PPS（`media.rs:61`）。因此**首帧关键帧及其参数集在 UDP 乱序下的可解性**直接决定新流和所有后续新订阅者能否起播：

- **`hevc.rs:69-71`**：首包即锁 `next_seq`，若首帧多包乱序（如 `slice2` 早于 `slice1`、`AP(SPS+PPS+slices)` 早于独立 `VPS`、FU 续片早于 FU 首片），先序包到达时因 `seq_less_than(seq, next)` 被直接丢弃，结果既丢参数集又输出不可解首帧。
- **`media.rs` 两级保护**：
  1. **同步前缓冲（`media.rs:312-355`）**：当 `next_seq` 尚未确立，若来包属于中段切片/FU 续片（`payload_starts_mid_picture`）或带 SPS/PPS 但缺 VPS（`payload_has_sps_or_pps_without_vps`），先缓存在 `reorder` 中不锁 `next_seq`，最多等 `STARTUP_KEY_HOLD_WINDOW = 150 ms`（由 50 ms `rctl` 节拍调用 `flush_expired` 兜底）或 128 包；
  2. **同步后首帧暂存（`PendingStartupKey`，`media.rs:220-248, 438-578`）**：若首个 IDR 已收齐但缺完整 `[VPS, SPS, PPS]`，先暂存最多 `STARTUP_KEY_HOLD_PACKETS = 8` 包或 `150 ms`，期间后续 delta / 未配置关键帧按序排队；同时间戳的迟到或后到参数包一到立即补全、发射并 ACK；若期间收到带完整配置的新关键帧则直接覆盖丢弃旧暂存帧；若超时则丢弃不可解关键帧（绝不 ACK）并置 `keyframe_wanted = true` 触发 PLI/FIR。

#### 1.3.5 错误恢复

CoreDevice 屏幕流的 RTCP 反馈要求对每收完一帧回 `frame_ack(our_ssrc, ts)`，并由 `RCTL`（50 ms）和 `PLI/FIR`（限频 300 ms）协同参考帧状态（`media.rs:8-10, 134-184`）。若接收端对残帧或不可解关键帧误发 `frame_ack`，手机硬件编码器会以为接收端已完整持有该参考帧，导致持续花屏。

- **`media.rs`**：所有异常路径（8 MiB 溢帧/溢 FU、孤立 FU 续片、带 marker 的未闭合 FU、无首片残帧、128 包丢包跳洞、缺参数集关键帧、首帧超时/冲突关键帧）统一做到**不广播、不发 `frame_ack`、置位 `keyframe_wanted` 触发 PLI/FIR**。
- **`hevc.rs`**：不感知 `frame_ack` 也不返回错误/丢帧信号，遇到损坏只静默跳过局部字节继续拼接输出，无法驱动闭环恢复。

#### 1.3.6 测试覆盖对比

- **`idevice/display_stream/hevc.rs`（1 个单测，31 行）**：
  - 仅 `gap_skip_preserves_order_across_u16_wraparound`（`hevc.rs:285-315`）：测试单 NAL 跨 `65535 -> 0` 跳洞顺序。
  - **未覆盖**：AP 解包/截断、FU 正常与乱序重组、跨时间戳 FU、参数集缓存与重发、多切片 IRAP、连续关键帧、AUD 边界、首帧乱序、异常输入。
  - *(同目录附带 `rtp.rs` 2 个单测、`rtcp.rs` 7 个单测。)*
- **`ictl-device/src/media.rs`（16 个单测，~730 行）**：
  1. `keyframes_get_the_parameter_sets`（参数集缓存补发、纯 AUD 忽略、无 marker 时间戳切帧）
  2. `unwatched_frames_keep_only_the_parameter_sets`（无订阅者不分配帧且保参数集）
  3. `oversized_frames_are_dropped`（8 MiB 溢帧丢弃、一次性 `take_dropped` 与下一帧恢复）
  4. `codec_string_from_the_phones_sps`（iOS 27.2.1 真实 SPS 防竞争字节解析 → `hvc1.1.6.L150.B0`）
  5. `subscribers_hear_when_the_stream_stops`（`WeakSender` 断流关闭语义）
  6. `hevc_cross_frame_reordering_keeps_frames_and_acks_separate`（跨帧乱序保持 3 帧与 3 ACK 独立）
  7. `hevc_fragment_reordering_emits_frame_and_ack`（FU 尾片早于首片到达重组与 ACK）
  8. `hevc_reordering_and_gap_skip_handle_u16_wraparound`（16 位回绕乱序与跳洞 + `skip_corrupt_ts` + `keyframe_wanted`）
  9. `hevc_lost_first_slice_never_emits_or_acks_partial_frame`（双切片帧丢首片不广播不 ACK）
  10. `hevc_startup_reordered_first_keyframe_never_emits_or_acks_partial_slice`（首帧双切片乱序、首片永久丢失、首帧 FU 乱序）
  11. `hevc_late_startup_parameter_set_packet_still_yields_decodable_keyframes`（首帧迟到参数包在帧中/帧后到达补全首帧及后续 IDR）
  12. `hevc_swapped_standalone_vps_and_sps_pps_ap_reassembles_complete_first_keyframe`（独立 VPS 与 `AP(SPS+PPS+slices)` 颠倒及 VPS 永久丢失恢复）
  13. `hevc_all_130_startup_packet_permutations_yield_decodable_first_keyframe_and_bounded_hold_expires`（4 种打包布局全部 130 种到达排列穷举 + 8 包/150 ms 过期 + 顺序尾参数包）
  14. `hevc_startup_never_applies_newer_keyframe_params_to_older_held_keyframe_or_emits_unconfigured_trailing_keys`（新配置覆盖旧暂存帧、同配置双关键帧与冲突部分参数关键帧 `chain_broken` 隔离）
  15. `hevc_startup_sps_pps_without_vps_expires_and_requests_keyframe_when_stream_stalls`（预缓冲停流 150 ms 过期与恢复）
  16. `ap_nals_handles_complete_empty_and_truncated_packets`（完整/空/截断 AP 在容错与严格模式下的行为）
  - **客观盲区（`media.rs` 尚可补测的 4 个细枝）**：`S=1 && E=1` 单包 FU、FU 累加路径触及 `MAX_FRAME_BYTES`、`marker == true && fu_active` 未闭合 FU 结帧、流中途孤立 FU 续片（`S=0` 且 `!fu_active`）。

### 1.4 HEVC RTP 可选方案

以下 3 个方案供用户决策（不代作决定）：

| 方案 | 概述 | 改动量 | 风险 | 需打新 tag | 真机验证要求 |
|---|---|---|---|---|---|
| **H1：合入 fork** | 将 `VideoPipeline`（帧级重排 + RFC 7798 解包 + 首帧保护 + `hevc_codec`/参数集校验）抽象后迁入 `Derrors/idevice`（保留旧 `HevcDepacketizer` 兼容 `idevice-tools` 或让其底层复用），`ictl-device/src/media.rs` 改为薄封装 | **中高**：`Derrors/idevice` 约 `+750～1,000` 行（含 16 个单测迁移），`ictl-device/src/media.rs` 删约 `1,000` 行；需在 fork 解耦 `ScreenFrame`/`Arc` 与 WebCodecs `hevc_codec` 钩子；更新 `THIRD_PARTY.md` | **中高**：1）`VideoPipeline` 与 `iphone-control` 的 WebCodecs 准入（`hevc_codec`）、`watched` 零拷贝、`rctl` 50 ms 节拍及 150 ms/8 包首帧窗口强耦合，抽入通用库易产生过度泛型或把项目业务语义固化进 fork（增加 D25 维护负担）；2）保留旧 `HevcDepacketizer` 则 fork 内反而存在两套状态机 | **需要**（`Derrors/idevice` 新打 `v0.1.68-8`，须用户批准） | **iPhone（iOS 27+ 原生，USB + Wi-Fi）**：控制台 WebCodecs HEVC 直通、弱网切换、FFmpeg H.264 转码、多浏览器中途订阅关键帧起播、`feed_settle` 60 fps 判稳、`run.py` + `scenarios.py --lock --url` 全回归；**iPad（iOS 17–26 WDA）**：因换了 `idevice` tag，需跑一轮全回归确认无回归 |
| **H2：删掉我们的，改用 `idevice` 现有 `HevcDepacketizer`** | 删除 `media.rs` 中的 `VideoPipeline`，回退为外包 `idevice::HevcDepacketizer` + `Assembler` | **小到中**：`media.rs` 删约 `800` 行并重写外层帧切分与 RTCP 适配；不动 fork | **高（确定性功能与稳定性倒退）**：直接重新引入 `#277` 已修的跨帧乱序合并与 `frame_ack` 错乱、首帧乱序不可解、连续关键帧漏补参数集、单参数集压制补发、跨时间戳 FU 未 `reset_fu()`、`fu_buffer` 无 8 MiB 上限、无丢帧触发 PLI/FIR、顺序热路径额外拷贝与无订阅持续分配；现有 16 个单测中至少 11 个会失败 | **不需要** | 若仍选择此项，须在 iOS 27+ iPhone（USB + Wi-Fi 尤其弱网/乱序场景）重点压测首帧起播、连续切换弱网、画面花屏恢复及 `feed_settle`；但已确认的协议缺陷无法靠真机测试消除 |
| **H3：维持现状** | `ictl-device/src/media.rs` 保留单层帧级 `VideoPipeline`（可选后续在本地补齐 4 个低优先级边界单测）；`idevice/hevc.rs` 不迁入业务管线（未来若 `idevice-tools` 需要可单独小修 `reset_fu()`） | **零**（若顺带在 `media.rs` 补 4 个边界单测约 `+60` 行纯测试代码；不动 fork） | **低**：`VideoPipeline` 已有 16 个单测（含 130 排列穷举）和多轮真机验证；唯一代价是 `Derrors/idevice` 仓库里继续存在一套 316 行、本项目不调用的 `HevcDepacketizer`（链接期 dead-code 消除，不增加发布二进制体积） | **不需要** | **无需**额外真机验证（纯维持现状；若仅补离线单测无需真机） |

---

## 二、DTX 对比：`ictl-ax/src/dtx.rs` vs `idevice/dvt/message.rs`

### 2.1 当前现状与已复用边界

先澄清一个容易误判的事实：**`ictl-ax/src/dtx.rs`（328 行）并不是与 `idevice/dvt/message.rs`（1,051 行）完全平行的重复实现**。`ictl-ax/Cargo.toml` 已经依赖 `idevice`，且 `dtx.rs:11` 已经直接复用了 `idevice::dvt::message::{Aux, AuxValue, Message, MessageHeader, PayloadHeader}`：

- **已复用 `idevice` 的部分**：
  - `dtx::invocation`（`dtx.rs:144-153`）直接调用 `Aux::from_values` + `Message::new(...).serialize()`；
  - `dtx::reply`（`dtx.rs:204-213`）直接调用 `PayloadHeader::return_value()` / `PayloadHeader::new()` + `Message::new(...).serialize()`；
  - `dtx::parse`（`dtx.rs:113`）直接调用 `Aux::from_bytes(...)`；
  - `PROCESS_DATA_FROM_HOST_SELECTOR`（`dtx.rs:130-141`）通过 `Message::new(...).serialize()` 在启动时派生一次常量字节。
- **`dtx.rs` 自留的核心代码（共约 140 行）**：
  1. `Frame` + `read_frame` / `read_frame_within` / `parse`（`dtx.rs:24-126`，约 70 行实现）：原始线缆读帧与切分；
  2. `PROCESS_DATA_FROM_HOST_SELECTOR` + `push_host_data_invocation`（`dtx.rs:130-201`，约 70 行实现，PR-4D-3 `#356` 新增）：面向 64 并发流水线走树的预编码批量零分配直写。

> **与 `RemoteServerClient` 的边界说明**：`ictl-ax/src/session.rs` 实现的是 `remoteAXService` 专用协议（握手应答 `hostAPIVersion = 7`、对任意 `expects_reply` 帧先回 DTX ACK、未订阅推送经顶层 bplist 零解码快跳过、64 并发滑动窗口合并单次 `write_all`、统一走树预算与写超时会话抛弃、`ictl-ax/src/archive.rs` 解析自定义 `AXMT*` 类与整数键字典）。`idevice` 的高层 `RemoteServerClient`（`dvt/remote_server.rs`）面向 `dtservicehub`/`XCUITest` 多通道与通用 plist 回调，既无 `pub` 级的 incoming handler，也不支持上述零解码快跳过与 64 路合并写；因此以下对比严格聚焦帧编解码层 `ictl-ax/src/dtx.rs` vs `idevice/dvt/message.rs`。

### 2.2 逐项差异对比总表

| 维度 | `ictl-ax/src/dtx.rs` | `idevice/src/services/dvt/message.rs` |
|---|---|---|
| **线格式定义（32 B `MessageHeader` + 16 B `PayloadHeader`）** | 完全一致（均小端，均验 `magic == 0x1F3D_5B79`，均未校验 `header_len == 32`） | 完全一致（`message.rs:74-114, 649-674`） |
| **短体（`< 16 B`）与长度越界校验** | 宽松：`< 16 B` 返回空 `Frame`；`total` / `aux_len` 做 `.min(...)` 钳位（`dtx.rs:105-111`） | 严格：`< 16 B` 报 `NotEnoughBytes`；`total_length < aux_length`、`aux_end`/`data_end` 越界均报错误（`message.rs:702-751`） |
| **分片上限与递增读取** | 总长上限 `64 MiB`、最多 `4096` 片；`take(len).read_to_end()` 递增读；`fragments > 1 && fragment == 0` 仅读头跳过体；均不支持跨消息交错分片与发包分片（`dtx.rs:53-99`） | 总长上限 `64 MiB`、最多 `4096` 片；`read_exact_growing`（预留上限 `64 KiB`）递增读；`fragment_count > 1 && fragment_id == 0` 仅读头跳过体；同不支持交错分片与发包分片（`message.rs:627-700`） |
| **分片元数据校验** | 不校验 `fragments == 0` 或 `fragment >= fragments`，用 `u32::from(fragment) + 1 >= u32::from(fragments)` 结束循环（`dtx.rs:95-98`） | 严格拒绝 `fragment_count == 0 \|\| fragment_id >= fragment_count`，以 `fragment_id == fragment_count - 1` 结束（`message.rs:675-699`） |
| **`aux` 解码** | 直接复用 `idevice::Aux::from_bytes`，再过滤仅保留 `AuxValue::Array(Vec<u8>)`；解码失败静默置空（`dtx.rs:112-123`） | 实现 Legacy（16 B `AuxHeader`）+ Modern（`0xF0` `PrimitiveDictionary`）双格式与 7 种 `AuxValue` + 防 OOM 边界校验；失败记 `debug!` 置 `aux: None`（`message.rs:176-344, 717-735`）。**两者共同问题**：`Aux::from_bytes(Vec<u8>)` 按值接收导致 `aux_slice.to_vec()` 多拷一次 |
| **`aux` 编码** | `invocation` 复用 `Aux::serialize`；`push_host_data_invocation` 内联写出逐字节等价的 Legacy `AuxHeader` + 单 `Array`（零中间分配，`dtx.rs:190-198`） | `Aux::serialize(&self) -> Vec<u8>` 支持全部 7 种 `AuxValue`（含 `PrimitiveDictionary`），每次分配 2 个 `Vec`（`message.rs:362-423`） |
| **`raw-channel` 支持（通道符号约定）** | **保留原始线缆 `channel`**（`word(24) as i32`），`reply` 原样写回 `to.channel`（`dtx.rs:97, 207`） | **无 raw-channel 读路径**：`Message::from_reader` 在偶数 `conversation_index` 硬编码 `wire_channel.wrapping_neg()`（`message.rs:657-666`）；`MessageHeader::serialize` 原样写 `channel`；`pub(crate) build_raw_reply` 在奇数 `conversation_index` 取 `-channel`（`message.rs:868-872`） |
| **Payload `data` 解码策略** | 保留原始 `data: Vec<u8>`，**绝不跑 `ns_keyed_archive`**；仅按需调用 `archive::decode_root_string` 读 selector（`dtx.rs:38-43, 124`） | **每帧无条件执行 `ns_keyed_archive::decode::from_bytes`** 且同时拷贝 `raw_data: Option<Vec<u8>>`（失败降级为 `data: None` 保留 `raw_data`，`message.rs:752-772`） |
| **热路径批量序列化** | `push_host_data_invocation(&mut out, id, arg)`：复用 `LazyLock` 预编码 `"processDataFromHost:"` selector，直接追加进调用方 `write_buf` 供 64 并发合并 `write_all`（`dtx.rs:130-201`） | 仅 `Message::serialize(&self) -> Vec<u8>`（每帧重新 `ns_keyed_archive::encode_to_bytes` + 5 次 `Vec` 分配）；无 `serialize_into(&mut Vec<u8>)`，无公开 raw-payload 序列化（`build_raw_reply` 为 `pub(crate)`） |
| **回复会话号回绕** | `to.conversation.wrapping_add(1)`（已测 `u32::MAX -> 0`，`dtx.rs:207, 284-286`） | 无公开 `reply` 助手；`pub(crate) build_raw_reply` 使用未检查 `incoming_conversation_index + 1`（`message.rs:866`） |
| **返回错误类型** | `std::io::Result<Frame>`（直接 `?` 转 `AxError::Io`） | `Result<Message, IdeviceError>` |
| **单元测试覆盖** | **6 个单测**（+ `session.rs` 19 个关联会话单测） | **5 个单测 + 1 个 doctest**（+ `remote_server.rs` 4 个关联单测） |

### 2.3 分项深度分析

#### 2.3.1 帧格式与校验严格度

- **校验对比**：在 `PayloadHeader` 解析上，`idevice/dvt/message.rs:702-751` 明显比 `ictl-ax/src/dtx.rs:102-126` 更严格——拒绝 `< 16` 字节短体、`total_length < aux_length` 以及 `aux_length`/`total_length` 超过报文总长的情况，而 `dtx.rs` 通过 `if p.len() < 16 { return f }` 与 `.min(...)` 静默截断。对于真实 iOS 27 `remoteAXService` 流量，合法 ACK 与调用均带有完整 16 字节 `PayloadHeader`，严格校验有助于在帧损坏时立刻察觉并重建会话。
- **Payload 解码开销**：`dvt/message.rs:752-772` 虽然在 F2 中已放宽为解码失败不报错、保留 `raw_data`，但对每一个非空 `data_slice` 依然会先 `to_vec()` 存 `raw_data`，再完整跑一遍 `ns_keyed_archive::decode::from_bytes(data_slice)`。对于 `ictl-ax`：
  - `session.rs:499-528`（PR-4D-3 `#356`）专门优化了“无订阅者/有等待者时跳过未订阅推送的全量解码”，仅做顶层 bplist 探测；如果读帧底层强行对每帧跑 `ns_keyed_archive`，会增加无意义的 CPU 与堆分配；
  - `ictl-ax/src/archive.rs:4-5` 说明 `ns-keyed-archive` 无法解析 `remoteAXService` 的自定义 ObjC 类且会把整数键字典转为字符串键，因此 `Message.data` 对复杂响应无用。

#### 2.3.2 分片细节差异

- 两边在核心安全边界上已完全对齐：**64 MiB 总长上限**、**4096 分片上限**、**递增分配防伪造大长度 OOM**、`fragment_count > 1 && fragment_id == 0` 跳过头片长度。
- 细微差别在异常片号处理：`dvt/message.rs:675-680` 拒绝 `fragment_count == 0 || fragment_id >= fragment_count`；`dtx.rs:96` 允许这些非法组合并提前退出。需要留意的是，`dtx.rs:281` 的单测 `odd_fragment_counts_end_and_counters_dont_overflow` 构造的夹具是 `fragment(u16::MAX, u16::MAX, &[])`——按 0-based `fragment_id < fragment_count` 定义这是非法的（合法最大 65535 片的末片应为 `fragment(u16::MAX - 1, u16::MAX, &[])`），若未来切向严格校验需同步修正该测试夹具。

#### 2.3.3 `aux` 编解码与隐藏拷贝

- `dtx.rs` 在解码与通用编码路径已经直接复用 `idevice::dvt::message::Aux`，完整继承了 Legacy + Modern（`0xF0` `PrimitiveDictionary`）双格式与防 OOM 边界校验。
- 两边共同存在的一处可优化点：`Aux::from_bytes(bytes: Vec<u8>)` 按值接收 `Vec<u8>`，迫使 `dtx.rs:113` 和 `dvt/message.rs:721` 先 `aux_slice.to_vec()` 整块拷贝一次，而内部 `read_exact_vec` 解析 `AuxValue::Array` 时再拷贝第二次。对于 `remoteAXService` 动辄数百 KB–数 MB 的树响应或推送，多了一次整块内存分配与复制；如果 `Aux` 额外提供 `from_slice(&[u8])` 即可直接消除第一层拷贝。

#### 2.3.4 `raw-channel` 支持（核心结构差异）

`idevice/dvt/message.rs:657-666` 将 `RemoteServerClient` 的多通道方向约定硬编码进了底层反序列化函数：

```rust
let wire_channel = i32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
let conversation_index = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
if conversation_index.is_multiple_of(2) {
    wire_channel.wrapping_neg()
} else {
    wire_channel
}
```

而在写路径上：
- `MessageHeader::serialize()`（`message.rs:554-567`）原样写出 `self.channel`；
- `pub(crate) Message::build_raw_reply()`（`message.rs:868-872`）在 `conversation_index % 2 == 1` 时又执行 `-channel` 还原。

这导致 **`Message::from_reader` 与 `Message::serialize` 本身不对称**：将一个 `channel = 42, conversation_index = 0` 的 `Message` 序列化后再喂给 `Message::from_reader`，读回的 `message_header.channel` 会变成 **`-42`**（这也是 `message.rs:33-58` doctest 故意只断言 `deserialized.data` 而不检查 `channel` 的原因）。

对 `ictl-ax` 而言：
- `dtx.rs:97, 207` 契约要求原样保留线缆 `channel` 并原样回显（由单测 `a_reply_carries_return_value_or_ack_type` 在 `channel = 2` 钉死）；
- 尽管 `remoteAXService` 实机当前所有消息都跑在全局通道 `0`（`-0 == 0` 碰巧等价），但直接改用 `Message::from_reader` 意味着 `dtx.rs` 对任何非 0 通道帧都会符号反转，且失去与 `MessageHeader::serialize` 对称的原始帧契约。

#### 2.3.5 我们依赖、而 `idevice/dvt/message.rs` 当前缺少的部分

汇总 `ictl-ax` 实际依赖但 `idevice/dvt/message.rs` 尚未公开提供的 5 项能力：

1. **不翻通道符号的原始读帧入口**：保留线缆原始 `i32` `channel`，不执行 `conversation_index % 2 == 0` 取反；
2. **跳过 `ns_keyed_archive::decode` 的原始读帧模式**：只切分 `MessageHeader`、`PayloadHeader`、`aux` 与原始 `data: Vec<u8>`，不消耗 CPU/内存对每帧执行无效的 `ns_keyed_archive` 全量解析；
3. **接受预编码负载并直接追加到目标缓冲区的批量序列化接口**：对应 `dtx::push_host_data_invocation(&mut write_buf, id, arg)`，供 64 并发流水线把多帧合并写入同一 `Vec<u8>` 一次 `write_all` 发出，避免每帧 5 次 `Vec` 分配与每请求重编码常量 selector `"processDataFromHost:"`；
4. **溢出安全的原始通道回复构造**：`conversation.wrapping_add(1)` + 原样写出 `channel`（`idevice` 仅有的 `build_raw_reply` 是 `pub(crate)`、非 wrapping 且带符号翻转）；
5. **（可选性能项）`Aux::from_slice(&[u8])`**：消除读帧时 `aux_slice.to_vec()` 的多余整块拷贝。

#### 2.3.6 测试覆盖对比

- **`ictl-ax/src/dtx.rs`（6 个单测）**：`an_invocation_reads_back`、`a_reply_carries_return_value_or_ack_type`（含非 0 通道 `channel = 2`）、`the_whole_message_is_limited_not_each_fragment`、`odd_fragment_counts_end_and_counters_dont_overflow`（含 `> 4096` 空片拒收与 `u32::MAX` 会话号回绕）、`replies_answer_the_conversation`、`preencoded_process_data_from_host_matches_generic_invocation_byte_for_byte`（含多帧批量拼接读回）。外加 `ictl-ax/src/session.rs` 19 个端到端会话单测覆盖握手、64 并发走树、推送快跳过与超时抛弃。
  - *盲区*：`dtx.rs` 未测试 `fragment_count == 0`、`< 16 B` 畸形体与 `total_length < aux_length`。
- **`idevice/src/services/dvt/message.rs`（5 个单测 + 1 个 doctest）**：`dvt_from_reader_rejects_malformed_headers_without_panicking`（`fragment_count == 0`、`< 16 B`、`total < aux`、2 GiB legacy aux、`u64::MAX` modern aux）、`payload_header_return_value_and_with_msg_type_serialize_type_byte`、`dvt_from_reader_preserves_raw_data_when_ns_keyed_archive_decode_fails`、`dvt_from_reader_rejects_bad_magic_and_enforces_total_limit_incrementally`、`dvt_from_reader_survives_unknown_aux_type_on_well_framed_message`。外加 `remote_server.rs` 4 个关联单测。
  - *盲区*：`dvt/message.rs` 未测试通道符号翻转往返、`> MAX_DVT_FRAGMENTS` 超限与 `u32::MAX` 会话号回绕。

### 2.4 DTX 可选方案

以下 3 个方案供用户决策（不代作决定）：

| 方案 | 概述 | 改动量 | 风险 | 需打新 tag | 真机验证要求 |
|---|---|---|---|---|---|
| **D1：合入 fork（新增原始帧 API）** | 在 `Derrors/idevice` 的 `dvt/message.rs` 抽取共享分片读取与 `PayloadHeader` 边界校验，新增 `RawFrame`/`Message::from_reader_raw`（不翻通道符号、不跑 `ns_keyed_archive`）、`Aux::from_slice(&[u8])`（去多余拷贝）及 `serialize_raw_into(&mut Vec<u8>, ...)`（供批量直写复用），同时完全保留 `Message::from_reader` 现有语义；`ictl-ax/src/dtx.rs` 退化为 ~70 行极薄适配层 | **中小**：`Derrors/idevice` 约 `+120～180` 行及 4–5 个新单测；`ictl-ax/src/dtx.rs` 精简约 `100～130` 行并修正 `fragment(u16::MAX, u16::MAX, &[])` 非法单测夹具；更新 `THIRD_PARTY.md` | **低到中**：1）`dtx.rs` 的 `< 16 B` / `total_length` 校验会收紧为严格模式，需真机确认 `remoteAXService` 所有真实帧均符合严格头边界；2）给 `Derrors/idevice` 新增一组公开原始帧 API，略微增加 fork 维护面；3）性能上借助 `Aux::from_slice` 反而消除一次大推送 aux 拷贝 | **需要**（`Derrors/idevice` 新打 `v0.1.68-8`，须用户批准） | **iPhone（iOS 27+ 原生，USB + Wi-Fi）**：`run.py` + `scenarios.py --lock --url` 全回归，重点验证 `remoteAXService` 握手、64 并发大树遍历（含多分片响应）、未订阅推送快跳过、`axauditd` 超时重连与延迟基准；**iPad（iOS 17–26 WDA）**：验证 `RemoteServerClient`（DVT `process_control`/`deviceinfo`）无回归 |
| **D2：删掉我们的，直接改用 `idevice` 现有 `Message::from_reader` + `Message::serialize`** | 删除 `dtx.rs` 的 `read_frame_within` 与 `push_host_data_invocation`，直接用现有 `Message::from_reader` 与 `Message::serialize` | **小**：`ictl-ax/src/dtx.rs` 删约 `170` 行；不动 fork | **中高（契约与性能双重倒退）**：1）`Message::from_reader` 偶数 `conversation_index` 翻转通道号，破坏 `a_reply_carries_return_value_or_ack_type`（`channel = 2`）及非 0 通道对称性（仅因 `remoteAXService` 目前碰巧全用通道 0 才未暴露）；2）每帧无条件跑 `ns_keyed_archive::decode` + 拷贝 `raw_data`，削弱 PR-4D-3 `#356` 未订阅推送零解码快跳过收益；3）失去 `push_host_data_invocation` 预编码与复用缓冲合并写，单次 400 元素走树多出 400 次 selector plist 编码与 ~2,000 次 `Vec` 分配 | **不需要** | **iPhone（iOS 27+ 原生，USB + Wi-Fi）**：`run.py` + `scenarios.py --lock --url` + `compare.py` 基准对比，实测走树耗时与 CPU 退化幅度，确认无真实帧被严格校验拒绝 |
| **D3：维持现状（可选本地小补严格校验）** | `ictl-ax/src/dtx.rs` 维持现有“复用 `idevice` 的 `Aux`/`Message::serialize` + 保留本地 ~140 行原始读帧与热路径批量直写”；可选顺带在 `dtx.rs` 本地补上 `fragment_count == 0 \|\| fragment_id >= fragment_count` 与 `total_length < aux_length` 严格校验（约 15 行） | **零**（纯维持现状）或 **极小**（仅本地补严格校验约 `+15` 行、修改 1 处非法测试夹具；不动 fork） | **低**：`dtx.rs` 已复用 `idevice` 绝大部分类型，实际重复仅 ~40 行分片循环与 ~45 行预编码头写入（且后者有逐字节等价单测防漂移）；不扩大 fork 维护面、不发新 tag。代价是分片循环存在小范围双份维护，且 `Aux::from_bytes(Vec<u8>)` 的多余一次拷贝保留 | **不需要** | 纯维持现状：**无需**额外真机验证；若本地补严格帧校验：建议在 **iPhone（iOS 27+ 原生）** 跑一轮 `run.py` 确认真机流量零误拒 |

---

## 三、决策汇总对照（供拍板）

| 议题 | 方案 | 动 fork | 需打新 tag | 改动量 | 核心利弊摘要 | 真机验证范围 |
|---|---|---|---|---|---|---|
| **HEVC RTP** | **H1 合入 fork** | 是 | 是（`idevice`） | 中高 | 统一为单份实现，但 `VideoPipeline` 强绑定 `iphone-control` 的 WebCodecs / `watched` / `rctl` 语义，易污染 fork 抽象 | iPhone（USB+Wi-Fi 控制台 HEVC/H.264/弱网/`feed_settle` + 全回归）+ iPad 回归 |
| **HEVC RTP** | **H2 删掉改用 `idevice`** | 否 | 否 | 小到中 | 减少代码，但**直接倒退**回 `#277` 前的跨帧/ACK 错乱、首帧乱序不可解、跨时间戳 FU 拼接、连续关键帧漏参数集与无上限内存风险 | iPhone（USB+Wi-Fi 乱序/弱网压测），但已知缺陷仍存在 |
| **HEVC RTP** | **H3 维持现状** | 否 | 否 | 零（可选补 4 个边界单测） | 保持已充分验证的帧级闭环管线与 16 个回归单测，不发 tag；仅 fork 中留存未调用的 316 行 `HevcDepacketizer` | 无需 |
| **DTX** | **D1 合入 fork（新原始帧 API）** | 是 | 是（`idevice`） | 中小 | 消除分片循环双份维护、补齐 `raw-channel` 与 `Aux::from_slice` 零多余拷贝、保留批量直写性能；需维护 fork 新公开 API | iPhone（USB+Wi-Fi 原生全回归）+ iPad（DVT 回归） |
| **DTX** | **D2 删掉改用 `idevice` 现有 API** | 否 | 否 | 小 | 精简 ~170 行，但引入通道符号不对称（依赖当前只用通道 0）并回退 PR-4D-3 零解码快跳过与预编码批量写性能 | iPhone（USB+Wi-Fi 全回归 + `compare.py` 延迟对照） |
| **DTX** | **D3 维持现状（可选本地补严格校验）** | 否 | 否 | 零（或极小 ~15 行） | `dtx.rs` 已复用 `idevice` 核心类型，自留代码仅 ~140 行且热路径有逐字节单测钉死，不动 fork 不发 tag；小范围分片循环仍双份存在 | 纯维持无需；若本地补严格校验则在 iPhone 跑一轮 `run.py` |

> **与阶段 5B 其余两项的衔接说明**：
> - 若用户在 HEVC RTP 或 DTX 中任选 **H1 / D1**（涉及修改 `Derrors/idevice` 并新打 `v0.1.68-8`），两项可合并在同一 fork tag 中一次发布并做一次双机全量回归；
> - 若用户均选择 **H3 / D3**（不动 fork），则阶段 5B 无需为协议整合发任何新 fork tag，后续只需推进 `LockdownClient::start_service_stream` 热连接复用接线（直接复用 `v0.1.68-6` 已有接口）与 Wi-Fi MTU 真机实验。

---

## 四、用户决定（2026-12-11）

两项协议整合均**不动 fork、不打新 tag**：

- **HEVC RTP**：采用 **H3（维持现状）**——`ictl-device/src/media.rs` 的单层帧级 `VideoPipeline` 已覆盖 RFC 7798、首帧保护与 RTCP 闭环且经多轮真机验证，无需为项目专属视频语义扩大 `Derrors/idevice` 分叉面，仅在本地补齐 1.3.6 节列出的 4 个边界单测（不改生产代码）。
- **DTX**：采用 **D3（维持现状 + 本地补严格帧校验）**——`ictl-ax/src/dtx.rs` 已复用 `idevice` 核心类型且自留代码仅约 140 行，仅在本地补齐 `< 16 B` 负载头、`total_length < aux_length`、`total_length` 越界、`fragment_count == 0`、`fragment_id >= fragment_count` 的严格校验与单测，并修正 `fragment(u16::MAX, u16::MAX, &[])` 非法测试夹具。
- **阶段 5B 其余两项（均已落地并完成真机验证）**：热 lockdown 会话复用已合入（#366，并在后续拆分为热 `StartService` RPC + 锁外服务端口/TLS 两阶段）并在 iPhone/iPad（USB 与纯 Wi-Fi）通过回归；Wi-Fi MTU 实验（2026-12-11，iPhone16,2 纯 Wi-Fi 对照 `1280`/`4096`/`8192`/`16000` + 逆序 `1280`）确认高 MTU 对整体操作耗时/AX/HEVC 无实质收益，维持默认 `1280`（详见 [wifi.md](../wifi.md#85-阶段-5a--5b-无线链路与会话复用演进2026-12)）。
