import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const html = viewerPage();

function loadStateEvents(context) {
  const vars = html.match(/^let stateEvents = null, stateEventsOpen = false;$/m);
  assert.ok(vars, 'stateEvents declarations');
  const names = ['stopStateEvents', 'startStateEvents', 'pollInfo'];
  const functions = names.map(name => {
    const match = html.match(new RegExp(`^(?:async )?function ${name}\\([^]*?^}`, 'm'));
    assert.ok(match, name);
    return match[0];
  });
  return runInNewContext(vars[0] + '\n' + functions.join('\n') + '\n({' + names.join(', ') + '})', context);
}

test('state SSE stream applies info/daemon/status/tasks and pauses polling while open', async () => {
  const made = [];
  class FakeES {
    constructor(url) { this.url = url; this.on = {}; this.closed = false; made.push(this); }
    addEventListener(name, f) { this.on[name] = f; }
    close() { this.closed = true; }
  }
  const applied = { info: [], daemon: [], status: [], tasks: [], offline: [], polls: 0 };
  const context = {
    S: { mode: 'live' },
    document: { hidden: false },
    EventSource: FakeES,
    applyInfo: v => applied.info.push(v),
    applyDaemonState: v => applied.daemon.push(v),
    applyDaemonOffline: v => applied.offline.push(v),
    applyStatusState: v => applied.status.push(v),
    wantsTasks: () => true,
    adoptTask: v => applied.tasks.push(v),
    loadInfo: async () => { applied.polls++; },
    setTimeout: () => 0,
  };
  const { startStateEvents, stopStateEvents, pollInfo } = loadStateEvents(context);

  startStateEvents();
  assert.equal(made.length, 1);
  assert.equal(made[0].url, '/api/events');

  made[0].on.open();
  made[0].on.info({ data: JSON.stringify({ udid: 'u1', state: 'Ready' }) });
  made[0].on.daemon({ data: JSON.stringify({ state: 'Ready', devices: [] }) });
  made[0].on.status({ data: JSON.stringify({ locked: false, route: 'native' }) });
  made[0].on.tasks({ data: JSON.stringify([{ id: 't1', state: 'running' }]) });
  made[0].on.offline({ data: JSON.stringify({ offline: true, error: 'daemon down', last_ok_ms: 1700000000000 }) });
  assert.equal(applied.info.length, 1);
  assert.equal(applied.daemon.length, 1);
  assert.equal(applied.status.length, 1);
  assert.equal(applied.tasks.length, 1);
  assert.equal(applied.offline.length, 1);
  assert.equal(applied.offline[0].offline, true);
  assert.equal(applied.offline[0].error, 'daemon down');
  assert.equal(applied.offline[0].last_ok_ms, 1700000000000);

  await pollInfo();
  assert.equal(applied.polls, 0, 'polling paused while SSE stream is open');

  made[0].on.error();
  await pollInfo();
  assert.equal(applied.polls, 1, 'polling resumes after SSE error');

  stopStateEvents();
  assert.equal(made[0].closed, true);
});

test('multi-instance device switcher labels/disables elsewhere devices, hides auto on no_auto, and locks on no_switch', () => {
  const names = ['renderDevices', 'stageNote'];
  const fns = names.map(name => {
    const match = html.match(new RegExp(`^(?:async )?function ${name}\\([^]*?^}`, 'm'));
    assert.ok(match, name);
    return match[0];
  });
  const deviceEl = { innerHTML: '', disabled: false, title: '', selectedOptions: [{ textContent: 'iPhone A' }] };
  const context = {
    S: {
      mode: 'live',
      udid: 'AAA',
      switching: false,
      devicesFixed: false,
      noAuto: true,
      noSwitch: false,
      devicesErr: '',
      handoff: null,
      connectionIssue: '',
      deviceName: 'iPhone A',
      daemon: { state: 'NeedsSelection', state_text: '请选定一台设备' },
      devices: [
        { udid: 'AAA', name: 'iPhone A', controlled: true },
        { udid: 'BBB', name: 'iPad B', controlled: false, elsewhere: { kind: 'controlled', instance: 'work', label: '由实例 work 控制' } },
      ],
    },
    deviceEl,
    frame: { hasAttribute: () => false },
    deviceOptionLabel: d => d.name,
    guarded: () => false,
    pickerSync: { device: () => {} },
    esc: s => String(s ?? ''),
    tr: s => s,
    handoffLabel: s => s,
    signButton: s => s,
  };
  const { renderDevices, stageNote } = runInNewContext(fns.join('\n') + '\n({ renderDevices, stageNote })', context);
  renderDevices();
  assert.ok(!deviceEl.innerHTML.includes('value="auto"'), 'no_auto must omit the automatic option');
  assert.ok(deviceEl.innerHTML.includes('value="BBB" disabled'), 'elsewhere device must be disabled');
  assert.ok(deviceEl.innerHTML.includes('由实例 work 控制'), 'elsewhere owner label must be displayed');
  assert.equal(deviceEl.disabled, false);

  context.S.noSwitch = true;
  renderDevices();
  assert.equal(deviceEl.disabled, true, 'no_switch must disable the device switcher');
  assert.equal(stageNote(), '请选定一台设备');

  context.S.daemon = { state: 'ClaimedElsewhere', claimed_by: 'work', state_text: '' };
  assert.ok(stageNote().includes('work'));

  context.S.daemon = { state: 'Unknown', state_text: '未知状态（请升级客户端）' };
  assert.equal(stageNote(), '未知状态（请升级客户端）');
  context.S.daemon = { state: 'Unknown', state_text: '' };
  assert.equal(stageNote(), '未知状态（请升级客户端）');
});

