import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { viewerPage } from './page.mjs';

const demoSrc = readFileSync(new URL('../../crates/ictl-viewer/web/js/demo.js', import.meta.url), 'utf8');
const html = viewerPage();

const pad = n => String(n).padStart(2, '0');
const fmtSw = ms => {
  const cs = Math.floor(ms / 10);
  return `${pad(Math.floor(cs / 6000))}:${pad(Math.floor(cs / 100) % 60)}.${pad(cs % 100)}`;
};

function loadDemo(initialMode = 'live') {
  let nowMs = 1000;
  let nextTimerId = 1;
  const timers = new Map();
  const createdTimers = [];
  const swTimeEl = { textContent: '' };
  const demoEl = { className: '', innerHTML: '' };

  const S = {
    mode: initialMode,
    dstatus: { foreground: '', locked: false },
    elements: [],
    elState: 'idle',
    devTab: 'status',
  };

  const ctx = {
    S,
    LANG: 'zh',
    Date,
    Math,
    Object,
    String,
    demoEl,
    performance: { now: () => nowMs },
    tr: s => s,
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    hhmm: () => '09:41',
    fmtSw,
    round1: n => Math.round(n * 10) / 10,
    $: (sel, root) => (sel === '.sw-time' && root === demoEl && api.D.screen === 'clock' && api.D.clockTab === 'stopwatch' ? swTimeEl : null),
    $$: () => [],
    renderChips: () => {},
    renderStatusPanel: () => {},
    renderElements: () => {},
    setInterval: (fn, ms) => {
      const id = nextTimerId++;
      const rec = { id, fn, ms, cleared: false };
      timers.set(id, rec);
      createdTimers.push(rec);
      return id;
    },
    clearInterval: id => {
      const rec = timers.get(id);
      if (rec) {
        rec.cleared = true;
        timers.delete(id);
      }
    },
  };

  const api = runInNewContext(
    demoSrc + '\n({ D, DEMO_DEVICES, demoAct, demoOpen, demoLaunch, demoKey, renderDemo, swElapsed, syncDemoSwTimer })',
    ctx,
  );

  return {
    ...api,
    S,
    demoEl,
    swTimeEl,
    timers,
    createdTimers,
    setNow: ms => { nowMs = ms; },
    advance: ms => { nowMs += ms; },
    tickAll() {
      for (const rec of [...timers.values()]) {
        if (!rec.cleared) rec.fn();
      }
    },
  };
}

test('demo_stopwatch_does_not_start_timer_in_live_or_detecting_mode', () => {
  // Confirm the control page embeds the exact demo.js executed by this test (including top-level statements).
  assert.ok(html.includes(demoSrc), 'viewerPage() must embed demo.js verbatim');

  for (const mode of ['live', 'detecting']) {
    const env = loadDemo(mode);
    assert.equal(env.createdTimers.length, 0, `evaluating demo.js in ${mode} mode must not register any setInterval`);
    assert.equal(env.timers.size, 0);

    // Even if demo functions are invoked while not in demo mode, the 20 Hz timer must stay off.
    env.demoAct('app:clock');
    env.demoAct('tab:stopwatch');
    env.demoAct('sw:toggle');
    assert.equal(env.createdTimers.length, 0, `sw:toggle in ${mode} mode must never start the 20 Hz timer`);
    assert.equal(env.timers.size, 0);
  }
});

