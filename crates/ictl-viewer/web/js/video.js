let firstFrameTimer = 0;
/* 标签页切到后台超过宽限期后主动断开画面流并停发 ack（节省手机编码与宿主机转码）；短暂切窗口看一眼不断流 */
const VIDEO_HIDDEN_GRACE_MS = 12000;
let hiddenTimer = 0;
let hiddenPaused = false;
function suspendHiddenVideo() {
  hiddenTimer = 0;
  if (S.mode !== 'live' || !document.hidden || hiddenPaused) return;
  hiddenPaused = true;
  cancelGestures(); ++feedEpoch;
  clearTimeout(firstFrameTimer); firstFrameTimer = 0; clearTimeout(retryTimer); retryTimer = 0;
  stopMjpegTurn(); stopVideo(); cv.hidden = true; live.style.visibility = 'hidden'; live.removeAttribute('src');
  stageMsg.textContent = tr('标签页在后台 · 画面已暂停'); delete stageMsg.dataset.note; stageMsg.hidden = false;
  S.stream = 'paused'; S.rtt = null;
  renderFeed(); renderChips();
}
function handleVideoVisibility() {
  if (document.hidden) {
    if (S.mode !== 'live' || hiddenPaused || hiddenTimer) return;
    hiddenTimer = setTimeout(suspendHiddenVideo, VIDEO_HIDDEN_GRACE_MS);
  } else {
    clearTimeout(hiddenTimer); hiddenTimer = 0;
    if (hiddenPaused) {
      hiddenPaused = false;
      if (S.mode === 'live') connect();
    }
  }
}
document.addEventListener('visibilitychange', handleVideoVisibility);
function feedError() {
  if (S.stream === 'error' || hiddenPaused) return;
  if (V.noDevice && V.devRetries > 0 && !V.devTimer) V.noDevice = false;
  cancelGestures(); ++feedEpoch;
  clearTimeout(firstFrameTimer); S.stream = 'error'; S.rtt = null;
  stopMjpegTurn(); stopVideo(); cv.hidden = true; live.style.visibility = 'hidden'; live.removeAttribute('src');
  marks.replaceChildren(); hoverDot = null; S.elements = []; S.elState = 'idle'; renderElements();
  applyZoom(); showStageNote(); renderFeed(); renderChips();
  const epoch = feedEpoch;
  retryTimer = setTimeout(async () => {
    await loadInfo();
    if (epoch === feedEpoch) connect();
  }, 3000);
}
function refreshFrame(reoriented = false) {
  if (S.mode !== 'live' || S.stream === 'error' || hiddenPaused || (V.on && !V.got) || !picW() || !picH()) return;
  if (S.stream === 'ok' && !reoriented && picW() === frameWidth && picH() === frameHeight) return;
  if (S.stream === 'ok') {
    cancelGestures(); marks.replaceChildren(); hoverDot = null; S.elements = []; S.elState = 'idle';
    loadInfo();
  }
  clearTimeout(firstFrameTimer);
  S.stream = 'ok'; stageMsg.hidden = true; picEl().style.visibility = '';
  frameWidth = picW(); frameHeight = picH();
  setRatio(frameWidth, frameHeight); syncMarksBox(); renderElements(); renderFeed(); renderChips();
}
/* Some iPads (iPad mini 6, iPad14,1) scan out a landscape framebuffer however they are held: upright at interface
 * rotation 270, a quarter turn off in portrait. `ui` is the interface rotation; returns how far to turn the frame.
 * Only for the framebuffer itself (`V.panel`): WDA's landscape pictures from an iPad are upright already */
function panelTurn(ui, w, h) {
  if (S.family !== 'ipad' || !V.panel || w <= h) return ui;
  return ((V.crop ? ui : S.display?.rotation ?? 0) + 90) % 360;
}
/* MJPEG 帧是竖的而界面是横的：img 照常接收（透明），每个动画帧把它转正画到 canvas 上。iPhone 的截图带 EXIF 方向，
 * 浏览器显示 img 时已经按它转正（naturalWidth 已是横的），这里就不转；没有方向标记的帧才用得上 */
