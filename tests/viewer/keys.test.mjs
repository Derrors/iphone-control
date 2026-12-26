import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const html = viewerPage();
const plain = v => JSON.parse(JSON.stringify(v));

function extractConst(name) {
  const single = html.match(new RegExp(`^const ${name} = [^\n]*;$`, 'm'));
  if (single) return single[0];
  const multi = html.match(new RegExp(`^const ${name} = [^]*?^(?:\\};|\\]\\);)$`, 'm'));
  assert.ok(multi, `missing const ${name}`);
  return multi[0];
}

function extractFn(name) {
  const match = html.match(new RegExp(`^(?:async )?function ${name}\\([^]*?^}`, 'm'));
  assert.ok(match, `missing function ${name}`);
  return match[0];
}

function makeKeyboardHarness(overrides = {}) {
  const stage = {
    tagName: 'DIV',
    focused: false,
    blurred: 0,
    inert: false,
    focus() { this.focused = true; doc.activeElement = stage; },
    blur() { this.focused = false; this.blurred += 1; if (doc.activeElement === stage) doc.activeElement = body; },
    closest(sel) { return sel === '[inert]' && this.inert ? this : null; },
  };
  const body = { tagName: 'BODY' };
  const frame = { dataset: {}, toggleAttribute() {} };
  const kbdBtn = {
    hidden: true,
    disabled: false,
    title: '',
    attrs: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
  };
  const kbdTxt = { textContent: '' };
  const readonlyAttr = { on: false };
  const dialogOpen = { on: false };
  const doc = {
    activeElement: body,
    documentElement: {
      hasAttribute(name) { return name === 'data-readonly' && readonlyAttr.on; },
      toggleAttribute(name, force) { if (name === 'data-readonly') readonlyAttr.on = !!force; },
    },
    querySelector(sel) {
      if (sel === 'dialog[open]') return dialogOpen.on ? { tagName: 'DIALOG' } : null;
      return null;
    },
  };
  const shown = [];
  const calls = [];
  let quietCount = 0;
  let refreshCount = 0;
  let loadInfoCount = 0;
  let feedRenders = 0;
  let nowMs = 10000;
  const S = {
    mode: 'live',
    udid: 'phone-A',
    hidCapable: true,
    liveTouch: true,
    handoff: null,
    switching: false,
    readOnly: false,
    display: { id: 'view-1' },
    link: 'usb',
    links: ['usb'],
    stream: 'ok',
    rtt: null,
    tasks: [],
    ...(overrides.S || {}),
  };
  const T = { q: [], busy: false, on: false, last: null, keep: 0, warm: 0, fails: 0, gesture: 0, ...(overrides.T || {}) };
  let isGuarded = overrides.guarded ?? false;
  const apiImpl = overrides.api || (async (path, body, device) => {
    calls.push({ path, body, device });
    return { ok: true, message: '' };
  });

  const src = [
    extractConst('MAX_KEY_BATCH'),
    extractConst('MAX_KEY_QUEUE'),
    extractConst('K'),
    extractConst('BARE_MODIFIER_CODES'),
    extractConst('BARE_MODIFIER_KEYS'),
    extractConst('PRIMARY_MOD_ALLOWED'),
    extractConst('HID_KEY_CODES'),
    extractFn('isInteractiveElement'),
    extractFn('canActivateKeyCapture'),
    extractFn('canCaptureKeys'),
    extractFn('mapKeyEvent'),
    extractFn('clearKeyQueue'),
    extractFn('renderKeyCapture'),
    extractFn('setKeyCapture'),
    extractFn('enqueueKeyChord'),
    extractFn('keyPump'),
    extractFn('onStageKeyDown'),
    extractFn('cancelGestures'),
    extractFn('applyInfo'),
    extractFn('touchPump'),
    `({
      K, MAX_KEY_BATCH, MAX_KEY_QUEUE, HID_KEY_CODES,
      isInteractiveElement, canActivateKeyCapture, canCaptureKeys,
      mapKeyEvent, clearKeyQueue, renderKeyCapture, setKeyCapture,
      enqueueKeyChord, keyPump, onStageKeyDown, cancelGestures, applyInfo, touchPump
    })`,
  ].join('\n');

  const context = {
    S, T, W: { on: false, pend: { x: 0, y: 0 }, idle: 0, raf: 0 }, V: {},
    down: null, appNames: {}, feedId: 'feed-1', feedEpoch: 1, hoverDot: null,
    stage, frame, document: doc, marks: { replaceChildren() {} },
    $: sel => ({ '#kbd-status': kbdBtn, '#kbd-status-text': kbdTxt, '#readonly-note': { textContent: '' } })[sel] || null,
    tr: String,
    performance,
    Date: { now: () => nowMs },
    clearInterval,
    clearTimeout,
    cancelAnimationFrame() {},
    guarded: () => isGuarded,
    alertQuiet() { quietCount += 1; },
    show(msg, kind) { shown.push({ msg, kind }); },
    renderFeed() { feedRenders += 1; },
    refreshStatusSoon() { refreshCount += 1; },
    loadInfo() { loadInfoCount += 1; },
    renderManual() {},
    syncSend() {},
    highlight() {},
    hideHoverDot() {},
    connect() {},
    loadDeviceState() {},
    fingerUp() {},
    api: apiImpl,
  };

  const fns = runInNewContext(src, context);
  function keyEvent(props = {}) {
    return {
      key: '',
      code: '',
      keyCode: 0,
      ctrlKey: false,
      shiftKey: false,
      altKey: false,
      metaKey: false,
      isComposing: false,
      target: stage,
      prevented: false,
      stopped: false,
      preventDefault() { this.prevented = true; },
      stopPropagation() { this.stopped = true; },
      ...props,
    };
  }

  return {
    ...fns,
    S, T, stage, body, frame, kbdBtn, kbdTxt, doc, readonlyAttr, dialogOpen,
    calls, shown, keyEvent, context,
    setGuarded(v) { isGuarded = v; },
    advanceNow(ms) { nowMs += ms; },
    stats() { return { quietCount, refreshCount, loadInfoCount, feedRenders }; },
  };
}

