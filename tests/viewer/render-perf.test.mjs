import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { bootViewer, viewerPage } from './page.mjs';

function encodeMsg(kind, payload) {
  const bytes = payload instanceof Uint8Array ? payload : new TextEncoder().encode(JSON.stringify(payload));
  const out = new Uint8Array(5 + bytes.length);
  out[0] = kind;
  const view = new DataView(out.buffer);
  view.setUint32(1, bytes.length, false);
  out.set(bytes, 5);
  return out;
}

function concatBytes(parts) {
  const total = parts.reduce((n, p) => n + p.length, 0);
  const out = new Uint8Array(total);
  let off = 0;
  for (const p of parts) { out.set(p, off); off += p.length; }
  return out;
}

function makeVideoFrame(w, h, id, closed) {
  return {
    id,
    displayWidth: w,
    displayHeight: h,
    close() { closed.push(id); },
  };
}

test('canvas requests 2d context with { alpha: false }', () => {
  const html = viewerPage();
  assert.match(
    html,
    /getContext\(\s*['"]2d['"]\s*,\s*\{\s*alpha:\s*false\s*\}\s*\)/,
    'live video canvas must request opaque 2d context with { alpha: false }',
  );
});

test('WebCodecs onFrame draws first frame immediately for background-tab safety, coalesces steady-state frames via rAF, and closes superseded or stopped pending frames', async () => {
  const drawn = [];
  const closed = [];
  const rAFs = [];
  let decOutput = null;
  let releaseRead = null;
  let readCount = 0;

  class FakeVideoDecoder {
    static async isConfigSupported() { return { supported: true }; }
    constructor({ output }) {
      this.state = 'unconfigured';
      this.decodeQueueSize = 0;
      decOutput = output;
    }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { this.state = 'closed'; }
  }
  class FakeEncodedVideoChunk {
    constructor(init) { Object.assign(this, init); }
  }

  const initChunk = encodeMsg(0, { codec: 'hev1.1.6.L120.B0', annexb: true, stream: 's1' });
  const page = bootViewer({
    VideoDecoder: FakeVideoDecoder,
    EncodedVideoChunk: FakeEncodedVideoChunk,
    fetch: url => {
      if (url.startsWith('/video?')) {
        return Promise.resolve({
          ok: true,
          status: 200,
          body: {
            getReader() {
              return {
                async read() {
                  readCount++;
                  if (readCount === 1) return { done: false, value: initChunk };
                  return new Promise(res => { releaseRead = res; });
                },
              };
            },
          },
        });
      }
      return new Promise(() => {});
    },
  });

  // Intercept requestAnimationFrame / cancelAnimationFrame on the booted page; verify first-frame
  // readiness, rAF coalescing, frame.close() lifecycle, and stopVideo() cleanup end-to-end.
  page.ctx.requestAnimationFrame = fn => {
    const rec = { fn, cleared: false };
    rAFs.push(rec);
    return rAFs.length;
  };
  page.ctx.cancelAnimationFrame = id => {
    if (rAFs[id - 1]) rAFs[id - 1].cleared = true;
  };

  page.S.mode = 'live';
  page.S.udid = 'PHONE-RAF';
  page.S.deviceVideo = true;
  page.S.video = 'h264';
  page.S.family = 'iphone';
  page.S.size = { w: 390, h: 844 };
  page.S.display = { id: 'd1', width: 390, height: 844, rotation: 0 };
  page.connect();

  const firstFrameTimer = page.timers.findLast(t => t.kind === 'timeout' && t.ms === 9000);
  assert.ok(firstFrameTimer, 'connect() arms 9s firstFrameTimer');

  // Wait for /video fetch + config + VideoDecoder setup.
  for (let i = 0; i < 10 && !decOutput; i++) await Promise.resolve();
  assert.ok(decOutput, 'VideoDecoder output callback registered');

  // 1. First frame: even with NO rAF firing (simulating background tab), V.got/V.frameRotation/canvas size
  //    update immediately and firstFrameTimer is cleared so background tabs never fall back to MJPEG.
  decOutput(makeVideoFrame(780, 1688, 'f1', closed));
  assert.equal(page.V.got, true, 'V.got set immediately inside onFrame');
  assert.equal(page.V.frameRotation, 0, 'V.frameRotation set immediately inside onFrame');
  assert.equal(page.el('live-v').width, 780, 'canvas width updated immediately on first frame');
  assert.equal(page.el('live-v').height, 1688, 'canvas height updated immediately on first frame');
  assert.equal(firstFrameTimer.cleared, true, 'firstFrameTimer cleared before rAF fires');
  assert.deepEqual(closed, ['f1'], 'first frame drawn and closed immediately');
  assert.equal(rAFs.length, 0, 'first frame did not queue a duplicate rAF');

  // 2. Steady-state burst of 3 same-size frames before next vsync (with a 0 -> 180 rotation on f4).
  closed.length = 0;
  decOutput(makeVideoFrame(780, 1688, 'f2', closed));
  decOutput(makeVideoFrame(780, 1688, 'f3', closed));
  page.V.rot = 180;
  decOutput(makeVideoFrame(780, 1688, 'f4', closed));
  assert.equal(rAFs.length, 1, 'three steady-state frames coalesce into one rAF');
  assert.deepEqual(closed, ['f2', 'f3'], 'superseded pending frames are closed immediately');
  assert.equal(page.V.frameRotation, 180, 'V.frameRotation updates immediately in onFrame');
  assert.equal(page.V.pending.frame.id, 'f4');
  assert.equal(page.V.pending.r, 180, 'pending slot captures rotation snapshot for f4');

  // Fire the single coalesced rAF: draws f4 and closes f4.
  rAFs[0].fn();
  assert.deepEqual(closed, ['f2', 'f3', 'f4']);
  assert.equal(page.V.pending, null);
  assert.equal(page.V.raf, 0);

  // 3. Pending frame queued, then stopVideo() runs before rAF: cancels rAF and closes pending frame (no GPU leak).
  closed.length = 0;
  decOutput(makeVideoFrame(780, 1688, 'f5', closed));
  assert.equal(rAFs.length, 2);
  assert.ok(page.V.pending);
  page.ctx.stopVideo();
  assert.equal(rAFs[1].cleared, true, 'stopVideo cancels pending rAF');
  assert.deepEqual(closed, ['f5'], 'stopVideo immediately closes pending VideoFrame');
  assert.equal(page.V.pending, null);
  assert.equal(page.V.raf, 0);

  if (releaseRead) releaseRead({ done: true });

  // 4. Verify drawImage & rotate calls directly via isolated startVideo context when rAF fires for a coalesced frame.
  const html = viewerPage();
  const src = ['function wdaTurn', 'function panelTurn', 'function dims', 'async function startVideo']
    .map(name => html.match(new RegExp(`^${name}\\([^]*?^}`, 'm'))[0]).join('\n');
  let isoOutput = null, isoRelease = null, isoReads = 0;
  const isoRafs = [], isoClosed = [];
  const isoCtx = {
    V: { ts: 0, bytes: 0, recv: 0, rot: 0, ctrl: null, dec: null, got: false, pending: null, raf: 0 },
    S: { mode: 'live', stream: 'ok', family: 'iphone', deviceVideo: true, size: { w: 390, h: 844 }, display: { id: 'd', width: 390, height: 844, rotation: 0 } },
    cv: { width: 0, height: 0 },
    cvx: {
      save() {}, restore() {}, translate() {},
      rotate(rad) { drawn.push({ rotateDeg: Math.round(rad * 180 / Math.PI) }); },
      drawImage(f) { drawn.push({ id: f.id }); },
    },
    LANG: 'zh', picW: () => isoCtx.cv.width, picH: () => isoCtx.cv.height,
    refreshFrame() {}, stopVideo() {}, videoEnded() {}, lowBandwidthOn: () => false, loggedOut: () => false,
    AbortController, TextDecoder, Uint8Array,
    requestAnimationFrame: fn => { isoRafs.push(fn); return isoRafs.length; },
    cancelAnimationFrame() {},
    createVideoFramer: () => {
      let sent = false;
      return {
        push() {},
        next: () => sent ? null : (sent = true, { kind: 0, body: new TextEncoder().encode(JSON.stringify({ codec: 'hev1', annexb: true })) }),
      };
    },
    EncodedVideoChunk: class {},
    VideoDecoder: class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) { isoOutput = output; }
      configure() { this.state = 'configured'; }
      decode() {}
    },
    fetch: async () => ({
      ok: true,
      body: {
        getReader: () => ({
          read: () => (++isoReads === 1 ? Promise.resolve({ done: false, value: new Uint8Array(1) }) : new Promise(r => { isoRelease = r; })),
        }),
      },
    }),
  };
  const { startVideo } = runInNewContext(`${src}\n({ startVideo })`, isoCtx);
  const runIso = startVideo('', true);
  for (let i = 0; i < 10 && !isoOutput; i++) await Promise.resolve();
  isoOutput(makeVideoFrame(780, 1688, 'a1', isoClosed));
  drawn.length = 0;
  isoOutput(makeVideoFrame(780, 1688, 'a2', isoClosed));
  isoCtx.V.rot = 180;
  isoOutput(makeVideoFrame(780, 1688, 'a3', isoClosed));
  assert.equal(drawn.length, 0, 'steady-state burst waits for rAF before drawing');
  assert.equal(isoRafs.length, 1);
  isoRafs[0]();
  assert.deepEqual(drawn, [{ rotateDeg: 180 }, { id: 'a3' }], 'coalesced rAF draws only the latest frame with its 180deg rotation');
  assert.deepEqual(isoClosed, ['a1', 'a2', 'a3']);
  isoRelease({ done: true });
  await runIso;
});