test('renderManual preserves noSwitch and elsewhere locks, and applyInfo upgrades MJPEG when encoder probe finishes', () => {
  const renderManualMatch = html.match(/^function renderManual\([^]*?^}/m);
  const applyInfoMatch = html.match(/^function applyInfo\([^]*?^}/m);
  assert.ok(renderManualMatch && applyInfoMatch);

  const deviceEl = { disabled: false };
  const navOwn = { disabled: false, dataset: {} };
  const navElsewhere = { disabled: true, dataset: { elsewhere: '1' } };
  const makeEl = () => ({ disabled: false, textContent: '', hidden: false, dataset: {}, replaceChildren() {}, toggleAttribute() {} });
  const els = new Map();
  const $ = sel => { if (!els.has(sel)) els.set(sel, makeEl()); return els.get(sel); };
  let connected = 0;
  const ctx = {
    S: {
      mode: 'live',
      udid: 'AAA',
      switching: false,
      devicesFixed: false,
      noSwitch: false,
      devices: [{ udid: 'AAA' }, { udid: 'BBB' }],
      video: null,
      deviceVideo: false,
      display: { id: 'd1' },
      deviceState: 'Ready',
      handoff: null,
      link: 'usb',
      endpointId: 'ep1',
      stream: 'ok',
      devTab: 'status',
      infoWarning: '',
    },
    V: { on: false, off: false, noDevice: false, devRetries: 0, offRetries: 0, devTimer: 0, offTimer: 0 },
    T: { fails: 0, warm: 0 },
    feedId: 'f1',
    document: { documentElement: { toggleAttribute() {} } },
    frame: makeEl(),
    marks: makeEl(),
    hoverDot: null,
    appNames: { map: null, loading: false },
    deviceEl,
    typeEl: makeEl(),
    $,
    $$: sel => (sel === '#nav-devices button' ? [navOwn, navElsewhere] : []),
    guarded: () => false,
    pickerSync: { device() {} },
    activeTask: () => null,
    taskStatus: () => ({ label: '' }),
    tr: s => s,
    cancelGestures() {},
    highlight() {},
    syncSend() {},
    connect: () => { connected++; },
    loadDeviceState() {},
    feedError() {},
    loadApps() {},
    show() {},
    clearTimeout() {},
  };
  const { renderManual, applyInfo } = runInNewContext(
    renderManualMatch[0] + '\n' + applyInfoMatch[0] + '\n({ renderManual, applyInfo })',
    ctx,
  );

  renderManual();
  assert.equal(deviceEl.disabled, false);
  assert.equal(navOwn.disabled, false);
  assert.equal(navElsewhere.disabled, true, 'elsewhere device button must remain disabled after renderManual');

  ctx.S.noSwitch = true;
  renderManual();
  assert.equal(deviceEl.disabled, true, 'noSwitch must keep device select disabled after renderManual');
  assert.equal(navOwn.disabled, true, 'noSwitch must keep nav-device buttons disabled after renderManual');

  // Startup encoder probe finishes while page is showing MJPEG: applyInfo reconnects to upgrade to H.264.
  applyInfo({ udid: 'AAA', state: 'Ready', display: { id: 'd1' }, link: 'usb', endpoint_id: 'ep1', video: 'VAAPI', device_video: false });
  assert.equal(connected, 1, 'transition from video=null to video=VAAPI must reconnect to upgrade to H.264');
  // Steady-state info with same encoder does not reconnect again.
  applyInfo({ udid: 'AAA', state: 'Ready', display: { id: 'd1' }, link: 'usb', endpoint_id: 'ep1', video: 'VAAPI', device_video: false });
  assert.equal(connected, 1);

  // Daemon offline clears Ready state and shows offline note; recovery triggers reconnect.
  const offlineFns = ['applyDaemonOffline', 'stageNote'].map(name => {
    const match = html.match(new RegExp(`^function ${name}\\([^]*?^}`, 'm'));
    assert.ok(match, name);
    return match[0];
  });
  let feedErrors = 0, stageShown = 0, uiRendered = 0;
  ctx.S.daemon = { state: 'Ready', devices: [{ udid: 'AAA' }] };
  ctx.S.dstatus = { locked: false };
  ctx.S.stream = 'ok';
  ctx.feedError = () => { feedErrors++; ctx.S.stream = 'error'; };
  ctx.showStageNote = () => { stageShown++; };
  ctx.renderDeviceStateUI = () => { uiRendered++; };
  ctx.esc = s => String(s ?? '');
  ctx.handoffLabel = s => s;
  ctx.signButton = s => s;
  const { applyDaemonOffline, stageNote } = runInNewContext(
    offlineFns.join('\n') + '\n({ applyDaemonOffline, stageNote })',
    ctx,
  );
  applyDaemonOffline({ offline: true, error: 'connection refused', last_ok_ms: 1700000000000 });
  assert.equal(ctx.S.daemon, null, 'stale Ready daemon state cleared');
  assert.equal(ctx.S.dstatus, null, 'stale device status cleared');
  assert.equal(ctx.S.devices.length, 0);
  assert.equal(ctx.S.daemonOffline.error, 'connection refused');
  assert.equal(ctx.S.daemonOffline.lastOkMs, 1700000000000);
  assert.equal(feedErrors, 1);
  assert.equal(stageShown, 1);
  assert.equal(uiRendered, 1);
  assert.ok(stageNote().includes('connection refused'), 'stageNote surfaces daemon disconnect error');

  // When daemon recovers and emits fresh info, daemonOffline clears and video reconnects.
  applyInfo({ udid: 'AAA', state: 'Ready', display: { id: 'd1' }, link: 'usb', endpoint_id: 'ep1', video: 'VAAPI', device_video: false });
  assert.equal(ctx.S.daemonOffline, null);
  assert.equal(connected, 2, 'recovery from daemon offline reconnects video');
});
