import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bootViewer } from './page.mjs';

class FakeVideoDecoder {
  static async isConfigSupported() { return { supported: true }; }
  constructor() { this.state = 'unconfigured'; }
  configure() { this.state = 'configured'; }
  decode() {}
  close() { this.state = 'closed'; }
}

function pendingVideoFetch() {
  return new Promise(() => {}); // hold open so V.on stays true and boot probes stay quiescent
}

test('toggling low-bandwidth persists setting, stops propagation before #appearance, reconnects with &low=1 for H.264 and HEVC, and updates feed status', () => {
  const page = bootViewer({ VideoDecoder: FakeVideoDecoder, fetch: pendingVideoFetch });
  const toggle = page.el('low-bandwidth');

  assert.equal(page.lowBandwidthOn(), false, 'off unless turned on');
  assert.equal(toggle.checked, false);
  assert.equal(page.storage['ictl.appearance.v1'], undefined, 'boot does not write appearance');

  // Set up live mode with host H.264 video first.
  page.S.mode = 'live';
  page.S.udid = 'PHONE-LOW';
  page.S.video = 'h264';
  page.S.deviceVideo = false;
  page.S.size = { w: 390, h: 844 };
  page.S.display = { id: 'd1', width: 390, height: 844, rotation: 0 };
  page.el('live-v').width = 390;
  page.el('live-v').height = 844;

  page.fetchCalls.length = 0;
  page.connect();
  const initialVideo = page.fetchCalls.filter(c => c.url.startsWith('/video?')).map(c => c.url);
  assert.equal(initialVideo.length, 1);
  assert.doesNotMatch(initialVideo[0], /&low=1/, 'initial video stream omits &low=1 when off');

  // Toggle low-bandwidth ON: bubbles unless stopPropagation() runs!
  page.fetchCalls.length = 0;
  toggle.checked = true;
  toggle.dispatchEvent({ type: 'change', bubbles: true });

  assert.equal(page.storage['ictl.lowBandwidth'], '1');
  assert.equal(page.lowBandwidthOn(), true);
  assert.equal(page.storage['ictl.appearance.v1'], undefined, 'stopPropagation prevents #appearance change handler from saving appearance settings');
  assert.equal(page.el('status').textContent, '已开启弱网模式，正在重新连接画面…');

  const h264Low = page.fetchCalls.filter(c => c.url.startsWith('/video?')).map(c => c.url);
  assert.equal(h264Low.length, 1, 'reconnected live H.264 stream once');
  assert.match(h264Low[0], /&low=1$/, 'host H.264 request includes &low=1');
  assert.doesNotMatch(h264Low[0], /&src=device/);

  // Feed status bar mentions low-bandwidth while video is active.
  page.S.stream = 'ok';
  page.renderFeed();
  assert.match(page.el('feed-text').textContent, /弱网模式/);

  // Switch to the phone's own HEVC stream: same request path appends both &src=device and &low=1.
  page.fetchCalls.length = 0;
  page.S.deviceVideo = true;
  page.V.noDevice = false;
  page.connect();
  const hevcLow = page.fetchCalls.filter(c => c.url.startsWith('/video?')).map(c => c.url);
  assert.equal(hevcLow.length, 1);
  assert.match(hevcLow[0], /&src=device&low=1$/, 'device HEVC request also includes &low=1');

  // Toggle low-bandwidth OFF: reconnects without &low=1 and clears feed badge.
  page.fetchCalls.length = 0;
  toggle.checked = false;
  toggle.dispatchEvent({ type: 'change', bubbles: true });
  assert.equal(page.storage['ictl.lowBandwidth'], '0');
  assert.equal(page.lowBandwidthOn(), false);
  assert.equal(page.el('status').textContent, '已关闭弱网模式，正在重新连接画面…');
  const afterOff = page.fetchCalls.filter(c => c.url.startsWith('/video?')).map(c => c.url);
  assert.equal(afterOff.length, 1);
  assert.doesNotMatch(afterOff[0], /&low=1/, 'video request drops &low=1 once turned off');
  page.S.stream = 'ok';
  page.renderFeed();
  assert.doesNotMatch(page.el('feed-text').textContent, /弱网模式/);
});

test('low-bandwidth restores from localStorage, syncs on storage events, and degrades safely when storage throws', () => {
  const synced = bootViewer({ storage: { 'ictl.lowBandwidth': '1' } });
  assert.equal(synced.lowBandwidthOn(), true);
  assert.equal(synced.el('low-bandwidth').checked, true, 'checkbox initializes from localStorage');

  synced.storage['ictl.lowBandwidth'] = '0';
  synced.dispatchWindow('storage', { key: 'ictl.lowBandwidth' });
  assert.equal(synced.el('low-bandwidth').checked, false, 'storage event syncs checkbox across tabs');

  // Storage disabled / throws: lowBandwidthOn() returns false and toggling does not throw.
  const broken = bootViewer({ storage: 'broken' });
  assert.equal(broken.lowBandwidthOn(), false, 'storage turned off degrades to false');
  assert.equal(broken.el('low-bandwidth').checked, false);
  broken.el('low-bandwidth').checked = true;
  assert.doesNotThrow(() => broken.el('low-bandwidth').dispatchEvent({ type: 'change', bubbles: true }));
});

test('low-bandwidth label, shared-HEVC hint, and toggle toasts are translated in English mode', () => {
  // Confirm the switch lives inside #appearance dialog and explains the shared-HEVC cost in Chinese.
  const zh = bootViewer({ lang: 'zh' });
  assert.match(zh.html, /<dialog[^>]*id="appearance"[^]*?id="low-bandwidth"[^]*?<\/dialog>/);
  assert.match(zh.el('low-bandwidth-hint').textContent, /所有在看这台手机的页面/, 'Chinese hint warns that everyone watching that phone shares HEVC downgrade');

  // In English mode, translateStatic() and tr() translate label, hint, and live toggle toasts.
  const en = bootViewer({ lang: 'en', VideoDecoder: FakeVideoDecoder, fetch: pendingVideoFetch });
  assert.equal(en.LANG, 'en');
  assert.equal(en.el('low-bandwidth-label').textContent, 'Low-bandwidth mode');
  assert.match(en.el('low-bandwidth-hint').textContent, /every page watching this phone/i);

  en.S.mode = 'live';
  en.S.udid = 'PHONE-EN';
  en.S.video = 'h264';
  const toggle = en.el('low-bandwidth');
  toggle.checked = true;
  toggle.dispatchEvent({ type: 'change', bubbles: true });
  assert.equal(en.el('status').textContent, 'Low-bandwidth mode on, reconnecting the picture…');
  toggle.checked = false;
  toggle.dispatchEvent({ type: 'change', bubbles: true });
  assert.equal(en.el('status').textContent, 'Low-bandwidth mode off, reconnecting the picture…');
});
