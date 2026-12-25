import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const src = readFileSync(new URL('../../crates/ictl-viewer/web/js/video.js', import.meta.url), 'utf8');
const body = src.match(/function panelTurn\([\s\S]*?\n\}/)[0];
const turn = (S, V, ui, w, h) => new Function('S', 'V', `${body}; return panelTurn;`)(S, V)(ui, w, h);
const ipad = rotation => ({ family: 'ipad', deviceVideo: true, display: { rotation } });

test('a landscape iPad framebuffer is turned from its own upright, both as HEVC and transcoded', () => {
  for (const [ui, want] of [[0, 90], [90, 180], [180, 270], [270, 0]]) {
    assert.equal(turn(ipad(ui), { crop: true }, ui, 2266, 1488), want);
    assert.equal(turn(ipad(ui), { crop: false }, 0, 1280, 840), want);
  }
});
test('portrait framebuffers, iPhones and WDA pictures are left as they were', () => {
  for (const ui of [0, 90, 180, 270]) {
    assert.equal(turn(ipad(ui), { crop: true }, ui, 1488, 2266), ui);
    assert.equal(turn({ ...ipad(ui), family: 'iphone' }, { crop: true }, ui, 2796, 1290), ui);
    assert.equal(turn({ ...ipad(ui), deviceVideo: false }, { crop: false }, 0, 1133, 744), 0);
  }
});
