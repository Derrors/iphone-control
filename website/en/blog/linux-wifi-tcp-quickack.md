---
title: "Chasing a 50 ms Latency Floor in a Rust Userspace Tunnel: iOS Nagle vs. Linux Delayed ACK"
description: "How we isolated a 42 ms wireless stall in a Rust userspace TCP-over-TLS tunnel to iOS without tcpdump, fixed it with one-shot Linux TCP_QUICKACK, and verified why macOS does not hit it."
---

# Chasing a 50 ms Latency Floor in a Rust Userspace Tunnel: iOS Nagle vs. Linux Delayed ACK

While adding Linux Wi-Fi support to [iphone-control](https://github.com/Derrors/iphone-control) — a single-binary Rust daemon that controls physical iPhones and iPads over USB or Wi-Fi without Xcode or jailbreak — I ran into a stubborn latency floor.

On my LAN, the Wi-Fi round-trip time from a wired Linux host to an iPhone is ~2.9 ms. Over USB, a single query through the iOS 17+ CoreDevice tunnel takes 1.0–2.9 ms. Over Wi-Fi, the exact same query inside the tunnel had a P50 of **52–57 ms** — roughly 18× the network RTT.

Even stranger: in an earlier benchmark that alternated tunnel queries with direct `lockdownd` queries outside the tunnel, direct `lockdownd` clocked in at **6.5 ms**. When I benchmarked direct `lockdownd` back-to-back on its own, it suddenly jumped to **48.6 ms** too.

This post walks through how we isolated the cause down to single TLS records without `tcpdump`, fixed it in 10 lines of Linux-only Rust (`TCP_QUICKACK`), cut tunnel P50 latency from 52.4 ms to **10.1 ms**, and verified why macOS doesn't hit the same stall.

## The stack: TCP inside TLS inside TCP

Since iOS 17, Apple moved developer and CoreDevice services (accessibility tree, HID input, screen capture, app launch) behind an encrypted userspace IPv6 tunnel:

```text
Application protocol (plist / RemoteXPC / DTX)
  └── Inner IPv6 + TCP  (jktcp, userspace TCP stack in Rust)
        └── TLS 1.2     (rustls over CoreDeviceProxy, or TLS-PSK over RemotePairing)
              └── Outer TCP (Linux kernel TcpStream over Wi-Fi)
```

Over USB, the outer transport is `usbmuxd` over a Unix domain socket and USB bulk transfers — there is no outer kernel TCP stack, which is why USB stayed at 1.0–2.9 ms. Over Wi-Fi, the outer transport is a regular `tokio::net::TcpStream` to the phone.

Our outer socket already had `TCP_NODELAY` enabled, and our fork of `jktcp` flushes non-empty writes immediately with no Nagle algorithm and no delayed-ACK timer. So where were 40+ milliseconds disappearing on every single request?

## Tracing single TLS records without `tcpdump`

I didn't have `tcpdump` installed on the test host, and I wanted to see exact read/write boundaries anyway. In Rust, wrapping the outer `TcpStream` with a thin `AsyncRead` / `AsyncWrite` logger takes twenty lines: record a microsecond timestamp and byte count on every `poll_write` and `poll_read`, and read `getsockopt(IPPROTO_TCP, TCP_INFO)` from the kernel to inspect `tcpi_rtt` and `tcpi_ato` (the ACK timeout).

Running 20 consecutive `LockdownClient::get_value("PasswordProtected")` calls over the `CoreDeviceProxy` Wi-Fi tunnel on an iPhone (iOS 27.2.1) produced `tcpi_rtt = 2.80–2.97 ms`, `tcpi_ato = 40.00 ms`, and this exact outer-socket event trace for a single 51.50 ms request:

```text
W(416B @  0.10 ms)  Host writes 1 TLS record: inner IPv6+TCP PSH (full GetValue plist request)
R( 89B @  3.46 ms)  Phone replies with 1 TLS record:
                    60B inner IPv6+TCP pure ACK + 29B TLS 1.2 AEAD overhead = 89B
                    ──► [+44.88 ms stall]
R( 93B @ 48.34 ms)  Phone sends: 60B IPv6+TCP + 4B plist length prefix + 29B TLS = 93B
W( 89B @ 48.38 ms)  Host jktcp sends inner pure ACK (89B) 0.04 ms later
R(404B @ 51.42 ms)  Phone sends: 60B IPv6+TCP + 315B plist XML body + 29B TLS = 404B
W( 89B @ 51.46 ms)  Host jktcp sends inner pure ACK (89B)
```

Every byte is accounted for, and the culprit is staring right at us.

## Anatomy of the deadlock

This is a textbook **Nagle × Delayed-ACK deadlock**, amplified by TCP-over-TCP framing:

1. **iOS keeps Nagle enabled on the server side and splits small replies across multiple writes.** Inside the tunnel, the phone first emits a `60 B` inner TCP pure ACK (`89 B` on the wire after TLS 1.2 AEAD framing), then writes the `4 B` plist length prefix (`93 B`), then the `315 B` XML body (`404 B`). Outside the tunnel, `lockdownd` does the same split: a `33 B` TLS record (`4 B` header + `29 B` TLS) followed by a `344 B` body record.
2. **Linux enters ping-pong delayed-ACK mode (`TCP_ATO_MIN = 40 ms`).** When the host reads `R(89B)`, Linux holds back the outer TCP ACK for up to 40 ms hoping the host will write something back to piggyback on.
3. **Neither side moves.** Because `R(89B)` is only an inner TCP pure ACK, `jktcp` has nothing to send back — TCP does not ACK an ACK. Meanwhile, the phone's outer `CoreDeviceProxy` socket has Nagle enabled and an unacknowledged small segment (`89 B`) in flight, so it refuses to transmit the `93 B` length prefix until Linux's 40 ms delayed-ACK timer expires.

Two secondary mysteries immediately clicked into place as well:

- **Why doesn't `R(93B) → R(404B)` stall for a *second* 40 ms?** Because `R(93B)` carries 4 bytes of inner payload. `jktcp` replies with an inner pure ACK `W(89B)` within **0.04 ms**. That outer `write` piggybacks the outer TCP ACK for `R(93B)`, immediately releasing Nagle on the phone so `R(404B)` arrives one RTT (3.04 ms) later.
- **Why did alternating direct `lockdownd` queries take 6.5 ms while back-to-back queries took 48.6 ms?** When alternated with a ~54 ms tunnel query, the idle gap between two `lockdownd` requests exceeded Linux's 40 ms delayed-ACK timer, so the previous ACK had already fired and Linux never locked into ping-pong mode. Back-to-back queries (< 40 ms apart) immediately tripped ping-pong mode and stalled 44.35 ms between `R(33B)` and `R(344B)`. Inside the tunnel, `jktcp`'s 0.04 ms `W(89B)` write forces the outer connection into ping-pong mode on *every* query, so even isolated requests hit the 40 ms wall.

The alternate iOS 27 `RemotePairing` tunnel (TLS 1.2 `PSK-AES256-CBC-SHA384`, 16-byte block alignment) showed the exact same stall: `W(469B)` → `R(133B)` → **+44.01 ms** → `R(149B)` → `W(133B)` → `R(453B)`.

## The fix: re-arming `TCP_QUICKACK` on Linux reads

We cannot turn off Nagle on Apple's `CoreDeviceProxy` or `lockdownd` daemons, and modifying `jktcp` cannot help because the stall lives in the outer kernel TCP layer. That leaves the Linux receiver side: `TCP_QUICKACK`.

One critical Linux quirk: **`TCP_QUICKACK` is not a sticky socket option.** Setting it once after `connect()` does not last — the kernel clears quickack mode again as normal TCP heuristics run. To prevent Linux from slipping back into delayed-ACK ping-pong mode, you have to re-arm `TCP_QUICKACK` after every non-empty read.

In our `idevice` fork ([`Derrors/idevice#14`](https://github.com/Derrors/idevice/pull/14)), every wireless connection passes through `TrackedSocket`. Here is the entire fix in `AsyncRead::poll_read`:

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

Checking `buf.filled().len() > before` ensures we skip the `setsockopt` on `Poll::Pending`, errors, and 0-byte EOF reads. We can also unit-test the kernel flag directly on Linux loopback without a physical phone:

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

## Results: back to pure RTT physics

With `TCP_QUICKACK` re-armed after each non-empty read, the outer trace collapsed from 51.50 ms to **9.72 ms**:

```text
W(416B @ 0.05 ms) -> R( 89B @ 3.72 ms)  [re-arm TCP_QUICKACK -> immediate outer ACK]
                  -> R( 93B @ 5.64 ms)  [+1.92 ms instead of +44.88 ms]
                  -> W( 89B @ 5.65 ms)
                  -> R(404B @ 9.66 ms) -> W(89B @ 9.67 ms)
```

Across 20 back-to-back queries (`n = 20`, 2 warmup calls) on both an iPhone (iOS 27.2.1) and an iPad (iPadOS 26.7.3) from the Linux host:

| Link (Linux wired host → Wi-Fi device) | `quickack=false` P50 (min / max) | `quickack=true` P50 (min / max) | Reduction |
|---|---:|---:|---:|
| iPhone direct `lockdownd` (port 62078) | 48.65 ms (47.15 / 51.44) | **6.54 ms** (6.25 / 9.80) | -42.11 ms (7.4×) |
| iPhone CoreDeviceProxy tunnel (`rustls` + `jktcp`) | 52.39 ms (50.84 / 57.11) | **10.13 ms** (9.52 / 14.64) | -42.26 ms (5.2×) |
| iPhone RemotePairing tunnel (`TLS-PSK` + `jktcp`) | 54.07 ms (51.14 / 58.23) | **10.49 ms** (9.52 / 11.20) | -43.58 ms (5.2×) |
| iPad direct `lockdownd` | 52.20 ms (47.88 / 56.62) | **6.51 ms** (5.20 / 15.07) | -45.69 ms (8.0×) |
| iPad CoreDeviceProxy tunnel | 56.65 ms (52.69 / 61.02) | **11.67 ms** (10.02 / 13.62) | -44.98 ms (4.9×) |

The remaining ~3.5 ms difference between direct `lockdownd` (~6.5 ms) and the tunnel (~10.1 ms) now matches wire physics to the millisecond:

- **Direct `lockdownd` = 2 Wi-Fi RTTs**: request → `33 B` header → outer ACK → `344 B` body (~6.5 ms).
- **Inside the tunnel = 3 Wi-Fi RTTs**: request → `89 B` inner pure ACK → outer ACK → `93 B` header → `89 B` inner ACK (unlocking iOS's inner Nagle) → `404 B` body (~10.1 ms).

That extra ~3.5 ms is exactly one Wi-Fi RTT — the irreducible cost of nested TCP with zero timer stalls left.

## What about macOS? (And a red herring from `awdl0`)

macOS doesn't have `TCP_QUICKACK` (it has `TCP_SENDMOREACKS`, and XNU's default `net.inet.tcp.delayed_ack = 3` uses adaptive streaming detection). Before porting any workaround blindly, I ran the same probe on a macOS host (Darwin 27.2.0, connected over Wi-Fi so the baseline two-hop ICMP RTT was ~7.1 ms) across both the iPhone and iPad (`n = 30`):

- **No delayed-ACK deadlock at all.** The critical `R(89B) → R(93B)` gap inside the tunnel had a P50 of **6.30 ms** on iPhone and **7.11 ms** on iPad — exactly 1.0× Wi-Fi RTT, 0 ms of delayed-ACK stall. Enabling `TCP_SENDMOREACKS` made no difference (`6.22 ms` / `6.94 ms`).
- **Even bulk transfers didn't trip it.** To check whether large bursts would flip XNU's `delayed_ack = 3` heuristic into delayed-ACK mode, I pulled two full PNG screenshots (240 KB + 286 KB on iPhone) over the same tunnel and immediately ran 20 queries with zero warmup. The very first query finished in `22.72 ms` (P50 `26.33 ms`, still pure 3 × RTT).
- **The 90–110 ms `max` spikes were a red herring.** Several runs showed occasional `max` latencies around 90–110 ms, which at first glance looked suspiciously like macOS's 100 ms delayed-ACK timer. Checking plain ICMP `ping` (no TCP involved) showed the exact same 83–93 ms spikes every ~500 ms, and in the packet traces those ~95 ms stalls landed randomly on any hop (`W→R1`, `R1→R2`, or `W2→R3`) rather than exclusively on `R1→R2`. It was macOS Wi-Fi / `awdl0` off-channel scanning, not TCP.

So `TrackedSocket` stays untouched on macOS (`#[cfg(not(target_os = "linux"))]`).

## Takeaways

1. **You don't always need root or `tcpdump` to find TCP stalls.** Timestamping `AsyncRead`/`AsyncWrite` boundaries alongside `getsockopt(TCP_INFO)` lets you pin a stall to the exact TLS record and byte count from userspace.
2. **On Linux, `TCP_QUICKACK` is one-shot.** If you talk to a peer you don't control that leaves Nagle on and writes length prefixes separately from payloads, setting `TCP_QUICKACK` once on connect won't save you — re-arm it after each non-empty read.
3. **Benchmark pacing changes kernel state machines.** Alternating two connections hid a 42 ms delayed-ACK bug on `lockdownd` because the gap between requests exceeded Linux's 40 ms timer; running back-to-back exposed it immediately.
4. **Verify OS heuristics separately before porting socket tweaks.** Linux's ping-pong delayed-ACK mode and macOS XNU's `delayed_ack = 3` streaming detector behave almost inversely on small interactive packets.
