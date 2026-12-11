import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bootViewer } from './page.mjs';

function livePage(opts = {}) {
  const page = bootViewer(opts);
  page.S.mode = 'live';
  page.S.udid = 'PHONE-ZOOM';
  page.S.link = 'usb';
  page.S.liveTouch = true;
  page.S.size = { w: 390, h: 844 };
  page.S.display = { id: 'd1', width: 390, height: 844, rotation: 0 };
  page.S.stream = 'ok';
  page.getLive().naturalWidth = 390;
  page.getLive().naturalHeight = 844;
  page.applyZoom();
  return page;
}

test('a pinch (Ctrl/⌘ + wheel) over the picture prevents default without zooming or swiping the phone', () => {
  const page = livePage();
  const stage = page.el('stage');
  const stageWrap = page.el('stage-wrap');
  const frame = page.el('frame');

  // Trackpad pinch (ctrlKey + wheel) bubbles from #stage to #stage-wrap:
  // #stage ignores it (does not swipe phone), #stage-wrap prevents browser page zoom, zoom stays 'fit'.
  const ctrlPinch = stage.dispatchEvent({ type: 'wheel', ctrlKey: true, deltaY: -120, clientX: 150, clientY: 300 });
  assert.equal(ctrlPinch.defaultPrevented, true, 'trackpad pinch prevented by stageWrap wheel listener');
  assert.equal(page.W.on, false, 'ctrl+wheel must not start a phone swipe');
  assert.equal(page.getZoom(), 'fit', 'ctrl+wheel must not change picture zoom');
  assert.equal(frame.dataset.zoom, undefined);

  const metaPinch = stage.dispatchEvent({ type: 'wheel', metaKey: true, deltaY: 120, clientX: 150, clientY: 300 });
  assert.equal(metaPinch.defaultPrevented, true, '⌘+wheel prevented by stageWrap wheel listener');
  assert.equal(page.W.on, false, '⌘+wheel must not start a phone swipe');
  assert.equal(page.getZoom(), 'fit', '⌘+wheel must not change picture zoom');

  // Plain scrolling (no ctrl/meta) on stageWrap itself is NOT prevented by blockZoomWheel.
  const plainWrap = stageWrap.dispatchEvent({ type: 'wheel', deltaY: 80 });
  assert.equal(plainWrap.defaultPrevented, false, 'plain scrolling is not blocked by blockZoomWheel');
});

test('Safari gesturestart/gesturechange/gestureend events on stage-wrap are prevented without changing zoom', () => {
  const page = livePage();
  const stageWrap = page.el('stage-wrap');

  for (const type of ['gesturestart', 'gesturechange', 'gestureend']) {
    const ev = stageWrap.dispatchEvent({ type, scale: 1.8 });
    assert.equal(ev.defaultPrevented, true, `${type} must be prevented`);
    assert.equal(page.getZoom(), 'fit', `${type} must not change picture zoom`);
  }
});

test('zoom buttons step, set 100%, clamp to [50%, 200%], persist to localStorage, and restore fit', () => {
  const page = livePage();
  const frame = page.el('frame');

  // Click 100% actual size button (`data-action="zoom-actual"`).
  page.el('zoom-val').dispatchEvent({ type: 'click' });
  assert.equal(page.getZoom(), 1);
  assert.equal(frame.dataset.zoom, 'fixed');
  assert.equal(frame.style.getPropertyValue('--fixed-w'), '412px', '390pt * 1 + 11px * 2');
  assert.equal(page.el('zoom-val').textContent, '100%');
  assert.equal(page.el('zoom-fit').getAttribute('aria-pressed'), 'false');
  assert.equal(page.storage['ictl.zoom'], '1');

  // Click zoom-in -> steps to 110%, then repeatedly until clamped at 200%.
  page.el('zoom-in').dispatchEvent({ type: 'click' });
  assert.equal(page.getZoom(), 1.1);
  assert.equal(page.el('zoom-val').textContent, '110%');
  for (let i = 0; i < 10; i++) page.el('zoom-in').dispatchEvent({ type: 'click' });
  assert.equal(page.getZoom(), 2);
  assert.equal(page.el('zoom-val').textContent, '200%');
  assert.equal(page.el('zoom-in').disabled, true, 'zoom-in disables at maximum 200%');
  assert.equal(page.el('zoom-out').disabled, false);

  // Click zoom-out repeatedly until clamped at 50%.
  for (let i = 0; i < 15; i++) page.el('zoom-out').dispatchEvent({ type: 'click' });
  assert.equal(page.getZoom(), 0.5);
  assert.equal(page.el('zoom-val').textContent, '50%');
  assert.equal(page.el('zoom-out').disabled, true, 'zoom-out disables at minimum 50%');
  assert.equal(page.el('zoom-in').disabled, false);
  assert.equal(page.storage['ictl.zoom'], '0.5');

  // Click zoom-fit -> restores fit mode and removes fixed width.
  page.el('zoom-fit').dispatchEvent({ type: 'click' });
  assert.equal(page.getZoom(), 'fit');
  assert.equal(frame.dataset.zoom, undefined);
  assert.equal(frame.style.getPropertyValue('--fixed-w'), '');
  assert.equal(page.el('zoom-fit').getAttribute('aria-pressed'), 'true');
  assert.equal(page.storage['ictl.zoom'], 'fit');
});

test('touch-screen CSS blocks pinch zoom around stage-wrap and UI no longer advertises wheel zoom', () => {
  const page = bootViewer();
  assert.match(page.html, /\.stage-wrap \{[^}]*touch-action: pan-x pan-y/, 'touch screens: no pinch zoom around the picture');
  assert.doesNotMatch(page.html, /Ctrl\/⌘ 滚动滚轮/, 'the buttons no longer offer wheel zoom');
});
