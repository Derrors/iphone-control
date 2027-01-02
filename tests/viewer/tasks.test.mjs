import assert from 'node:assert/strict';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import { bootViewer, viewerPage } from './page.mjs';

const html = viewerPage();

// The page's task handlers, with the network and rendering replaced (same approach as actions.test.mjs)
function handlers(names, context) {
  const functions = names.map(name => {
    const match = html.match(new RegExp(`^(?:async )?function ${name}\\([^]*?^}`, 'm'));
    assert.ok(match, name);
    return match[0];
  });
  return runInNewContext(functions.join('\n') + '\n({' + names.join(', ') + '})', context);
}

const ACTIVE = ['running', 'paused', 'takeover', 'waiting'];
const noop = () => {};

function page(tasks, serverTasks) {
  const S = { mode: 'live', tasks, seq: tasks.length, expanded: new Set(), agents: [] };
  const followed = [], shown = [];
  const context = {
    S, ACTIVE, adopting: false, tr: String, show: m => shown.push(m), renderAll: noop, scrollConvo: noop,
    BUILTIN_AGENTS: { claude: 'Claude Code', codex: 'Codex' },
    activeTask: () => S.tasks.find(t => ACTIVE.includes(t.status)),
    follow: (task, id) => { task.remoteId = id; followed.push([task, id]); },
    calls: 0,
    async api(path) { context.calls++; assert.equal(path, '/api/agent/tasks'); return { tasks: serverTasks }; },
  };
  return { S, followed, shown, context, ...handlers(['isExternal', 'lostTask', 'wantsTasks', 'adoptTask'], context) };
}

test('a task that was running before the reload is followed again', async () => {
  const mine = { id: 't1', status: 'running', steps: [{ id: 1, status: 'running' }], remoteId: 'abc', reattach: true };
  const { followed, adoptTask } = page([mine], [{ id: 'abc', state: 'paused', title: 'x', owner: 'claude' }]);
  await adoptTask();
  assert.deepEqual(followed.map(([t, id]) => [t.id, id]), [['t1', 'abc']]);
  assert.equal(mine.reattach, false);
  assert.equal(mine.status, 'running', 'the replayed events set the state');
});

test('a task the daemon no longer knows is marked stopped', async () => {
  const mine = { id: 't1', status: 'waiting', steps: [{ id: 1, status: 'waiting' }], remoteId: 'gone', reattach: true };
  const { followed, adoptTask } = page([mine], []);
  await adoptTask();
  assert.equal(followed.length, 0);
  assert.equal(mine.status, 'stopped');
  assert.equal(mine.steps[0].status, 'stopped');
});

test('a task started elsewhere shows up with its title and who runs it', async () => {
  const done = { id: 't1', status: 'success', steps: [], remoteId: 'old' };
  const server = [{ id: 'old', state: 'completed' }, { id: 'ext', state: 'running', title: '查天气', owner: 'happyclaw', started: 5 }];
  const { S, followed, shown, adoptTask } = page([done], server);
  await adoptTask();
  assert.equal(S.tasks.length, 2);
  assert.deepEqual(shown, ['接上了一个正在进行的外部任务'], 'not called an AI task');
  const t = S.tasks[1];
  assert.deepEqual([t.prompt, t.agent, t.status, t.startedAt], ['查天气', 'happyclaw', 'running', 5]);
  assert.deepEqual(followed.map(([, id]) => id), ['ext']);
  await adoptTask();
  assert.equal(S.tasks.length, 2, 'only once');
});

test('nothing to ask while this page follows its own task', async () => {
  const mine = { id: 't1', status: 'running', steps: [], remoteId: 'abc' };
  const { context, adoptTask } = page([mine], []);
  await adoptTask();
  assert.equal(context.calls, 0);
});

function who(agents = []) {
  const S = { agents, tasks: [] };
  const context = { S, tr: String };
  runInNewContext(html.match(/^const BUILTIN_AGENTS = .*$/m)[0] + '\nthis.BUILTIN_AGENTS = BUILTIN_AGENTS;', context);
  return { S, ...handlers(['isExternal', 'agentLabel'], context) };
}

test('each task shows who runs it; a task opened elsewhere is marked external', () => {
  const { isExternal, agentLabel } = who([{ id: 'claude', name: 'Claude Code', available: true }]);
  const live = agent => ({ source: 'live', agent });
  assert.equal(agentLabel(live('claude')), 'Claude Code');
  assert.equal(agentLabel(live('codex')), 'Codex', 'known even before the backends are read');
  assert.equal(agentLabel(live('happyclaw')), 'happyclaw · 外部任务');
  assert.equal(agentLabel({ source: 'demo', agent: 'claude' }), 'AI 助手');
  assert.equal(agentLabel({ source: 'live' }), 'AI 助手', 'records saved before the agent was kept');
  assert.deepEqual([live('claude'), live('codex'), live('external'), { source: 'live' }].map(isExternal), [false, false, true, false]);
});

test('a task opened elsewhere is never run again as a prompt', () => {
  const { S } = who();
  const started = [];
  const context = { S, tr: String, show: () => {}, BUILTIN_AGENTS: { claude: 'Claude Code', codex: 'Codex' }, activeTask: () => null, startTask: p => { started.push(p); return true; } };
  const { rerunTask } = handlers(['isExternal', 'rerunTask'], context);
  S.tasks = [{ id: 't1', source: 'live', agent: 'external', prompt: '外部任务测试' }, { id: 't2', source: 'live', agent: 'claude', prompt: '打开设置' }];
  rerunTask('t1');
  rerunTask('t2');
  assert.deepEqual(started, ['打开设置']);
});

// The list comes with the page's /api/info poll (`?tasks=1` while it wants one): no request of its own then
test('a task list from the info poll is used as it is', async () => {
  const { followed, context, wantsTasks, adoptTask } = page([], []);
  assert.equal(wantsTasks(), true, 'no task followed: the poll asks for the list');
  await adoptTask([{ id: 'xyz', state: 'running', title: 'from elsewhere', owner: 'external' }]);
  assert.equal(context.calls, 0, 'no request of its own');
  assert.deepEqual(followed.map(([, id]) => id), ['xyz']);
  assert.equal(wantsTasks(), false, 'following one now: the poll stops asking');
});

