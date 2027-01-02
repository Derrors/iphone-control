import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const html = viewerPage();

// Exercise the embedded page's handlers with their network and DOM boundaries replaced.
function handlers(names, context) {
  const functions = names.map(name => {
    const match = html.match(new RegExp(`^(?:async )?function ${name}\\([^]*?^}`, 'm'));
    assert.ok(match, name);
    return match[0];
  });
  return runInNewContext(functions.join('\n') + '\n({' + names.join(', ') + '})', context);
}

const noop = () => {};
const common = { performance, tr: String, show: noop, renderFeed: noop, refreshStatusSoon: noop, feedEpoch: 1 };

test('a same-phone handoff clears the old finger without releasing or replaying it over the new link', () => {
  const S = { mode: 'live', udid: 'phone', link: 'usb', handoff: null, display: { id: 'old' }, stream: 'ok' };
  const T = { q: [{ phase: 'move' }, { phase: 'up' }], gesture: 3, on: true, last: { x: 4, y: 5 } };
  const switches = [];
  const context = {
    S, T, W: { on: true }, V: {}, down: { gesture: 3 }, appNames: {}, feedId: 'feed', hoverDot: null,
    document: { documentElement: { toggleAttribute: noop } }, frame: { toggleAttribute: noop, dataset: {} },
    marks: { replaceChildren: noop }, highlight: noop, hideHoverDot: noop, clearInterval, clearTimeout,
    cancelAnimationFrame: noop, loadDeviceState: noop, connect() { switches.push(S.handoff || S.link); },
    fingerUp() { assert.fail('old contact must never go through the new route'); },
  };
  const { applyInfo, dims } = handlers(['applyInfo', 'cancelGestures', 'dims'], context);
  const base = { udid: 'phone', display: { id: 'old' }, live_touch: true };
  applyInfo({ ...base, handoff: 'wifi' });
  assert.equal(S.liveTouch, false);
  assert.equal(dims(), null, 'old pixels cannot be tapped');
  assert.equal(T.q.length, 0);
  assert.equal(T.on, false);
  assert.equal(context.down, null);
  assert.equal(context.W.on, false);
  applyInfo({ ...base, link: 'wifi', display: { id: 'new' } });
  assert.deepEqual(switches, ['wifi', 'wifi'], 'pause and reconnect even though the UDID is unchanged');
  assert.equal(S.liveTouch, true);
  applyInfo({ ...base, link: 'wifi', endpoint_id: 'replacement', display: { id: 'new' } });
  assert.deepEqual(switches, ['wifi', 'wifi', 'wifi'], 'replacement network endpoint invalidates the old stream');
  applyInfo({ ...base, udid: 'PHONE', link: 'wifi', endpoint_id: 'replacement', display: { id: 'new' } });
  assert.equal(switches.length, 3, 'a casing change alone keeps the stream');
});

test('two rejected stale downs keep live touch available for the next gesture', async () => {
  for (const reply of [new Error('HTTP 409'), { ok: false }, { ok: false, retry_as_gesture: false }]) {
    const S = { liveTouch: true };
    const T = { q: [], busy: false, fails: 0, gesture: 0 };
    const context = {
      ...common, S, T, W: { on: false }, down: null, loadInfo: noop, fingerUp: noop, hideHoverDot: noop,
      async api() { if (reply instanceof Error) throw reply; return reply; },
    };
    const { touchPump } = handlers(['touchPump'], context);
    for (let i = 0; i < 2; i++) {
      context.down = { legacy: false, gesture: T.gesture + 1 };
      T.q.push({ phase: 'down', device: 'phone', view: 'old', epoch: 1, gesture: ++T.gesture });
      await touchPump();
      assert.equal(T.fails, 0);
      assert.equal(context.down, null, 'do not replay a rejected press');
    }
    assert.equal(S.liveTouch, true);
    context.api = async (url, body) => { assert.equal(body.view, 'new'); return { ok: true }; };
    T.q.push({ phase: 'down', device: 'phone', view: 'new', epoch: 1, gesture: ++T.gesture });
    await touchPump();
    assert.equal(S.liveTouch, true);
  }
});

test('two confirmed HID connection failures still enable whole-gesture fallback', async () => {
  const S = { liveTouch: true };
  const T = { q: [], busy: false, fails: 0, gesture: 0 };
  const context = { ...common, S, T, down: null, fingerUp: noop, api: async () => ({ ok: false, retry_as_gesture: true }) };
  const { touchPump } = handlers(['touchPump'], context);
  for (let i = 0; i < 2; i++) {
    context.down = { legacy: false, gesture: T.gesture + 1 };
    T.q.push({ phase: 'down', device: 'phone', view: 'same', epoch: 1, gesture: ++T.gesture });
    await touchPump();
    assert.equal(context.down.legacy, true);
  }
  assert.equal(S.liveTouch, false);
});

