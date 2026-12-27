import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bootViewer } from './page.mjs';

function dispatchVisibility(page, hidden) {
  page.doc.hidden = hidden;
  for (const { fn } of [...(page.doc.listeners.get('visibilitychange') || [])]) {
    fn({ type: 'visibilitychange' });
  }
}

function makeFakeDecoder(stats) {
  return class FakeVideoDecoder {
    static async isConfigSupported() { return { supported: true }; }
    constructor() { this.state = 'configured'; stats.created++; }
    configure() { this.state = 'configured'; }
    decode() {}
    close() { stats.closed++; this.state = 'closed'; }
  };
}

function setupLiveVideo(page, { deviceVideo = true } = {}) {
  page.S.mode = 'live';
  page.S.udid = 'PHONE-VIS';
  page.S.video = 'h264';
  page.S.deviceVideo = deviceVideo;
  page.S.size = { w: 390, h: 844 };
  page.S.display = { id: 'd1', width: 390, height: 844, rotation: 0 };
  page.el('live-v').width = 390;
  page.el('live-v').height = 844;
}

test('brief tab hide within grace period cancels timer without aborting or reconnecting video', () => {
  const decStats = { created: 0, closed: 0 };
  const signals = [];
  const page = bootViewer({
    VideoDecoder: makeFakeDecoder(decStats),
    fetch: (url, init) => {
      if (url.startsWith('/video?')) signals.push(init.signal);
      return new Promise(() => {});
    },
  });
  setupLiveVideo(page);
  page.fetchCalls.length = 0;
  page.connect();
  page.S.stream = 'ok';
  page.V.got = true;
  page.V.stream = 'stream-1';
  page.V.dec = new page.ctx.VideoDecoder();
  assert.equal(signals.length, 1);
  assert.equal(signals[0].aborted, false);

  const timersBefore = page.timers.length;
  dispatchVisibility(page, true);
  const graceTimers = page.timers.slice(timersBefore).filter(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000);
  assert.equal(graceTimers.length, 1, 'hiding live tab arms one 10-15s grace timer');
  assert.equal(signals[0].aborted, false, 'brief hide must not abort video immediately');
  assert.equal(page.V.on, true);

  // Duplicate hidden visibilitychange must not arm a second timer.
  const countAfterFirst = page.timers.length;
  dispatchVisibility(page, true);
  assert.equal(page.timers.length, countAfterFirst, 'duplicate hidden event does not arm another timer');

  // Return visible before grace expires: timer cleared, zero abort, zero reconnect.
  page.fetchCalls.length = 0;
  dispatchVisibility(page, false);
  assert.equal(graceTimers[0].cleared, true, 'returning visible cancels pending grace timer');
  assert.equal(signals[0].aborted, false, 'stream must stay open after brief tab switch');
  assert.equal(decStats.closed, 0, 'decoder must not be closed on brief switch');
  assert.equal(page.V.on, true);
  assert.equal(page.fetchCalls.filter(c => c.url.startsWith('/video?')).length, 0, 'must not reconnect after brief switch');
});

