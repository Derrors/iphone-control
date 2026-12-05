//! 手机的剪贴板：CoreDevice `com.apple.coredevice.pasteboardservice`（RemoteXPC，经隧道，免签名）。
//!
//! HID 后备路线用它输入中文等美式键盘按不出来的文字（[`crate::Tunnel::paste_text`]）：先存下用户原来的剪贴板，
//! 写入要输入的文字并读回核对，按 Cmd-V 粘贴，再把原来的剪贴板写回去。
//!
//! 读写都用 idevice 的 [`PasteboardServiceClient`]（写用 `set_items` 并带 `sourceMetadata`，只写本机），
//! 分用两条各自复用的长连接（[`PasteboardPool`]）：既避免每次读写重建 RemoteXPC 握手，又保持读写分离，
//! 上一条读连接上晚到的 `PULL_REPLY` 不会被当成 `SET_REPLY`。连接断开时自动重连重试一次。剪贴板的内容不写日志。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use idevice::{
    ReadWrite, RsdService,
    core_device::{
        DataInclusionPolicy, GENERAL_PASTEBOARD, PasteboardPayload, PasteboardServiceClient, PasteboardSnapshot,
        PasteboardSourceMetadata, PasteboardWriteItem,
    },
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
};

use crate::Result;

const SERVICE: &str = "com.apple.coredevice.pasteboardservice";

/// 写文字时声明的类型，和 idevice 的 `set_text` 一样
const TEXT_UTIS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];

/// 剪贴板里的一项：声明的类型（按优先顺序）和每种类型的数据
pub(crate) type Item = PasteboardWriteItem;

/// 读到的剪贴板
#[derive(Debug, Clone)]
pub(crate) struct Contents {
    /// 每改一次加一。设备没给时为 None
    pub change_count: Option<i64>,
    /// 第一段文字（只看直接带着数据的项）
    pub text: Option<String>,
    /// 能原样写回时的全部内容：每一项的每种类型都直接带着数据。有「承诺」（要另外取的数据）或取数据出错的项时为 None
    pub items: Option<Vec<Item>>,
}

impl Contents {
    fn from_snapshot(s: &PasteboardSnapshot) -> Self {
        Self { change_count: s.change_count, text: s.text(), items: restorable(s) }
    }
}

/// 每一项的每种类型都直接带着数据时，按原来的顺序整理成能写回去的样子
fn restorable(s: &PasteboardSnapshot) -> Option<Vec<Item>> {
    s.items
        .iter()
        .map(|item| {
            let data = item
                .data
                .iter()
                .map(|e| match &e.payload {
                    PasteboardPayload::Inline(bytes) => Some((e.uti.clone(), bytes.clone())),
                    PasteboardPayload::Promised { .. } | PasteboardPayload::Error(_) => None,
                })
                .collect::<Option<Vec<_>>>()?;
            // 声明了类型却没给数据：写回去就少了，不算能还原
            if item.types.iter().any(|t| !data.iter().any(|(uti, _)| uti == t)) {
                return None;
            }
            Some(Item { types: item.types.clone(), data })
        })
        .collect()
}

/// 只有一段文字的剪贴板内容
pub(crate) fn text_items(text: &str) -> Vec<Item> {
    vec![Item {
        types: TEXT_UTIS.iter().map(|t| (*t).to_owned()).collect(),
        data: TEXT_UTIS.iter().map(|t| ((*t).to_owned(), text.as_bytes().to_vec())).collect(),
    }]
}

/// 写入方的标识（[`source_metadata`]）：每个进程一个
fn writer_nonce() -> &'static str {
    static NONCE: OnceLock<String> = OnceLock::new();
    NONCE.get_or_init(|| format!("iphone-control-{}", uuid::Uuid::new_v4()))
}

/// 本进程第几次写剪贴板（[`source_metadata`]）
static WRITES: AtomicI64 = AtomicI64::new(0);