function mjpegTurn() {
  const sw = live.naturalWidth, sh = live.naturalHeight, r = wdaTurn(sw, sh);
  if (!r) { stopMjpegTurn(); return; }
  M.on = true; cv.width = sh; cv.height = sw; cv.hidden = false; live.style.opacity = '0';
  cancelAnimationFrame(M.raf);
  const draw = () => {
    if (!M.on) return;
    cvx.save(); cvx.translate(sh / 2, sw / 2); cvx.rotate(r * Math.PI / 180);
    cvx.drawImage(live, -sw / 2, -sh / 2, sw, sh); cvx.restore();
    M.raf = requestAnimationFrame(draw);
  };
  draw();
}
function stopMjpegTurn() {
  if (!M.on) return;
  M.on = false; cancelAnimationFrame(M.raf); live.style.opacity = '';
  if (!V.on) cv.hidden = true;
}
/* 画面流的编号。不用 crypto.randomUUID：它只在安全上下文（HTTPS 或 localhost）里有，从局域网地址（viewer --lan）打开时没有 */
function newFeedId() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), x => x.toString(16).padStart(2, '0')).join('');
}
function connect() {
  if (hiddenPaused) return;
  stopMjpegTurn();
  cancelGestures(); const epoch = ++feedEpoch;
  clearTimeout(firstFrameTimer); clearTimeout(retryTimer);
  stopVideo(); cv.hidden = true;
  feedId = newFeedId();
  S.stream = 'connecting'; frameWidth = frameHeight = 0;
  applyZoom();
  stageMsg.textContent = tr('正在连接画面…'); delete stageMsg.dataset.note; stageMsg.hidden = false;
  const next = live.cloneNode(false); next.removeAttribute('src'); next.hidden = false; next.style.visibility = 'hidden';
  live.replaceWith(next); live.removeAttribute('src'); live = next;
  if (S.handoff) {
    S.stream = 'error'; showStageNote(); renderFeed(); renderChips();
    return; // pollInfo reconnects when the selected phone has a link again.
  }
  if (!S.udid) { feedError(); return; }
  const q = 'udid=' + encodeURIComponent(S.udid) + '&feed=' + encodeURIComponent(feedId);
  const dev = S.deviceVideo && !V.noDevice;
  if ((dev || (S.video && !V.off)) && 'VideoDecoder' in window) {
    V.on = true; next.hidden = true; cv.style.visibility = 'hidden'; cv.hidden = false;
    startVideo(q, dev);
  } else {
    next.onload = () => { if (epoch === feedEpoch) { mjpegTurn(); refreshFrame(); } };
    next.onerror = () => { if (epoch === feedEpoch) feedError(); };
    next.src = '/stream?' + q;
  }
  firstFrameTimer = setTimeout(() => {
    if (epoch !== feedEpoch) return;
    if (V.on && !V.got) { giveUpVideo(dev, false); connect(); }
    else feedError();
  }, 9000);
  renderFeed(); renderChips();
}
/* ---------- H.264 画面：服务端用 ffmpeg 编码（硬件优先），这里用 WebCodecs 解码（浏览器自己选硬件）画到 canvas。
 * 消息：1 字节类型 + 4 字节长度 + 内容。0 是解码配置（JSON），1 关键帧，2 其他帧。
 * 这一页从没出过画面就失败（没有编码器、浏览器解不了）就改用 MJPEG，之后不再试 ---------- */
/* 放弃这一路画面，改用下一种。服务端说走不通（404：没有编码器、手机不支持）就不再试；只是第一帧迟迟不来
 * （viewer 或守护进程正在重启、编码器正在启动）的，过一阵再试：之前这样一次就永远停在 MJPEG。最多再试几次，
 * 真走不通的不会一直断画面 */