test('hidCapable stays true after live-touch fallback and resets only on server capability change', async () => {
  const h = makeKeyboardHarness({
    S: { udid: 'phone-27', hidCapable: false, liveTouch: false },
    api: async (path, body, device) => {
      if (path === '/api/touch') return { ok: false, retry_as_gesture: true };
      h.calls.push({ path, body, device });
      return { ok: true };
    },
  });

  h.applyInfo({ udid: 'phone-27', display: { id: 'd1' }, live_touch: true });
  assert.equal(h.S.hidCapable, true);
  assert.equal(h.S.liveTouch, true);
  assert.equal(h.kbdBtn.hidden, false);

  // Two confirmed pre-contact HID touch failures fall back pointer gestures, but must NOT disable physical keyboard.
  for (let i = 0; i < 2; i++) {
    h.context.down = { legacy: false, gesture: h.T.gesture + 1 };
    h.T.q.push({ phase: 'down', device: 'phone-27', view: 'd1', epoch: 1, gesture: ++h.T.gesture });
    await h.touchPump();
  }
  assert.equal(h.T.fails, 2);
  assert.equal(h.S.liveTouch, false, 'pointer gestures fell back to whole gestures');
  assert.equal(h.S.hidCapable, true, 'server-reported HID capability stays intact');
  assert.equal(h.canActivateKeyCapture(), true);

  // Subsequent info poll still keeps S.liveTouch false (T.fails >= 2) while S.hidCapable stays true.
  h.applyInfo({ udid: 'phone-27', display: { id: 'd1' }, live_touch: true });
  assert.equal(h.S.liveTouch, false);
  assert.equal(h.S.hidCapable, true);

  // Focusing stage and typing still sends keys to phone-27.
  h.stage.focus();
  h.setKeyCapture(true);
  const ev = h.keyEvent({ key: 'a', code: 'KeyA' });
  h.onStageKeyDown(ev);
  await new Promise(r => setTimeout(r, 0));
  assert.equal(ev.prevented, true);
  assert.deepEqual(plain(h.calls), [{ path: '/api/keys', body: { keys: [{ key: 0x04 }] }, device: 'phone-27' }]);

  // Switching to an iOS 26 phone (live_touch: false) turns off hidCapable and capture immediately.
  h.applyInfo({ udid: 'phone-26', display: { id: 'd2' }, live_touch: false });
  assert.equal(h.S.hidCapable, false);
  assert.equal(h.K.active, false);
  assert.equal(h.kbdBtn.hidden, true);
  assert.equal(h.canActivateKeyCapture(), false);
});

