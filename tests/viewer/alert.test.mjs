import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const html = viewerPage();

// The page's system-alert handlers, with the network and DOM replaced (same approach as actions.test.mjs)
function page({ device = true, task = null, alert = null } = {}) {
  const el = { hidden: true, innerHTML: '' };
  const calls = [];
  const context = {
    S: { mode: 'live', display: { id: 'view-1' } }, V: { device }, document: { hidden: false },
    SA: { busy: false, key: '', quietUntil: 0 }, Date, tr: String, icon: () => '', setTimeout: () => {},
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    $: () => el, guarded: () => !!task, dims: () => ({ W: 430, H: 932 }),
    async api(path) { calls.push(path); return { alert }; },
    async act(path, body) { calls.push([path, body]); return { ok: true }; },
  };
  const names = ['pollAlert', 'renderSysAlert', 'tapSysAlert'];
  const fns = names.map(n => html.match(new RegExp(`^(?:async )?function ${n}\\([^]*?^}`, 'm'))[0]);
  return { el, calls, context, ...runInNewContext(fns.join('\n') + `\n({${names}})`, context) };
}

const prompt = {
  text: '允许“日历”使用你的位置？\n你的位置会用于出发时间提醒。', frame: { x: 80, y: 306, width: 270, height: 320 },
  buttons: [{ label: '精确位置：打开', x: 140, y: 405, width: 110 }, { label: '允许一次', x: 215, y: 520, width: 270 }, { label: '不允许', x: 215, y: 608, width: 270 }],
};

test('a system alert shows over the picture, its buttons tap where they are', async () => {
  const p = page({ alert: prompt });
  await p.pollAlert();
  assert.deepEqual(p.calls, ['/api/alert']);
  assert.equal(p.el.hidden, false);
  assert.match(p.el.innerHTML, /允许“日历”使用你的位置？/);
  assert.match(p.el.innerHTML, /不允许/);
  assert.doesNotMatch(p.el.innerHTML, /disabled/);
  // drawn where the real alert is, like it: title, message, the narrow toggle as a chip, the actions as full rows
  assert.match(p.el.innerHTML, /left:18\.60%;width:62\.79%;top:50\.00%/);
  assert.match(p.el.innerHTML, /class="sa-title">允许“日历”使用你的位置？</);
  assert.match(p.el.innerHTML, /class="sa-msg">你的位置会用于出发时间提醒。</);
  assert.match(p.el.innerHTML, /class="sa-chip"[^>]*>精确位置：打开</);
  assert.match(p.el.innerHTML, /class="sa-btn"[^>]*>不允许</);
  await p.tapSysAlert(2);
  // through JSON: the body was made inside the vm, with that realm's Object
  assert.deepEqual(JSON.parse(JSON.stringify(p.calls[1])), ['/api/tap', { x: 215, y: 608, view: 'view-1' }], 'by position: 不允许, not the first match for 允许');
  assert.equal(p.el.hidden, true, 'gone until the next look confirms');
});

test('only asked while the page shows the phone\'s own video', async () => {
  const p = page({ device: false, alert: prompt });
  await p.pollAlert();
  assert.deepEqual(p.calls, [], 'WDA\'s picture shows alerts itself');
  assert.equal(p.el.hidden, true);
});

test('during an AI task the buttons wait for a takeover', async () => {
  const p = page({ task: { status: 'running' }, alert: prompt });
  await p.pollAlert();
  assert.match(p.el.innerHTML, /disabled/);
  assert.match(p.el.innerHTML, /先接管/);
  await p.tapSysAlert(0);
  assert.deepEqual(p.calls, ['/api/alert'], 'no tap');
});

test('right after the user touched the phone, it doesn\'t ask (a touch would queue behind it)', async () => {
  const p = page({ alert: prompt });
  p.context.SA.quietUntil = Date.now() + 3000;
  await p.pollAlert();
  assert.deepEqual(p.calls, []);
});

test('no alert: nothing shown, and alert text can\'t inject markup', async () => {
  const none = page();
  await none.pollAlert();
  assert.equal(none.el.hidden, true);
  const evil = page({ alert: { text: '<img src=x onerror=alert(1)>', buttons: [{ label: '<b>x</b>', x: 1, y: 2 }] } });
  await evil.pollAlert();
  assert.doesNotMatch(evil.el.innerHTML, /<img|<b>/);
});

