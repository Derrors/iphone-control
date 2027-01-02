function dims() {
  if (S.mode === 'demo') return { W: DW(), H: DH() };
  if (!S.display?.id || S.handoff || S.switching || S.stream !== 'ok' || !picH()) return null;
  const { width, height, rotation } = S.display;
  if (!(width > 0 && height > 0) || ![0, 90, 180, 270].includes(rotation)) return null;
  if (V.device && V.frameRotation !== rotation) return null;
  const land = rotation === 90 || rotation === 270;
  const W = land ? height : width, H = land ? width : height;
  return Math.abs(picW() / picH() / (W / H) - 1) <= 0.01 ? { W, H } : null;
}
function setRatio(w, h) {
  stage.style.aspectRatio = `${w} / ${h}`; frame.style.setProperty('--ratio', String(w / h));
  frame.dataset.kind = S.mode === 'demo' ? demoDev.kind : S.family;
  applyZoom();
}
function applyDemoGeometry() {
  demoEl.style.setProperty('--dw', DW() + 'px'); demoEl.style.setProperty('--dh', DH() + 'px');
  setRatio(DW(), DH()); syncMarksBox();
  requestAnimationFrame(() => demoEl.style.setProperty('--k', String(stage.clientWidth / DW())));
}
function syncMarksBox() { const d = dims(); if (d) marks.setAttribute('viewBox', `0 0 ${d.W} ${d.H}`); }
let cachedStageRect = null;
function invalidateStageRect() {
  cachedStageRect = null;
  if (typeof down !== 'undefined' && down) down.rect = null;
  if (typeof W !== 'undefined' && W.rect) W.rect = null;
}
function measureStageRect() { cachedStageRect = stage.getBoundingClientRect(); return cachedStageRect; }
function pictureRect(rect = null) {
  const r = rect || measureStageRect();
  if (S.mode !== 'live') return r;
  const k = Math.min(r.width / picW(), r.height / picH());
  const width = k * picW(), height = k * picH();
  return { left: r.left + (r.width - width) / 2, top: r.top + (r.height - height) / 2, width, height };
}
function toPoints(cx, cy, clamp = false, rect = null) {
  const d = dims(); if (!d) return null;
  const r = pictureRect(rect); if (!r.width || !r.height) return null;
  const x = (cx - r.left) / r.width, y = (cy - r.top) / r.height;
  if (!clamp && (x < 0 || x > 1 || y < 0 || y > 1)) return null;
  return { x: round1(Math.min(1, Math.max(0, x)) * d.W), y: round1(Math.min(1, Math.max(0, y)) * d.H) };
}
new ResizeObserver(() => { invalidateStageRect(); demoEl.style.setProperty('--k', String(stage.clientWidth / DW())); }).observe(stage);
window.addEventListener('resize', invalidateStageRect, { passive: true });
window.addEventListener('scroll', invalidateStageRect, { passive: true, capture: true });

