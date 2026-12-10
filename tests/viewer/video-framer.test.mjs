import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import framerModule from '../../crates/ictl-viewer/web/js/video-framer.js';
import { viewerPage } from './page.mjs';

const {
  VIDEO_FRAME_INIT_CAP,
  VIDEO_FRAME_SHRINK_CAP,
  VIDEO_FRAME_MAX_LEN,
  createVideoFramer,
} = framerModule;

const framerSrc = readFileSync(new URL('../../crates/ictl-viewer/web/js/video-framer.js', import.meta.url), 'utf8');
const html = viewerPage();

function encodeFrame(kind, payload) {
  const body = payload instanceof Uint8Array ? payload : Uint8Array.from(payload);
  const out = new Uint8Array(5 + body.length);
  out[0] = kind & 0xff;
  const len = body.length >>> 0;
  out[1] = (len >>> 24) & 0xff;
  out[2] = (len >>> 16) & 0xff;
  out[3] = (len >>> 8) & 0xff;
  out[4] = len & 0xff;
  out.set(body, 5);
  return out;
}

function concatBytes(parts) {
  let total = 0;
  for (const p of parts) total += p.length;
  const out = new Uint8Array(total);
  let off = 0;
  for (const p of parts) {
    out.set(p, off);
    off += p.length;
  }
  return out;
}

function makePattern(len, seed) {
  const out = new Uint8Array(len);
  let x = (seed ^ 0x9e3779b9) >>> 0;
  for (let i = 0; i < len; i++) {
    x = (Math.imul(x, 1664525) + 1013904223) >>> 0;
    out[i] = (x >>> 24) & 0xff;
  }
  return out;
}

test('video_framer_handles_boundaries_empty_and_zero_length_frames', () => {
  // Confirm the control page embeds the exact same pure module file imported by Node tests.
  assert.ok(html.includes(framerSrc), 'viewerPage() must embed video-framer.js verbatim');
  assert.equal(VIDEO_FRAME_INIT_CAP, 64 * 1024);
  assert.equal(VIDEO_FRAME_SHRINK_CAP, 512 * 1024);
  assert.equal(VIDEO_FRAME_MAX_LEN, 16 * 1024 * 1024);

  const framer = createVideoFramer();
  assert.equal(framer.buffered(), 0);
  assert.equal(framer.capacity(), VIDEO_FRAME_INIT_CAP);
  assert.equal(framer.next(), null);

  // Empty chunks are harmless no-ops.
  framer.push(new Uint8Array(0));
  assert.equal(framer.buffered(), 0);
  assert.equal(framer.next(), null);

  // Exact header boundary (1..4 bytes return null; 5th byte completes a 0-length frame).
  const zeroFrame = encodeFrame(3, new Uint8Array(0));
  framer.push(zeroFrame.subarray(0, 4));
  assert.equal(framer.buffered(), 4);
  assert.equal(framer.next(), null);
  framer.push(zeroFrame.subarray(4, 5));
  const f0 = framer.next();
  assert.ok(f0);
  assert.equal(f0.kind, 3);
  assert.equal(f0.body.length, 0);
  assert.equal(framer.buffered(), 0);
  assert.equal(framer.next(), null);

  // Exact payload boundary (5 + len - 1 returns null; final byte completes the frame).
  const p1 = makePattern(19, 1);
  const frame1 = encodeFrame(1, p1);
  framer.push(frame1.subarray(0, frame1.length - 1));
  assert.equal(framer.next(), null);
  framer.push(frame1.subarray(frame1.length - 1));
  const got1 = framer.next();
  assert.ok(got1);
  assert.equal(got1.kind, 1);
  assert.deepEqual(got1.body, p1);
  // Zero-copy subarray view: shares the internal capacity buffer instead of allocating a fresh 19-byte copy.
  assert.equal(got1.body.buffer.byteLength, VIDEO_FRAME_INIT_CAP);
  assert.equal(got1.body.byteOffset, 5);
  assert.equal(framer.next(), null);

  // Multiple frames packed back-to-back in a single chunk drain in order without aliasing each other.
  const specs = [
    [0, new TextEncoder().encode('{"codec":"hev1.1.6.L30.90","annexb":true}')],
    [3, new TextEncoder().encode('{"rotation":90}')],
    [1, makePattern(37, 2)],
    [2, new Uint8Array(0)],
    [2, makePattern(111, 3)],
  ];
  const packed = concatBytes(specs.map(([k, b]) => encodeFrame(k, b)));
  framer.push(packed);
  const drained = [];
  for (let m; (m = framer.next()); ) drained.push(m);
  assert.equal(drained.length, specs.length);
  assert.equal(framer.buffered(), 0);
  // All views from the same chunk remain intact simultaneously (no copyWithin during next()).
  for (let i = 0; i < specs.length; i++) {
    assert.equal(drained[i].kind, specs[i][0]);
    assert.deepEqual(drained[i].body, specs[i][1]);
    assert.equal(drained[i].body.buffer, drained[0].body.buffer, 'all frames in one chunk share the backing buffer');
  }
});

