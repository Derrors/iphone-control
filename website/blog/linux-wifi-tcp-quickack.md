---
title: "追查 Rust 用户态隧道里的 50 ms 无线延迟底噪：当 iOS Nagle 撞上 Linux 40 ms 延迟 ACK"
description: "不依赖 tcpdump，在 Rust 用户态 TCP-over-TLS 隧道里逐字节定位 iOS Nagle 与 Linux 40 ms 延迟 ACK 死锁，用一次性的 TCP_QUICKACK 将无线查询 P50 从 52.4 ms 降到 10.1 ms，并验证 macOS 为何不受影响。"
---

# 追查 Rust 用户态隧道里的 50 ms 无线延迟底噪：当 iOS Nagle 撞上 Linux 40 ms 延迟 ACK

在给 [iphone-control](https://github.com/Derrors/iphone-control)（一个在 Linux 与 macOS 上免 Xcode、免越狱控制真实 iPhone / iPad 的单二进制 Rust 守护进程）补齐 Linux Wi-Fi 无线控制时，我撞上了一个非常顽固的延迟底噪。

我的局域网里，有线 Linux 宿主机到 iPhone 的 Wi-Fi 往返时延（RTT）只有 ~2.9 ms；走 USB 时，经 iOS 17+ CoreDevice 隧道发一次查询只需要 1.0–2.9 ms。但切到 Wi-Fi 后，隧道里完全相同的热查请求，P50 却死死卡在 **52–57 ms**——接近网络 RTT 的 18 倍。

更反常的是：早先的基准测试里，我把隧道查询和隧道外直连 `lockdownd` 的查询**交替**着跑，当时隧道外 `lockdownd` 只要 **6.5 ms**；可一旦把隧道外 `lockdownd` 改成**连续背靠背**单独跑，它的 P50 也立刻飙到了 **48.6 ms**。

这篇文章记录了如何在没有 `tcpdump` 的前提下把停顿定位到单条 TLS 记录与具体字节数、用 10 行 Linux 专属 Rust 代码（`TCP_QUICKACK`）把隧道 P50 从 52.4 ms 压到 **10.1 ms**，以及为什么 macOS 真机实测并不存在这个问题。

## 协议栈：套在 TLS 里的 TCP，再套在外层 TCP 里

从 iOS 17 起，苹果把开发者和 CoreDevice 服务（无障碍树、HID 触控/按键、截屏、应用启停等）收进了加密的用户态 IPv6 隧道：

```text
应用层协议（plist / RemoteXPC / DTX）
  └── 内层 IPv6 + TCP（jktcp，纯 Rust 用户态 TCP 栈）
        └── TLS 1.2（CoreDeviceProxy 走 rustls，RemotePairing 走 TLS-PSK）
              └── 外层 TCP（Linux 内核 TcpStream 经 Wi-Fi 传输）
```

走 USB 时，外层传输是 `usbmuxd` 的 Unix 域套接字加 USB bulk 传输，根本不经过内核 TCP 栈，所以稳定在 1.0–2.9 ms。走 Wi-Fi 时，外层则是一条指向手机的普通 `tokio::net::TcpStream`。

外层 socket 已经开了 `TCP_NODELAY`，我们维护的 `jktcp` fork 也没实现 Nagle 或延迟 ACK 定时器、每次非空写入都会立即刷出。那每次请求凭空多出来的 40 多毫秒到底耗在了哪一层？

## 不用 `tcpdump`，把追踪直接写进 `AsyncRead` / `AsyncWrite`

测试机上没装 `tcpdump`，而且我本来就想看精确的用户态读写事件边界。在 Rust 里，给外层 `TcpStream` 包一层薄的 `AsyncRead` / `AsyncWrite` 探针只需要二十行代码：在每次 `poll_write` 与 `poll_read` 上记下微秒级时间戳和字节数，再用 `getsockopt(IPPROTO_TCP, TCP_INFO)` 直接从内核读出当前连接的 `tcpi_rtt` 与 `tcpi_ato`（延迟 ACK 超时）。

在 iPhone（iOS 27.2.1）的 `CoreDeviceProxy` Wi-Fi 隧道上连续跑 20 次 `LockdownClient::get_value("PasswordProtected")`，内核报告 `tcpi_rtt = 2.80–2.97 ms`、`tcpi_ato = 40.00 ms`，而单次耗时 51.50 ms 的外层 socket 事件序列长这样：

```text
W(416B @  0.10 ms)  主机发出 1 条 TLS 记录：内层 IPv6+TCP PSH（完整 GetValue plist 请求）
R( 89B @  3.46 ms)  手机回发 1 条 TLS 记录：
                    60B 内层 IPv6+TCP 纯 ACK + 29B TLS 1.2 AEAD 开销 = 89B
                    ──►【+44.88 ms 停顿】
R( 93B @ 48.34 ms)  手机吐出：60B IPv6+TCP + 4B plist 长度前缀 + 29B TLS = 93B
W( 89B @ 48.38 ms)  主机 jktcp 在 0.04 ms 后回发内层纯 ACK（89B）
R(404B @ 51.42 ms)  手机送达正文：60B IPv6+TCP + 315B plist XML 正文 + 29B TLS = 404B
W( 89B @ 51.46 ms)  主机 jktcp 回发内层纯 ACK（89B）
```

每一个字节都对得严丝合缝，真凶一目了然。

## 死锁拆解

这是一场教科书级别的 **Nagle × 延迟 ACK 死锁**，又被双层 TCP 封装精准放大：

1. **iOS 服务端开着 Nagle，且把小响应拆成多次写。** 隧道内，手机先发出一条 `60 B` 的内层 TCP 纯 ACK（加上 TLS 1.2 AEAD 封装共 `89 B`），接着再单独写 `4 B` 的 plist 长度前缀（`93 B`），最后写 `315 B` 的 XML 正文（`404 B`）。隧道外 `lockdownd` 也是同款拆分：先写 `33 B`（`4 B` 长度头 + `29 B` TLS），再写 `344 B` 正文。
2. **Linux 进入了 ping-pong 延迟 ACK 模式（`TCP_ATO_MIN = 40 ms`）。** 主机读到 `R(89B)` 时，Linux 内核把外层 TCP ACK 扣住最多 40 ms，指望主机马上回写数据顺带捎带确认。
3. **两边互相干等。** 因为 `R(89B)` 只是一条内层 TCP 纯 ACK，`jktcp` 按 TCP 协议绝不能给纯 ACK 再回 ACK，于是外层没有任何写入；而手机侧外层 `CoreDeviceProxy` 开着 Nagle，前一条小包（`89 B`）还没收到确认，便死扣着下一条 `93 B` 长度头不发，直到 Linux 的 40 ms 延迟 ACK 定时器超时。

另外两个谜团也瞬间水落石出：

- **为什么 `R(93B) → R(404B)` 没有卡第二次 40 ms？** 因为 `R(93B)` 带着 4 字节内层负载，主机 `jktcp` 在 **0.04 ms** 内就写回了一条内层纯 ACK `W(89B)`。这次外层写操作顺带 **捎带确认（piggyback）了外层 `R(93B)`**，立刻解开了手机侧 Nagle，于是 `R(404B)` 隔了一个 RTT（3.04 ms）就到了。
- **为什么先前“交替查”隧道外 `lockdownd` 只要 6.5 ms，改成“背靠背”就飙到 48.6 ms？** 与 ~54 ms 的隧道查询交替跑时，两次 `lockdownd` 请求之间天然隔着超过 40 ms 的空闲期，上一次响应的延迟 ACK 早就超时发完，Linux 没有被锁在 ping-pong 模式里；改成连续背靠背查询（间隔 < 40 ms）后立刻进入 ping-pong 模式，在 `R(33B)` 与 `R(344B)` 之间卡满 44.35 ms。而在隧道里，`jktcp` 在每次请求末尾 0.04 ms 回写的 `W(89B)` 会把外层连接直接钉死在 ping-pong 模式，哪怕孤立查一次也必中 40 ms 停顿。

iOS 27 的另一条隧道 `RemotePairing`（TLS 1.2 `PSK-AES256-CBC-SHA384`，16 字节块对齐）复现了完全一样的卡顿：`W(469B)` → `R(133B)` → **+44.01 ms** → `R(149B)` → `W(133B)` → `R(453B)`。

## 修复：Linux 每次非空读后重设 `TCP_QUICKACK`

我们控制不了苹果 `CoreDeviceProxy` 和 `lockdownd` 的 Nagle 开关，改 `jktcp` 也无济于事（卡顿发生在内核外层 TCP），唯一可控的一侧就是 Linux 接收端的 `TCP_QUICKACK`。

Linux 上有一个很关键的坑：**`TCP_QUICKACK` 不是持久开关，而是一次性的。** 只在 `connect()` 后设一次没有用，内核在后续收发包过程中会自动把它清掉。想阻止 Linux 滑回延迟 ACK ping-pong 模式，必须在每次非空读取完成后重新设置一次。

在我们维护的 `idevice` fork（[`Derrors/idevice#14`](https://github.com/Derrors/idevice/pull/14)）里，所有无线外层连接都经过 `TrackedSocket`。完整修复就是 `AsyncRead::poll_read` 里的这几行：

```rust
fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    #[cfg(target_os = "linux")]
    {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.stream).poll_read(cx, buf);
        if matches!(res, Poll::Ready(Ok(())))
            && buf.filled().len() > before
            && let Err(err) = socket2::SockRef::from(&self.stream).set_tcp_quickack(true)
        {
            tracing::trace!("failed to re-arm TCP_QUICKACK on wireless socket: {err}");
        }
        res
    }

    #[cfg(not(target_os = "linux"))]
    {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}
```

判断 `buf.filled().len() > before` 可以避开 `Poll::Pending`、错误以及 0 字节 EOF 读。我们还可以在 Linux 本机回环上不接真机直接写回归单测验证内核标志位：

```rust
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tracked_socket_rearms_tcp_quickack_after_non_empty_read() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (client, (mut server, _)) = tokio::try_join!(
        tokio::net::TcpStream::connect(addr),
        listener.accept(),
    ).unwrap();
    let mut tracked = TrackedSocket::new(client);

    // 显式置入延迟 ACK 模式；单靠收到数据不应提前打开 quickack。
    socket2::SockRef::from(&tracked.stream).set_tcp_quickack(false).unwrap();
    server.write_all(b"hello").await.unwrap();
    tracked.stream.readable().await.unwrap();
    assert!(!socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());

    // 非空读后应重设 TCP_QUICKACK。
    let mut buf = [0u8; 16];
    assert_eq!(tracked.read(&mut buf).await.unwrap(), 5);
    assert!(socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());

    // 0 字节 EOF 读不应重设 TCP_QUICKACK。
    socket2::SockRef::from(&tracked.stream).set_tcp_quickack(false).unwrap();
    drop(server);
    assert_eq!(tracked.read(&mut buf).await.unwrap(), 0);
    assert!(!socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());
}
```

## 实测对比：回归纯 RTT 物理极限

加上每次非空读后重设 `TCP_QUICKACK`，单次隧道查询的逐包耗时直接从 51.50 ms 塌缩到 **9.72 ms**：

```text
W(416B @ 0.05 ms) -> R( 89B @ 3.72 ms)  [重设 TCP_QUICKACK -> 立即回外层 ACK]
                  -> R( 93B @ 5.64 ms)  [+1.92 ms，不再是 +44.88 ms]
                  -> W( 89B @ 5.65 ms)
                  -> R(404B @ 9.66 ms) -> W(89B @ 9.67 ms)
```

Linux 有线宿主机分别对 iPhone（iOS 27.2.1）和 iPad（iPadOS 26.7.3）各连续查询 20 次（先预热 2 次）的完整对比：

| 链路（Linux 有线主机 → Wi-Fi 设备） | `quickack=false` P50（min / max） | `quickack=true` P50（min / max） | 降幅 |
|---|---:|---:|---:|
| iPhone 隧道外直连 `lockdownd`（62078） | 48.65 ms（47.15 / 51.44） | **6.54 ms**（6.25 / 9.80） | -42.11 ms（7.4×） |
| iPhone CoreDeviceProxy 隧道（`rustls` + `jktcp`） | 52.39 ms（50.84 / 57.11） | **10.13 ms**（9.52 / 14.64） | -42.26 ms（5.2×） |
| iPhone RemotePairing 隧道（`TLS-PSK` + `jktcp`） | 54.07 ms（51.14 / 58.23） | **10.49 ms**（9.52 / 11.20） | -43.58 ms（5.2×） |
| iPad 隧道外直连 `lockdownd` | 52.20 ms（47.88 / 56.62） | **6.51 ms**（5.20 / 15.07） | -45.69 ms（8.0×） |
| iPad CoreDeviceProxy 隧道 | 56.65 ms（52.69 / 61.02） | **11.67 ms**（10.02 / 13.62） | -44.98 ms（4.9×） |

修复之后，隧道外直连（~6.5 ms）与隧道内（~10.1 ms）剩下的 ~3.5 ms 差距严丝合缝地对应网络物理规律：

- **隧道外直连 = 2 个 Wi-Fi RTT**：请求 → `33 B` 长度头 → 外层立即 ACK → `344 B` 正文（~6.5 ms）。
- **隧道内查询 = 3 个 Wi-Fi RTT**：请求 → `89 B` 内层纯 ACK → 外层立即 ACK → `93 B` 长度头 → `89 B` 内层 ACK（解开手机内层 Nagle）→ `404 B` 正文（~10.1 ms）。

多出来的 ~3.5 ms 恰好是 1 个 Wi-Fi RTT，属于双层 TCP 语义的固有开销，已没有任何人为定时器停顿。

## macOS 呢？（以及 `awdl0` 带来的假线索）

macOS 没有 `TCP_QUICKACK`（有 `TCP_SENDMOREACKS`，且 XNU 默认 `net.inet.tcp.delayed_ack = 3`，采用自适应流式检测）。在盲目往 macOS 移植任何补丁前，我们在 macOS（Darwin 27.2.0，经 Wi-Fi 接入路由器，两跳无线 ICMP RTT 基线 ~7.1 ms）上对两台真机各跑了 `n = 30` 复测：

- **完全不存在延迟 ACK 死锁。** 隧道内关键区间 `R(89B) → R(93B)` 的 P50 在 iPhone 上是 **6.30 ms**、iPad 上是 **7.11 ms**——恰好 1.0× Wi-Fi RTT，0 ms 延迟 ACK 停顿。开启 `TCP_SENDMOREACKS` 与默认无差异（`6.22 ms` / `6.94 ms`）。
- **大包突发也不会把 XNU 切进延迟 ACK 坑里。** 为了检验截图这类大包传输是否会触发 `delayed_ack = 3` 的流式检测，我们在同一条隧道上连截两张 PNG（iPhone `240 KB + 286 KB`）后零预热立刻连查 20 次，第 1 次耗时 `22.72 ms`（P50 `26.33 ms`，依然是纯 3 × RTT）。
- **偶发的 90–110 ms `max` 尖峰是虚惊一场。** 部分轮次里最大值跳到了 90–110 ms，初看很像 macOS 的 100 ms 延迟 ACK 定时器。但纯 ICMP `ping`（无 TCP 参与）同样每 ~500 ms 出现一次 83–93 ms 脉冲，而且逐包时间线里这 ~95 ms 停顿随机落在任意一跳（`W→R1`、`R1→R2` 或 `W2→R3`），而非固定卡在 `R1→R2`。根因是 macOS Wi-Fi / `awdl0` 的离信道扫描，和 TCP 无关。

因此 `TrackedSocket` 在 macOS 上保持原样（`#[cfg(not(target_os = "linux"))]`）。

## 几点经验

1. **排查 TCP 卡顿不一定非要 root 和 `tcpdump`。** 在用户态 `AsyncRead`/`AsyncWrite` 边界打微秒时间戳，配合 `getsockopt(TCP_INFO)`，同样可以把停顿精确钉死到单条 TLS 记录和具体字节数。
2. **Linux 的 `TCP_QUICKACK` 是一次性的。** 当你对接一个不可控、默认开着 Nagle 且把长度头和正文分两次写的对端时，只在建连时设一次 `TCP_QUICKACK` 救不了你，必须在每次非空读之后重设。
3. **基准测试的发包节奏会改变内核状态机。** 交替查两条连接掩盖了 `lockdownd` 上 42 ms 的延迟 ACK 死锁（因为间隔超过了 Linux 40 ms 定时器），改成连续背靠背查询才让它原形毕露。
4. **不要凭直觉把 Linux socket 优化搬到 macOS。** Linux 的 ping-pong 延迟 ACK 与 XNU 的 `delayed_ack = 3` 流式检测，在交互式小包上的行为几乎是反着来的。