test('a late transport error drops only moves from the original gesture', async () => {
  let rejectFirst;
  const pending = new Promise((_, reject) => { rejectFirst = reject; });
  const T = { q: [], busy: false, fails: 0, gesture: 1 };
  const sent = [];
  const context = {
    ...common, T, S: { liveTouch: true }, down: { gesture: 1 },
    async api(_url, event) {
      sent.push([event.phase, event.view]);
      if (sent.length === 1) await pending;
      return { ok: true };
    },
  };
  const { touchPump } = handlers(['touchPump'], context);
  const first = { device: 'phone', epoch: 1, gesture: 1, view: 'first' };
  const next = { ...first, gesture: 2, view: 'next' };
  T.q.push({ ...first, phase: 'down' });
  const draining = touchPump();
  T.q.push({ ...first, phase: 'move' }, { ...first, phase: 'up' }, { ...next, phase: 'down' }, { ...next, phase: 'move' });
  T.gesture = 2;
  context.down = { gesture: 2, legacy: false };
  rejectFirst(new Error('connection lost'));
  await draining;
  assert.deepEqual(sent, [['down', 'first'], ['up', 'first'], ['down', 'next'], ['move', 'next']]);
  assert.equal(context.down.legacy, false);
  assert.equal(T.fails, 0);
});

test('a named element can be tapped without a rendered frame and targets its device', async () => {
  const row = { label: 'Settings', type: 'Button', x: 5, y: 10, width: 20, height: 20 };
  const S = { mode: 'live', udid: 'phone', display: null, elements: [row, row], elState: 'ok' };
  const list = {}, count = {};
  const requests = [];
  let geometry = null;
  const { tapElement, renderElements } = handlers(['renderElements', 'tapElement', 'api', 'act'], {
    ...common, S, LANG: 'en', dims: () => geometry, guarded: () => false, highlight: noop, esc: String,
    $: id => ({ '#el-q': { value: '' }, '#elements': list, '#el-count': count })[id],
    fetch: async (url, opts) => {
      requests.push([url, opts.headers['X-Ictl-Device'], JSON.parse(opts.body)]);
      return { ok: true, json: async () => ({ ok: true }) };
    },
  });
  renderElements();
  assert.match(list.innerHTML, /data-action="tap-el"/);
  assert.doesNotMatch(list.innerHTML, / disabled/);
  await tapElement(1);
  assert.deepEqual(requests, [['/api/tap_element', 'phone', { text: 'Settings', index: 1 }]]);
  geometry = { W: 390, H: 844 };
  await tapElement(0);
  assert.deepEqual(requests[1], ['/api/tap_element', 'phone', { text: 'Settings', index: 0 }]);
  S.handoff = 'wifi'; S.elState = 'ok'; renderElements();
  assert.match(list.innerHTML, / disabled/);
  const previous = requests.length;
  await tapElement(0);
  assert.equal(requests.length, previous, 'an old element cannot send a tap during handoff');
  S.handoff = null; S.link = null; S.connectionIssue = 'Phone unreachable over Wi-Fi'; S.elState = 'ok'; renderElements();
  assert.match(list.innerHTML, / disabled/);
  await tapElement(0);
  assert.equal(requests.length, previous, 'an old element cannot send a tap while wireless phone is sleeping');
});

test('hovering keeps the HID session warm at most every 20 seconds', () => {
  const sent = [];
  let now = 100000;
  const context = {
    S: { liveTouch: true, mode: 'live' }, T: { warm: 0 }, dims: () => ({ W: 1, H: 1 }), guarded: () => false,
    touchSend: phase => sent.push(phase), Date: { now: () => now },
  };
  const { touchWarm } = handlers(['touchWarm'], context);
  touchWarm(); touchWarm();
  now += 19999; touchWarm();
  assert.deepEqual(sent, ['prepare'], 'one prepare per 20 s while the pointer moves');
  now += 1; touchWarm();
  assert.deepEqual(sent, ['prepare', 'prepare']);
  context.S.liveTouch = false; now += 20000; touchWarm();
  assert.equal(sent.length, 2, 'no warm-up without live touch');
});

