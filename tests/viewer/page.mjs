// The control page as the program embeds it: crates/ictl-viewer/web/index.html with each `@include <path>` line
// replaced by that file, as build.rs does. The page tests read it from here, and `smoke.mjs` shares the
// cross-platform control-socket / Windows named-pipe listen helper from this module.
import { createHash } from 'node:crypto';
import { readFileSync, realpathSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { runInNewContext } from 'node:vm';

const web = new URL('../../crates/ictl-viewer/web/', import.meta.url);

export function expandViewerIncludes(indexText, loadPart) {
  return indexText.replace(/^@include (\S+)\r?\n/gm, (_, rel) => loadPart(rel));
}

export function viewerPage() {
  return expandViewerIncludes(
    readFileSync(new URL('index.html', web), 'utf8'),
    rel => readFileSync(new URL(rel, web), 'utf8'),
  );
}

/**
 * Strips Windows `\\?\` verbatim prefixes (`\\?\UNC\server\share\...` -> `\\server\share\...`,
 * `\\?\C:\...` -> `C:\...`), leaving raw volume/device paths (`\\?\Volume{...}\`, `\\?\C:`, `\\.\...`)
 * and non-verbatim paths untouched. Mirrors `ictl_fs::strip_windows_verbatim`.
 */
export function stripWindowsVerbatim(raw) {
  if (!raw.startsWith('\\\\?\\')) return raw;
  const rest = raw.slice(4);
  if (/^UNC[\\/]/i.test(rest)) return `\\\\${rest.slice(4)}`;
  if (/^[A-Za-z]:[\\/]/.test(rest)) return rest;
  return raw;
}

function trimWindowsTrailingSep(s) {
  const unified = s.includes('/') ? s.replaceAll('/', '\\') : s;
  const trimmed = unified.replace(/\\+$/, '');
  // Preserve the root backslash on a drive root (`C:\` rather than drive-relative `C:`).
  if (/^[A-Za-z]:$/.test(trimmed) && unified.length >= 3) {
    return `${trimmed}\\`;
  }
  return trimmed.length === 0 ? unified : trimmed;
}

function parseWindowsAbsolute(s) {
  if (/^[A-Za-z]:[\\/]/.test(s)) {
    return { prefix: { kind: 'drive', drive: s[0] }, rest: s.slice(3) };
  }
  if ((s.startsWith('\\\\') || s.startsWith('//')) && !s.startsWith('\\\\?\\') && !s.startsWith('\\\\.\\')) {
    const rest = s.slice(2);
    const parts = rest.split(/[\\/]/);
    const server = parts[0];
    const share = parts[1];
    if (!server || !share) return null;
    const consumed = server.length + 1 + share.length;
    const tail = consumed < rest.length ? rest.slice(consumed + 1) : '';
    return { prefix: { kind: 'unc', server, share }, rest: tail };
  }
  return null;
}

function formatWinPrefixWith(prefix, segments) {
  if (prefix.kind === 'drive') {
    return segments.length === 0 ? `${prefix.drive}:\\` : `${prefix.drive}:\\${segments.join('\\')}`;
  }
  return segments.length === 0
    ? `\\\\${prefix.server}\\${prefix.share}`
    : `\\\\${prefix.server}\\${prefix.share}\\${segments.join('\\')}`;
}

function defaultWindowsCanonicalize(candidate) {
  try {
    return realpathSync.native(candidate);
  } catch {
    if (candidate.length >= 248 && !candidate.startsWith('\\\\?\\') && !candidate.startsWith('\\\\.\\')) {
      const extended = candidate.startsWith('\\\\')
        ? `\\\\?\\UNC\\${candidate.slice(2)}`
        : `\\\\?\\${candidate}`;
      try {
        return realpathSync.native(extended);
      } catch {
        return null;
      }
    }
    return null;
  }
}

/**
 * Normalizes a Windows path identically to `ictl_fs::path::normalize_windows_str_with`: resolves the
 * longest existing ancestor (expanding 8.3 short paths such as `RUNNER~1` and symlinks/junctions),
 * strips `\\?\` / `\\?\UNC\`, and re-appends uncreated child segments with unified backslashes.
 */
export function normalizeWindowsPath(raw, canonicalize = null) {
  if (!raw) return '';
  const stripped = stripWindowsVerbatim(raw);
  const parsed = parseWindowsAbsolute(stripped);
  if (!parsed) {
    if (stripped.startsWith('\\\\?\\') || stripped.startsWith('\\\\.\\')) return stripped;
    return trimWindowsTrailingSep(stripped);
  }

  const segments = [];
  for (const seg of parsed.rest.split(/[\\/]/)) {
    if (seg === '' || seg === '.') continue;
    if (seg === '..') {
      segments.pop();
    } else {
      segments.push(seg);
    }
  }

  if (canonicalize) {
    for (let i = segments.length; i >= 0; i--) {
      const candidate = formatWinPrefixWith(parsed.prefix, segments.slice(0, i));
      const canon = canonicalize(candidate);
      if (canon != null) {
        const base = trimWindowsTrailingSep(stripWindowsVerbatim(canon));
        const tail = segments.slice(i);
        if (tail.length === 0) return base;
        return base.endsWith('\\') ? `${base}${tail.join('\\')}` : `${base}\\${tail.join('\\')}`;
      }
    }
  }

  return formatWinPrefixWith(parsed.prefix, segments);
}

/** Canonical lowercased Windows comparison/hash key matching `ictl_fs::path_key`. */
export function windowsPathKey(raw, canonicalize = null) {
  return normalizeWindowsPath(raw, canonicalize).toLowerCase();
}

/**
 * Computes the Windows named pipe name `\\.\pipe\ictl-<sha256>` for `socketPath`, matching
 * `ictl_protocol::ipc::pipe_name` byte-for-byte both before and after the socket file exists.
 */
export function windowsPipeName(socketPath, opts = {}) {
  const stripped = stripWindowsVerbatim(String(socketPath));
  let abs = stripped;
  if (stripped) {
    if (typeof opts.resolve === 'function') {
      abs = opts.resolve(stripped);
    } else if (process.platform === 'win32' && !stripped.startsWith('\\\\?\\') && !stripped.startsWith('\\\\.\\')) {
      abs = path.win32.resolve(stripped);
    }
  }
  const canonicalize = opts.canonicalize !== undefined
    ? opts.canonicalize
    : (process.platform === 'win32' ? defaultWindowsCanonicalize : null);
  const key = windowsPathKey(abs, canonicalize);
  return `\\\\.\\pipe\\ictl-${createHash('sha256').update(key, 'utf8').digest('hex')}`;
}

/**
 * Where a daemon with `socketPath` listens: the Unix socket path on POSIX, or on Windows a named pipe
 * matching `ictl_protocol::ipc::pipe_name` (also creating the empty marker file unless `createMarker: false`).
 */
export function listenPath(socketPath, opts = {}) {
  const platform = opts.platform ?? process.platform;
  if (platform !== 'win32') return socketPath;
  if (opts.createMarker !== false) {
    writeFileSync(socketPath, '');
  }
  return windowsPipeName(socketPath, opts);
}

function camelToKebab(prop) {
  return prop.replace(/[A-Z]/g, c => '-' + c.toLowerCase());
}

function makeStyle() {
  const vars = new Map();
  return new Proxy({
    setProperty(k, v) { vars.set(k, String(v)); },
    removeProperty(k) { vars.delete(k); },
    getPropertyValue(k) { return vars.get(k) || ''; },
  }, {
    get(target, prop) {
      if (prop in target) return target[prop];
      return vars.get(String(prop)) || '';
    },
    set(target, prop, value) {
      vars.set(String(prop), String(value));
      return true;
    },
  });
}

class FakeElement {
  constructor(tag, id, owner) {
    this.tagName = tag.toUpperCase();
    this.id = id || '';
    this._owner = owner;
    this.parent = null;
    this.children = [];
    this.attrs = new Map();
    this._classes = new Set();
    this.listeners = new Map();
    this.style = makeStyle();
    this.textContent = '';
    this.innerHTML = '';
    this.value = '';
    this.title = '';
    this.checked = false;
    this.disabled = false;
    this.hidden = false;
    this.inert = false;
    this.open = false;
    this.src = '';
    this.naturalWidth = 0;
    this.naturalHeight = 0;
    this.clientWidth = 390;
    this.clientHeight = 844;
    this.offsetWidth = 390;
    this.offsetHeight = 844;
    this.scrollWidth = 390;
    this.scrollHeight = 844;
    this.scrollLeft = 0;
    this.scrollTop = 0;
    this.options = [];
    this.selectedOptions = [];
    this.classList = {
      add: (...cs) => cs.forEach(c => this._classes.add(c)),
      remove: (...cs) => cs.forEach(c => this._classes.delete(c)),
      toggle: (c, force) => {
        const on = force === undefined ? !this._classes.has(c) : !!force;
        if (on) this._classes.add(c); else this._classes.delete(c);
        return on;
      },
      contains: c => this._classes.has(c),
    };
    this.dataset = new Proxy({}, {
      get: (_, prop) => this.attrs.get('data-' + camelToKebab(String(prop))),
      set: (_, prop, value) => { this.attrs.set('data-' + camelToKebab(String(prop)), String(value)); return true; },
      deleteProperty: (_, prop) => { this.attrs.delete('data-' + camelToKebab(String(prop))); return true; },
      has: (_, prop) => this.attrs.has('data-' + camelToKebab(String(prop))),
    });
  }

  get className() { return [...this._classes].join(' '); }
  set className(v) { this._classes = new Set(String(v).split(/\s+/).filter(Boolean)); }

  getAttribute(name) { return this.attrs.has(name) ? this.attrs.get(name) : null; }
  setAttribute(name, value) { this.attrs.set(name, String(value)); }
  removeAttribute(name) {
    this.attrs.delete(name);
    if (name === 'src') this.src = '';
  }
  hasAttribute(name) { return this.attrs.has(name); }
  toggleAttribute(name, force) {
    const on = force === undefined ? !this.attrs.has(name) : !!force;
    if (on) this.attrs.set(name, ''); else this.attrs.delete(name);
    return on;
  }

  appendChild(child) {
    if (child.parent) child.parent.children = child.parent.children.filter(c => c !== child);
    child.parent = this;
    this.children.push(child);
    return child;
  }
  append(...nodes) { nodes.forEach(n => { if (n instanceof FakeElement) this.appendChild(n); }); }
  replaceChildren(...nodes) { this.children = []; this.append(...nodes); }
  insertAdjacentHTML() {}

  cloneNode() {
    const copy = new FakeElement(this.tagName, this.id, this._owner);
    copy.attrs = new Map(this.attrs);
    copy._classes = new Set(this._classes);
    copy.clientWidth = this.clientWidth;
    copy.clientHeight = this.clientHeight;
    return copy;
  }
  replaceWith(next) {
    if (this.parent) {
      const idx = this.parent.children.indexOf(this);
      if (idx >= 0) this.parent.children[idx] = next;
      next.parent = this.parent;
    }
    if (next.id) this._owner._register(next);
  }

  addEventListener(type, fn, opts) {
    let list = this.listeners.get(type);
    if (!list) { list = []; this.listeners.set(type, list); }
    list.push({ fn, opts });
  }
  removeEventListener(type, fn) {
    const list = this.listeners.get(type);
    if (list) this.listeners.set(type, list.filter(x => x.fn !== fn));
  }
  dispatchEvent(ev) {
    const event = { bubbles: true, cancelable: true, ...ev };
    event.target ??= this;
    event.defaultPrevented = false;
    let stopped = false;
    event.preventDefault = () => { event.defaultPrevented = true; };
    event.stopPropagation = () => { stopped = true; };
    let cur = this;
    while (cur) {
      event.currentTarget = cur;
      const list = cur.listeners?.get(event.type);
      if (list) {
        for (const { fn } of [...list]) fn.call(cur, event);
      }
      if (!event.bubbles || stopped) break;
      cur = cur.parent;
    }
    return event;
  }

  matches(sel) {
    return sel.split(',').map(s => s.trim()).some(part => {
      if (part === ':popover-open') return false;
      if (part.startsWith('#')) return this.id === part.slice(1);
      if (part.startsWith('.')) return this._classes.has(part.slice(1));
      const attrMatch = part.match(/^([a-z0-9_-]*)\[([a-z0-9_-]+)(?:="([^"]*)")?\]$/i);
      if (attrMatch) {
        const [, tag, attr, val] = attrMatch;
        if (tag && this.tagName !== tag.toUpperCase()) return false;
        return val === undefined ? this.hasAttribute(attr) : this.getAttribute(attr) === val;
      }
      return this.tagName === part.toUpperCase();
    });
  }
  closest(sel) {
    let cur = this;
    while (cur instanceof FakeElement) {
      if (cur.matches(sel)) return cur;
      cur = cur.parent;
    }
    return null;
  }
  contains(other) {
    let cur = other;
    while (cur) {
      if (cur === this) return true;
      cur = cur.parent;
    }
    return false;
  }
  querySelector(sel) { return this._owner._query(sel, this, false); }
  querySelectorAll(sel) { return this._owner._query(sel, this, true); }
  getBoundingClientRect() {
    return { left: 0, top: 0, right: this.clientWidth, bottom: this.clientHeight, width: this.clientWidth, height: this.clientHeight };
  }
  getClientRects() { return []; }
  getContext() {
    const noop = () => {};
    return { save: noop, restore: noop, translate: noop, rotate: noop, drawImage: noop, clearRect: noop, scale: noop, fillRect: noop };
  }
  focus() { this._owner.activeElement = this; }
  blur() {}
  showModal() { this.open = true; }
  close() { this.open = false; }
  showPopover() {}
  hidePopover() {}
  scrollIntoView() {}
  setPointerCapture() {}
}

function makeStorage(backing) {
  if (backing === 'broken') {
    const fail = () => { throw new Error('storage disabled'); };
    return { getItem: fail, setItem: fail, removeItem: fail };
  }
  const map = backing || {};
  return {
    getItem: k => (Object.prototype.hasOwnProperty.call(map, k) ? String(map[k]) : null),
    setItem: (k, v) => { map[k] = String(v); },
    removeItem: k => { delete map[k]; },
  };
}

// Boots the full embedded viewer <script> from viewerPage() inside a lightweight DOM sandbox
// so tests exercise real event listeners, state transitions, and network/storage boundaries.
export function bootViewer(opts = {}) {
  const html = viewerPage();
  const scriptStart = html.indexOf('<script>') + '<script>'.length;
  const scriptEnd = html.lastIndexOf('</script>');
  const script = html.slice(scriptStart, scriptEnd);

  const byId = new Map();
  const allElements = [];
  const docListeners = new Map();
  const winListeners = new Map();
  const textNodes = [];

  const doc = {
    title: 'iphone-control',
    hidden: !!opts.hidden,
    activeElement: null,
    listeners: docListeners,
    _register(el) {
      if (el.id) byId.set(el.id, el);
      if (!allElements.includes(el)) allElements.push(el);
      return el;
    },
    _ensure(id, tag = 'div') {
      if (byId.has(id)) return byId.get(id);
      const el = new FakeElement(tag, id, doc);
      el.parent = doc.body;
      doc._register(el);
      return el;
    },
    _query(sel, root, all) {
      if (/^#[A-Za-z0-9_-]+$/.test(sel)) {
        const el = doc._ensure(sel.slice(1));
        return all ? [el] : el;
      }
      const desc = sel.match(/^#([A-Za-z0-9_-]+)\s+(\.[A-Za-z0-9_-]+)$/);
      if (desc) {
        const parent = doc._ensure(desc[1]);
        const cls = desc[2].slice(1);
        const matches = allElements.filter(el => parent.contains(el) && el.classList.contains(cls));
        return all ? matches : matches[0] || null;
      }
      if (sel === 'select[data-picker]') {
        const res = allElements.filter(el => el.tagName === 'SELECT' && el.hasAttribute('data-picker'));
        return all ? res : res[0] || null;
      }
      const matches = allElements.filter(el => (root === doc || root.contains(el)) && el.matches(sel));
      return all ? matches : matches[0] || null;
    },
    getElementById(id) { return doc._ensure(id); },
    querySelector(sel) { return doc._query(sel, doc, false); },
    querySelectorAll(sel) { return doc._query(sel, doc, true); },
    createElement(tag) { return new FakeElement(tag, '', doc); },
    createElementNS(_ns, tag) { return new FakeElement(tag, '', doc); },
    createTreeWalker() {
      let i = 0;
      return { nextNode: () => (i < textNodes.length ? textNodes[i++] : null) };
    },
    createRange() {
      const range = { selected: null, selectNodeContents(node) { this.selected = node; } };
      createdRanges.push(range);
      return range;
    },
    execCommand(cmd) {
      execCommands.push(cmd);
      if (typeof opts.execCommand === 'function') return opts.execCommand(cmd);
      return opts.execCommand ?? false;
    },
    elementsFromPoint() { return []; },
    addEventListener(type, fn, o) {
      let list = docListeners.get(type);
      if (!list) { list = []; docListeners.set(type, list); }
      list.push({ fn, opts: o });
    },
    removeEventListener(type, fn) {
      const list = docListeners.get(type);
      if (list) docListeners.set(type, list.filter(x => x.fn !== fn));
    },
  };

  doc.documentElement = new FakeElement('html', '', doc);
  doc.documentElement.dataset.lang = opts.lang || 'zh';
  if (opts.viewer !== false) doc.documentElement.setAttribute('data-viewer', '');
  doc.body = new FakeElement('body', '', doc);
  doc.body.parent = doc;

  // Real DOM hierarchy for elements whose event bubbling and queries are exercised.
  const appearance = doc._ensure('appearance', 'dialog');
  const lowBandwidth = doc._ensure('low-bandwidth', 'input');
  appearance.appendChild(lowBandwidth);
  const lowLabel = doc._ensure('low-bandwidth-label', 'label');
  const lowHint = doc._ensure('low-bandwidth-hint', 'p');
  const labelMatch = html.match(/id="low-bandwidth-label">([^<]+)<\/label>/);
  const hintMatch = html.match(/id="low-bandwidth-hint">([^<]+)<\/p>/);
  if (labelMatch) {
    lowLabel.textContent = labelMatch[1];
    textNodes.push({ get nodeValue() { return lowLabel.textContent; }, set nodeValue(v) { lowLabel.textContent = v; } });
  }
  if (hintMatch) {
    lowHint.textContent = hintMatch[1];
    textNodes.push({ get nodeValue() { return lowHint.textContent; }, set nodeValue(v) { lowHint.textContent = v; } });
  }

  const stageWrap = doc._ensure('stage-wrap', 'div');
  stageWrap.clientWidth = 600; stageWrap.clientHeight = 800;
  stageWrap.scrollWidth = 600; stageWrap.scrollHeight = 800;
  const frame = doc._ensure('frame', 'div');
  frame.style.setProperty('--pad', '11');
  stageWrap.appendChild(frame);
  const stage = doc._ensure('stage', 'div');
  stage.clientWidth = 390; stage.clientHeight = 844;
  frame.appendChild(stage);
  for (const childId of ['live', 'live-v', 'demo', 'marks', 'stage-msg']) {
    frame.appendChild(doc._ensure(childId, childId === 'live-v' ? 'canvas' : childId === 'live' ? 'img' : 'div'));
  }

  for (const [id, action] of [['zoom-in', 'zoom-in'], ['zoom-out', 'zoom-out'], ['zoom-val', 'zoom-actual'], ['zoom-fit', 'zoom-fit']]) {
    const btn = doc._ensure(id, 'button');
    btn.dataset.action = action;
  }

  for (const picker of ['language', 'theme', 'text-size', 'device', 'agent']) {
    const sel = doc._ensure(`${picker}-value`, 'select');
    sel.dataset.picker = picker;
  }

  const paneDev = doc._ensure('pane-dev', 'section');
  const paneDevSeg = new FakeElement('div', '', doc);
  paneDevSeg.classList.add('seg');
  paneDev.appendChild(paneDevSeg);
  doc._register(paneDevSeg);

  const createdRanges = [];
  const execCommands = [];
  const selection = {
    ranges: [],
    removeAllRanges() { this.ranges = []; },
    addRange(r) { this.ranges.push(r); },
  };
  const timers = [];
  const fetchCalls = [];
  const storageData = opts.storage === 'broken' ? 'broken' : { ...(opts.storage || {}) };
  const localStorage = makeStorage(storageData);
  const sessionStorage = makeStorage({});

  const secureContext = opts.secureContext !== false;
  const cryptoObj = {
    getRandomValues: opts.getRandomValues || (arr => {
      for (let i = 0; i < arr.length; i++) arr[i] = (i * 17 + 3) & 0xff;
      return arr;
    }),
  };
  if (secureContext) cryptoObj.randomUUID = () => '00000000-0000-4000-8000-000000000000';

  const navObj = opts.navigator !== undefined
    ? opts.navigator
    : (secureContext ? { clipboard: { writeText: async () => {} } } : {});

  const fetchFn = (url, init = {}) => {
    fetchCalls.push({ url: String(url), init });
    if (opts.fetch) return opts.fetch(String(url), init);
    return new Promise(() => {});
  };

  class FakeResizeObserver {
    observe() {}
    disconnect() {}
  }

  const ctx = {
    document: doc,
    NodeFilter: { SHOW_TEXT: 4 },
    CSS: { escape: s => String(s) },
    Event: class FakeEvent { constructor(type, init = {}) { this.type = type; Object.assign(this, init); } },
    AbortController,
    AbortSignal,
    TextDecoder,
    TextEncoder,
    Uint8Array,
    DataView,
    Array,
    Object,
    String,
    Number,
    Boolean,
    Math,
    Date,
    JSON,
    Map,
    Set,
    RegExp,
    Error,
    Promise,
    parseInt,
    parseFloat,
    encodeURIComponent,
    decodeURIComponent,
    performance: { now: () => 1000 },
    console,
    crypto: cryptoObj,
    navigator: navObj,
    location: { reload() { ctx._reloaded = true; } },
    localStorage,
    sessionStorage,
    innerWidth: 1440,
    innerHeight: 900,
    matchMedia: () => ({ matches: false, addEventListener() {} }),
    getComputedStyle: el => el.style,
    getSelection: () => selection,
    ResizeObserver: FakeResizeObserver,
    fetch: fetchFn,
    setTimeout: (fn, ms) => timers.push({ kind: 'timeout', fn, ms, cleared: false }),
    clearTimeout: id => { if (timers[id - 1]) timers[id - 1].cleared = true; },
    setInterval: (fn, ms) => timers.push({ kind: 'interval', fn, ms, cleared: false }),
    clearInterval: id => { if (timers[id - 1]) timers[id - 1].cleared = true; },
    requestAnimationFrame: fn => timers.push({ kind: 'raf', fn, ms: 16, cleared: false }),
    cancelAnimationFrame: id => { if (timers[id - 1]) timers[id - 1].cleared = true; },
    addEventListener(type, fn, o) {
      let list = winListeners.get(type);
      if (!list) { list = []; winListeners.set(type, list); }
      list.push({ fn, opts: o });
    },
    removeEventListener(type, fn) {
      const list = winListeners.get(type);
      if (list) winListeners.set(type, list.filter(x => x.fn !== fn));
    },
    dispatchWindowEvent(type, ev = {}) {
      const list = winListeners.get(type) || [];
      for (const { fn } of [...list]) fn({ type, ...ev });
    },
  };
  if (opts.VideoDecoder) ctx.VideoDecoder = opts.VideoDecoder;
  if (opts.EncodedVideoChunk) ctx.EncodedVideoChunk = opts.EncodedVideoChunk;
  ctx.window = ctx;
  ctx.globalThis = ctx;

  const exports = runInNewContext(
    script + '\n({ S, V, W, M, T, LANG, tr, connect, applyInfo, applyZoom, act, startTask, sendSay, renderFeed, lowBandwidthOn, setZoom, zoomStep, blockZoomWheel, newFeedId, getFeedId: () => feedId, getLive: () => live, getZoom: () => zoom })',
    ctx,
  );

  return {
    ...exports,
    html,
    doc,
    ctx,
    storage: storageData,
    fetchCalls,
    timers,
    selection,
    createdRanges,
    execCommands,
    el: id => doc._ensure(id),
    dispatchWindow: (type, ev) => ctx.dispatchWindowEvent(type, ev),
  };
}

