/* `/video` 二进制消息的游标 + `subarray()` 零拷贝分帧器（网页端与 Node 测试共用同一份实现）。
 * 协议帧格式：1 字节 kind + 4 字节大端无符号长度 len + len 字节负载（0 配置、1 关键帧、2 增量帧、3 方向信息）。
 * 约定：`next()` 返回的 `body` 是内部缓冲的零拷贝视图，在下一次 `push()` 或 `reset()` 前有效（同一次 `push()`
 * 连续调用 `next()` 排空多帧时互不覆盖；且 `EncodedVideoChunk` / `TextDecoder.decode` 均同步消费 `body`）。 */
const VIDEO_FRAME_INIT_CAP = 64 * 1024;
const VIDEO_FRAME_SHRINK_CAP = 512 * 1024;
const VIDEO_FRAME_MAX_LEN = 16 * 1024 * 1024;

function createVideoFramer(opts) {
  const initCap = Number.isFinite(opts?.initCap) && opts.initCap > 0 ? Math.floor(opts.initCap) : VIDEO_FRAME_INIT_CAP;
  const shrinkCap = Number.isFinite(opts?.shrinkCap) && opts.shrinkCap > 0 ? Math.floor(opts.shrinkCap) : VIDEO_FRAME_SHRINK_CAP;
  const shrinkThreshold = Math.max(initCap, shrinkCap);
  const maxFrameBytes = Number.isFinite(opts?.maxFrameBytes) && opts.maxFrameBytes >= 0
    ? Math.floor(opts.maxFrameBytes)
    : VIDEO_FRAME_MAX_LEN;

  let buf = new Uint8Array(initCap);
  let head = 0;
  let tail = 0;

  function reset() {
    head = 0;
    tail = 0;
    if (buf.length > shrinkThreshold) buf = new Uint8Array(initCap);
  }

  function push(chunk) {
    if (!chunk || chunk.length === 0) return;
    const n = chunk.length;
    if (head === tail) {
      head = 0;
      tail = 0;
    }
    const avail = tail - head;
    if (tail + n > buf.length) {
      if (avail + n <= buf.length) {
        if (avail > 0) buf.copyWithin(0, head, tail);
        head = 0;
        tail = avail;
      } else {
        let cap = buf.length || initCap;
        const need = avail + n;
        while (cap < need) cap *= 2;
        const grown = new Uint8Array(cap);
        if (avail > 0) grown.set(buf.subarray(head, tail), 0);
        buf = grown;
        head = 0;
        tail = avail;
      }
    }
    buf.set(chunk, tail);
    tail += n;
  }

  function next() {
    const avail = tail - head;
    if (avail < 5) return null;
    const len = ((buf[head + 1] << 24) | (buf[head + 2] << 16) | (buf[head + 3] << 8) | buf[head + 4]) >>> 0;
    if (len > maxFrameBytes) {
      reset();
      throw new RangeError(`video frame too large: ${len} > ${maxFrameBytes}`);
    }
    if (avail < 5 + len) return null;
    const kind = buf[head];
    const body = buf.subarray(head + 5, head + 5 + len);
    head += 5 + len;
    if (head === tail) {
      head = 0;
      tail = 0;
      if (buf.length > shrinkThreshold) buf = new Uint8Array(initCap);
    }
    return { kind, body };
  }

  function buffered() {
    return tail - head;
  }

  function capacity() {
    return buf.length;
  }

  return { push, next, reset, buffered, capacity };
}

if (typeof module === 'object' && module && module.exports) {
  module.exports = {
    VIDEO_FRAME_INIT_CAP,
    VIDEO_FRAME_SHRINK_CAP,
    VIDEO_FRAME_MAX_LEN,
    createVideoFramer,
  };
}