const VIDEO_RETRY_MS = [30000, 60000, 120000];
function giveUpVideo(dev, permanent) {
  // 每一路只有一个等着的重试：再放弃一次时换成新的，切换设备时清掉（info.js），不会过后冒出来重连一次
  const key = dev ? 'devTimer' : 'offTimer';
  clearTimeout(V[key]); V[key] = 0;
  if (dev) V.noDevice = true; else V.off = true;
  if (permanent) {
    if (dev) V.devRetries = 0; else V.offRetries = 0;
    return;
  }
  const n = dev ? (V.devRetries = (V.devRetries || 0) + 1) : (V.offRetries = (V.offRetries || 0) + 1);
  // A phone without WDA has no MJPEG fallback. Keep probing native video at the slowest rate while blank.
  if (n > VIDEO_RETRY_MS.length && !dev) return;
  V[key] = setTimeout(() => {
    V[key] = 0;
    if (dev && n > VIDEO_RETRY_MS.length && S.stream === 'ok') return;
    if (dev) V.noDevice = false; else V.off = false;
    // the host's H.264 only comes in when the phone's own video isn't used: that one, back already, isn't interrupted
    if (S.mode === 'live' && (dev || !(S.deviceVideo && !V.noDevice))) connect();
  }, VIDEO_RETRY_MS[Math.min(n, VIDEO_RETRY_MS.length) - 1]);
}
/* 一路画面结束了：出过画面就是断了，照常重连；没出过画面时，服务端或浏览器明确说不行（404、解不了这种编码，
 * `refused`）才不再试，只是断开（服务正在重启、网络抖了一下、解码出错）的过一阵再试，先用下一种 */