// The event stream replays the whole task on each connection: a step's mark is drawn once, not again on reconnecting
function streams() {
  const made = [];
  class FakeES {
    static CLOSED = 2;
    constructor(url) { this.url = url; this.on = {}; this.readyState = 0; made.push(this); }
    addEventListener(name, f) { this.on[name] = f; }
    close() { this.readyState = 2; }
    emit(name, data) { this.on[name]({ data: JSON.stringify(data) }); }
  }
  return { made, FakeES };
}

// Exercise the real controls, API error handling and event handlers together.
async function livePage(started = true) {
  const { ctx, S, el } = bootViewer();
  Object.assign(S, { mode: 'live', udid: 'phone', agent: 'codex' });
  ctx.EventSource = streams().FakeES;
  const sent = [], shown = [];
  ctx.show = text => shown.push(text);
  ctx.fetch = async (path, init) => {
    sent.push([path, JSON.parse(init.body)]);
    return { ok: true, json: async () => ({ ok: true }) };
  };
  if (started) await ctx.adoptTask([{ id: 'abc', state: 'running', owner: 'codex', title: 'Test' }]);
  return { ctx, S, el, task: S.tasks[0], sent, shown };
}

test('a failed task control keeps the last server state, confirmation and stream', async () => {
  const { ctx, task, shown, el } = await livePage();
  const es = task.es;
  ctx.fetch = async () => ({ ok: false, status: 503, json: async () => ({ message: 'offline' }) });
  for (const [state, action] of [['running', 'pause'], ['paused', 'resume'], ['running', 'takeover'], ['takeover', 'handback']]) {
    es.emit('state', { state });
    shown.length = 0;
    await ctx.control(action);
    assert.equal(task.status, state, action);
    assert.equal(shown.length, 1);
    assert.match(shown[0], /^未能确认操作结果：.*offline/);
  }
  es.emit('confirm', { step: 3, action: '发送消息', detail: 'test' });
  ctx.fetch = async () => ({ ok: false, status: 409, json: async () => ({ message: '这一步已经不在等确认了' }) });
  shown.length = 0;
  await ctx.answerConfirm(true);
  assert.equal(task.status, 'waiting');
  assert.equal(task.steps[0].status, 'waiting');
  assert.match(shown[0], /^操作没有生效：.*这一步已经不在等确认了/);
  ctx.fetch = async () => ({ ok: false, status: 503, json: async () => ({ message: 'offline' }) });
  for (const approve of [true, false]) {
    await ctx.answerConfirm(approve);
    assert.equal(task.status, 'waiting');
    assert.equal(task.steps[0].status, 'waiting');
  }
  ctx.fetch = async () => { throw new TypeError('disconnected'); };
  await ctx.stopTask();
  assert.equal(task.status, 'waiting');
  assert.equal(el('runbar').hidden, false);
  assert.notEqual(es.readyState, ctx.EventSource.CLOSED);
  es.emit('state', { state: 'takeover' });
  assert.equal(task.status, 'takeover');
});

test('a step waiting for the user can be answered after taking over', async () => {
  const { ctx, task, sent, shown, el } = await livePage();
  const es = task.es;
  es.emit('confirm', { step: 3, action: '发送消息', detail: 'test' });
  await ctx.control('takeover');
  es.emit('state', { state: 'takeover' });
  assert.match(el('runbar').innerHTML, /data-action="goto-confirm"/);
  await ctx.control('handback');
  es.emit('state', { state: 'waiting' });
  assert.equal(task.steps[0].status, 'waiting');
  await ctx.control('takeover');
  es.emit('state', { state: 'takeover' });
  await ctx.answerConfirm(true);
  assert.deepEqual(sent.at(-1), ['/api/agent/tasks/abc/confirm', { step: 3, approve: true }]);
  es.emit('step', { id: 3, status: 'ok' });
  assert.equal(task.steps[0].status, 'ok');
  assert.equal(task.status, 'takeover');
  assert.doesNotMatch(el('runbar').innerHTML, /data-action="goto-confirm"/, 'step completion clears goto-confirm during takeover');
  assert.equal(shown.at(-1), '已批准，交还 AI 后继续执行');
  await ctx.control('handback');
  es.emit('state', { state: 'running' });
  assert.equal(task.status, 'running');
});

test('a late control reply cannot overwrite newer events or report success after done', async () => {
  const { ctx, task, shown } = await livePage();
  const reply = Promise.withResolvers();
  ctx.fetch = () => reply.promise;
  const pause = ctx.control('pause');
  assert.equal(task.status, 'running');
  task.es.emit('state', { state: 'paused' });
  task.es.emit('done', { ok: true, summary: 'finished' });
  reply.resolve({ ok: true, json: async () => ({ ok: true }) });
  await pause;
  assert.equal(task.status, 'success');
  assert.equal(shown.at(-1), 'AI 任务已完成');
});

test('stop while starting waits for the task id, then follows the stream through done', async () => {
  const { ctx, S, sent, el } = await livePage(false);
  const start = Promise.withResolvers(), send = ctx.fetch;
  ctx.fetch = (path, init) => path === '/api/agent/tasks' ? start.promise : send(path, init);
  ctx.startTask('test');
  const pause = ctx.control('pause');
  const task = S.tasks[0], stop = ctx.stopTask();
  await ctx.stopTask(); // repeated click while waiting for the id
  assert.equal(task.status, 'running');
  start.resolve({ ok: true, json: async () => ({ ok: true, id: 'new' }) });
  await Promise.all([pause, stop]);
  assert.deepEqual(sent, [['/api/agent/tasks/new/stop', {}]]);
  assert.notEqual(task.es.readyState, ctx.EventSource.CLOSED);
  task.es.emit('done', { stopped: true, summary: 'cancelled' });
  assert.equal(task.status, 'stopped');
  assert.equal(task.summary, 'cancelled');
  assert.equal(el('runbar').hidden, true);
});