test('strict capture gates emit zero keys when unfocused, in page inputs, modal dialog, readonly, handoff, switching, or AI task running', async () => {
  const h = makeKeyboardHarness();
  const tryKey = (overrides = {}) => {
    const ev = h.keyEvent({ key: 'a', code: 'KeyA', ...overrides });
    h.onStageKeyDown(ev);
    return ev;
  };

  // 1. Unfocused / inactive
  assert.equal(tryKey().prevented, false);
  assert.equal(h.calls.length, 0);

  // Focus stage without activating capture
  h.stage.focus();
  assert.equal(tryKey().prevented, false);
  assert.equal(h.calls.length, 0);

  // Activate capture properly -> baseline succeeds
  h.setKeyCapture(true);
  assert.equal(h.K.active, true);
  assert.equal(h.frame.dataset.kbd, 'on');

  // 2. Page interactive inputs (activeElement or event target)
  const inputs = [
    { tagName: 'INPUT' },
    { tagName: 'TEXTAREA' },
    { tagName: 'SELECT' },
    { tagName: 'BUTTON' },
    { tagName: 'DIV', isContentEditable: true },
    { tagName: 'DIV', getAttribute: a => (a === 'contenteditable' ? '' : null) },
    { tagName: 'SPAN', closest: () => ({ tagName: 'BUTTON' }) },
  ];
  for (const el of inputs) {
    h.doc.activeElement = el;
    assert.equal(tryKey({ target: el }).prevented, false, `must not capture when activeElement is ${el.tagName}`);
    h.doc.activeElement = h.stage;
    assert.equal(tryKey({ target: el }).prevented, false, `must not capture when event target is ${el.tagName}`);
  }
  assert.equal(h.calls.length, 0);

  // 3. Open modal dialog blocks keys AND must not hijack Escape
  h.doc.activeElement = h.stage;
  h.dialogOpen.on = true;
  const escInDialog = h.keyEvent({ key: 'Escape', code: 'Escape' });
  h.onStageKeyDown(escInDialog);
  assert.equal(escInDialog.prevented, false);
  assert.equal(escInDialog.stopped, false);
  assert.equal(h.K.active, false);
  assert.equal(tryKey().prevented, false);
  h.dialogOpen.on = false;

  // Re-activate
  h.setKeyCapture(true);
  assert.equal(h.K.active, true);

  // 4. Read-only mode (via S.readOnly or data-readonly attribute)
  h.S.readOnly = true;
  assert.equal(tryKey().prevented, false);
  h.S.readOnly = false;
  h.readonlyAttr.on = true;
  assert.equal(tryKey().prevented, false);
  h.renderKeyCapture();
  assert.equal(h.kbdBtn.hidden, true);
  h.readonlyAttr.on = false;

  // 5. Demo mode / non-HID / handoff / switching / inert / no udid
  h.setKeyCapture(true);
  h.S.mode = 'demo';
  assert.equal(tryKey().prevented, false);
  h.S.mode = 'live';

  h.S.hidCapable = false;
  assert.equal(tryKey().prevented, false);
  h.S.hidCapable = true;

  h.S.handoff = 'wifi';
  assert.equal(tryKey().prevented, false);
  h.S.handoff = null;

  h.S.switching = true;
  assert.equal(tryKey().prevented, false);
  h.S.switching = false;

  h.stage.inert = true;
  assert.equal(tryKey().prevented, false);
  h.stage.inert = false;

  h.S.udid = null;
  assert.equal(tryKey().prevented, false);
  h.S.udid = 'phone-A';

  // 6. Active un-taken-over AI task blocks keys; takeover allows keys again
  h.setGuarded(true);
  assert.equal(tryKey().prevented, false);
  assert.equal(h.calls.length, 0);

  h.setGuarded(false);
  h.setKeyCapture(true);
  const okEv = tryKey();
  await new Promise(r => setTimeout(r, 0));
  assert.equal(okEv.prevented, true);
  assert.equal(h.calls.length, 1);
  assert.deepEqual(plain(h.calls[0].body), { keys: [{ key: 0x04 }] });
});

