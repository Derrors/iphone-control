---
title: "Wi-Fi 下每个请求多等 40 ms：iOS 的 Nagle 撞上 Linux 的延迟 ACK"
description: "在 Rust 用户态 TCP-over-TLS 隧道里，不用 tcpdump 找出 Wi-Fi 下每个请求多出的 40 ms：iOS 端开着 Nagle，Linux 端在延迟 ACK。每次非空读后重设 TCP_QUICKACK，P50 从 52.4 ms 降到 10.1 ms；macOS 实测没有这个问题。"
---

# Wi-Fi 下每个请求多等 40 ms：iOS 的 Nagle 撞上 Linux 的延迟 ACK

[iphone-control](https://github.com/Derrors/iphone-control) 是一个单文件的 Rust 守护进程，在 Linux 和 macOS 上通过 USB 或 Wi-Fi 控制真机 iPhone / iPad，不需要 Xcode，也不需要越狱。给 Linux 补 Wi-Fi 控制时，我发现每个请求都比预期慢了四十多毫秒。

先看几个数。局域网里，有线接入的 Linux 主机到 iPhone 的 RTT 约 2.9 ms；走 USB 时，经 iOS 17+ 的 CoreDevice 隧道发一次查询要 1.0–2.9 ms。换成 Wi-Fi，同一个查询的 P50 变成了 52–57 ms，差不多是 RTT 的 18 倍。

还有一处对不上。之前的基准测试把隧道内查询和隧道外直连 `lockdownd` 的查询交替着跑，那时 `lockdownd` 只要 6.5 ms；后来把 `lockdownd` 单独拿出来连续跑，P50 也到了 48.6 ms。

下面是排查过程：没有 `tcpdump` 的情况下，怎么把停顿定位到具体哪条 TLS 记录、多少字节；怎么用十来行只在 Linux 上生效的代码（`TCP_QUICKACK`）把隧道 P50 从 52.4 ms 降到 10.1 ms；以及 macOS 为什么没有这个问题。

## 协议栈：TCP 套 TLS，再套 TCP

从 iOS 17 开始，开发者服务和 CoreDevice 服务（无障碍树、HID 触控与按键、截屏、启停应用等）都要经过一条加密的用户态 IPv6 隧道：

```text
应用层协议（plist / RemoteXPC / DTX）
  └── 内层 IPv6 + TCP（jktcp，纯 Rust 用户态 TCP 栈）
        └── TLS 1.2（CoreDeviceProxy 走 rustls，RemotePairing 走 TLS-PSK）
              └── 外层 TCP（Linux 内核 TcpStream 经 Wi-Fi 传输）
```

走 USB 时，外层是 `usbmuxd` 的 Unix 域套接字加 USB bulk 传输，不经过内核 TCP，所以一直在 1.0–2.9 ms。走 Wi-Fi 时，外层就是一条连到手机的普通 `tokio::net::TcpStream`。

外层 socket 已经开了 `TCP_NODELAY`；我维护的 `jktcp` fork 也没有实现 Nagle 和延迟 ACK 定时器，非空写入都会立即发出。那多出来的四十多毫秒是在哪一层耗掉的？

## 不用 `tcpdump`：在 `AsyncRead` / `AsyncWrite` 上打点

测试机上没装 `tcpdump`，而且我本来就想看用户态每次读写的边界。给外层 `TcpStream` 包一层 `AsyncRead` / `AsyncWrite`，大约二十行：每次 `poll_write`、`poll_read` 记下微秒时间戳和字节数，再用 `getsockopt(IPPROTO_TCP, TCP_INFO)` 读出内核里这条连接的 `tcpi_rtt` 和 `tcpi_ato`（延迟 ACK 超时）。

在 iPhone（iOS 27.2.1）的 `CoreDeviceProxy` Wi-Fi 隧道上连续调用 20 次 `LockdownClient::get_value("PasswordProtected")`，内核给出 `tcpi_rtt = 2.80–2.97 ms`、`tcpi_ato = 40.00 ms`。其中一次耗时 51.50 ms，外层 socket 上的事件如下：

```text
W(416B @  0.10 ms)  主机发出 1 条 TLS 记录：内层 IPv6+TCP PSH（完整 GetValue plist 请求）
R( 89B @  3.46 ms)  手机回 1 条 TLS 记录：
                    60B 内层 IPv6+TCP 纯 ACK + 29B TLS 1.2 AEAD 开销 = 89B
                    ──►【停顿 44.88 ms】
R( 93B @ 48.34 ms)  手机发来：60B IPv6+TCP + 4B plist 长度前缀 + 29B TLS = 93B
W( 89B @ 48.38 ms)  0.04 ms 后主机 jktcp 回内层纯 ACK（89B）
R(404B @ 51.42 ms)  手机发来正文：60B IPv6+TCP + 315B plist XML 正文 + 29B TLS = 404B
W( 89B @ 51.46 ms)  主机 jktcp 回内层纯 ACK（89B）
```

每条记录的字节数都能逐项对上。问题出在第二条和第三条之间：手机发来一条 89 B 的记录后，隔了 44.88 ms 才发下一条。

## 这 40 ms 是怎么来的

这是 Nagle 和延迟 ACK 互相等待的经典情形，而两层 TCP 嵌套让它在每个请求上都会发生：

1. **iOS 一侧开着 Nagle，而且把很小的响应分成几次写。** 隧道内，手机先发一个 60 B 的内层 TCP 纯 ACK（加上 TLS 1.2 AEAD 封装共 89 B），再单独写 4 B 的 plist 长度前缀（93 B），最后写 315 B 的 XML 正文（404 B）。隧道外的 `lockdownd` 也这样分：先写 33 B（4 B 长度前缀 + 29 B TLS），再写 344 B 正文。
2. **Linux 处在 ping-pong 延迟 ACK 模式（`TCP_ATO_MIN = 40 ms`）。** 主机收到 `R(89B)` 后，内核把外层 ACK 压住最多 40 ms，等应用写数据时顺带捎上。
3. **两边都在等对方。** `R(89B)` 只是内层的纯 ACK，TCP 不会对 ACK 再回 ACK，所以 `jktcp` 没有东西要写，外层也就一直没有写入。手机这边，外层 `CoreDeviceProxy` 开着 Nagle，上一个小段（89 B）还没被确认，就压着 93 B 的长度前缀不发。直到 Linux 的 40 ms 定时器到期、ACK 发出，才继续往下走。

严格来说这不算死锁：定时器到期后总能恢复，代价是每个请求白等 40 ms。

开头那两处反常现象也能解释了：

- **`R(93B)` 到 `R(404B)` 为什么没有再停 40 ms？** `R(93B)` 带了 4 字节内层数据，`jktcp` 在 0.04 ms 内回了一个内层 ACK `W(89B)`。这次写入既确认了内层的 4 字节，让手机内层的 Nagle 放行正文；又顺带捎上了外层对 `R(93B)` 的 ACK，外层 Nagle 也不再卡着。所以 `R(404B)` 只隔了一个 RTT（3.04 ms）就到了。
- **为什么交替跑时直连 `lockdownd` 只要 6.5 ms，连续跑就变成 48.6 ms？** 和一次约 54 ms 的隧道查询交替时，两次 `lockdownd` 请求之间空闲超过 40 ms，上一次的延迟 ACK 早已发出，连接没有停在 ping-pong 模式。连续跑时请求间隔不到 40 ms，连接马上进入 ping-pong 模式，`R(33B)` 和 `R(344B)` 之间停了 44.35 ms。隧道里更糟：`jktcp` 在每个请求末尾 0.04 ms 就回写一个 `W(89B)`，外层连接因此一直处在 ping-pong 模式，哪怕只单独查一次也要停 40 ms。

iOS 27 上的另一条隧道 `RemotePairing`（TLS 1.2 `PSK-AES256-CBC-SHA384`，按 16 字节分组对齐）也停在同一个位置：`W(469B)` → `R(133B)` → 停顿 44.01 ms → `R(149B)` → `W(133B)` → `R(453B)`。

## 修复：Linux 上每次非空读后重设 `TCP_QUICKACK`

苹果的 `CoreDeviceProxy` 和 `lockdownd` 开不开 Nagle，我们管不了；改 `jktcp` 也没用，停顿发生在内核里的外层 TCP。能动的只有 Linux 接收端的 `TCP_QUICKACK`。

这里有个容易踩的坑：**Linux 的 `TCP_QUICKACK` 不是持久选项，设一次只管一阵。** 只在 `connect()` 之后设一次不够，内核在后续收发中会把它清掉。要让连接不回到 ping-pong 延迟 ACK 模式，得在每次读到数据后重新设一次。

在 `idevice` fork 里（[`Derrors/idevice#14`](https://github.com/Derrors/idevice/pull/14)），所有无线外层连接都经过 `TrackedSocket`，改动就是 `AsyncRead::poll_read` 里这几行：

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

`buf.filled().len() > before` 这个条件排除了 `Poll::Pending`、出错和 0 字节的 EOF。这个行为可以直接在 Linux 回环上测，不需要真机：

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

## 效果：只剩 RTT

每次非空读后重设 `TCP_QUICKACK`，同样一次隧道查询从 51.50 ms 降到 9.72 ms：

```text
W(416B @ 0.05 ms) -> R( 89B @ 3.72 ms)  [重设 TCP_QUICKACK -> 立即回外层 ACK]
                  -> R( 93B @ 5.64 ms)  [+1.92 ms，原来是 +44.88 ms]
                  -> W( 89B @ 5.65 ms)
                  -> R(404B @ 9.66 ms) -> W(89B @ 9.67 ms)
```

在 Linux 有线主机上，对 iPhone（iOS 27.2.1）和 iPad（iPadOS 26.7.3）各预热 2 次，再连续查询 20 次：

| 链路（Linux 有线主机 → Wi-Fi 设备） | `quickack=false` P50（min / max） | `quickack=true` P50（min / max） | 降幅 |
|---|---:|---:|---:|
| iPhone 隧道外直连 `lockdownd`（62078） | 48.65 ms（47.15 / 51.44） | **6.54 ms**（6.25 / 9.80） | -42.11 ms（7.4×） |
| iPhone CoreDeviceProxy 隧道（`rustls` + `jktcp`） | 52.39 ms（50.84 / 57.11） | **10.13 ms**（9.52 / 14.64） | -42.26 ms（5.2×） |
| iPhone RemotePairing 隧道（`TLS-PSK` + `jktcp`） | 54.07 ms（51.14 / 58.23） | **10.49 ms**（9.52 / 11.20） | -43.58 ms（5.2×） |
| iPad 隧道外直连 `lockdownd` | 52.20 ms（47.88 / 56.62） | **6.51 ms**（5.20 / 15.07） | -45.69 ms（8.0×） |
| iPad CoreDeviceProxy 隧道 | 56.65 ms（52.69 / 61.02） | **11.67 ms**（10.02 / 13.62） | -44.98 ms（4.9×） |

修复后，隧道外直连（约 6.5 ms）和隧道内（约 10.1 ms）还差 3.5 ms 左右，正好是一个 Wi-Fi RTT：

- **隧道外直连是 2 个 RTT**：请求 → 33 B 长度前缀 → 外层 ACK → 344 B 正文，约 6.5 ms。
- **隧道内是 3 个 RTT**：请求 → 89 B 内层纯 ACK → 外层 ACK → 93 B 长度前缀 → 89 B 内层 ACK（放行手机内层的 Nagle）→ 404 B 正文，约 10.1 ms。

多出的这个 RTT 是 TCP 套 TCP 本身的开销，定时器造成的等待已经没有了。

## macOS 呢？顺带排除了 `awdl0` 的干扰

macOS 没有 `TCP_QUICKACK`，相近的选项是 `TCP_SENDMOREACKS`；XNU 默认 `net.inet.tcp.delayed_ack = 3`，会根据流量特征自适应决定是否延迟 ACK。在把修复搬到 macOS 之前，我先在 macOS 上测了一遍（Darwin 27.2.0，主机也走 Wi-Fi 接路由器，两跳无线的 ICMP RTT 基线约 7.1 ms），两台设备各 `n = 30`：

- **没有延迟 ACK 造成的停顿。** 隧道内关键的 `R(89B) → R(93B)` 间隔，P50 在 iPhone 上是 6.30 ms，iPad 上是 7.11 ms，就是一个 Wi-Fi RTT。打开 `TCP_SENDMOREACKS` 也没区别（6.22 ms / 6.94 ms）。
- **大块传输之后也没有。** 为了确认截图这类大块传输会不会让 XNU 的 `delayed_ack = 3` 切到延迟 ACK，我在同一条隧道上连截两张 PNG（iPhone 上分别是 240 KB 和 286 KB），不预热，紧接着查 20 次。第一次 22.72 ms，P50 26.33 ms，仍然是 3 个 RTT。
- **偶尔出现的 90–110 ms 最大值和 TCP 无关。** 有几轮的 `max` 到了 90–110 ms，乍看像 macOS 的 100 ms 延迟 ACK 定时器。但不经过 TCP 的 ICMP `ping` 也大约每 500 ms 出现一次 83–93 ms 的尖峰；逐包时间线里，这约 95 ms 的停顿随机落在任意一段（`W→R1`、`R1→R2` 或 `W2→R3`），并不固定在 `R1→R2`。原因是 macOS 的 Wi-Fi / `awdl0` 离信道扫描。

所以 macOS 上的 `TrackedSocket` 保持原样（`#[cfg(not(target_os = "linux"))]`）。

## 小结

1. **查 TCP 停顿不一定要 root 和 `tcpdump`。** 在用户态 `AsyncRead` / `AsyncWrite` 上打微秒时间戳，再配合 `getsockopt(TCP_INFO)`，就能定位到是哪条 TLS 记录、多少字节。
2. **Linux 的 `TCP_QUICKACK` 只管一次。** 对端不受你控制、开着 Nagle、还把长度前缀和正文分开写时，只在建连时设一次不够，要在每次非空读后重设。
3. **基准测试的请求节奏会改变内核状态。** 交替查两条连接时，请求间隔超过了 Linux 的 40 ms 定时器，`lockdownd` 上四十多毫秒的停顿被掩盖了；改成连续查询才暴露出来。
4. **Linux 上的 socket 调优别直接搬到 macOS。** Linux 的 ping-pong 延迟 ACK 和 XNU 的 `delayed_ack = 3` 是两套不同的策略，在交互式小包上的表现差别很大，要分别实测。
