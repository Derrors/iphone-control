---
title: 工程博客
description: iphone-control 开发过程中的真机协议分析、网络排障与 Rust 系统编程实战记录。
---

# 工程博客

记录 `iphone-control` 开发过程中在 iOS 底层协议、Linux / macOS 网络栈和 Rust 系统编程方面踩过的坑与实测数据。

- **[追查 Rust 用户态隧道里的 50 ms 无线延迟底噪：当 iOS Nagle 撞上 Linux 40 ms 延迟 ACK](./linux-wifi-tcp-quickack)** *(2026-12-13)*  
  不依赖 `tcpdump`，在 `tokio` 的 `AsyncRead`/`AsyncWrite` 边界定位 iOS Nagle × Linux 40 ms 延迟 ACK 死锁，用一次性 `TCP_QUICKACK` 将无线隧道 P50 从 52.4 ms 压至 10.1 ms，并实测验证 macOS 为何不受影响。
