---
title: Engineering Blog
description: Notes on iOS device protocols, Linux/macOS networking, and Rust systems programming from building iphone-control.
---

# Engineering Blog

Notes on iOS protocols, Linux/macOS networking, and Rust systems programming from building `iphone-control`, with the debugging steps and measurements behind them.

- **[An Extra 40 ms on Every Wi-Fi Request: iOS Nagle Meets Linux Delayed ACK](./linux-wifi-tcp-quickack)** *(2026-12-13)*  
  Tracing a 40 ms per-request stall to individual TLS records without `tcpdump`, fixing it by re-arming `TCP_QUICKACK` on Linux (P50 52.4 ms → 10.1 ms), and checking why macOS isn't affected.