const SVGNS = 'http://www.w3.org/2000/svg';
function svgEl(tag, attrs) { const el = document.createElementNS(SVGNS, tag); for (const k in attrs) el.setAttribute(k, attrs[k]); return el; }
function shape(p, r) {
  return svgEl('rect', { x: p.x - r, y: p.y - r, width: r * 2, height: r * 2, transform: `rotate(45 ${p.x} ${p.y})`, class: 'mk-shape' });
}
function drawMark(kind, who, p, p2) {
  // 只标 AI 的操作；自己的操作看画面就够了
  if (!p || who !== 'ai') return;
  const g = svgEl('g', { class: 'mk mk-ai' });
  if (kind === 'swipe' && p2) {
    g.append(svgEl('line', { x1: p.x, y1: p.y, x2: p2.x, y2: p2.y, class: 'mk-line' }), svgEl('circle', { cx: p.x, cy: p.y, r: 7, class: 'mk-dot' }), shape(p2, 12));
  } else {
    g.append(shape(p, kind === 'long_press' ? 24 : 16));
    if (kind === 'long_press') g.append(svgEl('circle', { cx: p.x, cy: p.y, r: 36, class: 'mk-ring' }));
  }
  const t = svgEl('text', { x: p.x + 26, y: p.y - 22, class: 'mk-tag' }); t.textContent = 'AI'; g.append(t);
  marks.append(g);
  setTimeout(() => g.classList.add('out'), 1000);
  setTimeout(() => g.remove(), 1250);
}
let hlRect = null;
function highlight(el) {
  hlRect?.remove(); hlRect = null;
  if (!el || !el.width || !dims()) return;
  hlRect = svgEl('rect', { x: el.x, y: el.y, width: el.width, height: el.height, rx: 6, class: 'mk-hl' });
  marks.append(hlRect);
}
/* 实时屏幕标注叠加层（2E：dry_run 蓝色虚线预演 / guide 琥珀色脉冲引导），严格 pointer-events: none 且只用 textContent 防 XSS */
const activeAnnotations = new Map();
function clearAnnotations() {
  for (const entry of activeAnnotations.values()) {
    clearTimeout(entry.fadeTimer);
    clearTimeout(entry.rmTimer);
    entry.el.remove();
  }
  activeAnnotations.clear();
}
function drawAnnotation(ev) {
  if (!ev || typeof ev !== 'object') return;
  if (ev.udid && S.udid && ev.udid.toUpperCase() !== S.udid.toUpperCase()) return;
  if (ev.kind === 'clear') { clearAnnotations(); return; }
  const d = dims();
  if (!d) return;
  syncMarksBox();
  const styleCls = ev.style === 'dry_run' ? 'mk-dryrun' : 'mk-guide';
  const g = svgEl('g', { class: `mk mk-ann ${styleCls}`, 'data-ann-id': String(ev.id ?? '') });
  const num = v => (typeof v === 'number' && Number.isFinite(v) ? v : null);
  const x = num(ev.x), y = num(ev.y), w = num(ev.width), h = num(ev.height), x2 = num(ev.x2), y2 = num(ev.y2);
  let lx = x ?? 16, ly = y ?? 48;
  if (ev.kind === 'box' && x != null && y != null && w != null && h != null) {
    g.append(svgEl('rect', { x, y, width: Math.max(w, 4), height: Math.max(h, 4), rx: 8, class: 'mk-ann-box' }));
    if (ev.style === 'dry_run') {
      const cx = x + w / 2, cy = y + h / 2;
      g.append(
        svgEl('line', { x1: cx - 8, y1: cy, x2: cx + 8, y2: cy, class: 'mk-ann-cross' }),
        svgEl('line', { x1: cx, y1: cy - 8, x2: cx, y2: cy + 8, class: 'mk-ann-cross' })
      );
    }
    lx = x; ly = y > 28 ? y - 8 : y + h + 18;
  } else if (ev.kind === 'point' && x != null && y != null) {
    g.append(
      svgEl('circle', { cx: x, cy: y, r: 22, class: 'mk-ann-pulse' }),
      svgEl('circle', { cx: x, cy: y, r: 7, class: 'mk-ann-dot' })
    );
    if (ev.style === 'dry_run') {
      g.append(
        svgEl('line', { x1: x - 12, y1: y, x2: x + 12, y2: y, class: 'mk-ann-cross' }),
        svgEl('line', { x1: x, y1: y - 12, x2: x, y2: y + 12, class: 'mk-ann-cross' })
      );
    }
    lx = Math.min(Math.max(12, x + 18), Math.max(12, d.W - 140));
    ly = y > 32 ? y - 16 : y + 32;
  } else if (ev.kind === 'arrow' && x != null && y != null && x2 != null && y2 != null) {
    g.append(svgEl('line', { x1: x, y1: y, x2, y2, class: 'mk-ann-arrow' }));
    g.append(svgEl('circle', { cx: x, cy: y, r: 6, class: 'mk-ann-dot' }));
    const ang = Math.atan2(y2 - y, x2 - x), head = 14;
    const ax1 = x2 - head * Math.cos(ang - Math.PI / 6), ay1 = y2 - head * Math.sin(ang - Math.PI / 6);
    const ax2 = x2 - head * Math.cos(ang + Math.PI / 6), ay2 = y2 - head * Math.sin(ang + Math.PI / 6);
    g.append(svgEl('polygon', { points: `${x2},${y2} ${ax1.toFixed(1)},${ay1.toFixed(1)} ${ax2.toFixed(1)},${ay2.toFixed(1)}`, class: 'mk-ann-head' }));
    lx = Math.min(Math.max(12, (x + x2) / 2), Math.max(12, d.W - 140));
    ly = Math.max(24, Math.min(y, y2) - 10);
  } else {
    return;
  }
  const rawLabel = typeof ev.label === 'string' ? ev.label.trim() : '';
  const badgeText = ev.style === 'dry_run' ? (rawLabel || tr('[预演]')) : rawLabel;
  if (badgeText) {
    const safeX = Math.min(Math.max(10, lx), Math.max(10, d.W - 160));
    const safeY = Math.min(Math.max(20, ly), Math.max(20, d.H - 12));
    const txt = svgEl('text', { x: safeX, y: safeY, class: 'mk-ann-label' });
    txt.textContent = badgeText;
    g.append(txt);
  }
  const key = ev.id != null ? String(ev.id) : `a-${Date.now()}-${Math.random()}`;
  const prev = activeAnnotations.get(key);
  if (prev) { clearTimeout(prev.fadeTimer); clearTimeout(prev.rmTimer); prev.el.remove(); }
  while (activeAnnotations.size >= 8) {
    const firstKey = activeAnnotations.keys().next().value;
    const old = activeAnnotations.get(firstKey);
    if (old) { clearTimeout(old.fadeTimer); clearTimeout(old.rmTimer); old.el.remove(); }
    activeAnnotations.delete(firstKey);
  }
  marks.append(g);
  const ttl = Math.min(30000, Math.max(500, Number(ev.ttl_ms) || 4000));
  const fadeTimer = setTimeout(() => g.classList.add('out'), Math.max(200, ttl - 250));
  const rmTimer = setTimeout(() => { g.remove(); activeAnnotations.delete(key); }, ttl);
  activeAnnotations.set(key, { el: g, fadeTimer, rmTimer });
}

/* ================================================================
 * 请求
 * ================================================================ */
/* 登录过期或令牌换了（viewer token --new）：刷新，服务端回登录页。只在真的接上了 viewer 时（演示模式没有登录） */
function loggedOut(r) {
  if (r.status !== 401 || !document.documentElement.hasAttribute('data-viewer')) return false;
  if (!loggedOut.done) { loggedOut.done = true; location.reload(); }
  return true;
}
async function api(path, body, device = S.udid, signal) {
  const opt = body === undefined ? {} : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) };
  if (signal) opt.signal = signal;
  opt.headers = { ...(opt.headers || {}), 'X-Ictl-Lang': LANG };
  // 操作只发给本页显示的那台；守护进程已换到别的设备时会被拒绝，不会点到用户没在看的手机上
  if (device && !path.startsWith('/api/updates')) opt.headers['X-Ictl-Device'] = device;
  const r = await fetch(path, opt);
  if (loggedOut(r)) throw new Error(tr('登录已过期'));
  if (!r.ok) {
    let msg = '';
    try { msg = (await r.json()).message || ''; } catch { /* 不是 JSON */ }
    if (r.status === 404 && !msg) msg = `viewer ${tr('没有这个接口（')}${path.split('?')[0]}${tr('）')}`;
    const err = new Error(msg || `${tr('请求失败（')}HTTP ${r.status}${tr('）')}`);
    err.status = r.status;
    throw err;
  }
  return r.json();
}
async function act(path, body, quiet) {
  if (S.readOnly) { show(tr('只读登录：只能看，不能操作'), 'warn'); return { ok: false }; }
  const unavailable = S.handoff || (!S.link && S.connectionIssue);
  if (S.mode === 'live' && path !== '/api/select' && (unavailable || S.switching || !S.udid)) return { ok: false };
  const t0 = performance.now(), epoch = feedEpoch;
  try {
    const v = await api(path, body);
    if (epoch !== feedEpoch) return v;
    S.rtt = Math.round(performance.now() - t0); renderFeed();
    // 画面上的手势、底栏的按键和输入：成功时不弹提示，画面本身就是结果；失败照样提示
    if (!quiet || !v.ok) show(v.message || (v.ok ? tr('完成') : tr('失败')), v.ok ? null : 'err');
    if (v.ok) refreshStatusSoon();
    // 失败可能是设备已在别处换掉（操作带着旧 UDID 被拒）：马上看一眼，换了就跟过去，不用等 10 秒的轮询
    else if (S.mode === 'live') loadInfo();
    return v;
  } catch (e) { show(String(e.message || e), 'err'); return { ok: false, message: String(e.message || e) }; }
}