test('IME composition and bare modifiers never emit raw HID keys', async () => {
  const h = makeKeyboardHarness();
  h.stage.focus();
  h.setKeyCapture(true);

  for (const imeProps of [
    { key: 'a', code: 'KeyA', isComposing: true },
    { key: 'Process', code: 'KeyA', keyCode: 229 },
    { key: 'Process', code: 'KeyB' },
    { key: 'Dead', code: 'Backquote' },
  ]) {
    const ev = h.keyEvent(imeProps);
    h.onStageKeyDown(ev);
    assert.equal(ev.prevented, false, `IME event must not be prevented: ${JSON.stringify(imeProps)}`);
  }
  assert.equal(h.calls.length, 0);
  assert.equal(h.shown.length, 1, 'IME hint toast is rate-limited');

  // compositionstart..compositionend window blocks even normal-looking keydowns
  h.K.composing = true;
  const midComp = h.keyEvent({ key: 'n', code: 'KeyN' });
  h.onStageKeyDown(midComp);
  assert.equal(midComp.prevented, false);
  assert.equal(h.calls.length, 0);
  h.K.composing = false;

  // Bare modifiers never emit standalone KeyChords
  for (const [code, key] of [
    ['ShiftLeft', 'Shift'], ['ShiftRight', 'Shift'],
    ['ControlLeft', 'Control'], ['ControlRight', 'Control'],
    ['AltLeft', 'Alt'], ['AltRight', 'Alt'],
    ['MetaLeft', 'Meta'], ['MetaRight', 'Meta'],
    ['OSLeft', 'Meta'], ['OSRight', 'Meta'],
    ['', 'AltGraph'],
  ]) {
    const ev = h.keyEvent({ code, key, shiftKey: key === 'Shift', ctrlKey: key === 'Control', altKey: key === 'Alt', metaKey: key === 'Meta' });
    h.onStageKeyDown(ev);
    assert.equal(ev.prevented, false, `bare modifier ${code}/${key} must not be prevented`);
  }
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 0);
});