function videoEnded(dev, got, refused) {
  if (got) { feedError(); return; }
  giveUpVideo(dev, refused);
  connect();
}
function stopVideo() {
  if (V.ctrl) V.ctrl.abort();
  if (V.raf && typeof cancelAnimationFrame === 'function') cancelAnimationFrame(V.raf);
  V.raf = 0;
  if (V.pending) { try { V.pending.frame.close(); } catch { /* 已经关了 */ } V.pending = null; }
  V.ctrl = null; V.on = false; V.got = false; V.rate = null; V.stream = ''; V.recv = 0; V.acked = 0; V.acking = 0; V.reported = 0;
  V.device = false; V.crop = false; V.panel = false; V.rot = null; V.frameRotation = null; V.bytes = 0; V.codecName = '';
  if (V.dec && V.dec.state !== 'closed') { try { V.dec.close(); } catch { /* 已经关了 */ } }
  V.dec = null;
}
async function startVideo(q, dev) {
  const ctrl = new AbortController(); V.ctrl = ctrl;
  const DECODE_QUEUE_MAX = 8, DECODE_QUEUE_LOW = 4;
  // `refused`：这一路走不通（见 videoEnded）
  const ended = (refused = false) => {
    if (V.ctrl !== ctrl) return;   // 已经换了一条连接
    const got = V.got;
    stopVideo();
    videoEnded(dev, got, refused);
  };
  const closePending = () => {
    if (V.raf && typeof cancelAnimationFrame === 'function') cancelAnimationFrame(V.raf);
    V.raf = 0;
    if (V.pending) { try { V.pending.frame.close(); } catch { /* 已经关了 */ } V.pending = null; }
  };
  const drawSlot = p => {
    try {
      if (cv.width !== p.W || cv.height !== p.H) { cv.width = p.W; cv.height = p.H; }
      if (p.r) {
        cvx.save();
        try {
          cvx.translate(p.W / 2, p.H / 2); cvx.rotate(p.r * Math.PI / 180);  // r：竖放的顶边顺时针转过的角度，画面同向转回来
          cvx.drawImage(p.frame, 0, 0, p.sw, p.sh, -p.sw / 2, -p.sh / 2, p.sw, p.sh);
        } finally {
          cvx.restore();
        }
      } else cvx.drawImage(p.frame, 0, 0, p.sw, p.sh, 0, 0, p.sw, p.sh);
    } finally {
      try { p.frame.close(); } catch { /* 已经关了 */ }
    }
  };
  const flushPending = () => {
    V.raf = 0;
    const p = V.pending; V.pending = null;
    if (!p) return;
    if (V.ctrl !== ctrl) { try { p.frame.close(); } catch { /* 已经关了 */ } return; }
    drawSlot(p);
  };
  const waitDecodeDrain = dec => {
    if (!dec || dec.state !== 'configured' || !(dec.decodeQueueSize >= DECODE_QUEUE_MAX)) return Promise.resolve();
    return new Promise(resolve => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        if (timer) clearTimeout(timer);
        if (typeof dec.removeEventListener === 'function') dec.removeEventListener('dequeue', check);
        ctrl.signal.removeEventListener('abort', finish);
        resolve();
      };
      const check = () => {
        if (ctrl.signal.aborted || V.ctrl !== ctrl || dec.state !== 'configured' || !(dec.decodeQueueSize > DECODE_QUEUE_LOW)) finish();
      };
      const timer = typeof setTimeout === 'function' ? setTimeout(finish, 100) : 0;
      if (typeof dec.addEventListener === 'function') dec.addEventListener('dequeue', check);
      ctrl.signal.addEventListener('abort', finish, { once: true });
      check();
    });
  };
  const onFrame = f => {
    if (V.ctrl !== ctrl) { f.close(); return; }
    // 手机的视频是帧缓冲（一般是竖的，有的 iPad 是横的，见 panelTurn），宽高补到 16 的倍数（1320×2868 编成 1328×2896）：
    // 裁掉补的边，再按界面方向转正
    let sw = f.displayWidth, sh = f.displayHeight;
    if (V.crop && S.size) {
      const pw = Math.min(S.size.w, S.size.h), ph = Math.max(S.size.w, S.size.h), k = Math.round(Math.min(sw, sh) / pw) || 1;
      const [cw, ch] = sw > sh ? [ph, pw] : [pw, ph];
      sw = Math.min(sw, Math.round(cw * k)); sh = Math.min(sh, Math.round(ch * k));
    }
    const ui = V.crop ? (V.rot ?? S.display?.rotation ?? 0) : wdaTurn(sw, sh);
    const r = panelTurn(ui, sw, sh), turned = r === 90 || r === 270;
    const W = turned ? sh : sw, H = turned ? sw : sh;
    const slot = { frame: f, sw, sh, W, H, r };
    const resized = cv.width !== W || cv.height !== H;
    // 首帧与尺寸变化立即绘制（确保 picW/picH 立刻就绪，后台标签页不会误触 9s 首帧超时，且尺寸变化不闪黑帧）；
    // 稳态同尺寸帧合并到单个 rAF 绘制，被覆盖的旧待绘帧立刻 close() 防止 GPU 帧泄漏。
    if (!V.got || resized || typeof requestAnimationFrame !== 'function') {
      closePending();
      drawSlot(slot);
    } else {
      if (V.pending) { try { V.pending.frame.close(); } catch { /* 已经关了 */ } }
      V.pending = slot;
      if (!V.raf) V.raf = requestAnimationFrame(flushPending);
    }
    const reoriented = V.frameRotation !== ui;
    // 这一路出了画面：之前断开过几次不算数了，以后再断开还能重试那么多次
    if (!V.got) { if (dev) V.devRetries = 0; else V.offRetries = 0; }
    V.frameRotation = ui; V.got = true;
    refreshFrame(reoriented);
  };
  try {
    const r = await fetch(`/video?${q}${dev ? '&src=device' : ''}${lowBandwidthOn() ? '&low=1' : ''}`, { signal: ctrl.signal, headers: { 'X-Ictl-Lang': LANG } });
    if (loggedOut(r)) return;
    if (!r.ok || !r.body) return ended(r.status === 404);
    const rd = r.body.getReader();
    const framer = createVideoFramer();
    const td = new TextDecoder();
    for (;;) {
      const { value, done } = await rd.read();
      if (V.ctrl !== ctrl) return;
      if (done) return ended();
      V.bytes += value.length; V.recv += value.length;
      framer.push(value);
      for (let msg; (msg = framer.next()); ) {
        const { kind, body } = msg;
        if (kind === 0) {
          const c = JSON.parse(td.decode(body));
          // 手机的 HEVC 是 Annex-B（参数集在关键帧里），不带 description
          const config = c.annexb ? { codec: c.codec, optimizeForLatency: true }
            : { codec: c.codec, description: Uint8Array.from(c.description.match(/../g) || [], h => parseInt(h, 16)), optimizeForLatency: true };
          V.device = !!c.annexb; V.crop = !!c.annexb; V.panel = !!(c.annexb || c.panel); V.codecName = /^(hvc|hev)/.test(c.codec) ? 'HEVC' : 'H.264';
          let ok = false;
          try { ok = (await VideoDecoder.isConfigSupported(config)).supported; } catch { /* 当作不支持 */ }
          if (!ok) return ended(true);
          if (V.ctrl !== ctrl) return;
          if (!V.dec) V.dec = new VideoDecoder({ output: onFrame, error: () => ended() });
          V.dec.configure(config); V.label = c.encoder || ''; V.stream = c.stream || '';
        } else if (kind === 3) {
          // 手机的视频：界面转了多少度（竖放的顶边顺时针转过去的角度），下一帧按它转正
          try { const i = JSON.parse(td.decode(body)); if (typeof i.rotation === 'number') V.rot = i.rotation; } catch { /* 忽略 */ }
        } else if (V.dec && V.dec.state === 'configured') {
          V.dec.decode(new EncodedVideoChunk({ type: kind === 1 ? 'key' : 'delta', timestamp: V.ts += 40000, data: body }));
          while (V.dec && V.dec.state === 'configured' && V.dec.decodeQueueSize >= DECODE_QUEUE_MAX) {
            await waitDecodeDrain(V.dec);
            if (V.ctrl !== ctrl) return;
          }
        }
      }
    }
  } catch {
    if (!ctrl.signal.aborted) ended();
  }
}
/* 每秒算一次 H.264 画面的流量，显示在画面下方；静屏（连续 0 字节）跳过重复 DOM 改写 */
setInterval(() => {
  if (!V.on) return;
  const next = V.bytes; V.bytes = 0;
  if (next === 0 && V.rate === 0) return;
  V.rate = next;
  renderFeed();
}, 1000);
/* 告诉服务端读到了多少：链路慢、隧道里堆了数据时，它据此少编几帧，画面不会越来越滞后。
 * 服务端收到才算报过，丢了的下一轮再报（不然它会一直等这次回报）。最多两个回报同时在路上：
 * Wi-Fi 上一次回报偶尔要几百毫秒，下一个不必等它，先到的就先算 */