test('video_framer_reassembles_cross_chunk_fragments_and_compacts_in_place', () => {
  // 1. 1-byte drip feed across multiple frame headers and payloads.
  const dripSpecs = [
    [0, makePattern(7, 10)],
    [1, makePattern(0, 11)],
    [2, makePattern(43, 12)],
    [3, makePattern(15, 13)],
  ];
  const dripStream = concatBytes(dripSpecs.map(([k, b]) => encodeFrame(k, b)));
  const dripFramer = createVideoFramer({ initCap: 32, shrinkCap: 128 });
  const dripOut = [];
  for (let i = 0; i < dripStream.length; i++) {
    // Pass a subarray with non-zero byteOffset to verify chunk offsets are honored.
    dripFramer.push(dripStream.subarray(i, i + 1));
    for (let m; (m = dripFramer.next()); ) {
      dripOut.push([m.kind, Uint8Array.from(m.body)]);
    }
  }
  assert.equal(dripFramer.buffered(), 0);
  assert.equal(dripOut.length, dripSpecs.length);
  for (let i = 0; i < dripSpecs.length; i++) {
    assert.equal(dripOut[i][0], dripSpecs[i][0]);
    assert.deepEqual(dripOut[i][1], dripSpecs[i][1]);
  }

  // 2. In-place copyWithin compaction without reallocation when head > 0 and avail + n <= capacity.
  const compactFramer = createVideoFramer({ initCap: 64, shrinkCap: 256 });
  const c1Body = makePattern(35, 20); // 40 bytes framed
  const c2Body = makePattern(25, 21); // 30 bytes framed
  const c1 = encodeFrame(1, c1Body);
  const c2 = encodeFrame(2, c2Body);
  // Push frame 1 (40B) + first 15B of frame 2 -> head=0, tail=55 (cap=64).
  compactFramer.push(concatBytes([c1, c2.subarray(0, 15)]));
  const gotC1 = compactFramer.next();
  assert.ok(gotC1);
  assert.deepEqual(gotC1.body, c1Body);
  const backingBeforeCompact = gotC1.body.buffer;
  assert.equal(compactFramer.next(), null);
  assert.equal(compactFramer.buffered(), 15);
  assert.equal(compactFramer.capacity(), 64);
  // Now head=40, tail=55. Pushing remaining 15B makes tail+15=70 > 64, while avail+15=30 <= 64 -> must compact in place!
  compactFramer.push(c2.subarray(15));
  assert.equal(compactFramer.capacity(), 64, 'compaction must reuse buffer without growing');
  const gotC2 = compactFramer.next();
  assert.ok(gotC2);
  assert.equal(gotC2.kind, 2);
  assert.equal(gotC2.body.buffer, backingBeforeCompact, 'in-place copyWithin compaction must reuse the exact same ArrayBuffer');
  assert.deepEqual(gotC2.body, c2Body);
  assert.equal(compactFramer.buffered(), 0);

  // 3. Geometric growth past shrinkCap, shrink back to initCap on drain, and preserved returned subarray.
  const bigBody = makePattern(600 * 1024, 30);
  const bigFrame = encodeFrame(1, bigBody);
  const shrinkFramer = createVideoFramer(); // default 64 KiB init, 512 KiB shrink threshold
  let gotBig = null;
  for (let off = 0; off < bigFrame.length; off += 16 * 1024) {
    shrinkFramer.push(bigFrame.subarray(off, Math.min(bigFrame.length, off + 16 * 1024)));
    const m = shrinkFramer.next();
    if (m) gotBig = m;
  }
  assert.ok(gotBig, '600 KiB frame must complete across 16 KiB chunks');
  assert.equal(shrinkFramer.buffered(), 0);
  assert.equal(shrinkFramer.capacity(), VIDEO_FRAME_INIT_CAP, 'buffer must shrink back to 64 KiB once drained');
  // Subsequent writes into the shrunk buffer must NOT clobber the already-returned big subarray view.
  shrinkFramer.push(encodeFrame(2, makePattern(128, 31)));
  const smallFollow = shrinkFramer.next();
  assert.ok(smallFollow);
  assert.notEqual(gotBig.body.buffer, smallFollow.body.buffer);
  assert.deepEqual(gotBig.body, bigBody, 'returned subarray from pre-shrink buffer must remain intact');

  // 4. Prime-sized arbitrary chunk splits across 80 mixed frames.
  const mixSpecs = [];
  for (let i = 0; i < 80; i++) {
    const len = i % 13 === 0 ? 0 : i % 17 === 0 ? 4096 + i * 37 : (i * 97) % 1500;
    mixSpecs.push([i % 4, makePattern(len, 100 + i)]);
  }
  const mixStream = concatBytes(mixSpecs.map(([k, b]) => encodeFrame(k, b)));
  const mixFramer = createVideoFramer({ initCap: 512, shrinkCap: 4096 });
  const chunkSizes = [1, 3, 7, 13, 29, 101, 509, 2003, 4099];
  const mixOut = [];
  let pos = 0;
  let step = 0;
  while (pos < mixStream.length) {
    const sz = chunkSizes[step++ % chunkSizes.length];
    mixFramer.push(mixStream.subarray(pos, Math.min(mixStream.length, pos + sz)));
    pos += sz;
    for (let m; (m = mixFramer.next()); ) {
      mixOut.push([m.kind, Uint8Array.from(m.body)]);
    }
  }
  assert.equal(mixFramer.buffered(), 0);
  assert.equal(mixOut.length, mixSpecs.length);
  for (let i = 0; i < mixSpecs.length; i++) {
    assert.equal(mixOut[i][0], mixSpecs[i][0]);
    assert.deepEqual(mixOut[i][1], mixSpecs[i][1]);
  }
});