test('tab hidden past grace aborts video, stops acks and retries, blocks reconnects while hidden, and resumes immediately when visible', () => {
  const decStats = { created: 0, closed: 0 };
  const signals = [];
  const page = bootViewer({
    VideoDecoder: makeFakeDecoder(decStats),
    fetch: (url, init) => {
      if (url.startsWith('/video?')) signals.push(init.signal);
      return new Promise(() => {});
    },
  });
  setupLiveVideo(page);
  page.fetchCalls.length = 0;
  page.connect();
  const firstFrameTimer = page.timers.findLast(t => t.kind === 'timeout' && t.ms === 9000);
  assert.ok(firstFrameTimer, 'connect() armed firstFrameTimer');
  page.S.stream = 'ok';
  page.V.got = true;
  page.V.stream = 'stream-1';
  page.V.recv = 4096;
  page.V.acked = 0;
  page.V.dec = new page.ctx.VideoDecoder();

  // Locate the real 100ms /api/video/ack interval registered by video.js.
  const ackInterval = page.timers.find(t => t.kind === 'interval' && t.ms === 100);
  assert.ok(ackInterval, 'video.js must register the 100ms /api/video/ack interval');

  // Sanity check: while visible and streaming, the ack interval posts /api/video/ack.
  page.fetchCalls.length = 0;
  ackInterval.fn();
  assert.equal(page.fetchCalls.filter(c => c.url === '/api/video/ack').length, 1, 'active visible stream sends /api/video/ack');
  page.V.recv = 8192;
  page.V.acking = 0;

  // Hide tab and let grace period expire.
  const timersBefore = page.timers.length;
  dispatchVisibility(page, true);
  const grace = page.timers.slice(timersBefore).find(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000);
  assert.ok(grace, 'grace timer scheduled');

  page.fetchCalls.length = 0;
  grace.fn();

  assert.equal(signals[0].aborted, true, 'active /video fetch AbortController must be aborted past grace');
  assert.equal(decStats.closed, 1, 'WebCodecs VideoDecoder must be closed past grace');
  assert.equal(page.V.on, false, 'V.on must be cleared when paused');
  assert.equal(page.V.stream, '', 'V.stream must be cleared when paused');
  assert.equal(page.V.ctrl, null);
  assert.equal(firstFrameTimer.cleared, true, 'pending firstFrameTimer must be cleared on suspend');
  assert.equal(page.S.stream, 'paused');
  assert.equal(page.el('live-v').hidden, true);
  assert.equal(page.el('stage-msg').hidden, false);
  assert.equal(page.el('stage-msg').textContent, '标签页在后台 · 画面已暂停');
  assert.equal(page.el('feed-text').textContent, '标签页在后台 · 画面已暂停');
  assert.equal(page.el('feed-dot').classList.contains('wait'), true);

  // Even if V.on/V.stream were stale and recv advanced, the hiddenPaused guard suppresses /api/video/ack.
  page.V.on = true;
  page.V.stream = 'stale-stream';
  page.V.recv = 16384;
  page.V.acked = 0;
  page.V.reported = 0;
  ackInterval.fn();
  assert.equal(page.fetchCalls.filter(c => c.url === '/api/video/ack').length, 0, 'paused hidden tab must not send /api/video/ack');
  page.V.on = false;
  page.V.stream = '';

  page.connect();
  assert.equal(page.fetchCalls.filter(c => c.url.startsWith('/video?')).length, 0, 'connect() must be a no-op while hiddenPaused');

  // Even a direct feedError() trigger (applyInfo with feed_open: false while S.stream === 'ok' and unchanged display)
  // must stay suppressed while hiddenPaused and must NOT enter an error retry loop.
  const retriesBefore = page.timers.filter(t => t.kind === 'timeout' && t.ms === 3000).length;
  page.S.stream = 'ok';
  page.applyInfo({
    udid: 'PHONE-VIS',
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844, rotation: 0 },
    state: 'Ready',
    video: 'h264',
    device_video: true,
    feed_open: false,
  });
  assert.equal(page.S.stream, 'ok', 'feedError() must return early while hiddenPaused without flipping S.stream to error');
  assert.equal(page.timers.filter(t => t.kind === 'timeout' && t.ms === 3000).length, retriesBefore, 'feedError() must not schedule retry timer while hiddenPaused');
  assert.equal(page.fetchCalls.filter(c => c.url.startsWith('/video?')).length, 0);
  page.S.stream = 'paused';

  // Return visible -> clears hiddenPaused and reconnects immediately.
  page.fetchCalls.length = 0;
  dispatchVisibility(page, false);
  assert.equal(page.fetchCalls.filter(c => c.url.startsWith('/video?')).length, 1, 'returning visible after pause must reconnect immediately');
  assert.equal(signals.length, 2);
  assert.equal(signals[1].aborted, false);
  assert.equal(page.V.on, true);
  assert.equal(page.S.stream, 'connecting');

  // If a tab enters an error retry loop (retryTimer active) and is then hidden past grace, suspendHiddenVideo clears
  // retryTimer so background tabs stop polling every 3 s.
  page.S.udid = null;
  page.connect(); // !S.udid triggers feedError() and arms the 3000 ms retryTimer
  const retryTimer = page.timers.findLast(t => t.kind === 'timeout' && t.ms === 3000);
  assert.ok(retryTimer && !retryTimer.cleared, 'feedError armed 3000ms retryTimer');
  const tBefore2 = page.timers.length;
  dispatchVisibility(page, true);
  const grace2 = page.timers.slice(tBefore2).find(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000);
  assert.ok(grace2);
  grace2.fn();
  assert.equal(retryTimer.cleared, true, 'suspending hidden tab must clear active retryTimer');
});