test('WebCodecs decodeQueueSize backpressure pauses rd.read without dropping delta frames and resumes on dequeue', async () => {
  const html = viewerPage();
  const src = ['function wdaTurn', 'function panelTurn', 'function dims', 'async function startVideo']
    .map(name => html.match(new RegExp(`^${name}\\([^]*?^}`, 'm'))[0]).join('\n');

  const decoded = [];
  const reads = [];
  let decInstance = null;

  class BackpressureDecoder {
    static async isConfigSupported() { return { supported: true }; }
    constructor() {
      this.state = 'unconfigured';
      this.decodeQueueSize = 0;
      this._listeners = new Set();
      decInstance = this;
    }
    configure() { this.state = 'configured'; }
    decode(chunk) {
      decoded.push({ type: chunk.type, firstByte: chunk.data[0] });
      this.decodeQueueSize += 1;
    }
    addEventListener(type, fn) { if (type === 'dequeue') this._listeners.add(fn); }
    removeEventListener(type, fn) { if (type === 'dequeue') this._listeners.delete(fn); }
    drainTo(n) {
      this.decodeQueueSize = n;
      for (const fn of [...this._listeners]) fn();
    }
    close() { this.state = 'closed'; }
  }

  // Chunk 1: config + 1 keyframe + 9 deltas (10 frames in ONE read) -> pauses at 8 before decoding frames 9-10.
  const batch1 = concatBytes([
    encodeMsg(0, { codec: 'hev1.1.6.L120.B0', annexb: true }),
    encodeMsg(1, new Uint8Array([10])),
    ...[11, 12, 13, 14, 15, 16, 17, 18, 19].map(b => encodeMsg(2, new Uint8Array([b]))),
  ]);
  // Chunk 2: 2 more deltas that must wait until decoder drains, and must NEVER be dropped.
  const batch2 = concatBytes([
    encodeMsg(2, new Uint8Array([20])),
    encodeMsg(2, new Uint8Array([21])),
  ]);
  const chunks = [batch1, batch2];

  const timers = [];
  const ctx = {
    V: { ts: 0, bytes: 0, recv: 0, rot: null, ctrl: null, dec: null, got: false, pending: null, raf: 0 },
    S: { mode: 'live', stream: 'ok', family: 'iphone', deviceVideo: true, size: { w: 390, h: 844 }, display: { id: 'd', width: 390, height: 844, rotation: 0 } },
    cv: { width: 0, height: 0 },
    cvx: { save() {}, restore() {}, translate() {}, rotate() {}, drawImage() {} },
    LANG: 'zh',
    picW: () => 0, picH: () => 0,
    refreshFrame() {}, stopVideo() {}, videoEnded() {}, lowBandwidthOn: () => false, loggedOut: () => false,
    AbortController, TextDecoder, Uint8Array,
    setTimeout: (fn, ms) => timers.push({ fn, ms, cleared: false }),
    clearTimeout: id => { if (timers[id - 1]) timers[id - 1].cleared = true; },
    createVideoFramer: (() => {
      const m = html.match(/^const VIDEO_FRAME_INIT_CAP[\s\S]*?^function createVideoFramer\([^]*?^}/m);
      return runInNewContext(`${m[0]}\ncreateVideoFramer`, { Uint8Array, Number, Math, RangeError });
    })(),
    EncodedVideoChunk: class { constructor(init) { this.type = init.type; this.data = Uint8Array.from(init.data); } },
    VideoDecoder: BackpressureDecoder,
    fetch: async () => ({
      ok: true,
      body: {
        getReader() {
          let i = 0;
          return {
            async read() {
              reads.push(i);
              if (i < chunks.length) return { done: false, value: chunks[i++] };
              return { done: true, value: undefined };
            },
          };
        },
      },
    }),
  };

  const { startVideo } = runInNewContext(`${src}\n({ startVideo })`, ctx);
  const running = startVideo('', true);

  // Let batch1 read and decode; loop must pause BEFORE reading batch2 because decodeQueueSize === 8.
  for (let i = 0; i < 20; i++) await Promise.resolve();
  assert.equal(reads.length, 1, 'rd.read() paused once decodeQueueSize reached high water mark (8)');
  assert.equal(decoded.length, 8, 'all 8 frames from chunk 1 were decoded');
  assert.equal(decInstance.decodeQueueSize, 8);

  // Partial drain to 6 (still > low water mark 4) keeps stream paused.
  decInstance.drainTo(6);
  for (let i = 0; i < 10; i++) await Promise.resolve();
  assert.equal(reads.length, 1, 'still paused while decodeQueueSize > low water mark (4)');

  // Drain to 4 (<= low water mark): stream resumes, decodes remaining frames 9-10 in chunk 1 (queue 4->6),
  // reads batch2 (frames 11-12, queue 6->8), and pauses once more before reading chunk 3 (EOF).
  decInstance.drainTo(4);
  for (let i = 0; i < 20; i++) await Promise.resolve();
  assert.equal(reads.length, 2, 'resumed rd.read() for batch2 and paused again once decodeQueueSize hit 8');
  assert.equal(decoded.length, 12, 'decoded remaining intra-chunk frames and batch2 in order');
  assert.equal(decInstance.decodeQueueSize, 8);

  // Drain to 2: stream resumes for EOF and exits cleanly.
  decInstance.drainTo(2);
  await running;
  assert.equal(reads.length, 3, 'resumed rd.read() for EOF after second drain');
  assert.deepEqual(
    decoded.map(d => [d.type, d.firstByte]),
    [
      ['key', 10], ['delta', 11], ['delta', 12], ['delta', 13],
      ['delta', 14], ['delta', 15], ['delta', 16], ['delta', 17],
      ['delta', 18], ['delta', 19], ['delta', 20], ['delta', 21],
    ],
    'zero delta frames dropped under intra-chunk or cross-chunk backpressure',
  );
  assert.equal(timers[0].cleared, true, 'first safety timeout cleared cleanly upon dequeue');
  assert.equal(timers[1].cleared, true, 'second safety timeout cleared cleanly upon dequeue');
});