test('browser/system shortcuts pass through while allowed iOS chords map to USB HID usages', async () => {
  const h = makeKeyboardHarness();
  h.stage.focus();
  h.setKeyCapture(true);

  const passthrough = [
    { code: 'KeyR', ctrlKey: true },
    { code: 'KeyR', metaKey: true },
    { code: 'KeyR', metaKey: true, shiftKey: true },
    { code: 'KeyT', ctrlKey: true },
    { code: 'KeyT', metaKey: true },
    { code: 'KeyW', ctrlKey: true },
    { code: 'KeyW', metaKey: true },
    { code: 'KeyL', ctrlKey: true },
    { code: 'KeyL', metaKey: true },
    { code: 'Tab', ctrlKey: true },
    { code: 'Tab', metaKey: true },
    { code: 'Tab', altKey: true },
    { code: 'KeyN', metaKey: true },
    { code: 'KeyQ', metaKey: true },
    { code: 'KeyH', metaKey: true },
    { code: 'KeyP', ctrlKey: true },
    { code: 'KeyS', metaKey: true },
    { code: 'KeyF', metaKey: true },
    { code: 'Digit1', metaKey: true },
    { code: 'Digit9', ctrlKey: true },
    { code: 'KeyI', ctrlKey: true, shiftKey: true },
    { code: 'KeyI', metaKey: true, altKey: true },
    { code: 'Delete', ctrlKey: true, altKey: true },
    { code: 'Space', metaKey: true },
    { code: 'Space', ctrlKey: true },
    { code: 'Home', altKey: true },
    { code: 'F5' },
    { code: 'F11' },
    { code: 'F12' },
    { code: 'CapsLock' },
  ];
  for (const props of passthrough) {
    const ev = h.keyEvent(props);
    h.onStageKeyDown(ev);
    assert.equal(ev.prevented, false, `browser/system shortcut must pass through: ${JSON.stringify(props)}`);
  }
  assert.equal(h.calls.length, 0);

  const expected = [
    [{ code: 'KeyA' }, { key: 0x04 }],
    [{ code: 'KeyZ', shiftKey: true }, { key: 0x1D, modifiers: [0xE1] }],
    [{ code: 'Digit1' }, { key: 0x1E }],
    [{ code: 'Digit0' }, { key: 0x27 }],
    [{ code: 'Enter' }, { key: 0x28 }],
    [{ code: 'Backspace' }, { key: 0x2A }],
    [{ code: 'Tab' }, { key: 0x2B }],
    [{ code: 'Space' }, { key: 0x2C }],
    [{ code: 'ArrowLeft' }, { key: 0x50 }],
    [{ code: 'ArrowRight', altKey: true }, { key: 0x4F, modifiers: [0xE2] }],
    [{ code: 'Delete' }, { key: 0x4C }],
    [{ code: 'NumpadEnter' }, { key: 0x58 }],
    [{ code: 'KeyA', metaKey: true }, { key: 0x04, modifiers: [0xE3] }],
    [{ code: 'KeyC', metaKey: true }, { key: 0x06, modifiers: [0xE3] }],
    [{ code: 'KeyV', metaKey: true }, { key: 0x19, modifiers: [0xE3] }],
    [{ code: 'KeyX', metaKey: true }, { key: 0x1B, modifiers: [0xE3] }],
    [{ code: 'KeyZ', metaKey: true, shiftKey: true }, { key: 0x1D, modifiers: [0xE1, 0xE3] }],
    [{ code: 'KeyA', ctrlKey: true }, { key: 0x04, modifiers: [0xE0] }],
    [{ code: 'Backspace', altKey: true }, { key: 0x2A, modifiers: [0xE2] }],
  ];
  for (const [props, chord] of expected) {
    const mapped = h.mapKeyEvent(h.keyEvent(props));
    assert.equal(mapped.kind, 'chord', JSON.stringify(props));
    assert.deepEqual(plain(mapped.chord), chord, JSON.stringify(props));
  }
});