/* ================================================================
 * 手动操作
 * ================================================================ */
let down = null;
function nudgeGuard() {
  const g = $('#guard');
  g.classList.remove('nudge'); void g.offsetWidth; g.classList.add('nudge');
  const t = activeTask();
  show(t && t.status === 'waiting' ? tr('AI 在等你确认一步操作。要自己操作，先点「接管」。') : tr('AI 正在操作这台设备。要自己操作，先点「接管」。'), 'warn');
}
/* 画面外的点夹到屏幕边上（拖动时手指不会离开屏幕） */
function pointsPerPx(rect = null) {
  const d = dims();
  return d ? d.W / pictureRect(rect).width : 1;
}

/* ---------- 实时手指（iOS 27 起，经 CoreDevice HID）：按下、移动、抬起各发一次，设备跟着鼠标动 ----------
 * 一次只有一个请求在路上：还没发出去的移动只留最新的一个，按下、抬起一定按顺序发。
 * 按住不动时每 100 毫秒再报一次当前位置，长按、拖动中途停顿都和真手指一样。 */
const T = { q: [], busy: false, on: false, last: null, keep: 0, warm: 0, fails: 0, gesture: 0 };
function touchSend(phase, p) {
  alertQuiet();
  const tail = T.q[T.q.length - 1];
  if (phase === 'move' && tail?.phase === 'move' && tail.gesture === T.gesture) tail.p = p;
  else T.q.push({ phase, p, gesture: T.gesture, view: S.display?.id, device: S.udid, epoch: feedEpoch });
  touchPump();
}
async function touchPump() {
  if (T.busy) return;
  T.busy = true;
  while (T.q.length) {
    const e = T.q.shift(), t0 = performance.now();
    let v;
    try { v = await api('/api/touch', { phase: e.phase, x: e.p ? e.p.x : 0, y: e.p ? e.p.y : 0, view: e.view }, e.device); }
    catch (err) { v = { ok: false, message: String(err.message || err) }; }
    if (!v.ok && e.phase === 'down') {
      // Don't send moves from a failed press. Keep its release in case the reply was lost.
      T.q = T.q.filter(next => next.gesture !== e.gesture || next.phase !== 'move');
    }
    if (e.epoch !== feedEpoch || e.gesture !== T.gesture) continue;
    if (e.phase === 'down' || e.phase === 'up') { S.rtt = Math.round(performance.now() - t0); renderFeed(); }
    if (v.ok) { if (e.phase === 'down') T.fails = 0; if (e.phase === 'up') refreshStatusSoon(); continue; }
    if (e.phase === 'prepare') continue;
    show(v.message || tr('操作失败'), 'err');
    if (e.phase === 'down') {
      fingerUp(T.last);
      if (v.retry_as_gesture !== true) {
        if (down?.gesture === e.gesture) { down = null; hideHoverDot(); }
        if (W.on && W.gesture === e.gesture) {
          W.on = false; W.rect = null; W.pend = { x: 0, y: 0 };
          clearTimeout(W.idle); cancelAnimationFrame(W.raf);
        }
        loadInfo();
        continue;
      }
      if (down?.gesture === e.gesture) down.legacy = true;
      // 同一画面连续两次在按下前无法建立 HID 会话，后续改用整段手势。
      if (++T.fails >= 2) { S.liveTouch = false; renderFeed(); }
    }
  }
  T.busy = false;
}
/* 只读登录：画面上的手指、滚轮都不发给手机（服务端也会拒绝，但每次都弹一个错误），只提示一下，三秒内不重复 */
let viewOnlyShown = 0;
function viewOnly() {
  if (!S.readOnly) return false;
  if (Date.now() - viewOnlyShown > 3000) { viewOnlyShown = Date.now(); show(tr('只读登录：只能看，不能操作'), 'warn'); }
  return true;
}
function touchWarm() {
  if (S.readOnly || !S.liveTouch || S.mode !== 'live' || !dims() || guarded() || Date.now() - T.warm < 20000) return;
  T.warm = Date.now(); touchSend('prepare', null);
}
function fingerDown(p) {
  ++T.gesture; T.on = true; T.last = p;
  touchSend('down', p);
  clearInterval(T.keep);
  T.keep = setInterval(() => { if (T.on && T.last) touchSend('move', T.last); }, 100);
  return T.gesture;
}
function fingerMove(p) { if (!T.on) return; T.last = p; touchSend('move', p); }
function fingerUp(p) { if (!T.on) return; T.on = false; clearInterval(T.keep); touchSend('up', p || T.last); T.last = null; }
stage.addEventListener('pointerenter', () => { measureStageRect(); touchWarm(); });
// 画在画面上的系统弹窗：按下、移动、滚轮都不交给画面（否则会在卡片所在的位置再点一下手机），点击照常冒泡到事件委托
for (const t of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel', 'wheel']) $('#sys-alert').addEventListener(t, ev => ev.stopPropagation());

stage.addEventListener('pointerdown', ev => {
  if (ev.button !== 0 || S.mode === 'detecting' || ev.target.closest('button, a, code')) return;
  if (viewOnly()) return;
  if (guarded()) { nudgeGuard(); return; }
  // 触摸起点必须重新测量 stage.getBoundingClientRect()（侧栏开合/外层滚动会位移 stage 而不触发 ResizeObserver）
  const rect = measureStageRect();
  const p = toPoints(ev.clientX, ev.clientY, false, rect);
  if (!p || down) return;
  if (canActivateKeyCapture()) {
    stage.focus({ preventScroll: true });
    setKeyCapture(true);
  }
  stage.setPointerCapture(ev.pointerId);
  wheelEnd(true);
  const liveFinger = S.mode === 'live' && S.liveTouch && !!p;
  down = { p, pointerId: ev.pointerId, t: performance.now(), cx: ev.clientX, cy: ev.clientY, live: liveFinger, legacy: false, rect };
  if (liveFinger) down.gesture = fingerDown(p);
});
/* 鼠标悬停时跟随光标的小圆点，标出将要点到的位置；触屏、画面外、AI 操作时不显示（rAF 合批 + CSS transform 移动） */
let hoverDot = null, hoverPending = null, hoverRaf = 0;
function applyHoverDot() {
  hoverRaf = 0;
  const next = hoverPending; hoverPending = null;
  if (!next || !dims()) { hideHoverDot(); return; }
  if (!hoverDot) {
    hoverDot = svgEl('g', { class: 'hover-dot' });
    const scale = svgEl('g', { class: 'dot-scale' });
    scale.append(svgEl('circle', { cx: 0, cy: 0, r: 9, class: 'ring' }), svgEl('circle', { cx: 0, cy: 0, r: 2.5, class: 'core' }));
    hoverDot.append(scale);
  }
  if (!hoverDot.isConnected) marks.append(hoverDot);
  hoverDot.removeAttribute('hidden');
  hoverDot.style.transform = `translate(${next.x}px, ${next.y}px)`;
  hoverDot.classList.toggle('pressed', !!down);
}
function moveHoverDot(p, ev) {
  if (!p || ev.pointerType === 'touch' || guarded() || S.readOnly) { hideHoverDot(); return; }
  hoverPending = { x: p.x, y: p.y };
  if (!hoverRaf) hoverRaf = requestAnimationFrame(applyHoverDot);
}
function hideHoverDot() {
  hoverPending = null;
  if (hoverRaf && typeof cancelAnimationFrame === 'function') cancelAnimationFrame(hoverRaf);
  hoverRaf = 0;
  hoverDot?.setAttribute('hidden', '');
}
stage.addEventListener('pointerleave', hideHoverDot);
stage.addEventListener('pointermove', ev => {
  if (down && ev.pointerId !== down.pointerId) return;
  const rect = down ? (down.rect || measureStageRect()) : (cachedStageRect || measureStageRect());
  const p = toPoints(ev.clientX, ev.clientY, false, rect);
  moveHoverDot(p, ev);
  // 鼠标停在画面上移动时也保持 HID 会话打开（空闲 30 秒会被关，按下时重开要约 0.5 秒）；touchWarm 自己限频到 20 秒一次
  if (!down) touchWarm();
  if (down && down.live && !down.legacy) {
    const pos = p || toPoints(ev.clientX, ev.clientY, true, rect);
    if (pos) fingerMove(pos); else cancelGestures();
  }
});
function endPointer(ev, cancelled) {
  if (!down || ev.pointerId !== down.pointerId) return;
  const start = down; down = null;
  if (!dims()) { cancelGestures(); return; }
  hoverDot?.classList.remove('pressed');
  if (start.live && !start.legacy) { fingerUp(toPoints(ev.clientX, ev.clientY, true, start.rect || null)); return; }
  if (cancelled) return;
  const end = toPoints(ev.clientX, ev.clientY, false, start.rect || null), held = (performance.now() - start.t) / 1000;
  if (!start.p) { show(dims() ? tr('这个位置在画面外面') : tr('还不知道屏幕尺寸，稍后再试'), 'err'); return; }
  if (Math.hypot(ev.clientX - start.cx, ev.clientY - start.cy) < 8) userGesture(held < 0.5 ? 'tap' : 'long_press', start.p, null, held, start.cx, start.cy);
  else if (end) userGesture('swipe', start.p, end, held);
}
stage.addEventListener('pointerup', ev => endPointer(ev, false));
stage.addEventListener('pointercancel', ev => { endPointer(ev, true); hideHoverDot(); });

/* ---------- 滚轮、触控板：在画面上滚动就滚动设备上的页面，不用按住鼠标 ----------
 * 实时手指：在光标处按下（离屏幕边缘太近就挪进来，免得变成回主屏、下拉通知的手势），按滚动量移动，
 * 停下 160 毫秒后抬起；抬起前已经停住，不会再甩一段。触控板松手后的惯性滚动由浏览器继续发滚轮事件。
 * 手指走到屏幕边上就抬起、回到起点重新按下（按下会停住上一段的惯性）。
 * 没有实时手指时（iOS 27 以下）攒起滚动量，停下后发一次滑动。按住 Ctrl（触控板捏合）时不处理：捏合不缩放画面，也不滑手机（blockZoomWheel）。 */
const W = { on: false, start: null, cur: null, rect: null, pend: { x: 0, y: 0 }, idle: 0, raf: 0 };
const EDGE = 90;
function wheelSafe(p) { const d = dims(); return { x: Math.min(d.W - 30, Math.max(30, p.x)), y: Math.min(d.H - EDGE, Math.max(EDGE, p.y)) }; }
stage.addEventListener('wheel', ev => {
  // read-only: the page scrolls as any page, nothing goes to the phone
  if (S.mode !== 'live' || S.readOnly || ev.ctrlKey || ev.metaKey || down) return;
  // 滚轮手势起点必须重新测量 stage.getBoundingClientRect()，同一连续滚动手势内复用该次测量
  const rect = !W.on ? measureStageRect() : (W.rect || measureStageRect());
  const p = toPoints(ev.clientX, ev.clientY, false, rect);
  if (!p) return;
  ev.preventDefault();
  if (guarded()) { nudgeGuard(); return; }
  const d = dims(), ppp = pointsPerPx(rect), k = ev.deltaMode === 1 ? 16 : ev.deltaMode === 2 ? d.H * 0.8 / ppp : 1;
  W.pend.x += ev.deltaX * k * ppp; W.pend.y += ev.deltaY * k * ppp;
  if (!W.on) {
    W.on = true; W.rect = rect; W.start = wheelSafe(p); W.cur = { ...W.start };
    if (S.liveTouch) { W.gesture = fingerDown(W.cur); W.raf = requestAnimationFrame(wheelStep); }
  }
  clearTimeout(W.idle); W.idle = setTimeout(() => wheelEnd(false), 160);
}, { passive: false });
function wheelStep() {
  if (!W.on) return;
  const d = dims(); if (!d) { cancelGestures(); return; }
  // 一格滚轮分几帧走完，像手指拖过去
  const step = a => (Math.abs(a) < 1 ? a : a * 0.45);
  const sx = step(W.pend.x), sy = step(W.pend.y);
  W.pend.x -= sx; W.pend.y -= sy;
  if (sx || sy) {
    const next = { x: round1(W.cur.x - sx), y: round1(W.cur.y - sy) };
    if (next.x < 20 || next.x > d.W - 20 || next.y < 40 || next.y > d.H - 40) {
      fingerUp(W.cur); W.cur = { ...W.start }; W.gesture = fingerDown(W.cur);
    } else { W.cur = next; fingerMove(W.cur); }
  }
  W.raf = requestAnimationFrame(wheelStep);
}
function wheelEnd(now) {
  if (!W.on) return;
  if (!dims()) { cancelGestures(); return; }
  // 边移动边滑动时等手指把剩下的滚动量走完；整段手势（iOS 27 以下）没人消耗它，等下去就永远发不出滑动
  if (!now && S.liveTouch && (Math.abs(W.pend.x) > 1 || Math.abs(W.pend.y) > 1)) { W.idle = setTimeout(() => wheelEnd(false), 60); return; }
  clearTimeout(W.idle); cancelAnimationFrame(W.raf); W.on = false; W.rect = null;
  if (S.liveTouch) { fingerUp(W.cur); }
  else {
    // 整段滑动：从光标处往滚动的反方向拖，最长 70% 屏高
    const d = dims(), max = d.H * 0.7;
    const dx = Math.max(-max, Math.min(max, W.pend.x)), dy = Math.max(-max, Math.min(max, W.pend.y));
    if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
      const a = W.start, b = { x: round1(Math.min(d.W - 10, Math.max(10, a.x - dx))), y: round1(Math.min(d.H - 10, Math.max(10, a.y - dy))) };
      act('/api/swipe', { view: S.display.id, x1: a.x, y1: a.y, x2: b.x, y2: b.y, seconds: 0.3 }, true);
    }
  }
  W.pend = { x: 0, y: 0 };
}