/// 写入都带 `sourceMetadata`：手机上的 dtpasteboardd 只在有它时才按「只写本机」写入（UIPasteboard
/// `setItemProviders:localOnly:expirationDate:`，Xcode 从电脑同步剪贴板也这样）。不带的话，写进去的内容会经「通用剪贴板」
/// 提供给机主的其他苹果设备，把那边的剪贴板也换掉
fn source_metadata() -> PasteboardSourceMetadata {
    PasteboardSourceMetadata {
        nonce: writer_nonce().into(),
        pasteboard_name: "iphone-control".into(),
        change_count: WRITES.fetch_add(1, Ordering::Relaxed) + 1,
    }
}

/// Close kept pasteboard RemoteXPC connections after this much idle time (matches `kept::KEEP_FOR`).
const PASTEBOARD_IDLE: Duration = crate::kept::KEEP_FOR;

struct HeldConn<C> {
    conn: C,
    used: Instant,
}

impl<C> HeldConn<C> {
    fn new(conn: C) -> Self {
        Self { conn, used: Instant::now() }
    }

    fn fresh_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.used) < PASTEBOARD_IDLE
    }
}

/// Separate kept reader and writer connections for `com.apple.coredevice.pasteboardservice`.
/// Keeping read and write on distinct connections avoids `PULL_REPLY`/`SET_REPLY` collisions while
/// eliminating up to 5 RemoteXPC handshakes per paste + restore cycle.
///
/// Cancellation safety: every operation `take()`s the connection out of the pool *before* awaiting
/// and only stores it back after a complete `Ok` round-trip. If an outer `limit(...)` timeout drops
/// the future mid-request, the half-read connection is dropped rather than left in the pool with an
/// unread reply that would desync the next call.
#[derive(Default)]
pub(crate) struct PasteboardPool {
    reader: Option<HeldConn<PasteboardServiceClient<Box<dyn ReadWrite>>>>,
    writer: Option<HeldConn<PasteboardServiceClient<Box<dyn ReadWrite>>>>,
}

impl PasteboardPool {
    /// Closes kept connections that have been idle for [`PASTEBOARD_IDLE`].
    pub(crate) fn drop_idle(&mut self) {
        let now = Instant::now();
        if self.reader.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.reader = None;
        }
        if self.writer.as_ref().is_some_and(|h| !h.fresh_at(now)) {
            self.writer = None;
        }
    }

    /// 读通用剪贴板。`matchSource`：数据是不是直接带着由放进去的 App 决定，不让手机现取每一项
    /// （`allResolved` 遇到别的 App 承诺的大数据可能要等很久）
    pub(crate) async fn read(&mut self, adapter: &mut AdapterHandle, handshake: &mut RsdHandshake) -> Result<Contents> {
        if let Some(HeldConn { mut conn, used }) = self.reader.take()
            && Instant::now().saturating_duration_since(used) < PASTEBOARD_IDLE
        {
            match conn.get_with_policy(GENERAL_PASTEBOARD, DataInclusionPolicy::MatchSource).await {
                Ok(s) => {
                    self.reader = Some(HeldConn::new(conn));
                    return Ok(Contents::from_snapshot(&s));
                }
                Err(e) => {
                    tracing::debug!("pasteboard read on kept connection failed, reconnecting: {e}");
                }
            }
        }
        let mut c: PasteboardServiceClient<Box<dyn ReadWrite>> =
            PasteboardServiceClient::connect_rsd(adapter, handshake).await?;
        let s = c.get_with_policy(GENERAL_PASTEBOARD, DataInclusionPolicy::MatchSource).await?;
        self.reader = Some(HeldConn::new(c));
        Ok(Contents::from_snapshot(&s))
    }

    /// 用 `items` 替换通用剪贴板
    pub(crate) async fn write(
        &mut self,
        adapter: &mut AdapterHandle,
        handshake: &mut RsdHandshake,
        items: &[Item],
    ) -> Result<()> {
        let meta = source_metadata();
        if let Some(HeldConn { mut conn, used }) = self.writer.take()
            && Instant::now().saturating_duration_since(used) < PASTEBOARD_IDLE
        {
            match conn.set_items(GENERAL_PASTEBOARD, items, Some(&meta)).await {
                Ok(()) => {
                    self.writer = Some(HeldConn::new(conn));
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!("pasteboard write on kept connection failed, reconnecting: {e}");
                }
            }
        }
        let mut w: PasteboardServiceClient<Box<dyn ReadWrite>> =
            PasteboardServiceClient::connect_rsd(adapter, handshake).await?;
        w.set_items(GENERAL_PASTEBOARD, items, Some(&meta)).await?;
        self.writer = Some(HeldConn::new(w));
        Ok(())
    }
}

