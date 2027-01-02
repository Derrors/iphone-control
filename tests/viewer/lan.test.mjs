import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bootViewer } from './page.mjs';

function framePacket(kind, payloadBytes) {
  const out = new Uint8Array(5 + payloadBytes.length);
  out[0] = kind;
  new DataView(out.buffer).setUint32(1, payloadBytes.length, false);
  out.set(payloadBytes, 5);
  return out;
}

// Opened at a network address (`viewer --lan`, plain HTTP) the page isn't a secure context: browsers leave out
// crypto.randomUUID, WebCodecs (VideoDecoder), and navigator.clipboard. The page must connect and fall back cleanly.
test('HTTP LAN context without crypto.randomUUID or VideoDecoder connects via MJPEG with a valid feed id', () => {
  const page = bootViewer({
    secureContext: false,
    getRandomValues: arr => {
      for (let i = 0; i < arr.length; i++) arr[i] = i * 17;
      return arr;
    },
  });
  page.fetchCalls.length = 0;
  page.S.mode = 'live';
  page.applyInfo({
    udid: 'PHONE-LAN',
    state: 'Ready',
    link: 'usb',
    video: 'h264',
    device_video: true,
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844 },
  });
  page.connect();

  const feedId = page.getFeedId();
  assert.match(feedId, /^[0-9a-f]{32}$/, 'feedId uses 16 random bytes as lowercase hex');
  assert.ok(feedId.length <= 80, 'viewer accepts feed ids up to 80 characters');
  assert.equal(page.V.on, false, 'WebCodecs stays off when VideoDecoder is absent from window');
  assert.equal(page.getLive().src, `/stream?udid=PHONE-LAN&feed=${feedId}`);
  assert.equal(page.fetchCalls.filter(c => c.url.startsWith('/video?')).length, 0, 'no /video fetch without VideoDecoder');
});

test('when VideoDecoder exists but rejects the codec config, startVideo falls back to MJPEG without throwing', async () => {
  const cfg = new TextEncoder().encode(JSON.stringify({ codec: 'avc1.640028', description: '01640028', encoder: 'x264', stream: 's1' }));
  const packet = framePacket(0, cfg);
  let videoFetches = 0;
  let constructed = 0;
  class UnsupportedDecoder {
    static async isConfigSupported() { return { supported: false }; }
    constructor() { constructed++; }
  }
  const page = bootViewer({
    secureContext: true,
    VideoDecoder: UnsupportedDecoder,
    fetch: async url => {
      if (url.startsWith('/video?')) {
        videoFetches++;
        let sent = false;
        return {
          ok: true,
          status: 200,
          body: {
            getReader: () => ({
              async read() {
                if (sent) return { done: true, value: undefined };
                sent = true;
                return { done: false, value: packet };
              },
            }),
          },
        };
      }
      return new Promise(() => {});
    },
  });
  page.S.mode = 'live';
  page.S.udid = 'PHONE-LAN';
  page.S.video = 'h264';
  page.S.deviceVideo = false;
  page.connect();

  // Flush the async fetch + reader + isConfigSupported microtask queue.
  await new Promise(r => setImmediate(r));

  assert.equal(videoFetches, 1, 'tried /video once when VideoDecoder is present');
  assert.equal(constructed, 0, 'must not construct VideoDecoder when codec is unsupported');
  assert.equal(page.V.off, true, 'unsupported codec permanently gives up H.264');
  assert.equal(page.V.on, false, 'reconnected to MJPEG');
  assert.match(page.getLive().src, /^\/stream\?udid=PHONE-LAN&feed=[0-9a-f]{32}$/);
});