/* 整段手势（没有实时手指时）：松开后一次发出 */
function userGesture(kind, p, p2, held, cx, cy) {
  alertQuiet();
  if (S.mode === 'live') {
    if (kind === 'tap') act('/api/tap', { ...p, view: S.display.id }, true);
    else if (kind === 'long_press') act('/api/long_press', { ...p, view: S.display.id, seconds: round1(held) }, true);
    else act('/api/swipe', { view: S.display.id, x1: p.x, y1: p.y, x2: p2.x, y2: p2.y, seconds: Math.max(round1(held), 0.1) }, true);
    return;
  }
  const at = `(${p.x}, ${p.y})`;
  if (kind === 'tap') {
    const hit = document.elementsFromPoint(cx, cy).map(e => e.closest && e.closest('[data-act]')).find(e => e && demoEl.contains(e));
    show(`${tr('轻点')} ${at}${tr('：')}${hit ? demoAct(hit.dataset.act) : tr('这里没有可点的东西')}`);
  } else if (kind === 'long_press') show(`${tr('长按')} ${at} ${held.toFixed(1)} ${tr('秒：演示模式没有模拟长按菜单')}`);
  else {
    const up = p.y - p2.y;
    if ((D.screen === 'lock' && up > 80) || (p.y > DH() - 60 && up > 80)) show(`${tr('从')} ${at} ${tr('上滑：')}${demoKey('home')}`);
    else show(`${tr('滑动')} ${at} → (${p2.x}, ${p2.y})${tr('：演示画面不支持滚动')}`);
  }
}
$$('[data-key]').forEach(b => b.addEventListener('click', () => {
  if (guarded()) { nudgeGuard(); return; }
  if (S.mode === 'live') act('/api/button', { button: b.dataset.key }, true); else if (S.mode === 'demo') show(demoKey(b.dataset.key));
}));
async function typeText(submit) {
  if (guarded()) { nudgeGuard(); return; }
  const text = typeEl.value;
  if (!text && !submit) { show(tr('先输入要打到设备上的文字'), 'err'); typeEl.focus(); return; }
  if (S.mode === 'live') {
    const udid = S.udid?.toUpperCase() ?? null;
    // 迟到的成功不能抹掉期间改过的输入，或切到另一台设备后的草稿；画面重连/切后台不改设备，照常清空
    if ((await act('/api/type', { text, submit }, true)).ok && S.mode === 'live' && (S.udid?.toUpperCase() ?? null) === udid && typeEl.value === text) {
      typeEl.value = '';
    }
    return;
  }
  const r = demoType(text, submit);
  show(r.message, r.ok ? null : 'err');
  if (r.ok) typeEl.value = '';
}
$('#type-btn').addEventListener('click', () => typeText(false));
$('#type-submit').addEventListener('click', () => typeText(true));
typeEl.addEventListener('keydown', ev => { if (ev.key === 'Enter' && !ev.isComposing && ev.keyCode !== 229) { ev.preventDefault(); typeText(false); } });