test('a stop dialog cannot stop the task that replaced its original target', async () => {
  const { ctx, task, sent, el } = await livePage();
  const button = el('test-stop');
  button.dataset.action = 'stop';
  button.dispatchEvent({ type: 'click' });
  assert.equal(el('stop-dialog').open, true);
  task.es.emit('done', { ok: true, summary: 'finished' });
  await ctx.adoptTask([{ id: 'next', state: 'running', owner: 'codex', title: 'Next' }]);
  el('stop-confirm').dispatchEvent({ type: 'click' });
  assert.deepEqual(sent, []);
  assert.equal(el('runbar').hidden, false);
});

test('an unreachable task list leaves the task available for reattachment', async () => {
  const { ctx, task } = await livePage();
  const old = task.es;
  old.close();
  ctx.setTimeout = fn => fn(); // run the reconnect delays immediately
  ctx.fetch = async () => { throw new TypeError('disconnected'); };
  await ctx.streamClosed(task, task.remoteId);
  assert.equal(task.status, 'running');
  assert.equal(task.reattach, true);
  await ctx.adoptTask([{ id: task.remoteId, state: 'paused' }]);
  assert.notEqual(task.es, old);
  task.es.emit('state', { state: 'paused' });
  assert.equal(task.status, 'paused');
});

test('reattach after streamClosed recovers while state SSE stays open and preserves lost-stream summary', async () => {
  const { ctx, S, task } = await livePage();
  // Open /api/events SSE (simulating healthy state stream whose deduplicated tasks channel stays quiet).
  const created = [];
  const BaseES = ctx.EventSource;
  ctx.EventSource = class extends BaseES {
    constructor(url) { super(url); created.push(this); }
  };
  ctx.startStateEvents();
  const stateEs = created.find(e => e.url.startsWith('/api/events'));
  assert.ok(stateEs, 'state SSE opened');
  stateEs.on.open();

  const oldEs = task.es;
  oldEs.close();
  const origSetTimeout = ctx.setTimeout;
  ctx.setTimeout = fn => fn();
  ctx.fetch = async () => { throw new TypeError('disconnected'); };
  await ctx.streamClosed(task, task.remoteId);
  assert.equal(task.reattach, true);

  // Even while state SSE remains open with no new `tasks` event, pollInfo reattaches once /api/agent/tasks recovers.
  let taskListFetches = 0;
  ctx.setTimeout = () => 0; // don't recurse pollInfo timer
  ctx.fetch = async path => {
    if (path === '/api/agent/tasks') {
      taskListFetches++;
      return { ok: true, json: async () => ({ tasks: [{ id: task.remoteId, state: 'running' }] }) };
    }
    return { ok: true, json: async () => ({ ok: true }) };
  };
  await ctx.pollInfo();
  assert.equal(taskListFetches, 1, 'pollInfo polled /api/agent/tasks for pending reattach while state SSE was open');
  assert.equal(task.reattach, false);
  assert.notEqual(task.es, oldEs);

  // A stale streamClosed referencing the replaced EventSource must not open a duplicate stream or re-flag reattach.
  const currentEs = task.es;
  ctx.setTimeout = fn => fn();
  ctx.fetch = async () => { throw new TypeError('stale'); };
  await ctx.streamClosed(task, task.remoteId, 0, oldEs);
  assert.equal(task.es, currentEs);
  assert.equal(task.reattach, false);

  // If the daemon forgot the task after stream loss, adoptTask uses the stream-lost summary (not page-reload copy).
  currentEs.close();
  await ctx.streamClosed(task, task.remoteId);
  assert.equal(task.reattach, true);
  await ctx.adoptTask([]);
  assert.equal(task.status, 'stopped');
  assert.equal(task.summary, '和这个任务的事件流断开了，页面不再跟踪它的进度。');
  assert.equal(S.tasks.some(t => t.reattach), false);
  ctx.setTimeout = origSetTimeout;
});

test('runLive passes a timeout signal and fails cleanly if start returns no task id', async () => {
  const { ctx, S, el } = await livePage(false);
  let sawSignal = false;
  ctx.fetch = async (path, init) => {
    if (path === '/api/agent/tasks') {
      sawSignal = !!init.signal;
      return { ok: true, json: async () => ({ ok: true }) };
    }
    return { ok: true, json: async () => ({ ok: true }) };
  };
  ctx.startTask('test');
  const task = S.tasks[0];
  await task.starting;
  assert.equal(sawSignal, true, 'start request carries AbortSignal timeout');
  assert.equal(task.status, 'failed');
  assert.equal(el('runbar').hidden, true);
});

test('a step mark is drawn once however often the stream replays it', () => {
  const { made, FakeES } = streams();
  const marks = [];
  const task = { id: 't1', status: 'running', steps: [] };
  const context = { ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, scrollConvo: noop, refreshStatusSoon: noop,
    drawMark: (...a) => marks.push(a), finish: noop, streamClosed: noop };
  const { follow } = handlers(['upsertStep', 'follow'], context);
  const tap = { id: 1, tool: 'iphone_tap', status: 'running', gesture: { kind: 'tap', x: 1, y: 2 } };
  follow(task, 'abc');
  made[0].emit('step', tap);
  follow(task, 'abc');                       // reconnected: the same step replayed
  made[1].emit('step', tap);
  made[1].emit('step', { ...tap, id: 2 });
  assert.equal(marks.length, 2, 'step 1 once, step 2 once');
});