test('Escape exits keyboard capture with stopPropagation without closing the layout drawer', () => {
  const h = makeKeyboardHarness();
  h.stage.focus();
  h.setKeyCapture(true);
  h.K.q.push({ chord: { key: 0x04 }, device: 'phone-A', seq: h.K.seq });
  assert.equal(h.K.active, true);
  assert.equal(h.frame.dataset.kbd, 'on');

  // Extract layout.js's real document Escape drawer handler logic.
  const layoutEscapeMatch = html.match(/document\.addEventListener\('keydown', ev => \{ if \(ev\.key === 'Escape'[^}]+\}\);/);
  assert.ok(layoutEscapeMatch, 'layout.js Escape drawer handler must exist');
  let devOpen = true;
  const drawerCtx = {
    S: { get devOpen() { return devOpen; } },
    mqDrawer: { matches: true },
    document: h.doc,
    setDevOpen(v) { devOpen = v; },
    documentListeners: [],
  };
  drawerCtx.document = { ...h.doc, addEventListener(type, fn) { if (type === 'keydown') drawerCtx.documentListeners.push(fn); } };
  runInNewContext(layoutEscapeMatch[0], drawerCtx);
  const docEscHandler = drawerCtx.documentListeners[0];

  // Bubble simulation: stage handles Escape first, stops propagation -> drawer stays open.
  const ev1 = h.keyEvent({ key: 'Escape', code: 'Escape' });
  h.onStageKeyDown(ev1);
  if (!ev1.stopped) docEscHandler(ev1);
  assert.equal(ev1.prevented, true);
  assert.equal(ev1.stopped, true);
  assert.equal(h.K.active, false);
  assert.equal(h.K.q.length, 0, 'pending key queue cleared on Escape exit');
  assert.equal(h.stage.blurred, 1);
  assert.equal(h.frame.dataset.kbd, undefined);
  assert.equal(devOpen, true, 'first Escape must NOT close the device drawer');
  assert.equal(h.calls.length, 0);

  // Second Escape (now stage is unfocused and capture inactive) reaches document and closes drawer.
  const ev2 = h.keyEvent({ key: 'Escape', code: 'Escape', target: h.body });
  if (!ev2.stopped) docEscHandler(ev2);
  assert.equal(devOpen, false, 'second Escape closes the drawer normally');

  // When capture is inactive (e.g. iOS 26 phone with stage focused), Escape must NOT swallow drawer close.
  devOpen = true;
  h.S.hidCapable = false;
  h.stage.focus();
  assert.equal(h.K.active, false);
  const ev3 = h.keyEvent({ key: 'Escape', code: 'Escape' });
  h.onStageKeyDown(ev3);
  if (!ev3.stopped) docEscHandler(ev3);
  assert.equal(ev3.stopped, false, 'inactive capture must not stopPropagation on Escape');
  assert.equal(devOpen, false, 'drawer closes on first Escape when capture is inactive');
});