test('idle 1s bitrate interval skips redundant #feed-text updates when bytes and rate stay 0', () => {
  const page = bootViewer();
  page.S.mode = 'live';
  page.S.stream = 'ok';
  page.S.dstatus = { route: 'native' };
  page.S.display = { id: 'd1', width: 390, height: 844, rotation: 0 };
  page.el('live-v').width = 390;
  page.el('live-v').height = 844;
  page.V.on = true;
  page.V.got = true;
  page.V.device = true;
  page.V.frameRotation = 0;
  page.V.rate = null;
  page.V.bytes = 0;

  const feedText = page.el('feed-text');
  let writes = 0;
  let current = feedText.textContent;
  Object.defineProperty(feedText, 'textContent', {
    get: () => current,
    set: v => { writes++; current = v; },
    configurable: true,
  });

  const rateInterval = page.timers.find(t => t.kind === 'interval' && t.ms === 1000 && String(t.fn).includes('V.bytes'));
  assert.ok(rateInterval, '1s bitrate interval registered');

  // First idle second transitions V.rate null -> 0 (updates once).
  rateInterval.fn();
  assert.equal(page.V.rate, 0);
  assert.equal(writes, 1);

  // Subsequent idle seconds (bytes=0, rate=0) must not touch #feed-text.
  rateInterval.fn();
  rateInterval.fn();
  assert.equal(writes, 1, 'consecutive idle seconds skip redundant renderFeed()');

  // Traffic resumes: updates #feed-text.
  page.V.bytes = 4096;
  rateInterval.fn();
  assert.equal(page.V.rate, 4096);
  assert.equal(writes, 2);

  // Returning to idle updates once (4096 -> 0), then stops updating again.
  rateInterval.fn();
  assert.equal(page.V.rate, 0);
  assert.equal(writes, 3);
  rateInterval.fn();
  assert.equal(writes, 3);
});