test('video_framer_rejects_oversized_frames_immediately_and_recovers', () => {
  // 1. Exact boundary maxFrameBytes is accepted; maxFrameBytes + 1 is rejected on the 5-byte header alone.
  const framer = createVideoFramer({ initCap: 64, shrinkCap: 256, maxFrameBytes: 128 });
  const exactBody = makePattern(128, 40);
  framer.push(encodeFrame(1, exactBody));
  const exact = framer.next();
  assert.ok(exact);
  assert.deepEqual(exact.body, exactBody);
  assert.equal(framer.buffered(), 0);

  const overHeader = new Uint8Array([1, 0, 0, 0, 129]); // len = 129 > 128, no payload sent yet
  const capBeforeOver = framer.capacity();
  framer.push(overHeader);
  assert.throws(() => framer.next(), RangeError, 'len = maxFrameBytes + 1 must throw immediately on header');
  assert.equal(framer.buffered(), 0, 'failed oversized header must reset buffered state');
  assert.equal(framer.capacity(), capBeforeOver, 'oversized header must never trigger payload-sized allocation');

  // Fresh framer stays at initCap when rejecting an oversized header.
  const freshOver = createVideoFramer({ initCap: 64, shrinkCap: 256, maxFrameBytes: 128 });
  freshOver.push(overHeader);
  assert.throws(() => freshOver.next(), RangeError);
  assert.equal(freshOver.capacity(), 64);

  // 2. High-bit lengths (0x80000000 and 0xFFFFFFFF) split across chunks verify unsigned `>>> 0` parsing.
  for (const [b1, b2, b3, b4] of [[0x80, 0x00, 0x00, 0x00], [0xff, 0xff, 0xff, 0xff]]) {
    const highFramer = createVideoFramer();
    highFramer.push(new Uint8Array([2, b1]));
    assert.equal(highFramer.next(), null);
    highFramer.push(new Uint8Array([b2, b3, b4]));
    assert.throws(() => highFramer.next(), RangeError, 'high-bit u32 length must be treated as unsigned and rejected');
    assert.equal(highFramer.buffered(), 0);
    assert.equal(highFramer.capacity(), VIDEO_FRAME_INIT_CAP);
  }

  // 3. Default 16 MiB + 1 header is rejected immediately without allocating 16 MiB.
  const defFramer = createVideoFramer();
  const over16M = VIDEO_FRAME_MAX_LEN + 1;
  defFramer.push(new Uint8Array([
    1,
    (over16M >>> 24) & 0xff,
    (over16M >>> 16) & 0xff,
    (over16M >>> 8) & 0xff,
    over16M & 0xff,
  ]));
  assert.throws(() => defFramer.next(), RangeError);
  assert.equal(defFramer.capacity(), VIDEO_FRAME_INIT_CAP);

  // 4. Valid frame followed by an oversized header in the same chunk delivers the valid frame first, then throws & recovers.
  const okBody = makePattern(16, 41);
  const badTail = new Uint8Array([2, 0, 0, 1, 0, 0xaa, 0xbb]); // len = 256 > 128 + trailing garbage
  framer.push(concatBytes([encodeFrame(2, okBody), badTail]));
  const first = framer.next();
  assert.ok(first);
  assert.deepEqual(first.body, okBody);
  assert.throws(() => framer.next(), RangeError);
  assert.equal(framer.buffered(), 0);

  // After reset, a fresh valid frame parses cleanly.
  const afterBody = makePattern(12, 42);
  framer.push(encodeFrame(1, afterBody));
  const after = framer.next();
  assert.ok(after);
  assert.deepEqual(after.body, afterBody);
});