test('single-flight micro-batch preserves FIFO order, caps at MAX_KEYS, and clears on device switch or blur', async () => {
  const resolvers = [];
  const h = makeKeyboardHarness({
    api: (path, body, device) => new Promise(resolve => {
      h.calls.push({ path, body, device });
      resolvers.push(resolve);
    }),
  });
  h.stage.focus();
  h.setKeyCapture(true);

  // Key 1 dispatches immediately; rapid burst while in flight coalesces into one micro-batch.
  for (const code of ['KeyH', 'KeyI', 'Space', 'Digit1', 'Enter']) {
    h.onStageKeyDown(h.keyEvent({ code }));
  }
  assert.equal(h.calls.length, 1, 'single-flight: only first request in flight');
  assert.deepEqual(plain(h.calls[0]), { path: '/api/keys', body: { keys: [{ key: 0x0B }] }, device: 'phone-A' });

  resolvers.shift()({ ok: true });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 2, 'backlogged keys coalesced into one micro-batch');
  assert.deepEqual(plain(h.calls[1].body.keys), [
    { key: 0x0C }, { key: 0x2C }, { key: 0x1E }, { key: 0x28 },
  ]);

  // > MAX_KEYS (70 keys) queued while request 2 is in flight splits into 64 + 6 in strict order.
  for (let i = 0; i < 70; i++) {
    h.enqueueKeyChord({ key: 0x04 + (i % 26) });
  }
  resolvers.shift()({ ok: true });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 3);
  assert.equal(h.calls[2].body.keys.length, 64);
  assert.equal(h.calls[2].body.keys[0].key, 0x04);
  assert.equal(h.calls[2].body.keys[63].key, 0x04 + (63 % 26));

  resolvers.shift()({ ok: true });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 4);
  assert.equal(h.calls[3].body.keys.length, 6);
  assert.equal(h.calls[3].body.keys[0].key, 0x04 + (64 % 26));
  assert.equal(h.calls[3].body.keys[5].key, 0x04 + (69 % 26));

  // While request 4 is in flight on phone-A, queue 3 more keys and then switch devices -> queue drops immediately.
  h.enqueueKeyChord({ key: 0x04 });
  h.enqueueKeyChord({ key: 0x05 });
  h.enqueueKeyChord({ key: 0x06 });
  assert.equal(h.K.q.length, 3);
  h.applyInfo({ udid: 'phone-B', display: { id: 'view-2' }, live_touch: true });
  assert.equal(h.K.q.length, 0, 'device switch clears pending keys immediately');
  assert.equal(h.K.active, false, 'device switch exits capture immediately');

  // Resolving phone-A's late in-flight reply must NOT dispatch any stale keys to phone-B.
  resolvers.shift()({ ok: true });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 4);

  // Wireless sleeping/unreachable (!link && connection_issue) disables capture immediately.
  h.stage.focus();
  h.setKeyCapture(true);
  assert.equal(h.K.active, true);
  h.applyInfo({ udid: 'phone-B', display: { id: 'view-2' }, live_touch: true, link: null, connection_issue: 'Wi-Fi sleeping' });
  assert.equal(h.K.active, false);
  assert.equal(h.canActivateKeyCapture(), false);

  // Restore online link, enqueue 2 bursts; a server failure on batch 1 drops remaining queued keys and calls loadInfo().
  h.applyInfo({ udid: 'phone-B', display: { id: 'view-2' }, live_touch: true, link: 'wifi', connection_issue: '' });
  h.stage.focus();
  h.setKeyCapture(true);
  const beforeLoadInfo = h.stats().loadInfoCount;
  h.onStageKeyDown(h.keyEvent({ code: 'KeyA' }));
  h.onStageKeyDown(h.keyEvent({ code: 'KeyB' }));
  assert.equal(h.calls.length, 5);
  assert.equal(h.K.q.length, 1);
  resolvers.shift()({ ok: false, message: 'task running' });
  await new Promise(r => setTimeout(r, 0));
  assert.equal(h.calls.length, 5, 'failed batch must drop remaining queued keys from same burst');
  assert.equal(h.K.q.length, 0);
  assert.equal(h.stats().loadInfoCount, beforeLoadInfo + 1);
  assert.equal(h.shown.at(-1).kind, 'err');
  assert.equal(h.shown.at(-1).msg, 'task running');
});

test('keyboard capture UI markup, readonly hiding, and bilingual i18n entries are wired', () => {
  assert.match(html, /id="stage"[^>]*tabindex="0"/);
  assert.match(html, /id="kbd-status"/);
  assert.match(html, /\[data-readonly\] #kbd-status \{ display: none !important; \}/);
  assert.match(html, /\.frame\[data-kbd="on"\]/);

  const enMatch = html.match(/const EN = \{[\s\S]*?function tr\(/);
  assert.ok(enMatch, 'EN dictionary block present');
  const enObj = runInNewContext(enMatch[0].replace(/function tr\($/, '') + '\nEN', {});
  for (const zh of [
    '设备实时画面：单击轻点，拖动或滚动滚轮滑动，按住长按，聚焦后可直通物理键盘',
    '点画面直通物理键盘',
    '物理键盘直通中 · Esc 退出',
    '输入法组字请使用下方文字输入框',
  ]) {
    assert.ok(typeof enObj[zh] === 'string' && enObj[zh].length > 0, `missing English translation for: ${zh}`);
  }
});