/// 手机是否提供剪贴板服务
pub(crate) fn supported(handshake: &RsdHandshake) -> bool {
    handshake.services.contains_key(SERVICE)
}

#[cfg(test)]
mod tests {
    use idevice::core_device::{PasteboardEntry, PasteboardItem};

    use super::*;

    fn snapshot(items: Vec<PasteboardItem>) -> PasteboardSnapshot {
        PasteboardSnapshot { pasteboard_name: Some("general".into()), change_count: Some(7), items }
    }

    fn entry(uti: &str, payload: PasteboardPayload) -> PasteboardEntry {
        PasteboardEntry { uti: uti.into(), payload }
    }

    #[test]
    fn inline_items_can_be_written_back_as_they_were() {
        let s = snapshot(vec![
            PasteboardItem {
                index: 0,
                types: vec!["public.utf8-plain-text".into(), "public.html".into()],
                data: vec![
                    entry("public.utf8-plain-text", PasteboardPayload::Inline(b"hi".to_vec())),
                    entry("public.html", PasteboardPayload::Inline(b"<b>hi</b>".to_vec())),
                ],
            },
            PasteboardItem {
                index: 1,
                types: vec!["public.png".into()],
                data: vec![entry("public.png", PasteboardPayload::Inline(vec![0x89, 0x50]))],
            },
        ]);
        let c = Contents::from_snapshot(&s);
        assert_eq!(c.change_count, Some(7));
        assert_eq!(c.text.as_deref(), Some("hi"));
        let items = c.items.expect("all inline");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].types, ["public.utf8-plain-text", "public.html"]);
        assert_eq!(items[1].data, [("public.png".to_owned(), vec![0x89, 0x50])]);
    }

    #[test]
    fn an_empty_pasteboard_is_written_back_empty() {
        let c = Contents::from_snapshot(&snapshot(vec![]));
        assert_eq!(c.items, Some(vec![]));
        assert_eq!(c.text, None);
    }

    #[test]
    fn promised_or_failed_data_cannot_be_written_back() {
        for payload in [PasteboardPayload::Promised { size: Some(10) }, PasteboardPayload::Error("x".into())] {
            let s = snapshot(vec![PasteboardItem {
                index: 0,
                types: vec!["public.jpeg".into()],
                data: vec![entry("public.jpeg", payload)],
            }]);
            assert!(Contents::from_snapshot(&s).items.is_none());
        }
        // a declared type with no data at all
        let s = snapshot(vec![PasteboardItem {
            index: 0,
            types: vec!["public.utf8-plain-text".into(), "public.rtf".into()],
            data: vec![entry("public.utf8-plain-text", PasteboardPayload::Inline(b"a".to_vec()))],
        }]);
        assert!(Contents::from_snapshot(&s).items.is_none());
    }

    #[test]
    fn text_items_and_source_metadata_mark_local_writes() {
        let items = text_items("你好");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].types, TEXT_UTIS);
        assert_eq!(
            items[0].data.iter().find(|(u, _)| u == "public.utf8-plain-text").map(|(_, b)| b.as_slice()),
            Some("你好".as_bytes())
        );
        // 带 sourceMetadata 才只写本机，不经「通用剪贴板」同步到别的设备
        let first = source_metadata();
        let second = source_metadata();
        assert!(first.nonce.starts_with("iphone-control-"));
        assert_eq!(first.nonce, second.nonce);
        assert_eq!(first.pasteboard_name, "iphone-control");
        assert!(second.change_count > first.change_count);
    }

    #[test]
    fn pasteboard_held_conn_expires_after_idle_ttl() {
        let t0 = Instant::now();
        let held = HeldConn { conn: (), used: t0 };
        assert!(held.fresh_at(t0 + PASTEBOARD_IDLE - Duration::from_secs(1)));
        assert!(!held.fresh_at(t0 + PASTEBOARD_IDLE));
    }
}