test('MJPEG fallback clears img src on hidden suspend and reconnects /stream on return; English translation matches', () => {
  const page = bootViewer({ lang: 'en', fetch: () => new Promise(() => {}) });
  assert.equal(page.LANG, 'en');
  setupLiveVideo(page, { deviceVideo: false });
  page.S.video = null;

  page.connect();
  const imgBefore = page.getLive();
  assert.match(imgBefore.src, /^\/stream\?/, 'connected via MJPEG fallback without VideoDecoder');
  page.S.stream = 'ok';

  const timersBefore = page.timers.length;
  dispatchVisibility(page, true);
  const grace = page.timers.slice(timersBefore).find(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000);
  assert.ok(grace);
  grace.fn();

  assert.equal(page.getLive().src, '', 'MJPEG img src must be cleared when hidden tab pauses');
  assert.equal(page.S.stream, 'paused');
  assert.equal(page.el('feed-text').textContent, 'Tab in background · picture paused');

  // Stale onerror from clearing img src must not trigger retry loop.
  const retriesBefore = page.timers.filter(t => t.kind === 'timeout' && t.ms === 3000).length;
  if (typeof imgBefore.onerror === 'function') imgBefore.onerror();
  assert.equal(page.timers.filter(t => t.kind === 'timeout' && t.ms === 3000).length, retriesBefore);
  assert.equal(page.S.stream, 'paused');

  // Returning visible reconnects MJPEG immediately.
  dispatchVisibility(page, false);
  assert.match(page.getLive().src, /^\/stream\?/, 'returning visible must reconnect MJPEG /stream');
  assert.equal(page.S.stream, 'connecting');
});

test('background-opened live page arms hidden grace timer after detect(); demo mode never suspends', async () => {
  // 1. Live tab opened in background (`hidden: true`) arms grace timer once detect() enters live mode.
  const signals = [];
  const bg = bootViewer({
    hidden: true,
    VideoDecoder: makeFakeDecoder({ created: 0, closed: 0 }),
    fetch: (url, init) => {
      if (url === '/api/info') {
        return Promise.resolve({
          ok: true,
          status: 200,
          json: async () => ({ udid: 'PHONE-BG', width: 390, height: 844, state: 'Ready', video: 'h264', device_video: true }),
        });
      }
      if (url.startsWith('/video?')) signals.push(init.signal);
      return new Promise(() => {});
    },
  });
  // Flush detect() microtasks.
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert.equal(bg.S.mode, 'live');
  assert.equal(signals.length, 1);
  const grace = bg.timers.find(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000);
  assert.ok(grace, 'background-opened live tab must arm hidden grace timer');
  grace.fn();
  assert.equal(signals[0].aborted, true, 'background-opened tab suspends stream after grace');
  assert.equal(bg.S.stream, 'paused');

  // 2. Demo mode does not schedule suspension on visibilitychange.
  const demo = bootViewer({
    viewer: false,
    fetch: url => (url === '/api/info' ? Promise.reject(new Error('offline')) : new Promise(() => {})),
  });
  for (let i = 0; i < 6; i++) await Promise.resolve();
  assert.equal(demo.S.mode, 'demo');
  const before = demo.timers.length;
  dispatchVisibility(demo, true);
  assert.equal(
    demo.timers.slice(before).filter(t => t.kind === 'timeout' && t.ms >= 10000 && t.ms <= 15000).length,
    0,
    'demo mode must not schedule hidden video suspension',
  );
});