// The steps saved before a reload keep their gestures, so the replayed stream doesn't draw them again
test('a mark drawn before a reload is not drawn again after it', () => {
  const { made, FakeES } = streams();
  const marks = [];
  const S = { tasks: [{ id: 't1', status: 'running', remoteId: 'abc', steps: [] }] };
  const context = { S, MAX_TASKS: 50, ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, scrollConvo: noop,
    refreshStatusSoon: noop, drawMark: (...a) => marks.push(a), finish: noop, streamClosed: noop };
  const { follow, serializeTasks } = handlers(['upsertStep', 'follow', 'serializeTasks'], context);
  const tap = { id: 1, tool: 'iphone_tap', status: 'ok', gesture: { kind: 'tap', x: 1, y: 2 } };
  follow(S.tasks[0], 'abc');
  made[0].emit('step', tap);
  assert.equal(marks.length, 1);
  const [saved] = JSON.parse(serializeTasks(false));   // the page reloads
  follow(saved, 'abc');
  made[1].emit('step', tap);
  assert.equal(marks.length, 1, 'known before the reload');
  made[1].emit('step', { ...tap, id: 2 });
  assert.equal(marks.length, 2, 'a new one is drawn');
});

// A task that ends leaves no step spinning: an older daemon sends done with a step still open
test('steps still open when a task ends are stopped', () => {
  const task = { id: 't1', status: 'running', steps: [{ id: 1, status: 'ok' }, { id: 2, status: 'running' }, { id: 3, status: 'waiting' }] };
  const context = { S: { expanded: new Set() }, tr: String, show: noop, renderAll: noop, scrollConvo: noop };
  const { finish } = handlers(['finish'], context);
  finish(task, 'stopped', '');
  assert.deepEqual(task.steps.map(s => s.status), ['ok', 'stopped', 'stopped']);
});

test('an unknown task state is shown as it is and does not replace a known one', () => {
  const { made, FakeES } = streams();
  const task = { id: 't1', status: 'running', steps: [] };
  const context = { ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, scrollConvo: noop, refreshStatusSoon: noop, drawMark: noop, finish: noop, streamClosed: noop };
  const { follow } = handlers(['upsertStep', 'follow'], context);
  follow(task, 'abc');
  made[0].emit('state', { state: 'something-new' });
  assert.equal(task.status, 'running');
  made[0].emit('state', { state: 'paused' });
  assert.equal(task.status, 'paused');
  const state = html.match(/^function taskStatus\([^]*?^}/m) || html.match(/^function taskStatus.*$/m);
  const ts = runInNewContext(html.match(/^const TASK_STATUS = \{[^]*?^\};/m)[0] + '\n' + state[0] + '\ntaskStatus', { tr: String });
  assert.equal(ts('something-new').label, 'something-new');
  assert.equal(ts('paused').label, '已暂停');
});

test('a stream the browser gave up on is followed again if the task is still there, else marked stopped', async () => {
  const { made, FakeES } = streams();
  for (const [server, want] of [[[{ id: 'abc', state: 'running' }], 'followed'], [[], 'stopped']]) {
    made.length = 0;
    const task = { id: 't1', status: 'running', steps: [{ id: 1, status: 'running' }], remoteId: 'abc' };
    const context = { ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, scrollConvo: noop, refreshStatusSoon: noop, drawMark: noop, finish: noop,
      sleep: async () => {}, api: async () => ({ tasks: server }) };
    const h = handlers(['upsertStep', 'follow', 'lostTask', 'streamClosed'], context);
    runInNewContext(html.match(/^const REFOLLOW_MS = .*$/m)[0] + '\n' + html.match(/^const LOST_STREAM = .*$/m)[0] + '\nthis.REFOLLOW_MS = REFOLLOW_MS; this.REFOLLOW_TRIES = REFOLLOW_TRIES; this.LOST_STREAM = LOST_STREAM;', context);
    context.follow = h.follow; context.lostTask = h.lostTask; context.streamClosed = h.streamClosed;
    await h.streamClosed(task, 'abc');
    assert.equal(want === 'followed' ? made.length : task.status, want === 'followed' ? 1 : 'stopped', want);
  }
});

// What the user says to a running task (#146): one entry per message however often the stream replays it, its
// delivery followed; one still waiting when the task ends never reached the agent, and steps aren't counted with them
test('a message to a running task is shown once, with whether it reached the agent', () => {
  const { made, FakeES } = streams();
  const task = { id: 't1', status: 'running', steps: [] };
  const context = { S: { expanded: new Set() }, ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, scrollConvo: noop,
    refreshStatusSoon: noop, drawMark: noop, streamClosed: noop };
  const h = handlers(['upsertStep', 'upsertNote', 'stepCount', 'finish', 'follow'], context);
  context.finish = h.finish;
  const replay = es => {
    es.emit('step', { id: 1, tool: 'iphone_screenshot', status: 'ok' });
    es.emit('note', { id: 1, text: '用第二个账号', status: 'pending', by: 'viewer:owner' });
    es.emit('note', { id: 1, status: 'delivered', how: 'refused' });
    es.emit('note', { id: 2, text: '<b>跳过</b>', status: 'pending' });
  };
  h.follow(task, 'abc');
  replay(made[0]);
  h.follow(task, 'abc');                       // reconnected: replayed from the start
  replay(made[1]);
  const notes = task.steps.filter(s => s.note != null);
  assert.deepEqual(notes.map(s => [s.note, s.thought, s.status]), [[1, '用第二个账号', 'delivered'], [2, '<b>跳过</b>', 'pending']]);
  assert.equal(h.stepCount(task), 1, 'messages are not steps');
  made[1].emit('done', { ok: false, stopped: true, outcome: 'cancelled', summary: '' });
  assert.equal(notes[1].status, 'undelivered');
});

// While a live task runs, the composer sends what is typed to it instead of starting a task; a demo task takes nothing
test('the composer sends a message to the task under way', async () => {
  const calls = [], shown = [];
  const promptEl = { value: '  用第二个账号 ' };
  const live = { id: 't1', source: 'live', status: 'paused', remoteId: 'abc', steps: [] };
  const S = { mode: 'live', udid: 'u', tasks: [live], readOnly: false };
  const context = { S, ACTIVE, promptEl, tr: String, show: (m, k) => shown.push([m, k]), autosize: noop, MAX_SAY: 2000, saying: false,
    activeTask: () => S.tasks.find(t => ACTIVE.includes(t.status)),
    async api(path, body) { calls.push([path, body]); return { ok: true }; } };
  runInNewContext('var saying = false; var MAX_SAY = 2000;', context);
  const { sendPrompt } = handlers(['sendSay', 'sendPrompt'], context);
  await sendPrompt();
  assert.equal(JSON.stringify(calls), JSON.stringify([['/api/agent/tasks/abc/say', { text: '用第二个账号' }]]));
  assert.equal(promptEl.value, '', 'cleared once sent');
  promptEl.value = 'x'.repeat(2001);
  await sendPrompt();
  assert.equal(calls.length, 1, 'too long: not sent');
  S.tasks = [{ id: 't2', source: 'demo', status: 'running', steps: [] }];
  promptEl.value = '演示';
  await sendPrompt();
  assert.equal(calls.length, 1, 'a demo task takes no messages');
});