setInterval(() => {
  if (hiddenPaused || !V.on || !V.stream || V.recv === V.acked || V.acking >= 2 || V.recv === V.reported) return;
  const stream = V.stream, bytes = V.recv;
  V.acking = (V.acking || 0) + 1; V.reported = bytes;
  fetch('/api/video/ack', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ stream, bytes }) })
    .then(r => { if (r.ok && V.stream === stream) V.acked = Math.max(V.acked, bytes); else if (V.stream === stream) V.reported = V.acked; })
    .catch(() => { if (V.stream === stream) V.reported = V.acked; })
    .finally(() => { if (V.stream === stream) V.acking = Math.max(0, V.acking - 1); });
}, 100);
function renderFeed() {
  const dot = $('#feed-dot'), txt = $('#feed-text');
  dot.className = 'feed-dot';
  if (S.mode === 'demo') { txt.textContent = tr('演示画面 · 本地模拟'); return; }
  if (S.handoff) { dot.classList.add('wait'); txt.textContent = handoffLabel(S.handoff); return; }
  if (hiddenPaused) { dot.classList.add('wait'); txt.textContent = tr('标签页在后台 · 画面已暂停'); return; }
  if (S.mode === 'detecting' || S.stream === 'connecting') { dot.classList.add('wait'); txt.textContent = tr('正在连接画面…'); return; }
  if (frame.hasAttribute('data-absent')) { dot.classList.add('wait'); txt.textContent = tr('等待设备连接'); return; }
  if (S.stream === 'error') { dot.classList.add('off'); txt.textContent = tr('画面断开 · 自动重试中'); return; }
  if (!dims()) { dot.classList.add('wait'); txt.textContent = tr('画面已连接 · 等待屏幕尺寸和方向，仅可观看'); return; }
  const route = S.dstatus?.route === 'hid' ? tr('HID 后备') : S.dstatus?.route === 'native' ? tr('原生') : 'WDA';
  const codec = V.on ? ` · ${V.codecName || 'H.264'}${V.label ? ` ${V.label}` : ''}${V.rate != null ? ` ${Math.round(V.rate / 1024)} KB/s` : ''}` : ' · MJPEG';
  const low = V.on && lowBandwidthOn() ? ` · ${tr('弱网模式')}` : '';
  txt.textContent = `${tr('实时画面')} · ${route}${codec}${low}${S.rtt != null ? ` · ${tr('操作往返')} ${S.rtt} ms` : ''}`;
}

/* ================================================================
 * 设备：状态、切换
 * ================================================================ */