/* ---------- 物理键盘实时按键直通（iOS 27 起，经 CoreDevice HID Request::Keys）----------
 * 仅在画面显式聚焦激活且满足全部安全门禁时捕获：非只读、具备服务端上报的 HID 能力（S.hidCapable，
 * 独立于触摸失败降级的 S.liveTouch）、无未接管 AI 任务、无打开弹窗、非 handoff/切设备、且焦点不在页面自身输入控件。
 * 映射采用标准 USB HID Keyboard/Keypad Page (0x07) usage（0x04..=0x67，修饰键 0xE0..=0xE6 仅作为组合修饰态）：
 * - 非 macOS 上 Ctrl 映射为 iOS Command（0xE3），AltGr 映射为 Right Option（0xE6）；macOS 保持 Ctrl/Cmd 原生映射；
 * - 聚焦画面时 Ctrl+V（非 macOS）/ Cmd+V（macOS）经浏览器 paste 事件按同一有序队列走 /api/type 粘贴电脑剪贴板；
 * - 遇到 CJK 输入法组字（isComposing / Process / 非死键 keyCode 229）绝不拆成裸键；欧式硬件死键（Dead）与 ISO 键位对调直通 iOS 原生组字；
 * - 保留浏览器/系统标签页快捷键，按 Esc 退出捕获且不误关侧边抽屉。
 * 发送队列单飞有序：在途期间积压按键在 MAX_KEY_BATCH（64）内自动微批合并，长按重复键超过 MAX_KEY_REPEAT_BACKLOG 时节流丢弃，
 * 切设备/失焦/弹窗/接管外立即清空。 */