// A page that lost a task stops waiting for its messages too; sending one needs no phone connected
test('a lost task leaves no message waiting, and a message needs no phone', () => {
  const t = { id: 't1', status: 'running', steps: [{ note: 1, status: 'pending' }, { id: 1, status: 'running' }] };
  const { lostTask } = handlers(['lostTask'], { tr: String });
  lostTask(t);
  assert.deepEqual(t.steps.map(s => s.status), ['undelivered', 'stopped']);
  const send = { disabled: null };
  const S = { mode: 'live', udid: null, tasks: [{ id: 't2', source: 'live', status: 'running', steps: [] }] };
  const context = { S, ACTIVE, promptEl: { value: 'x', disabled: false }, $: () => send, activeTask: () => S.tasks.find(x => ACTIVE.includes(x.status)) };
  const { syncSend } = handlers(['syncSend'], context);
  syncSend();
  assert.equal(send.disabled, false, 'unplugged: the message still goes to the task');
  S.tasks = [];
  syncSend();
  assert.equal(send.disabled, true, 'no task and no device: nothing to start');
});

test('malformed JSON on task SSE events is ignored safely without throwing or breaking subsequent events', () => {
  const { made, FakeES } = streams();
  const task = { id: 't1', status: 'running', steps: [] };
  let finished = null;
  const context = {
    ACTIVE,
    EventSource: FakeES,
    tr: String,
    show: noop,
    renderAll: noop,
    renderTurns: noop,
    scrollConvo: noop,
    refreshStatusSoon: noop,
    drawMark: noop,
    streamClosed: noop,
    finish: (t, status, summary) => { finished = { status, summary }; t.status = status; },
  };
  const h = handlers(['upsertStep', 'upsertNote', 'follow'], context);
  h.follow(task, 'abc');
  const es = made[0];
  for (const evName of ['step', 'note', 'confirm', 'state', 'done']) {
    assert.doesNotThrow(() => {
      es.on[evName]({ data: '{bad-json' });
    }, `${evName} must ignore malformed JSON without throwing`);
  }
  assert.equal(task.steps.length, 0);
  assert.equal(task.status, 'running');
  assert.equal(finished, null);
  // Valid events after malformed frames still work normally.
  es.emit('step', { id: 1, tool: 'iphone_status', status: 'ok' });
  es.emit('done', { ok: true, summary: 'all good' });
  assert.equal(task.steps.length, 1);
  assert.deepEqual(finished, { status: 'success', summary: 'all good' });
});

test('confirm card renders bilingual timeout hint only for positive integer timeout_secs and closes on timeout step', () => {
  const match = html.match(/^const EN = .*$/m);
  assert.ok(match, 'EN dictionary present in viewer page');
  const enObj = runInNewContext(
    html.slice(html.indexOf('const EN ='), html.indexOf('function tr(zh)')) + '\nEN',
    {},
  );
  const tpl = '超时 {s} 秒未回复将自动拒绝（接管期间暂停计时）';
  assert.equal(enObj[tpl], 'Auto-denied if unanswered after {s} s (paused during takeover)');

  const makeStepHtml = lang => {
    const context = {
      STEP_STATUS: {
        waiting: { tone: 'warn', icon: 'alert', label: 'waiting' },
        rejected: { tone: 'muted', icon: 'x', label: 'rejected' },
        running: { tone: 'ok', icon: 'loader', label: 'running' },
      },
      NOTE_STATUS: { pending: { label: 'pending' } },
      tr: s => (lang === 'en' ? (enObj[s] ?? s) : s),
      esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
      icon: () => '',
      describeStep: () => 'confirm',
    };
    return handlers(['stepHtml'], context).stepHtml;
  };

  const zhStepHtml = makeStepHtml('zh');
  const enStepHtml = makeStepHtml('en');

  const withTimeout = {
    n: 1, id: 1, status: 'waiting',
    confirm: { step: 1, action: '打开敏感链接（tel:）：tel:10086', detail: '仅放行本次', timeout_secs: 120 },
  };
  const zhOut = zhStepHtml(withTimeout);
  assert.ok(zhOut.includes('<p class="confirm-timeout">超时 120 秒未回复将自动拒绝（接管期间暂停计时）</p>'), zhOut);
  const enOut = enStepHtml(withTimeout);
  assert.ok(enOut.includes('<p class="confirm-timeout">Auto-denied if unanswered after 120 s (paused during takeover)</p>'), enOut);

  for (const bad of [undefined, null, 0, -5, 1.5, '120']) {
    const out = zhStepHtml({
      n: 2, id: 2, status: 'waiting',
      confirm: { step: 2, action: 'act', detail: 'det', ...(bad !== undefined ? { timeout_secs: bad } : {}) },
    });
    assert.ok(!out.includes('confirm-timeout'), `unexpected timeout hint for ${String(bad)}: ${out}`);
  }

  // Once the daemon emits the rejected step (after confirm_timeout), the confirm card disappears.
  const afterTimeout = zhStepHtml({
    n: 1, id: 1, status: 'rejected',
    confirm: { step: 1, action: 'act', detail: 'det', timeout_secs: 120 },
  });
  assert.ok(!afterTimeout.includes('class="confirm"'), afterTimeout);
});

