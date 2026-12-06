//! Raw Annex-B HEVC stream helpers shared by ffmpeg pipelines (`transcode` and daemon `feed_settle`).

use tokio::io::{AsyncWrite, AsyncWriteExt};

/// HEVC Access Unit Delimiter (NAL type 35, `pic_type = 2` for I/P/B) appended after each frame written
/// to `ffmpeg`'s raw `-f hevc -i pipe:0` stdin so the parser flushes the just-written access unit
/// immediately instead of holding it until the next frame arrives (which never comes once the phone's
/// screen stops changing).
pub const AUD: [u8; 7] = [0x00, 0x00, 0x00, 0x01, 0x46, 0x01, 0x50];

/// Writes one Annex-B HEVC access unit followed by [`AUD`] and flushes `stdin` so `ffmpeg`'s raw HEVC
/// demuxer emits the frame without waiting for the start of a subsequent frame.
pub async fn write_frame<W: AsyncWrite + Unpin>(stdin: &mut W, frame: &[u8]) -> std::io::Result<()> {
    stdin.write_all(frame).await?;
    stdin.write_all(&AUD).await?;
    stdin.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_frame_appends_hevc_aud() {
        let mut sink = Vec::new();
        let frame = [0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaa, 0xbb];
        write_frame(&mut sink, &frame).await.unwrap();
        assert_eq!(&sink[..frame.len()], &frame);
        assert_eq!(&sink[frame.len()..], &AUD);
    }
}