const MAX_KEY_BATCH = 64;
const MAX_KEY_QUEUE = 256;
const MAX_KEY_REPEAT_BACKLOG = 4;
const K = { active: false, composing: false, q: [], busy: false, seq: 0, imeHintAt: 0 };
function isMacPlatform() {
  return /Mac|iPhone|iPad/i.test(globalThis.navigator?.userAgentData?.platform || globalThis.navigator?.platform || '');
}
const BARE_MODIFIER_CODES = new Set([
  'ShiftLeft', 'ShiftRight', 'ControlLeft', 'ControlRight',
  'AltLeft', 'AltRight', 'MetaLeft', 'MetaRight', 'OSLeft', 'OSRight'
]);
const BARE_MODIFIER_KEYS = new Set(['Shift', 'Control', 'Alt', 'Meta', 'AltGraph']);
const PRIMARY_MOD_ALLOWED = new Set([
  'KeyA', 'KeyC', 'KeyX', 'KeyV', 'KeyZ',
  'ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown',
  'Backspace', 'Delete', 'Enter', 'NumpadEnter'
]);
const HID_KEY_CODES = {
  KeyA: 0x04, KeyB: 0x05, KeyC: 0x06, KeyD: 0x07, KeyE: 0x08, KeyF: 0x09, KeyG: 0x0A, KeyH: 0x0B,
  KeyI: 0x0C, KeyJ: 0x0D, KeyK: 0x0E, KeyL: 0x0F, KeyM: 0x10, KeyN: 0x11, KeyO: 0x12, KeyP: 0x13,
  KeyQ: 0x14, KeyR: 0x15, KeyS: 0x16, KeyT: 0x17, KeyU: 0x18, KeyV: 0x19, KeyW: 0x1A, KeyX: 0x1B,
  KeyY: 0x1C, KeyZ: 0x1D,
  Digit1: 0x1E, Digit2: 0x1F, Digit3: 0x20, Digit4: 0x21, Digit5: 0x22,
  Digit6: 0x23, Digit7: 0x24, Digit8: 0x25, Digit9: 0x26, Digit0: 0x27,
  Enter: 0x28, Backspace: 0x2A, Tab: 0x2B, Space: 0x2C,
  Minus: 0x2D, Equal: 0x2E, BracketLeft: 0x2F, BracketRight: 0x30, Backslash: 0x31, IntlHash: 0x32,
  Semicolon: 0x33, Quote: 0x34, Backquote: 0x35, Comma: 0x36, Period: 0x37, Slash: 0x38,
  Insert: 0x49, Home: 0x4A, PageUp: 0x4B, Delete: 0x4C, End: 0x4D, PageDown: 0x4E,
  ArrowRight: 0x4F, ArrowLeft: 0x50, ArrowDown: 0x51, ArrowUp: 0x52,
  NumpadDivide: 0x54, NumpadMultiply: 0x55, NumpadSubtract: 0x56, NumpadAdd: 0x57, NumpadEnter: 0x58,
  Numpad1: 0x59, Numpad2: 0x5A, Numpad3: 0x5B, Numpad4: 0x5C, Numpad5: 0x5D,
  Numpad6: 0x5E, Numpad7: 0x5F, Numpad8: 0x60, Numpad9: 0x61, Numpad0: 0x62,
  NumpadDecimal: 0x63, IntlBackslash: 0x64, NumpadEqual: 0x67
};
function isInteractiveElement(el) {
  if (!el || el === stage) return false;
  const tag = String(el.tagName || '').toUpperCase();
  if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || tag === 'BUTTON' || tag === 'A') return true;
  if (el.isContentEditable) return true;
  const ce = typeof el.getAttribute === 'function' ? el.getAttribute('contenteditable') : null;
  if (ce !== null && String(ce).toLowerCase() !== 'false') return true;
  if (typeof el.closest === 'function') {
    const hit = el.closest('input, textarea, select, button, a, [contenteditable]:not([contenteditable="false"])');
    if (hit && hit !== stage) return true;
  }
  return false;
}
function canActivateKeyCapture() {
  if (S.mode !== 'live' || !S.hidCapable || !S.udid || S.handoff || S.switching || S.readOnly) return false;
  if (!S.link && S.connectionIssue) return false;
  if (document.documentElement?.hasAttribute?.('data-readonly')) return false;
  if (guarded()) return false;
  if (document.querySelector?.('dialog[open]')) return false;
  if (typeof stage.closest === 'function' && stage.closest('[inert]')) return false;
  return true;
}
function canCaptureKeys(ev) {
  if (!K.active || !canActivateKeyCapture()) return false;
  const active = document.activeElement;
  if (active !== stage) return false;
  if (isInteractiveElement(active) || (ev && isInteractiveElement(ev.target))) return false;
  return true;
}
function mapKeyEvent(ev) {
  if (!ev) return { kind: 'pass' };
  // Block CJK / IME composition without blocking European hardware dead keys (`ev.key === 'Dead'`, !isComposing),
  // which iOS composes natively from physical HID usages (e.g. Spanish ´ + a -> á).
  if (K.composing || ev.isComposing || ev.key === 'Process' || (ev.keyCode === 229 && ev.key !== 'Dead')) {
    return { kind: 'ime' };
  }
  if (ev.key === 'Escape' || ev.code === 'Escape') return { kind: 'exit' };
  if (BARE_MODIFIER_CODES.has(ev.code) || BARE_MODIFIER_KEYS.has(ev.key)) return { kind: 'modifier' };
  const onMac = isMacPlatform();
  // Windows/Linux report AltGr (Right Option) via AltGraph (Windows also sets ctrlKey + altKey).
  const altGr = !onMac && !!ev.getModifierState?.('AltGraph');
  const ctrl = !!ev.ctrlKey && !altGr;
  const alt = !!ev.altKey && !altGr;
  const meta = !!ev.metaKey;
  // Numeric keypad with Num Lock off sends navigation keys (ArrowLeft, Home, Delete, ...); keep NumpadEnter distinct.
  const code = /^Numpad(?:\d|Decimal)$/.test(ev.code) && typeof ev.key === 'string' && ev.key.length > 1 && HID_KEY_CODES[ev.key]
    ? ev.key
    : ev.code;
  // Computer clipboard paste: Ctrl+V off Mac, Cmd+V on Mac -> let the browser fire `paste` for `/api/type`.
  if (code === 'KeyV' && !alt && !altGr && !ev.shiftKey && (onMac ? (meta && !ctrl) : (ctrl && !meta))) {
    return { kind: 'paste' };
  }
  if (ctrl || meta) {
    if (alt || !PRIMARY_MOD_ALLOWED.has(code)) return { kind: 'pass' };
  } else if (alt && (code === 'Tab' || code === 'Home')) {
    return { kind: 'pass' };
  }
  let usage = HID_KEY_CODES[code];
  if (!usage) return { kind: 'pass' };
  // Apple ISO layouts swap the two extra ISO keys relative to PC HID codes: left of 1 (º, ^) and left of Z (<).
  // Keep US Backquote (` / ~) and synthetic key-less events on 0x35.
  if (code === 'IntlBackslash') usage = HID_KEY_CODES.Backquote;
  else if (code === 'Backquote' && ev.key && !/^[`~]$/.test(ev.key)) usage = HID_KEY_CODES.IntlBackslash;
  // Caps Lock stays on the host computer: synthesize Shift for single letters when Caps Lock produced uppercase.
  const letter = typeof ev.key === 'string' && ev.key.length === 1 && ev.key.toLowerCase() !== ev.key.toUpperCase();
  const shift = letter && ev.getModifierState?.('CapsLock') && !ctrl && !alt && !altGr && !meta
    ? ev.key === ev.key.toUpperCase()
    : !!ev.shiftKey;
  // Strictly ascending HID modifier usages (0xE0..0xE6), preventing duplicates.
  // Off Mac, Ctrl acts as iOS Command (0xE3) so Ctrl+A/C/X/Z work natively on iOS.
  const modifiers = [];
  if (ctrl && onMac) modifiers.push(0xE0);
  if (shift) modifiers.push(0xE1);
  if (alt) modifiers.push(0xE2);
  if (meta || (ctrl && !onMac)) modifiers.push(0xE3);
  if (altGr) modifiers.push(0xE6);
  return { kind: 'chord', chord: modifiers.length ? { key: usage, modifiers } : { key: usage } };
}
function clearKeyQueue() {
  ++K.seq;
  K.q.length = 0;
}
function renderKeyCapture() {
  const btn = typeof $ === 'function' ? $('#kbd-status') : null;
  const txt = typeof $ === 'function' ? $('#kbd-status-text') : null;
  const showPill = S.mode === 'live' && !!S.hidCapable && !S.readOnly && !document.documentElement?.hasAttribute?.('data-readonly');
  const liveOn = K.active && canActivateKeyCapture();
  if (K.active && !liveOn) {
    K.active = false;
    clearKeyQueue();
  }
  if (frame?.dataset) {
    if (liveOn) frame.dataset.kbd = 'on';
    else delete frame.dataset.kbd;
  }
  if (!btn) return;
  btn.hidden = !showPill;
  if (!showPill) return;
  btn.disabled = !canActivateKeyCapture();
  btn.setAttribute('aria-pressed', String(liveOn));
  const label = liveOn ? tr('物理键盘直通中 · Esc 退出') : tr('点画面直通物理键盘');
  if (txt) txt.textContent = label;
  btn.title = liveOn
    ? tr('正在直通物理键盘到手机：按 Esc 或点击此处退出；支持 Ctrl/Cmd+V 粘贴电脑剪贴板，保留浏览器标签页快捷键，中文输入法请用下方文字输入框')
    : tr('点击画面或此按钮启用物理键盘直通（iOS 27+），Esc 退出；保留浏览器标签页快捷键（如 Ctrl/Cmd+R/T/W/L/Tab），常用编辑键（非 Mac 上 Ctrl 映射为 Command）直通手机，Ctrl/Cmd+V 粘贴电脑剪贴板，中文输入法请用下方文字输入框');
}
function setKeyCapture(on) {
  const next = !!on && canActivateKeyCapture();
  if (!next) {
    K.composing = false;
    clearKeyQueue();
  }
  K.active = next;
  renderKeyCapture();
}
function enqueueKeyChord(chord) {
  if (!S.udid || K.q.length >= MAX_KEY_QUEUE) return;
  if (typeof alertQuiet === 'function') alertQuiet();
  K.q.push({ chord, device: S.udid, seq: K.seq });
  keyPump();
}
function enqueuePasteText(text) {
  if (!S.udid || !text || K.q.length >= MAX_KEY_QUEUE) return;
  if (typeof alertQuiet === 'function') alertQuiet();
  K.q.push({ text, device: S.udid, seq: K.seq });
  keyPump();
}
async function keyPump() {
  if (K.busy) return;
  K.busy = true;
  try {
    while (K.q.length) {
      const { device, seq, text } = K.q[0];
      if (seq !== K.seq || !device || device !== S.udid || !canActivateKeyCapture()) {
        K.q.length = 0;
        break;
      }
      let path, body;
      if (text !== undefined) {
        K.q.shift();
        path = '/api/type';
        body = { text, submit: false };
      } else {
        const batch = [];
        while (K.q.length && batch.length < MAX_KEY_BATCH && K.q[0].chord && K.q[0].seq === seq && K.q[0].device === device) {
          batch.push(K.q.shift().chord);
        }
        if (!batch.length) continue;
        path = '/api/keys';
        body = { keys: batch };
      }
      const t0 = performance.now();
      let v;
      try { v = await api(path, body, device); }
      catch (err) { v = { ok: false, message: String(err.message || err) }; }
      if (seq !== K.seq || device !== S.udid) continue;
      S.rtt = Math.round(performance.now() - t0); renderFeed();
      if (v.ok) { refreshStatusSoon(); continue; }
      K.q = K.q.filter(item => item.seq !== seq);
      show(v.message || tr('操作失败'), 'err');
      if (S.mode === 'live' && typeof loadInfo === 'function') loadInfo();
    }
  } finally {
    K.busy = false;
  }
}
function onStageKeyDown(ev) {
  if (document.querySelector?.('dialog[open]')) {
    if (K.active) setKeyCapture(false);
    return;
  }
  if ((ev.key === 'Escape' || ev.code === 'Escape') && !K.composing && !ev.isComposing && ev.keyCode !== 229) {
    if (K.active) {
      ev.preventDefault();
      ev.stopPropagation();
      setKeyCapture(false);
      stage.blur?.();
    }
    return;
  }
  if (!canCaptureKeys(ev)) return;
  const mapped = mapKeyEvent(ev);
  if (mapped.kind === 'ime') {
    if (Date.now() - K.imeHintAt > 5000) {
      K.imeHintAt = Date.now();
      show(tr('输入法组字请使用下方文字输入框'), 'warn');
    }
    return;
  }
  if (mapped.kind === 'paste') {
    if (ev.repeat) ev.preventDefault();
    return;
  }
  if (mapped.kind !== 'chord') return;
  ev.preventDefault();
  if (ev.repeat && K.q.length > MAX_KEY_REPEAT_BACKLOG) return;
  enqueueKeyChord(mapped.chord);
}
function onStagePaste(ev) {
  if (!canCaptureKeys(ev)) return;
  const text = ev?.clipboardData?.getData?.('text/plain');
  if (!text) return;
  ev.preventDefault();
  enqueuePasteText(text);
}
stage.addEventListener('focus', () => { if (canActivateKeyCapture()) setKeyCapture(true); });
stage.addEventListener('blur', () => setKeyCapture(false));
stage.addEventListener('keydown', onStageKeyDown);
stage.addEventListener('compositionstart', () => { K.composing = true; });
stage.addEventListener('compositionend', () => { K.composing = false; });
document.addEventListener('paste', onStagePaste);
const kbdBtn = $('#kbd-status');
if (kbdBtn) {
  kbdBtn.addEventListener('pointerdown', ev => { if (ev.button === 0) ev.preventDefault(); });
  kbdBtn.addEventListener('click', () => {
    if (K.active) { setKeyCapture(false); stage.blur(); }
    else if (canActivateKeyCapture()) { stage.focus({ preventScroll: true }); setKeyCapture(true); }
  });
}
document.addEventListener('focusin', ev => { if (K.active && ev.target !== stage) setKeyCapture(false); });
window.addEventListener('blur', () => setKeyCapture(false));
document.addEventListener('visibilitychange', () => { if (document.hidden) setKeyCapture(false); });

/* ================================================================
 * 实时画面
 * ================================================================ */
function cancelGestures(release = true) {
  down = null; W.on = false; W.rect = null; W.pend = { x:0, y:0 };
  clearTimeout(W.idle); cancelAnimationFrame(W.raf);
  if (typeof clearKeyQueue === 'function') clearKeyQueue();
  if (release) {
    T.q = T.q.filter(e => e.phase === 'up');
    fingerUp(T.last);
  } else {
    T.q.length = 0; ++T.gesture;
    clearInterval(T.keep); T.on = false; T.last = null;
  }
  hideHoverDot();
}