// Helper that loads both alert handlers and applyInfo so real switch/route/display transitions run together.
function switchablePage({ apiImpl } = {}) {
  const el = { hidden: true, innerHTML: '' };
  const taps = [];
  const noop = () => {};
  const context = {
    S: {
      mode: 'live', udid: 'DEVICE-A', endpointId: 'ep-a', link: 'usb', handoff: null,
      display: { id: 'view-a', width: 430, height: 932, rotation: 0 }, deviceState: 'Ready',
      switching: false, sysAlert: null,
    },
    V: { device: true, noDevice: false, devRetries: 0, devTimer: 0, off: false, offRetries: 0, offTimer: 0 },
    T: { fails: 0, warm: 0 },
    SA: { busy: false, key: '', quietUntil: 0, seq: 0 },
    appNames: {}, feedId: 'feed-1', hoverDot: null,
    document: { hidden: false, documentElement: { toggleAttribute: noop } },
    frame: { toggleAttribute: noop, dataset: {} },
    marks: { replaceChildren: noop },
    Date, tr: String, icon: () => '', setTimeout: () => {}, clearTimeout: noop,
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    $: () => el, guarded: () => false, dims: () => ({ W: 430, H: 932 }),
    cancelGestures: noop, highlight: noop, connect: noop, loadDeviceState: noop,
    renderManual: noop, syncSend: noop, loadApps: noop, show: noop, feedError: noop, renderScopePick: noop,
    async api(path, body, device) { return apiImpl(path, body, device); },
    async act(path, body) { taps.push([path, context.S.udid, body]); return { ok: true }; },
  };
  const names = ['pollAlert', 'renderSysAlert', 'tapSysAlert', 'applyInfo'];
  const fns = names.map(n => html.match(new RegExp(`^(?:async )?function ${n}\\([^]*?^}`, 'm'))[0]);
  return { el, taps, context, ...runInNewContext(fns.join('\n') + `\n({${names}})`, context) };
}

test('P1 regression: switching devices hides an already-shown alert and clicking an old button sends zero requests', async () => {
  const p = switchablePage({ apiImpl: async () => ({ alert: prompt }) });
  await p.pollAlert();
  assert.equal(p.el.hidden, false);
  assert.match(p.el.innerHTML, /不允许/);

  // Switch from device A to device B via applyInfo: old alert must vanish immediately.
  p.applyInfo({
    udid: 'DEVICE-B', endpoint_id: 'ep-b', link: 'usb', state: 'Ready',
    display: { id: 'view-b', width: 393, height: 852, rotation: 0 }, live_touch: true, device_video: true,
  });
  assert.equal(p.context.S.sysAlert, null);
  assert.equal(p.el.hidden, true);
  assert.equal(p.el.innerHTML, '');

  // Attempting to tap any old button index after switching must send zero device requests.
  await p.tapSysAlert(0);
  await p.tapSysAlert(2);
  assert.deepEqual(p.taps, [], 'stale alert buttons must never tap the new device');
});

test('P1 regression: an in-flight alert response from device A delivered after switching to device B is discarded', async () => {
  let deliverA;
  const inFlight = new Promise(resolve => { deliverA = resolve; });
  const p = switchablePage({ apiImpl: () => inFlight });

  // Start polling while on device A.
  const polling = p.pollAlert();
  assert.equal(p.context.SA.busy, true);

  // Switch to device B before device A's /api/alert resolves.
  p.applyInfo({
    udid: 'DEVICE-B', endpoint_id: 'ep-b', link: 'usb', state: 'Ready',
    display: { id: 'view-b', width: 393, height: 852, rotation: 0 }, live_touch: true, device_video: true,
  });

  // Now deliver device A's successful alert response.
  deliverA({ alert: prompt });
  await polling;

  assert.equal(p.context.S.sysAlert, null, 'late device A alert must be discarded');
  assert.equal(p.el.hidden, true, 'device B must never display device A alert');
  assert.equal(p.el.innerHTML, '');

  await p.tapSysAlert(1);
  assert.deepEqual(p.taps, [], 'clicking after late response must produce zero device requests');
});

test('P1 regression: tapSysAlert double-checks sampled device, endpoint, and display even if state mutated directly', async () => {
  const p = switchablePage({ apiImpl: async () => ({ alert: prompt }) });
  await p.pollAlert();
  assert.equal(p.el.hidden, false);

  // Even without applyInfo clearing S.sysAlert, a changed endpoint_id, display.id, or udid must reject the tap.
  p.context.S.endpointId = 'ep-a-reconnected';
  await p.tapSysAlert(2);
  assert.deepEqual(p.taps, [], 'endpoint mismatch must block tap');
  assert.equal(p.context.S.sysAlert, null);
  assert.equal(p.el.hidden, true);

  // Re-poll on the new endpoint, then mutate display.id (e.g. rotation) and verify tap is blocked.
  await p.pollAlert();
  assert.equal(p.el.hidden, false);
  p.context.S.display = { id: 'view-a-rotated', width: 932, height: 430, rotation: 90 };
  await p.tapSysAlert(1);
  assert.deepEqual(p.taps, [], 'display mismatch must block tap');
  assert.equal(p.el.hidden, true);
});

test('P2 regression: degraded text-only alert clears old buttons while showing the new prompt text', async () => {
  let reply = { alert: prompt };
  const p = switchablePage({ apiImpl: async () => reply });
  await p.pollAlert();
  assert.match(p.el.innerHTML, /不允许/);

  reply = { alert: { text: '允许“相机”访问照片？', frame: null, buttons: [] } };
  await p.pollAlert();
  assert.equal(p.el.hidden, false);
  assert.match(p.el.innerHTML, /允许“相机”访问照片？/);
  assert.doesNotMatch(p.el.innerHTML, /不允许/, 'old buttons must be cleared');
  assert.doesNotMatch(p.el.innerHTML, /data-action="sys-alert-tap"/);
});
