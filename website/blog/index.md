---
title: 工程博客
description: iphone-control 开发中的真机协议分析、网络排障和 Rust 系统编程记录。
---

# 工程博客

`iphone-control` 开发中遇到的 iOS 底层协议、Linux / macOS 网络栈和 Rust 系统编程问题，以及排查过程和实测数据。

- **[Wi-Fi 下每个请求多等 40 ms：iOS 的 Nagle 撞上 Linux 的延迟 ACK](./linux-wifi-tcp-quickack)** *(2026-12-13)*  
  不用 `tcpdump`，在 `tokio` 的 `AsyncRead` / `AsyncWrite` 上打点，查出 iOS Nagle 与 Linux 40 ms 延迟 ACK 互相等待；每次非空读后重设 `TCP_QUICKACK`，无线隧道 P50 从 52.4 ms 降到 10.1 ms。另附 macOS 对照实测。
