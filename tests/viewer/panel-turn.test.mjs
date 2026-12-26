// Which way the live picture is turned, by where it comes from: the page's own startVideo and dims, given one frame.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const html = viewerPage();
const src = ['function wdaTurn', 'function panelTurn', 'function dims', 'async function startVideo']
  .map(name => html.match(new RegExp(`^${name}\\([^]*?^}`, 'm'))[0]).join('\n');

/** Shows one `w`×`h` frame at interface rotation `rotation`; `config` is what the server says about the stream */
async function show(config, rotation, w, h, { family = 'ipad', size = { w: 744, h: 1133 } } = {}) {
  const json = v => new TextEncoder().encode(JSON.stringify(v));
  const messages = [{ kind: 0, body: json({ codec: 'x', description: '', ...config }) }];
  if (config.annexb) messages.push({ kind: 3, body: json({ rotation }) });
  messages.push({ kind: 1, body: new Uint8Array(4) });
  let turn = 0, reads = 0;
  const cv = { width: 0, height: 0 };
  const ctx = {
    V: { ts: 0, bytes: 0, recv: 0, rot: null }, cv, LANG: 'zh',
    // iOS 27: deviceVideo is true whether or not this picture is the phone's own video
    S: { mode: 'live', stream: 'ok', family, deviceVideo: true, size, display: { id: 'd', width: size.w, height: size.h, rotation } },
    cvx: { save() {}, restore() {}, translate() {}, drawImage() {}, rotate(a) { turn = Math.round(a * 180 / Math.PI); } },
    picW: () => cv.width, picH: () => cv.height,
    refreshFrame() {}, stopVideo() {}, videoEnded() {}, lowBandwidthOn: () => false, loggedOut: () => false,
    AbortController, TextDecoder, Uint8Array,
    createVideoFramer: () => ({ push() {}, next: () => messages.shift() || null }),
    EncodedVideoChunk: class {},
    VideoDecoder: class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) { this.output = output; }
      configure() { this.state = 'configured'; }
      decode() { this.output({ displayWidth: w, displayHeight: h, close() {} }); }
    },
    fetch: async () => ({ ok: true, body: { getReader: () => ({ read: async () => reads++ ? { done: true } : { value: new Uint8Array(1) } }) } }),
  };
  const page = runInNewContext(`${src}\n({ startVideo, dims })`, ctx);
  await page.startVideo('', !!config.annexb);
  const d = page.dims();
  return { turn, canvas: [cv.width, cv.height], touch: d && [d.W, d.H] };
}
const HEVC = { annexb: true }, TRANSCODED = { panel: true }, WDA = { panel: false };

test('a landscape iPad framebuffer is turned upright and can be touched, as HEVC and transcoded', async () => {
  for (const [rotation, turn] of [[0, 90], [90, 180], [180, 270], [270, 0]]) {
    const upright = rotation % 180 === 0;
    const want = { turn, canvas: upright ? [1488, 2266] : [2266, 1488], touch: upright ? [744, 1133] : [1133, 744] };
    assert.deepEqual(await show(HEVC, rotation, 2272, 1504), want, `HEVC at ${rotation}`);
    assert.deepEqual(await show(TRANSCODED, rotation, 2266, 1488), want, `transcoded at ${rotation}`);
  }
});

test("WDA's pictures from an iPad on iOS 27 are upright already and stay as they are", async () => {
  for (const rotation of [0, 90, 180, 270]) {
    const [w, h] = rotation % 180 === 0 ? [744, 1133] : [1133, 744];
    assert.deepEqual(await show(WDA, rotation, w, h), { turn: 0, canvas: [w, h], touch: [w, h] }, `at ${rotation}`);
  }
});

test('portrait framebuffers are turned by the interface rotation, on iPads and iPhones', async () => {
  const iphone = { family: 'iphone', size: { w: 430, h: 932 } };
  for (const rotation of [0, 90, 180, 270]) {
    assert.equal((await show(HEVC, rotation, 1488, 2272)).turn, rotation);
    const { turn, touch } = await show(HEVC, rotation, 1328, 2896, iphone);
    assert.equal(turn, rotation);
    assert.deepEqual(touch, rotation % 180 === 0 ? [430, 932] : [932, 430]);
  }
  assert.equal((await show(TRANSCODED, 90, 1290, 2796, iphone)).turn, 90);
});