test('demo_stopwatch_starts_ticks_laps_stops_resumes_and_resets_on_demand', () => {
  const env = loadDemo('demo');
  assert.equal(env.createdTimers.length, 0, 'loading demo.js must not start any timer before stopwatch runs');

  // Entering demo home, opening Clock, and switching to Stopwatch while idle still registers zero timers.
  env.renderDemo();
  env.demoAct('app:clock');
  env.demoAct('tab:stopwatch');
  assert.equal(env.timers.size, 0);
  assert.equal(env.createdTimers.length, 0);
  assert.match(env.demoEl.innerHTML, />00:00\.00</);

  // Start stopwatch at t=1000 -> starts one 50 ms interval.
  env.setNow(1000);
  assert.equal(env.demoAct('sw:toggle'), '秒表开始计时');
  assert.equal(env.D.sw.running, true);
  assert.equal(env.timers.size, 1);
  assert.equal([...env.timers.values()][0].ms, 50);

  // Ticking updates `.sw-time` text with elapsed time.
  env.advance(230); // t=1230 -> 230 ms -> 00:00.23
  env.tickAll();
  assert.equal(env.swTimeEl.textContent, '00:00.23');

  // Lap records elapsed time without stacking a second interval.
  env.advance(270); // t=1500 -> 500 ms -> 00:00.50
  assert.equal(env.demoAct('sw:lap'), '记了第 1 次计次');
  assert.equal(env.D.sw.laps.length, 1);
  assert.equal(env.D.sw.laps[0], 500);
  assert.equal(env.timers.size, 1, 'lap must reuse existing interval rather than stacking duplicates');
  assert.equal(env.createdTimers.length, 1);
  assert.match(env.demoEl.innerHTML, />00:00\.50</);

  // Stop freezes elapsed time and immediately clears the interval.
  env.advance(750); // t=2250 -> 1250 ms -> 00:01.25
  assert.equal(env.demoAct('sw:toggle'), '秒表已停止');
  assert.equal(env.D.sw.running, false);
  assert.equal(env.D.sw.acc, 1250);
  assert.equal(env.timers.size, 0, 'stopping stopwatch must clearInterval');
  assert.match(env.demoEl.innerHTML, />00:01\.25</);

  // Advancing time while stopped does not advance elapsed time.
  env.advance(3000); // t=5250
  assert.equal(env.swElapsed(), 1250);

  // Resume continues accumulating from 1250 ms and restarts a single 50 ms timer.
  assert.equal(env.demoAct('sw:toggle'), '秒表开始计时');
  assert.equal(env.timers.size, 1);
  env.advance(750); // t=6000 -> total 2000 ms -> 00:02.00
  env.tickAll();
  assert.equal(env.swTimeEl.textContent, '00:02.00');

  // Reset while running stops the timer, zeroes elapsed/laps, and renders 00:00.00.
  assert.equal(env.demoAct('sw:reset'), '秒表已复位');
  assert.equal(env.D.sw.running, false);
  assert.equal(env.D.sw.acc, 0);
  assert.equal(env.D.sw.laps.length, 0);
  assert.equal(env.timers.size, 0, 'reset while running must clearInterval');
  assert.match(env.demoEl.innerHTML, />00:00\.00</);
});

test('demo_stopwatch_pauses_timer_when_leaving_page_and_resumes_on_return', () => {
  const env = loadDemo('demo');
  env.setNow(1000);
  env.demoAct('app:clock');
  env.demoAct('tab:stopwatch');
  env.demoAct('sw:toggle');
  assert.equal(env.timers.size, 1);

  // 1. Switching to another Clock tab clears the timer while keeping the stopwatch running in background.
  env.advance(400); // t=1400
  env.demoAct('tab:world');
  assert.equal(env.timers.size, 0, 'leaving stopwatch tab must clearInterval');
  assert.equal(env.D.sw.running, true);

  // Returning to Stopwatch tab resumes the timer with continuous elapsed time.
  env.advance(600); // t=2000 -> 1000 ms elapsed
  env.demoAct('tab:stopwatch');
  assert.equal(env.timers.size, 1, 'returning to stopwatch tab while running must resume interval');
  env.advance(150); // t=2150 -> 1150 ms -> 00:01.15
  env.tickAll();
  assert.equal(env.swTimeEl.textContent, '00:01.15');

  // 2. Going Home (or Lock / another app) clears the timer immediately; reopening Clock resumes it.
  env.demoKey('home');
  assert.equal(env.timers.size, 0, 'pressing Home must clearInterval');
  env.demoAct('app:clock');
  assert.equal(env.timers.size, 1, 'reopening Clock on stopwatch tab while running must resume interval');

  env.demoKey('lock');
  assert.equal(env.timers.size, 0, 'locking screen must clearInterval');
  env.demoAct('app:clock');
  assert.equal(env.timers.size, 1);

  env.demoAct('app:settings');
  assert.equal(env.timers.size, 0, 'switching to another app must clearInterval');
  env.demoAct('app:clock');
  assert.equal(env.timers.size, 1);

  // 3. Defensive self-disarm: if S.mode leaves 'demo' without re-rendering, the next tick clears itself.
  env.swTimeEl.textContent = 'unchanged';
  env.S.mode = 'live';
  env.advance(200);
  env.tickAll();
  assert.equal(env.timers.size, 0, 'tickDemoSw must self-clear when S.mode is no longer demo');
  assert.equal(env.swTimeEl.textContent, 'unchanged');
});