test('stepHtml renders step duration and bilingual 6-stage timings tooltip', () => {
  const mk = (lang, trMap) => handlers(['describeStep', 'stepHtml'], {
    LANG: lang,
    tr: s => trMap[s] ?? s,
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    icon: n => `<i data-i="${n}"></i>`,
    appLabel: String,
    NOTE_STATUS: { pending: { label: 'p' }, delivered: { label: 'd' }, undelivered: { label: 'u' } },
    STEP_STATUS: { ok: { label: 'ok', tone: 'ok', icon: 'check' }, running: { label: 'r', tone: 'accent', icon: 'loader' } },
  }).stepHtml;

  const zhStepHtml = mk('zh', {});
  const enStepHtml = mk('en', { '准入': 'admit', '等锁': 'lock', '观察': 'obs', '执行': 'disp', '判稳': 'settle', '等待人工': 'wait', '总计': 'total' });

  const step = {
    n: 1, id: 1, tool: 'iphone_tap_element', status: 'ok', thought: 'Tap Settings', ms: 1320,
    timings_ms: { admit: 2, lock_wait: 1, observe: 95, dispatch: 38, settle: 180, human_wait: 1000, total: 1320 },
  };
  const zhOut = zhStepHtml(step);
  assert.ok(zhOut.includes('<span class="step-ms" title="准入 2ms · 等锁 1ms · 观察 95ms · 执行 38ms · 判稳 180ms · 等待人工 1.0s · 总计 1.3s">1.3s</span>'), zhOut);
  const enOut = enStepHtml(step);
  assert.ok(enOut.includes('<span class="step-ms" title="admit 2ms · lock 1ms · obs 95ms · disp 38ms · settle 180ms · wait 1.0s · total 1.3s">1.3s</span>'), enOut);

  // Legacy step with only `ms` shows duration without a broken tooltip.
  const legacyOut = zhStepHtml({ n: 2, id: 2, tool: 'iphone_screenshot', status: 'ok', thought: 'Look', ms: 240 });
  assert.ok(legacyOut.includes('<span class="step-ms">240ms</span>'), legacyOut);
  assert.ok(!legacyOut.includes('title="准入'), legacyOut);

  // `iphone_pinch` renders bilingual step descriptions when thought is absent.
  const zhPinch = zhStepHtml({ n: 3, id: 3, tool: 'iphone_pinch', args: { x: 200, y: 400, scale: 2 }, status: 'ok' });
  assert.ok(zhPinch.includes('双指缩放或旋转屏幕'), zhPinch);
  const enPinchHtml = mk('en', { '双指缩放或旋转屏幕': 'Pinch or rotate the screen' });
  const enPinch = enPinchHtml({ n: 3, id: 3, tool: 'iphone_pinch', args: { x: 200, y: 400, scale: 2 }, status: 'ok' });
  assert.ok(enPinch.includes('Pinch or rotate the screen'), enPinch);

  // `iphone_fill_secret` renders handle name only in both languages.
  const zhFill = zhStepHtml({ n: 4, id: 4, tool: 'iphone_fill_secret', args: { handle: 'env://ICTL_SECRET_DEMO' }, status: 'ok' });
  assert.ok(zhFill.includes('填入密钥句柄「env://ICTL_SECRET_DEMO」'), zhFill);
  const enFillHtml = mk('en', { '填入密钥句柄': 'Fill secret handle' });
  const enFill = enFillHtml({ n: 4, id: 4, tool: 'iphone_fill_secret', args: { handle: 'env://ICTL_SECRET_DEMO' }, status: 'ok' });
  assert.ok(enFill.includes('Fill secret handle “env://ICTL_SECRET_DEMO”'), enFill);
});

test('turnHtml shows export button only on finished live tasks (including read-only) and exportTask downloads or reports errors', async () => {
  const S = {
    tasks: [], expanded: new Set(), agents: [], pendingDelete: null, readOnly: true,
  };
  const shown = [];
  const downloads = [];
  let fetchResponse = null;
  let lastFetch = null;

  const ctx = {
    S, ACTIVE, LANG: 'en',
    BUILTIN_AGENTS: { claude: 'Claude Code', codex: 'Codex' },
    tr: s => ({ '导出报告': 'Export report', '导出离线审计报告': 'Export offline audit report', '已导出任务审计报告': 'Task audit report exported', '导出失败：': 'Export failed: ' }[s] ?? s),
    esc: s => String(s ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c])),
    icon: n => `<i data-i="${n}"></i>`,
    hhmm: () => '12:00',
    mmss: () => '00:05',
    badge: () => '<span class="badge"></span>',
    mdLite: String,
    scopeText: a => a.join(','),
    taskStatus: () => ({ label: 'ok', tone: 'ok', icon: 'check' }),
    activeTask: () => S.tasks.find(t => ACTIVE.includes(t.status)) || null,
    stepHtml: () => '',
    show: (m, kind) => shown.push([m, kind || null]),
    fetch: async (url, opts) => { lastFetch = { url, opts }; return fetchResponse(); },
    URL: {
      createObjectURL: b => `blob:mock/${b.size}`,
      revokeObjectURL: () => {},
    },
    document: {
      createElement: tag => ({ tag, click() { downloads.push({ href: this.href, download: this.download }); }, remove() {} }),
      body: { appendChild() {} },
    },
    setTimeout: fn => { fn(); return 0; },
  };

  const { turnHtml, exportTask } = handlers(['stepCount', 'isExternal', 'agentLabel', 'turnHtml', 'exportTask'], ctx);
  const doneLive = { id: 't1', prompt: 'Open', status: 'success', source: 'live', agent: 'claude', remoteId: 'abc123def456', startedAt: 1000, endedAt: 2000, steps: [] };
  const activeLive = { id: 't2', prompt: 'Run', status: 'running', source: 'live', agent: 'claude', remoteId: 'run123', startedAt: 1000, steps: [] };
  const doneDemo = { id: 't3', prompt: 'Demo', status: 'success', source: 'demo', startedAt: 1000, endedAt: 2000, steps: [] };
  S.tasks = [doneLive, activeLive, doneDemo];

  assert.ok(turnHtml(doneLive).includes('data-action="export"'), 'finished live task must show export button even in readOnly mode');
  assert.ok(!turnHtml(activeLive).includes('data-action="export"'), 'active task must not show export button');
  assert.ok(!turnHtml(doneDemo).includes('data-action="export"'), 'demo task must not show export button');

  fetchResponse = () => ({ ok: true, status: 200, blob: async () => ({ size: 42 }) });
  await exportTask('t1');
  assert.equal(lastFetch.url, '/api/agent/tasks/abc123def456/export');
  assert.equal(lastFetch.opts.headers['X-Ictl-Lang'], 'en');
  assert.deepEqual(downloads, [{ href: 'blob:mock/42', download: 'task-abc123def456-report.html' }]);
  assert.deepEqual(shown.pop(), ['Task audit report exported', null]);

  fetchResponse = () => ({ ok: false, status: 409, json: async () => ({ message: 'Task is still running' }) });
  await exportTask('t1');
  assert.deepEqual(shown.pop(), ['Export failed: Task is still running', 'err']);
});

