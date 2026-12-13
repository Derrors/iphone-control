---
title: Engineering Blog
description: Real-device protocol deep dives, Linux/macOS networking postmortems, and Rust systems engineering notes from building iphone-control.
---

# Engineering Blog

Deep dives into iOS protocols, Linux/macOS networking, and Rust systems engineering from building `iphone-control`.

- **[Chasing a 50 ms Latency Floor in a Rust Userspace Tunnel: iOS Nagle vs. Linux Delayed ACK](./linux-wifi-tcp-quickack)** *(2026-12-13)*  
  Pinpointing a 42 ms wireless stall to single TLS records without `tcpdump`, fixing it with one-shot Linux `TCP_QUICKACK` (52.4 ms → 10.1 ms P50), and verifying why macOS doesn't hit the same deadlock.