test('copying the upgrade command falls back to text selection + execCommand when clipboard is missing or rejects', async () => {
  // 1. Insecure HTTP context: navigator.clipboard is undefined, execCommand('copy') succeeds.
  const insecureOk = bootViewer({ secureContext: false, execCommand: true });
  insecureOk.el('update-details').hidden = true;
  insecureOk.el('update-command').textContent = 'iphone-control update apply';
  insecureOk.el('update-copy').dispatchEvent({ type: 'click' });
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert.equal(insecureOk.el('update-details').hidden, false, 'opens details so user can see selected command');
  assert.equal(insecureOk.selection.ranges.length, 1);
  assert.equal(insecureOk.selection.ranges[0].selected, insecureOk.el('update-command'));
  assert.deepEqual(insecureOk.execCommands, ['copy']);
  assert.equal(insecureOk.el('update-copy-status').textContent, '已复制');

  // 2. navigator.clipboard.writeText rejects and execCommand fails -> instructs manual copy.
  const insecureManual = bootViewer({
    secureContext: true,
    navigator: { clipboard: { writeText: async () => { throw new Error('NotAllowedError'); } } },
    execCommand: () => { throw new Error('blocked'); },
  });
  insecureManual.el('update-command').textContent = 'iphone-control update apply';
  insecureManual.el('update-copy').dispatchEvent({ type: 'click' });
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert.equal(insecureManual.selection.ranges[0].selected, insecureManual.el('update-command'));
  assert.equal(insecureManual.el('update-copy-status').textContent, '请选中命令并手动复制。');

  // 3. Secure context: navigator.clipboard.writeText succeeds directly without execCommand fallback.
  const written = [];
  const secureOk = bootViewer({
    secureContext: true,
    navigator: { clipboard: { writeText: async text => { written.push(text); } } },
  });
  secureOk.el('update-command').textContent = 'iphone-control update apply';
  secureOk.el('update-copy').dispatchEvent({ type: 'click' });
  for (let i = 0; i < 4; i++) await Promise.resolve();
  assert.deepEqual(written, ['iphone-control update apply']);
  assert.deepEqual(secureOk.execCommands, []);
  assert.equal(secureOk.el('update-copy-status').textContent, '已复制');
});

// A read-only token (`viewer token add … --read-only`): the page marks data-readonly, explains it, and
// stops every mutating action, task start, follow-up say, and wheel swipe before sending any request.
test('a read-only login sets data-readonly and blocks actions, tasks, say, and wheel swipes', async () => {
  const page = bootViewer({
    secureContext: false,
    fetch: url => {
      if (url === '/api/updates' || url.startsWith('/api/info')) return new Promise(() => {});
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, id: 'unexpected' }) });
    },
  });
  page.S.mode = 'live';
  page.applyInfo({
    udid: 'PHONE-RO',
    state: 'Ready',
    link: 'usb',
    live_touch: true,
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844 },
    login: { name: 'tv', role: 'view' },
  });
  assert.equal(page.S.readOnly, true);
  assert.equal(page.doc.documentElement.hasAttribute('data-readonly'), true);
  assert.match(page.el('readonly-note').textContent, /只读登录（tv）/);
  assert.match(page.html, /\[data-readonly\] #composer[^{]*#dock[^{]*\{ display: none !important; \}/);

  page.fetchCalls.length = 0;

  const tapRes = await page.act('/api/tap', { x: 100, y: 200 });
  assert.deepEqual(JSON.parse(JSON.stringify(tapRes)), { ok: false });
  assert.equal(page.el('status').textContent, '只读登录：只能看，不能操作');
  assert.equal(page.fetchCalls.length, 0, 'act must not send any request in read-only mode');

  assert.equal(page.startTask('打开设置'), false);
  assert.equal(page.S.tasks.length, 0, 'startTask must not queue a task in read-only mode');
  assert.equal(page.fetchCalls.length, 0);

  page.el('prompt').value = '点一下确定';
  await page.sendSay({ remoteId: 'task-1' });
  assert.equal(page.fetchCalls.length, 0, 'sendSay must not post in read-only mode');

  const wheelEv = page.el('stage').dispatchEvent({ type: 'wheel', deltaX: 0, deltaY: 120, clientX: 100, clientY: 200 });
  assert.equal(wheelEv.defaultPrevented, false, 'read-only wheel lets the page scroll instead of swiping the phone');
  assert.equal(page.W.on, false);
  assert.equal(page.fetchCalls.length, 0);

  // Switching to an operate login clears read-only state and attribute.
  page.applyInfo({
    udid: 'PHONE-RO',
    state: 'Ready',
    link: 'usb',
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844 },
    login: { name: 'owner', role: 'operate' },
  });
  assert.equal(page.S.readOnly, false);
  assert.equal(page.doc.documentElement.hasAttribute('data-readonly'), false);
});