test('serializeTasks persists step timings_ms in localStorage payload', () => {
  const S = {
    tasks: [{
      id: 't1', prompt: 'Check', status: 'success', source: 'live', agent: 'claude', apps: [],
      startedAt: 1000, endedAt: 2000, summary: 'ok', remoteId: 'abc123',
      steps: [{ id: 1, n: 1, tool: 'iphone_tap', status: 'ok', ms: 120, timings_ms: { admit: 2, lock_wait: 1, observe: 0, dispatch: 110, settle: 0, total: 120 } }],
    }],
  };
  const { serializeTasks } = handlers(['serializeTasks'], { S, MAX_TASKS: 50 });
  const parsed = JSON.parse(serializeTasks(true));
  assert.deepEqual(parsed[0].steps[0].timings_ms, { admit: 2, lock_wait: 1, observe: 0, dispatch: 110, settle: 0, total: 120 });
});

test('2E: non-Drive running task unlocks click-through dock while keeping device switcher locked, and drawAnnotation is XSS-safe', () => {
  const mkClassList = () => {
    const set = new Set();
    return {
      add: c => set.add(c),
      remove: c => set.delete(c),
      toggle: (c, f) => (f === undefined ? (set.has(c) ? set.delete(c) : set.add(c)) : f ? set.add(c) : set.delete(c)),
      contains: c => set.has(c),
    };
  };
  const mkEl = (tag = 'div') => ({
    tagName: tag,
    hidden: false,
    disabled: false,
    inert: false,
    innerHTML: '',
    textContent: '',
    dataset: {},
    attrs: {},
    children: [],
    classList: mkClassList(),
    style: {},
    setAttribute(k, v) { this.attrs[k] = String(v); },
    getAttribute(k) { return this.attrs[k] ?? null; },
    removeAttribute(k) { delete this.attrs[k]; },
    append(...nodes) { this.children.push(...nodes); },
    remove() { this.removed = true; },
    replaceChildren() { this.children.length = 0; },
    addEventListener() {},
  });
  const dock = mkEl('div'), guard = mkEl('div'), handback = mkEl('button'), frame = mkEl('div');
  const deviceEl = mkEl('select'), navBtn = mkEl('button'), keyBtn = mkEl('button');
  const typeEl = mkEl('input'), typeBtn = mkEl('button'), typeSub = mkEl('button'), urlEl = mkEl('input'), urlBtn = mkEl('button');
  const vtLabel = mkEl('span'), marks = mkEl('svg');
  const byId = {
    '#dock': dock, '#guard': guard, '#dock-handback': handback, '#frame': frame,
    '#device-value': deviceEl, '#type-btn': typeBtn, '#type-submit': typeSub,
    '#url': urlEl, '#url-btn': urlBtn, '#vt-agent-label': vtLabel, '#marks': marks,
  };
  const S = {
    mode: 'live', udid: 'U1', switching: false, devices: [{ udid: 'U1' }], devicesFixed: false, noSwitch: false,
    readOnly: false, tasks: [{ id: 't1', status: 'running', mode: 'guide', source: 'live', steps: [] }],
  };
  const ctx = {
    S, ACTIVE,
    tr: s => s, esc: s => String(s), icon: () => '', LANG: 'zh',
    $: sel => byId[sel] || mkEl(),
    $$: sel => (sel === '[data-key]' ? [keyBtn] : sel === '#nav-devices button' ? [navBtn] : []),
    frame, deviceEl, typeEl, marks,
    pickerSync: { device() {} },
    document: { createElementNS: (_ns, tag) => mkEl(tag) },
    dims: () => ({ W: 390, H: 844 }),
    syncMarksBox() {},
    setTimeout: () => 1,
    clearTimeout() {},
  };
  const extract = re => {
    const m = html.match(re);
    assert.ok(m, String(re));
    return m[0];
  };
  const apiObj = runInNewContext([
    'const activeTask = () => S.tasks.find(t => ACTIVE.includes(t.status)) || null;',
    extract(/^const guarded = \(\) => \{[^]*?^};/m),
    'function taskStatus(s) { return { label: s, tone: "accent", icon: "dot" }; }',
    'function isExternal() { return false; }',
    extract(/^function renderGuard\([^]*?^}/m),
    extract(/^function renderManual\([^]*?^}/m),
    'const SVGNS = "http://www.w3.org/2000/svg";',
    'function svgEl(tag, attrs) { const el = document.createElementNS(SVGNS, tag); for (const k in attrs) el.setAttribute(k, attrs[k]); return el; }',
    'const activeAnnotations = new Map();',
    extract(/^function clearAnnotations\([^]*?^}/m),
    extract(/^function drawAnnotation\([^]*?^}/m),
    '({ guarded, renderGuard, renderManual, drawAnnotation, clearAnnotations, activeAnnotations })',
  ].join('\n'), ctx);

  // 1. Running Guide task: guarded() === false, dock unlocked, device switcher STILL disabled!
  assert.equal(apiObj.guarded(), false);
  apiObj.renderGuard();
  apiObj.renderManual();
  assert.equal(guard.hidden, true);
  assert.equal(dock.classList.contains('is-covered'), false);
  assert.equal(dock.inert, false);
  assert.equal(keyBtn.disabled, false);
  assert.equal(deviceEl.disabled, true, 'device switcher must remain locked during active Guide task');
  assert.equal(navBtn.disabled, true, 'nav-devices must remain locked during active Guide task');

  // 2. Switching task back to Drive locks dock & screen again!
  S.tasks[0].mode = 'drive';
  assert.equal(apiObj.guarded(), true);
  apiObj.renderGuard();
  apiObj.renderManual();
  assert.equal(guard.hidden, false);
  assert.equal(dock.classList.contains('is-covered'), true);
  assert.equal(dock.inert, true);
  assert.equal(keyBtn.disabled, true);
  assert.equal(deviceEl.disabled, true);

  // 3. drawAnnotation renders mk-guide / mk-dryrun with XSS-safe textContent and clears on kind === "clear".
  apiObj.drawAnnotation({ id: 1, udid: 'U1', style: 'guide', kind: 'box', x: 10, y: 20, width: 100, height: 40, label: '<img src=x onerror=alert(1)>', ttl_ms: 4000 });
  assert.equal(marks.children.length, 1);
  const g = marks.children[0];
  assert.ok(g.attrs.class.includes('mk-guide'));
  const txtNode = g.children.find(c => c.tagName === 'text');
  assert.equal(txtNode.textContent, '<img src=x onerror=alert(1)>');
  assert.equal(txtNode.innerHTML, '', 'label must be assigned via textContent, never innerHTML');

  apiObj.drawAnnotation({ id: 2, udid: 'U1', style: 'dry_run', kind: 'point', x: 50, y: 60, label: '[DRY-RUN] tap', ttl_ms: 4000 });
  assert.equal(marks.children.length, 2);
  assert.ok(marks.children[1].attrs.class.includes('mk-dryrun'));

  apiObj.drawAnnotation({ id: 3, udid: 'U1', style: 'guide', kind: 'clear', ttl_ms: 0 });
  assert.equal(g.removed, true);
  assert.equal(apiObj.activeAnnotations.size, 0);
});