test('pointerdown and wheel always re-measure stage rect on gesture start while pointermove and wheel ticks reuse it, and hoverDot uses rAF + CSS transform', async () => {
  const touchCalls = [];
  const page = bootViewer({
    fetch: (url, init) => {
      if (url === '/api/touch') {
        touchCalls.push(JSON.parse(init.body));
        return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true }) });
      }
      return new Promise(() => {});
    },
  });

  const stage = page.el('stage');
  page.S.mode = 'live';
  page.S.udid = 'PHONE-GEO';
  page.S.stream = 'ok';
  page.S.liveTouch = true;
  page.S.hidCapable = true;
  page.S.display = { id: 'v1', width: 390, height: 844, rotation: 0 };
  page.V.on = true;
  page.V.got = true;
  page.el('live-v').width = 390;
  page.el('live-v').height = 844;

  let stageLeft = 100;
  let rectReads = 0;
  stage.getBoundingClientRect = () => {
    rectReads++;
    return { left: stageLeft, top: 50, right: stageLeft + 390, bottom: 894, width: 390, height: 844 };
  };

  // 1. Hover: pointerenter measures once; 4 pointermoves reuse cached rect and coalesce hoverDot into 1 rAF.
  const rafBefore = page.timers.length;
  stage.dispatchEvent({ type: 'pointerenter', clientX: 150, clientY: 150, pointerType: 'mouse' });
  assert.equal(rectReads, 1, 'pointerenter measures stage rect once');
  for (const x of [160, 170, 180, 190]) {
    stage.dispatchEvent({ type: 'pointermove', pointerId: 1, clientX: x, clientY: 150, pointerType: 'mouse' });
  }
  assert.equal(rectReads, 1, 'steady hover pointermoves reuse cached stage rect (0 extra layout reads)');
  const hoverRafs = page.timers.slice(rafBefore).filter(t => t.kind === 'raf');
  assert.equal(hoverRafs.length, 1, '4 hover pointermoves coalesce into 1 rAF');
  hoverRafs[0].fn();

  const marks = page.el('marks');
  const dot = marks.children.find(c => c.getAttribute('class') === 'hover-dot');
  assert.ok(dot, 'hoverDot appended to #marks on rAF');
  assert.equal(dot.style.transform, 'translate(90px, 100px)', 'hoverDot moves via CSS transform');
  assert.equal(dot.getAttribute('transform'), null, 'hoverDot no longer mutates SVG transform attribute');

  // Let pointerenter's warm-up prepare finish before testing pointerdown.
  for (let i = 0; i < 6; i++) await Promise.resolve();

  // 2. Stage shifts horizontally WITHOUT firing ResizeObserver (e.g. sidebar toggle / scroll):
  //    pointerdown MUST re-measure stage.getBoundingClientRect(), and drag pointermoves MUST reuse down.rect.
  stageLeft = 220;
  rectReads = 0;
  touchCalls.length = 0;
  stage.dispatchEvent({ type: 'pointerdown', button: 0, pointerId: 1, clientX: 320, clientY: 250, pointerType: 'mouse' });
  assert.equal(rectReads, 1, 'pointerdown always re-measures fresh stage rect');
  assert.equal(touchCalls[0].phase, 'down');
  assert.deepEqual([touchCalls[0].x, touchCalls[0].y], [100, 200], 'pointerdown uses newly shifted stageLeft=220');

  stage.dispatchEvent({ type: 'pointermove', pointerId: 1, clientX: 350, clientY: 270, pointerType: 'mouse' });
  stage.dispatchEvent({ type: 'pointermove', pointerId: 1, clientX: 370, clientY: 290, pointerType: 'mouse' });
  assert.equal(rectReads, 1, 'drag pointermoves reuse gesture rect with 0 getBoundingClientRect calls');

  // Releasing pointer before hover rAF fires must NOT leave .pressed stuck on hoverDot.
  const dragRaf = page.timers.findLast(t => t.kind === 'raf' && !t.cleared);
  stage.dispatchEvent({ type: 'pointerup', pointerId: 1, clientX: 370, clientY: 290, pointerType: 'mouse' });
  dragRaf.fn();
  assert.equal(dot.classList.contains('pressed'), false, 'applyHoverDot reads live down state so pointerup never leaves .pressed stuck');

  // 3. Stage shifts again before a wheel gesture: wheel start MUST re-measure, consecutive wheel ticks reuse W.rect.
  stageLeft = 300;
  rectReads = 0;
  stage.dispatchEvent({ type: 'wheel', clientX: 400, clientY: 300, deltaX: 0, deltaY: 20, deltaMode: 0 });
  assert.equal(rectReads, 1, 'wheel gesture start re-measures stage rect exactly once (not 3-4x)');
  assert.deepEqual([page.W.start.x, page.W.start.y], [100, 250], 'wheel start reflects shifted stageLeft=300');

  stage.dispatchEvent({ type: 'wheel', clientX: 400, clientY: 300, deltaX: 0, deltaY: 20, deltaMode: 0 });
  stage.dispatchEvent({ type: 'wheel', clientX: 400, clientY: 300, deltaX: 0, deltaY: 20, deltaMode: 0 });
  assert.equal(rectReads, 1, 'consecutive wheel ticks within same gesture reuse W.rect (0 extra layout reads)');

  // 4. Mid-gesture window resize invalidates cached & active gesture rects so the next wheel tick re-measures.
  page.ctx.dispatchWindowEvent('resize');
  stage.dispatchEvent({ type: 'wheel', clientX: 400, clientY: 300, deltaX: 0, deltaY: 20, deltaMode: 0 });
  assert.equal(rectReads, 2, 'window resize invalidates active gesture rect');
});