test('start_video_uses_video_framer_across_async_config_and_rejects_oversized', async () => {
  const startVideoMatch = html.match(/^async function startVideo\([^]*?^}/m);
  assert.ok(startVideoMatch, 'startVideo exists in viewerPage()');

  async function runStream(chunks, { supported = true } = {}) {
    const decoded = [];
    const configured = [];
    const endedCalls = [];
    const V = { ctrl: null, got: false, dec: null, ts: 0, bytes: 0, recv: 0, rot: null };
    let idx = 0;

    class FakeEncodedVideoChunk {
      constructor({ type, timestamp, data }) {
        // Spec-accurate synchronous copy of the subarray view.
        this.type = type;
        this.timestamp = timestamp;
        this.data = Uint8Array.from(data);
      }
    }

    class FakeVideoDecoder {
      static async isConfigSupported(cfg) {
        // Yield a microtask to verify subarray safety across await inside kind === 0.
        await Promise.resolve();
        return { supported, config: cfg };
      }
      constructor() {
        this.state = 'unconfigured';
      }
      configure(cfg) {
        this.state = 'configured';
        configured.push(cfg);
      }
      decode(chunk) {
        decoded.push(chunk);
      }
      close() {
        this.state = 'closed';
      }
    }

    const ctx = {
      V,
      S: { size: { w: 393, h: 852 } },
      LANG: 'zh',
      AbortController,
      TextDecoder,
      Uint8Array,
      VideoDecoder: FakeVideoDecoder,
      EncodedVideoChunk: FakeEncodedVideoChunk,
      lowBandwidthOn: () => false,
      loggedOut: () => false,
      stopVideo: () => { V.ctrl?.abort(); V.ctrl = null; },
      videoEnded: (dev, got, refused) => endedCalls.push({ dev, got, refused }),
      fetch: async () => ({
        ok: true,
        status: 200,
        body: {
          getReader() {
            return {
              async read() {
                if (idx >= chunks.length) return { done: true, value: undefined };
                return { done: false, value: chunks[idx++] };
              },
            };
          },
        },
      }),
    };

    const { startVideo } = runInNewContext(
      framerSrc + '\n' + startVideoMatch[0] + '\n({ startVideo })',
      ctx,
    );
    await startVideo('udid=u1&feed=f1', true);
    return { V, decoded, configured, endedCalls };
  }

  // Pack kind=0 (async config), kind=3 (rotation), kind=1 (keyframe), and split kind=2 (delta) across two chunks.
  const cfg = new TextEncoder().encode(JSON.stringify({ codec: 'hev1.1.6.L30.90', annexb: true, encoder: 'iPhone', stream: 's1' }));
  const rot = new TextEncoder().encode(JSON.stringify({ rotation: 90 }));
  const key = makePattern(64, 50);
  const delta = makePattern(96, 51);
  const deltaFramed = encodeFrame(2, delta);

  const chunk1 = concatBytes([
    encodeFrame(0, cfg),
    encodeFrame(3, rot),
    encodeFrame(1, key),
    deltaFramed.subarray(0, 23),
  ]);
  const chunk2 = deltaFramed.subarray(23);

  const okRun = await runStream([chunk1, chunk2]);
  assert.equal(okRun.configured.length, 1);
  assert.equal(okRun.configured[0].codec, 'hev1.1.6.L30.90');
  assert.equal(okRun.V.rot, 90);
  assert.equal(okRun.V.codecName, 'HEVC');
  assert.equal(okRun.V.stream, 's1');
  assert.equal(okRun.decoded.length, 2);
  assert.equal(okRun.decoded[0].type, 'key');
  assert.deepEqual(okRun.decoded[0].data, key);
  assert.equal(okRun.decoded[1].type, 'delta');
  assert.deepEqual(okRun.decoded[1].data, delta);
  assert.deepEqual(okRun.endedCalls, [{ dev: true, got: false, refused: false }], 'clean EOF calls ended(false)');

  // Oversized frame in stream triggers ended(false) (reconnect/retry, not permanent refused).
  const badLen = VIDEO_FRAME_MAX_LEN + 1;
  const badHeader = new Uint8Array([
    1,
    (badLen >>> 24) & 0xff,
    (badLen >>> 16) & 0xff,
    (badLen >>> 8) & 0xff,
    badLen & 0xff,
  ]);
  const overRun = await runStream([concatBytes([encodeFrame(0, cfg), badHeader])]);
  assert.equal(overRun.configured.length, 1);
  assert.equal(overRun.decoded.length, 0);
  assert.deepEqual(overRun.endedCalls, [{ dev: true, got: false, refused: false }]);
});