test('a task list that arrives before the followed task ends is adopted when that task ends', async () => {
  const { ctx, S } = await livePage();
  const task = S.tasks[0];
  const created = [];
  const BaseES = ctx.EventSource;
  ctx.EventSource = class extends BaseES { constructor(url) { super(url); created.push(this); } };
  ctx.startStateEvents();
  const stateEs = created.find(e => e.url.startsWith('/api/events'));
  assert.ok(stateEs, 'state SSE opened');
  stateEs.on.open();
  // B opens elsewhere and waits: its only list event arrives while the page follows its own task
  stateEs.on['tasks']({ data: JSON.stringify([{ id: 'bbb', state: 'waiting', title: 'B', owner: 'claude' }]) });
  assert.equal(S.tasks.length, 1, 'not adopted while the page follows its own task');
  task.es.emit('done', { ok: true, summary: 'done' });
  assert.equal(S.tasks.length, 2, 'the kept list is reconciled once the followed task ends');
  const b = S.tasks.find(t => t.remoteId === 'bbb');
  assert.ok(b && b.status === 'waiting' && b.source === 'live', 'B is followed with its state');
});

test('serializeTasks keeps the dry-run marker and the task mode so the rehearsal badge survives a reload', () => {
  const S = {
    tasks: [{
      id: 't1', prompt: 'Check', status: 'success', source: 'live', agent: 'claude', apps: [], mode: 'dry_run',
      startedAt: 1000, endedAt: 2000, summary: 'ok', remoteId: 'abc123',
      steps: [
        { id: 1, n: 1, tool: 'iphone_tap', thought: '点设置', status: 'ok', dry_run: true },
        { id: 2, n: 2, tool: 'iphone_screenshot', thought: '看屏幕', status: 'ok' },
      ],
    }],
  };
  const { serializeTasks } = handlers(['serializeTasks'], { S, MAX_TASKS: 50 });
  const [saved] = JSON.parse(serializeTasks(true));
  assert.equal(saved.mode, 'dry_run', 'the task mode survives');
  assert.equal(saved.steps[0].dry_run, true, 'the rehearsal marker survives');
  assert.equal(saved.steps[1].dry_run, undefined);
  const stepHtml = handlers(['describeStep', 'stepHtml'], {
    LANG: 'zh', tr: String, esc: String, icon: () => '', appLabel: String,
    NOTE_STATUS: { pending: { label: 'p' } },
    STEP_STATUS: { ok: { label: 'ok', tone: 'ok', icon: 'check' } },
  }).stepHtml;
  assert.match(stepHtml(saved.steps[0]), /step-dryrun/, 'the badge renders after the round-trip');
  assert.doesNotMatch(stepHtml(saved.steps[1]), /step-dryrun/);
});

test('reconnecting past log cap during takeover with an open confirm preserves takeover state', () => {
  const { made, FakeES } = streams();
  const task = { id: 't1', status: 'running', mode: 'drive', steps: [] };
  const context = {
    ACTIVE, EventSource: FakeES, tr: String, show: noop, renderAll: noop, renderTurns: noop, renderRunbar: noop,
    scrollConvo: noop, refreshStatusSoon: noop, drawMark: noop, finish: noop, streamClosed: noop,
  };
  const { follow, pendingConfirm } = handlers(['upsertStep', 'pendingConfirm', 'follow'], context);
  follow(task, 'abc');
  // Live snapshot emits confirm BEFORE state/mode: confirm attaches the open prompt, then state restores takeover.
  made[0].emit('confirm', { step: 7, action: 'Send message', detail: 'hi' });
  made[0].emit('state', { state: 'takeover' });
  made[0].emit('mode', { mode: 'drive' });
  assert.equal(task.status, 'takeover', 'takeover must not be overwritten by confirm');
  assert.equal(pendingConfirm(task)?.id, 7, 'open confirmation stays attached for answering during takeover');
});