test('task SSE step/note bursts coalesce into one rAF and incrementally replace only the active task <li>', async () => {
  const page = bootViewer();
  const { ctx, S, el } = page;
  Object.assign(S, { mode: 'live', udid: 'phone', agent: 'claude' });

  class FakeES {
    static CLOSED = 2;
    constructor(url) { this.url = url; this.on = {}; this.readyState = 0; }
    addEventListener(name, f) { this.on[name] = f; }
    close() { this.readyState = 2; }
    emit(name, data) { this.on[name]({ data: JSON.stringify(data) }); }
  }
  ctx.EventSource = FakeES;

  // Populate 10 historical tasks + 1 active task, and simulate real browser DOM children + <template> parsing.
  const turnsEl = el('turns');
  const histNodes = [];
  for (let i = 1; i <= 10; i++) {
    const id = `t${i}`;
    S.tasks.push({ id, prompt: `old ${i}`, status: 'success', steps: [], startedAt: i * 1000, endedAt: i * 1000 + 500, source: 'live' });
    const li = page.doc.createElement('li');
    li.className = 'turn';
    li.dataset.taskId = id;
    turnsEl.appendChild(li);
    histNodes.push(li);
  }
  S.seq = 10;

  // Support <template> parsing for incremental single-<li> replacement in our lightweight DOM sandbox.
  const origCreate = page.doc.createElement.bind(page.doc);
  page.doc.createElement = tag => {
    const node = origCreate(tag);
    if (String(tag).toLowerCase() === 'template') {
      let parsed = null;
      Object.defineProperty(node, 'innerHTML', {
        get: () => parsed?.innerHTML || '',
        set: htmlStr => {
          const li = origCreate('li');
          li.className = 'turn';
          const m = htmlStr.match(/data-task-id="([^"]+)"/);
          if (m) li.dataset.taskId = m[1];
          li.innerHTML = htmlStr;
          parsed = li;
        },
        configurable: true,
      });
      node.content = { get firstElementChild() { return parsed; } };
    }
    return node;
  };

  await ctx.adoptTask([{ id: 'remote-11', state: 'running', owner: 'claude', title: 'Active task' }]);
  const active = S.tasks.at(-1);
  assert.equal(S.tasks.length, 11);

  // Put real <li> nodes back in turnsEl as a browser would after adoptTask's initial full renderAll().
  turnsEl.children.length = 0;
  for (const li of histNodes) turnsEl.appendChild(li);
  const activeLi = origCreate('li');
  activeLi.className = 'turn';
  activeLi.dataset.taskId = active.id;
  turnsEl.appendChild(activeLi);

  // Instrument full innerHTML rewrites on turnsEl and localStorage writes.
  let fullHtmlWrites = 0;
  let lastInnerHtml = turnsEl.innerHTML;
  Object.defineProperty(turnsEl, 'innerHTML', {
    get: () => lastInnerHtml,
    set: v => { fullHtmlWrites++; lastInnerHtml = v; },
    configurable: true,
  });
  let storageWrites = 0;
  const origSetItem = ctx.localStorage.setItem.bind(ctx.localStorage);
  ctx.localStorage.setItem = (k, v) => { if (k.includes('tasks')) storageWrites++; return origSetItem(k, v); };

  const rafBefore = page.timers.length;
  for (let i = 1; i <= 15; i++) {
    active.es.emit('step', { id: i, tool: 'iphone_tap', status: 'ok', thought: `step ${i}` });
  }
  active.es.emit('note', { id: 1, text: '补充一句', status: 'pending' });

  // During the burst: 0 full rewrites, 0 debounced saveTasks timers armed, exactly 1 rAF scheduled.
  const turnRafs = page.timers.slice(rafBefore).filter(t => t.kind === 'raf');
  const burstSaveTimers = page.timers.slice(rafBefore).filter(t => t.kind === 'timeout' && t.ms === 300);
  assert.equal(turnRafs.length, 1, '16 SSE step/note events coalesce into a single rAF');
  assert.equal(fullHtmlWrites, 0, 'no synchronous full turnsEl.innerHTML rewrite during SSE burst');
  assert.equal(burstSaveTimers.length, 0, 'saveTasks deferred until single rAF flush');

  // Fire the single rAF: only the active task's <li> is replaced; all 10 historical <li> nodes stay intact.
  const timersBeforeFlush = page.timers.length;
  turnRafs[0].fn();
  const flushSaveTimers = page.timers.slice(timersBeforeFlush).filter(t => t.kind === 'timeout' && t.ms === 300);
  assert.equal(fullHtmlWrites, 0, 'incremental update never rewrote full turnsEl.innerHTML');
  assert.equal(flushSaveTimers.length, 1, 'saveTasks scheduled once for the whole burst');
  flushSaveTimers[0].fn();
  assert.equal(storageWrites, 1, 'localStorage persisted once after debounce');
  for (let i = 0; i < 10; i++) {
    assert.strictEqual(turnsEl.children[i], histNodes[i], `historical task <li> #${i} was untouched`);
  }
  assert.notStrictEqual(turnsEl.children[10], activeLi, 'active task <li> was replaced incrementally');
  assert.equal(turnsEl.children[10].dataset.taskId, active.id);
  assert.match(turnsEl.children[10].innerHTML, /step 15/);
  assert.match(turnsEl.children[10].innerHTML, /补充一句/);

  // Immediate state event (done) while another step rAF is pending cancels the pending rAF and renders immediately.
  const rafBeforeDone = page.timers.length;
  active.es.emit('step', { id: 16, tool: 'iphone_status', status: 'ok', thought: 'step 16' });
  const pendingRaf = page.timers.slice(rafBeforeDone).find(t => t.kind === 'raf');
  assert.ok(pendingRaf, 'step 16 scheduled a rAF');
  active.es.emit('done', { ok: true, summary: 'All done' });
  assert.equal(pendingRaf.cleared, true, 'immediate done event cancels queued step rAF');
  assert.equal(active.status, 'success');
  assert.equal(fullHtmlWrites, 1, 'done triggers immediate full render so rerun buttons re-enable');

  // Two distinct tasks dirtied in the same rAF frame fall back to a single full turnsEl.innerHTML render.
  const rafBeforeMulti = page.timers.length;
  ctx.renderTurns(false, { defer: true, task: S.tasks[0] });
  ctx.renderTurns(false, { defer: true, task: S.tasks[1] });
  const multiRafs = page.timers.slice(rafBeforeMulti).filter(t => t.kind === 'raf');
  assert.equal(multiRafs.length, 1, 'two distinct task updates in one frame still schedule only one rAF');
  multiRafs[0].fn();
  assert.equal(fullHtmlWrites, 2, 'two distinct task updates in one rAF fall back to full turnsEl.innerHTML render');
});