// A read-only login following an AI task: neither the guard nor the runbar may offer mutating buttons
// (pause/resume/takeover/handback/stop) and liveControl must not send anything; navigation to confirmation stays.
test('a read-only login gets no mutating guard or runbar buttons and sends no control request', async () => {
  const page = bootViewer({
    secureContext: false,
    fetch: url => {
      if (url === '/api/updates' || url.startsWith('/api/info')) return new Promise(() => {});
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true }) });
    },
  });
  const sent = [];
  page.ctx.fetch = async path => {
    sent.push(path);
    return { ok: true, json: async () => ({ ok: true }) };
  };
  page.S.mode = 'live';
  page.applyInfo({
    udid: 'PHONE-GUARD',
    state: 'Ready',
    link: 'usb',
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844 },
    login: { name: 'tv', role: 'view' },
  });
  assert.equal(page.S.readOnly, true);

  const mutating = ['pause', 'resume', 'takeover', 'handback', 'stop', 'set-mode'];
  const assertNoMutating = (html, where) => {
    for (const action of mutating) {
      assert.ok(!html.includes(`data-action="${action}"`), `${where} must not render ${action} for read-only login`);
    }
  };

  const task = { id: 't1', status: 'running', source: 'live', agent: 'claude', remoteId: 'abc', steps: [], pendingControl: null };
  page.S.tasks.push(task);

  for (const status of ['running', 'paused', 'takeover']) {
    task.status = status;
    page.ctx.renderGuard();
    page.ctx.renderRunbar();
    assertNoMutating(page.el('guard').innerHTML, `guard(${status})`);
    assertNoMutating(page.el('runbar').innerHTML, `runbar(${status})`);
    if (status === 'takeover') {
      assert.equal(page.el('dock-handback').hidden, true, 'dock handback stays hidden for read-only login');
    }
  }
  task.status = 'paused';
  page.ctx.renderGuard();
  assert.equal(page.el('guard').hidden, false, 'the guard bar still shows for the followed task');

  task.status = 'waiting';
  page.ctx.renderGuard();
  page.ctx.renderRunbar();
  assert.ok(page.el('guard').innerHTML.includes('data-action="goto-confirm"'), 'guard navigation to confirmation stays available');
  assert.ok(page.el('runbar').innerHTML.includes('data-action="goto-confirm"'), 'runbar navigation to confirmation stays available');
  assertNoMutating(page.el('guard').innerHTML, 'guard(waiting)');
  assertNoMutating(page.el('runbar').innerHTML, 'runbar(waiting)');

  task.status = 'paused';
  await page.ctx.liveControl(task, 'resume');
  assert.equal(sent.length, 0, 'liveControl must not send any request in read-only mode');

  // Switching to an operate login automatically restores both guard and runbar buttons and requests.
  page.applyInfo({
    udid: 'PHONE-GUARD',
    state: 'Ready',
    link: 'usb',
    width: 390,
    height: 844,
    display: { id: 'd1', width: 390, height: 844 },
    login: { name: 'owner', role: 'operate' },
  });
  assert.equal(page.S.readOnly, false);
  assert.ok(page.el('guard').innerHTML.includes('data-action="resume"'), 'resume returns in guard for operate login');
  assert.ok(page.el('guard').innerHTML.includes('data-action="takeover"'), 'take-over returns in guard for operate login');
  assert.ok(page.el('runbar').innerHTML.includes('data-action="resume"'), 'resume returns in runbar for operate login');
  assert.ok(page.el('runbar').innerHTML.includes('data-action="takeover"'), 'take-over returns in runbar for operate login');
  assert.ok(page.el('runbar').innerHTML.includes('data-action="stop"'), 'stop returns in runbar for operate login');
  await page.ctx.liveControl(task, 'resume');
  assert.deepEqual(sent, ['/api/agent/tasks/abc/resume']);
});
