---
title: "An Extra 40 ms on Every Wi-Fi Request: iOS Nagle Meets Linux Delayed ACK"
description: "Tracking down a 40 ms per-request stall in a Rust userspace TCP-over-TLS tunnel without tcpdump: iOS keeps Nagle on, Linux delays the ACK. Re-arming TCP_QUICKACK after each non-empty read cuts P50 from 52.4 ms to 10.1 ms; macOS turns out not to be affected."
---

# An Extra 40 ms on Every Wi-Fi Request: iOS Nagle Meets Linux Delayed ACK

[iphone-control](https://github.com/Derrors/iphone-control) is a single-binary Rust daemon that controls physical iPhones and iPads over USB or Wi-Fi from Linux and macOS, with no Xcode and no jailbreak. While adding Wi-Fi support on Linux, I noticed every request was taking about 40 ms longer than it should.

Some numbers first. On my LAN, the round-trip time from a wired Linux host to the iPhone is about 2.9 ms. Over USB, one query through the iOS 17+ CoreDevice tunnel takes 1.0–2.9 ms. Over Wi-Fi, the same query had a P50 of 52–57 ms, roughly 18 times the RTT.

Something else didn't add up. An earlier benchmark alternated tunnel queries with direct `lockdownd` queries outside the tunnel, and direct `lockdownd` took 6.5 ms. When I ran direct `lockdownd` back-to-back on its own, its P50 went up to 48.6 ms as well.

This post covers how I traced the stall to a specific TLS record and byte count without `tcpdump`, how about ten lines of Linux-only code (`TCP_QUICKACK`) brought tunnel P50 from 52.4 ms down to 10.1 ms, and why macOS doesn't have the problem.

## The stack: TCP inside TLS inside TCP

Since iOS 17, developer and CoreDevice services (accessibility tree, HID touch and key input, screen capture, app launch and termination) go through an encrypted userspace IPv6 tunnel:

```text
Application protocol (plist / RemoteXPC / DTX)
  └── Inner IPv6 + TCP  (jktcp, userspace TCP stack in Rust)
        └── TLS 1.2     (rustls over CoreDeviceProxy, or TLS-PSK over RemotePairing)
              └── Outer TCP (Linux kernel TcpStream over Wi-Fi)
```

Over USB, the outer transport is `usbmuxd` on a Unix domain socket plus USB bulk transfers. The kernel TCP stack isn't involved, which is why USB stays at 1.0–2.9 ms. Over Wi-Fi, the outer transport is an ordinary `tokio::net::TcpStream` to the phone.

The outer socket already had `TCP_NODELAY` set, and my fork of `jktcp` implements neither Nagle nor a delayed-ACK timer, so every non-empty write goes out immediately. Where were the extra 40-odd milliseconds going?

## Tracing reads and writes without `tcpdump`

The test host didn't have `tcpdump`, and I wanted the exact userspace read/write boundaries anyway. Wrapping the outer `TcpStream` in an `AsyncRead` / `AsyncWrite` shim takes about twenty lines: log a microsecond timestamp and byte count on every `poll_write` and `poll_read`, and call `getsockopt(IPPROTO_TCP, TCP_INFO)` to read the connection's `tcpi_rtt` and `tcpi_ato` (delayed-ACK timeout) from the kernel.

I ran 20 consecutive `LockdownClient::get_value("PasswordProtected")` calls over the `CoreDeviceProxy` Wi-Fi tunnel to an iPhone (iOS 27.2.1). The kernel reported `tcpi_rtt = 2.80–2.97 ms` and `tcpi_ato = 40.00 ms`. Here are the outer socket events for one request that took 51.50 ms:

```text
W(416B @  0.10 ms)  Host writes 1 TLS record: inner IPv6+TCP PSH (full GetValue plist request)
R( 89B @  3.46 ms)  Phone replies with 1 TLS record:
                    60B inner IPv6+TCP pure ACK + 29B TLS 1.2 AEAD overhead = 89B
                    ──► [44.88 ms stall]
R( 93B @ 48.34 ms)  Phone sends: 60B IPv6+TCP + 4B plist length prefix + 29B TLS = 93B
W( 89B @ 48.38 ms)  Host jktcp sends inner pure ACK (89B) 0.04 ms later
R(404B @ 51.42 ms)  Phone sends: 60B IPv6+TCP + 315B plist XML body + 29B TLS = 404B
W( 89B @ 51.46 ms)  Host jktcp sends inner pure ACK (89B)
```

Every record's byte count adds up. The problem is between the second and third lines: after the phone sends an 89-byte record, it waits 44.88 ms before sending the next one.

## Where the 40 ms comes from

This is the classic Nagle versus delayed-ACK standoff, and the nested TCP layers make it happen on every request:

1. **iOS has Nagle enabled and splits small replies into several writes.** Inside the tunnel, the phone first sends a 60-byte inner TCP pure ACK (89 bytes after TLS 1.2 AEAD framing), then writes the 4-byte plist length prefix on its own (93 bytes), then the 315-byte XML body (404 bytes). Outside the tunnel, `lockdownd` splits the same way: a 33-byte record (4-byte prefix + 29 bytes of TLS), then a 344-byte body.
2. **Linux is in ping-pong delayed-ACK mode (`TCP_ATO_MIN = 40 ms`).** When the host receives `R(89B)`, the kernel holds the outer ACK for up to 40 ms, expecting the application to write something it can piggyback on.
3. **Each side waits for the other.** `R(89B)` is only an inner pure ACK, and TCP doesn't ACK an ACK, so `jktcp` has nothing to send and the outer socket sees no write. On the phone, the outer `CoreDeviceProxy` socket has Nagle on and an unacknowledged small segment (89 bytes) in flight, so it holds back the 93-byte length prefix. Things only move again when Linux's 40 ms timer fires and the ACK goes out.

Strictly speaking this isn't a deadlock: the timer always breaks it. The cost is 40 ms of dead time on every request.

That also explains the two oddities from earlier:

- **Why is there no second 40 ms stall between `R(93B)` and `R(404B)`?** `R(93B)` carries 4 bytes of inner payload, so `jktcp` answers with an inner ACK, `W(89B)`, within 0.04 ms. That write acknowledges the 4 inner bytes, which lets the phone's inner Nagle release the body, and it also carries the outer ACK for `R(93B)`, so outer Nagle stops holding anything back. `R(404B)` arrives one RTT (3.04 ms) later.
- **Why did direct `lockdownd` take 6.5 ms when alternated but 48.6 ms back-to-back?** Alternating with a ~54 ms tunnel query left more than 40 ms of idle time between two `lockdownd` requests, so the previous delayed ACK had already gone out and the connection never stayed in ping-pong mode. Back-to-back requests arrive less than 40 ms apart, so the connection enters ping-pong mode right away and stalls 44.35 ms between `R(33B)` and `R(344B)`. The tunnel is worse: `jktcp` writes `W(89B)` 0.04 ms after the end of every request, which keeps the outer connection in ping-pong mode permanently, so even a single isolated query hits the 40 ms stall.

The other iOS 27 tunnel, `RemotePairing` (TLS 1.2 `PSK-AES256-CBC-SHA384`, 16-byte block alignment), stalls at the same point: `W(469B)` → `R(133B)` → 44.01 ms stall → `R(149B)` → `W(133B)` → `R(453B)`.

## The fix: re-arm `TCP_QUICKACK` after each read on Linux

We can't turn off Nagle in Apple's `CoreDeviceProxy` or `lockdownd`, and changing `jktcp` won't help because the stall happens in the kernel's outer TCP. The one thing we control is the Linux receiver, through `TCP_QUICKACK`.

The catch: **on Linux, `TCP_QUICKACK` isn't a persistent option.** Setting it once after `connect()` isn't enough, because the kernel clears it again as traffic flows. To keep the connection out of ping-pong delayed-ACK mode, you have to set it again after every read that returns data.

In my `idevice` fork ([`Derrors/idevice#14`](https://github.com/Derrors/idevice/pull/14)), every wireless outer connection goes through `TrackedSocket`. The whole change is these lines in `AsyncRead::poll_read`:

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

The `buf.filled().len() > before` check skips the `setsockopt` call on `Poll::Pending`, on errors, and on 0-byte EOF reads. The behavior can be tested on Linux loopback, no phone needed:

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

    // Force delayed-ACK mode; incoming bytes alone should not re-enable quickack.
    socket2::SockRef::from(&tracked.stream).set_tcp_quickack(false).unwrap();
    server.write_all(b"hello").await.unwrap();
    tracked.stream.readable().await.unwrap();
    assert!(!socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());

    // A non-empty read re-arms TCP_QUICKACK.
    let mut buf = [0u8; 16];
    assert_eq!(tracked.read(&mut buf).await.unwrap(), 5);
    assert!(socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());

    // A 0-byte EOF read must not re-arm TCP_QUICKACK.
    socket2::SockRef::from(&tracked.stream).set_tcp_quickack(false).unwrap();
    drop(server);
    assert_eq!(tracked.read(&mut buf).await.unwrap(), 0);
    assert!(!socket2::SockRef::from(&tracked.stream).tcp_quickack().unwrap());
}
```

## Results: only the RTTs are left

With `TCP_QUICKACK` re-armed after each non-empty read, the same tunnel query drops from 51.50 ms to 9.72 ms:

```text
W(416B @ 0.05 ms) -> R( 89B @ 3.72 ms)  [re-arm TCP_QUICKACK -> immediate outer ACK]
                  -> R( 93B @ 5.64 ms)  [+1.92 ms, was +44.88 ms]
                  -> W( 89B @ 5.65 ms)
                  -> R(404B @ 9.66 ms) -> W(89B @ 9.67 ms)
```

From the wired Linux host, I ran 2 warmup calls and then 20 back-to-back queries against an iPhone (iOS 27.2.1) and an iPad (iPadOS 26.7.3):

| Link (Linux wired host → Wi-Fi device) | `quickack=false` P50 (min / max) | `quickack=true` P50 (min / max) | Reduction |
|---|---:|---:|---:|
| iPhone direct `lockdownd` (port 62078) | 48.65 ms (47.15 / 51.44) | **6.54 ms** (6.25 / 9.80) | -42.11 ms (7.4×) |
| iPhone CoreDeviceProxy tunnel (`rustls` + `jktcp`) | 52.39 ms (50.84 / 57.11) | **10.13 ms** (9.52 / 14.64) | -42.26 ms (5.2×) |
| iPhone RemotePairing tunnel (`TLS-PSK` + `jktcp`) | 54.07 ms (51.14 / 58.23) | **10.49 ms** (9.52 / 11.20) | -43.58 ms (5.2×) |
| iPad direct `lockdownd` | 52.20 ms (47.88 / 56.62) | **6.51 ms** (5.20 / 15.07) | -45.69 ms (8.0×) |
| iPad CoreDeviceProxy tunnel | 56.65 ms (52.69 / 61.02) | **11.67 ms** (10.02 / 13.62) | -44.98 ms (4.9×) |

After the fix, direct `lockdownd` (~6.5 ms) and the tunnel (~10.1 ms) still differ by about 3.5 ms, which is one Wi-Fi RTT:

- **Direct `lockdownd` takes 2 RTTs**: request → 33-byte length prefix → outer ACK → 344-byte body, about 6.5 ms.
- **The tunnel takes 3 RTTs**: request → 89-byte inner pure ACK → outer ACK → 93-byte length prefix → 89-byte inner ACK (releasing the phone's inner Nagle) → 404-byte body, about 10.1 ms.

That extra RTT is the inherent cost of running TCP over TCP. The timer-driven waits are gone.

## What about macOS? (And a false lead from `awdl0`)

macOS has no `TCP_QUICKACK`; the closest option is `TCP_SENDMOREACKS`. XNU defaults to `net.inet.tcp.delayed_ack = 3`, which decides adaptively whether to delay ACKs based on the traffic pattern. Before porting anything, I ran the same probe on a macOS host (Darwin 27.2.0, itself on Wi-Fi, so the two-hop ICMP RTT baseline was about 7.1 ms) against both devices, `n = 30` each:

- **No delayed-ACK stall.** The critical `R(89B) → R(93B)` gap inside the tunnel had a P50 of 6.30 ms on the iPhone and 7.11 ms on the iPad: one Wi-Fi RTT and nothing more. Turning on `TCP_SENDMOREACKS` made no difference (6.22 ms / 6.94 ms).
- **Not after bulk transfers either.** To see whether a large transfer such as a screenshot would push XNU's `delayed_ack = 3` heuristic into delaying ACKs, I pulled two PNG screenshots over the same tunnel (240 KB and 286 KB on the iPhone), then immediately ran 20 queries with no warmup. The first took 22.72 ms and the P50 was 26.33 ms, still 3 RTTs.
- **The occasional 90–110 ms maximums had nothing to do with TCP.** A few runs had a `max` of 90–110 ms, which at first looked like macOS's 100 ms delayed-ACK timer. But plain ICMP `ping`, with no TCP involved, showed 83–93 ms spikes about every 500 ms, and in the per-packet traces the ~95 ms stalls landed on any hop at random (`W→R1`, `R1→R2`, or `W2→R3`) instead of always on `R1→R2`. The cause was off-channel scanning by macOS Wi-Fi / `awdl0`.

So `TrackedSocket` is unchanged on macOS (`#[cfg(not(target_os = "linux"))]`).

## Takeaways

1. **You don't always need root or `tcpdump` to find a TCP stall.** Microsecond timestamps at the `AsyncRead` / `AsyncWrite` boundary, together with `getsockopt(TCP_INFO)`, are enough to pin it to a specific TLS record and byte count from userspace.
2. **On Linux, `TCP_QUICKACK` only lasts for a while.** If the peer is out of your control, has Nagle on, and writes length prefixes separately from payloads, setting `TCP_QUICKACK` once at connect time isn't enough. Set it again after every non-empty read.
3. **Benchmark pacing changes kernel state.** Alternating between two connections spaced `lockdownd` requests more than 40 ms apart, which hid its 40-odd ms stall. Running the queries back-to-back exposed it.
4. **Don't carry Linux socket tuning over to macOS without measuring.** Linux's ping-pong delayed-ACK mode and XNU's `delayed_ack = 3` are different policies and behave very differently on small interactive packets.