test('WebCodecs onFrame draws immediately on same-size reconnect (!V.got) and on post-V.got dimension change (resized)', async () => {
  const html = viewerPage();
  const src = ['function wdaTurn', 'function panelTurn', 'function dims', 'async function startVideo']
    .map(name => html.match(new RegExp(`^${name}\\([^]*?^}`, 'm'))[0]).join('\n');

  let out = null;
  let releaseRead = null;
  let reads = 0;
  const drawn = [];
  const closed = [];
  const rafs = [];
  const isoCtx = {
    V: { ts: 0, bytes: 0, recv: 0, rot: 0, ctrl: null, dec: null, got: false, pending: null, raf: 0 },
    S: { mode: 'live', stream: 'ok', family: 'iphone', deviceVideo: true, size: { w: 390, h: 844 }, display: { id: 'd', width: 390, height: 844, rotation: 0 } },
    // Pre-sized canvas from a prior stream before reconnect: resized === false while !V.got === true.
    cv: { width: 780, height: 1688 },
    cvx: {
      save() {}, restore() {}, translate() {}, rotate() {},
      drawImage(f) { drawn.push({ id: f.id, w: isoCtx.cv.width, h: isoCtx.cv.height }); },
    },
    LANG: 'zh', picW: () => isoCtx.cv.width, picH: () => isoCtx.cv.height,
    refreshFrame() {}, stopVideo() {}, videoEnded() {}, lowBandwidthOn: () => false, loggedOut: () => false,
    AbortController, TextDecoder, Uint8Array,
    requestAnimationFrame: fn => { const rec = { fn, cleared: false }; rafs.push(rec); return rafs.length; },
    cancelAnimationFrame: id => { if (rafs[id - 1]) rafs[id - 1].cleared = true; },
    createVideoFramer: () => {
      let sent = false;
      return {
        push() {},
        next: () => sent ? null : (sent = true, { kind: 0, body: new TextEncoder().encode(JSON.stringify({ codec: 'hev1', annexb: true })) }),
      };
    },
    EncodedVideoChunk: class {},
    VideoDecoder: class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) { out = output; }
      configure() { this.state = 'configured'; }
      decode() {}
    },
    fetch: async () => ({
      ok: true,
      body: {
        getReader: () => ({
          read: () => (++reads === 1 ? Promise.resolve({ done: false, value: new Uint8Array(1) }) : new Promise(r => { releaseRead = r; })),
        }),
      },
    }),
  };

  const { startVideo } = runInNewContext(`${src}\n({ startVideo })`, isoCtx);
  const running = startVideo('', true);
  for (let i = 0; i < 10 && !out; i++) await Promise.resolve();
  assert.ok(out);

  // 1. Same-size reconnect (!V.got === true, resized === false): must draw immediately without queuing rAF.
  out(makeVideoFrame(780, 1688, 'reconnect-first', closed));
  assert.equal(isoCtx.V.got, true);
  assert.equal(rafs.length, 0, 'first frame after same-size reconnect draws immediately (!V.got)');
  assert.deepEqual(drawn, [{ id: 'reconnect-first', w: 780, h: 1688 }]);
  assert.deepEqual(closed, ['reconnect-first']);

  // 2. Queue a steady-state same-size pending frame on rAF, then rotate to 90deg (resized === true while V.got === true):
  //    must cancel pending rAF, close superseded frame, resize canvas, and draw immediately.
  out(makeVideoFrame(780, 1688, 'steady-pending', closed));
  assert.equal(rafs.length, 1);
  assert.equal(drawn.length, 1);

  isoCtx.V.rot = 90;
  out(makeVideoFrame(780, 1688, 'rotated-resize', closed));
  assert.equal(rafs[0].cleared, true, 'resize cancels superseded steady-state rAF');
  assert.equal(rafs.length, 1, 'resize draws immediately instead of queuing another rAF');
  assert.deepEqual(drawn, [
    { id: 'reconnect-first', w: 780, h: 1688 },
    { id: 'rotated-resize', w: 1688, h: 780 },
  ], 'post-V.got dimension change draws immediately (resized)');
  assert.deepEqual(closed, ['reconnect-first', 'steady-pending', 'rotated-resize']);
  assert.equal(isoCtx.V.pending, null);
  assert.equal(isoCtx.V.raf, 0);

  releaseRead({ done: true });
  await running;
});