// Read-only login: the picture takes no finger (the server refuses anyway, with an error each time); a note, not a flood
test('a read-only page sends no finger and says so once in a while', () => {
  const shown = [], sent = [];
  const S = { readOnly: true, liveTouch: true, mode: 'live' };
  const context = { S, tr: String, show: (m, k) => shown.push([m, k]), Date: { now: () => context.now }, now: 10000,
    T: { warm: 0 }, dims: () => ({ W: 1, H: 1 }), guarded: () => false, touchSend: (...a) => sent.push(a) };
  const fns = ['viewOnly', 'touchWarm'].map(n => html.match(new RegExp(`^function ${n}\\([^]*?^}`, 'm'))[0]).join('\n');
  const { viewOnly, touchWarm } = runInNewContext('let viewOnlyShown = 0;\n' + fns + '\n({ viewOnly, touchWarm })', context);
  assert.equal(viewOnly(), true);
  assert.equal(viewOnly(), true);
  assert.equal(shown.length, 1, 'once, not on every touch');
  context.now += 4000;
  viewOnly();
  assert.equal(shown.length, 2);
  touchWarm();
  assert.equal(sent.length, 0, 'not even the HID session warmed');
  S.readOnly = false;
  assert.equal(viewOnly(), false);
  context.now += 20000;                       // past its once-in-20-s
  touchWarm();
  assert.equal(sent.length, 1);
});

test('the Apps tab refreshes on the new ready endpoint and ignores the old response', async () => {
  const S = { udid: 'phone', endpointId: 'old', link: 'wifi', handoff: null, deviceState: 'Ready', devTab: 'apps', mode: 'live' };
  const pending = [];
  const ctx = {
    S, T: {}, V: {}, appNames: {}, feedId: 1, hoverDot: null,
    frame: { toggleAttribute: noop, dataset: {} }, document: { documentElement: { toggleAttribute: noop } },
    marks: { replaceChildren: noop }, highlight: noop, cancelGestures: noop, clearTimeout,
    connect: noop, loadDeviceState: noop, renderApps: noop, $: () => ({ checked: false }),
    api: () => new Promise(resolve => pending.push(resolve)),
  };
  const { loadApps, applyInfo } = handlers(['loadApps', 'applyInfo'], ctx);
  const old = loadApps();
  const route = { udid: 'phone', endpoint_id: 'new', link: 'wifi' };
  applyInfo({ ...route, state: 'Preparing' });
  assert.equal(pending.length, 1);
  applyInfo({ ...route, state: 'Ready' });
  assert.equal(pending.length, 2);
  pending[1]({ apps: ['new'] });
  await new Promise(resolve => setImmediate(resolve));
  pending[0]({ apps: ['stale'] });
  await old;
  assert.deepEqual(S.apps, ['new']);
});

test('a delayed typing success never erases a newer draft or another phone\'s field, but still clears after a feed reconnect', async () => {
  const mk = () => {
    const S = { mode: 'live', udid: 'PHONE-A' };
    const typeEl = { value: 'first', focus: noop };
    let release;
    const gate = new Promise(r => { release = r; });
    const sent = [];
    const context = {
      S, typeEl, feedEpoch: 1, guarded: () => false, nudgeGuard: noop, tr: String, show: noop,
      demoType: () => ({ ok: true, message: '' }),
      async act(path, body) { sent.push(body.text); await gate; return { ok: true }; },
    };
    const { typeText } = handlers(['typeText'], context);
    return { S, typeEl, sent, context, typeText, release };
  };
  // 1. User edited the input while /api/type was in flight: keep the new draft.
  const t1 = mk();
  const inFlight = t1.typeText(false);
  t1.typeEl.value = 'second';
  t1.release();
  await inFlight;
  assert.equal(t1.typeEl.value, 'second', 'a late success leaves the re-typed draft');
  assert.deepEqual(t1.sent, ['first'], 'only the first text was sent');

  // 2. Switched to another phone (or phone disconnected) while /api/type was in flight: keep the field untouched.
  const t2 = mk();
  const switched = t2.typeText(false);
  t2.S.udid = 'PHONE-B';
  t2.release();
  await switched;
  assert.equal(t2.typeEl.value, 'first', 'a reply for the previous phone does not clear another phone\'s field');

  const t2b = mk();
  const unplugged = t2b.typeText(false);
  t2b.S.udid = null;
  t2b.release();
  await unplugged;
  assert.equal(t2b.typeEl.value, 'first', 'a reply after disconnect does not touch the field');

  // 3. Video feed reconnected / tab returned from >12s background on the SAME phone (feedEpoch changed): still clear.
  const t3 = mk();
  const reconnected = t3.typeText(false);
  t3.context.feedEpoch = 5;
  t3.S.udid = 'phone-a';
  t3.release();
  await reconnected;
  assert.equal(t3.typeEl.value, '', 'a video reconnect on the same phone still clears the delivered text');

  // 4. Clean unchanged case: cleared.
  const t4 = mk();
  const clean = t4.typeText(false);
  t4.release();
  await clean;
  assert.equal(t4.typeEl.value, '', 'an unchanged field is still cleared');
});
