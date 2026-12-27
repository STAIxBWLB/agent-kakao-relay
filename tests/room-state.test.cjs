const test = require('node:test');
const assert = require('node:assert/strict');
const RoomState = require('../src/static/room-state.js');
const room = (name, fields = {}) => ({ name, configured: true, managed: true, send_allowed: false, priority: 'medium', ...fields });
const payload = (rooms, revision = 'r1') => ({ rooms, revision });

test('drafts in every editable field survive unrelated registration and scan snapshots', () => {
  const state = new RoomState(); state.merge(payload([room('A')]));
  state.edit('A', 'managed', false); state.edit('A', 'priority', 'high'); state.edit('A', 'send_allowed', true);
  state.merge(payload([room('A'), room('B')], 'r2'));
  assert.equal(state.confirmed.get('A').priority, 'medium');
  assert.deepEqual(state.rows()[0], room('A', { managed: false, priority: 'high' }));
  assert.deepEqual(state.snapshot().body, { rooms: [{ name: 'A', managed: false, priority: 'high', send_allowed: false }], revision: 'r2' });
});

test('turning off a room drops a new send grant and a disabled room cannot enable sending', () => {
  const state = new RoomState(); state.merge(payload([room('A')]));
  state.edit('A', 'send_allowed', true);
  assert.equal(state.rows()[0].send_allowed, true);
  state.edit('A', 'managed', false);
  assert.equal(state.rows()[0].send_allowed, false);
  state.edit('A', 'send_allowed', true);
  assert.equal(state.rows()[0].send_allowed, false);
  assert.deepEqual(state.snapshot().body.rooms[0], { name: 'A', managed: false, send_allowed: false, priority: 'medium' });
});

test('turning off a room preserves a previously saved send flag', () => {
  const state = new RoomState(); state.merge(payload([room('A', { send_allowed: true })]));
  state.edit('A', 'managed', false);
  assert.deepEqual(state.snapshot().body.rooms[0], { name: 'A', managed: false, send_allowed: true, priority: 'medium' });
});

const filePayload = (allowed, overrides = {}) => ({
  ...payload([room('A', { files_allowed: allowed }), room('B', { files_allowed: false })]),
  files_enabled: true, files_download_dir_configured: true, ...overrides,
});

test('only an explicit file draft submits consent and unrelated settings never enable files', () => {
  const state = new RoomState(); state.merge(filePayload(false));
  assert.equal(state.snapshot().body.rooms.length, 0);
  state.edit('B', 'priority', 'high');
  state.edit('A', 'files_allowed', true);
  assert.equal(state.fileControl(state.rows()[0]).saved, false);
  assert.equal(state.snapshot().body.rooms[0].files_allowed, undefined);
  assert.equal(state.snapshot().body.rooms[1].files_allowed, true);
  assert.equal(state.stopSnapshot('A').body.rooms[0].files_allowed, undefined);
  state.edit('A', 'managed', false); state.edit('A', 'managed', true);
  assert.equal(state.rows()[0].files_allowed, false);
  assert.equal(state.drafts.has('A'), false);
  state.merge(filePayload(true)); state.edit('A', 'priority', 'low');
  assert.equal(state.snapshot().body.rooms[1].files_allowed, undefined);
  assert.equal(state.fileControl(state.rows()[0]).status, 'fileAvailable');
  state.merge(filePayload(true, { files_download_dir_configured: false }));
  assert.equal(state.fileControl(state.rows()[0]).status, 'fileNoDirectory');
});

test('file controls explain unavailable grants, and saved consent remains revocable', () => {
  const { label } = require('../src/static/dashboard.js');
  for (const [fields, settings, reason] of [
    [{}, { files_enabled: false }, 'fileGlobalOff'],
    [{ managed: false }, {}, 'fileEnableRoom'],
    [{ ambiguous: true }, {}, 'fileAmbiguous'],
    [{ configured: false }, {}, 'fileRegister'],
    [{}, { registry_consistent: false }, 'fileRepair'],
  ]) {
    const state = new RoomState();
    const data = allowed => filePayload(allowed, { ...settings, rooms: [room('A', { files_allowed: allowed, ...fields })] });
    state.merge(data(false));
    assert.deepEqual(state.fileControl(state.rows()[0]), { saved: false, disabled: true, status: reason });
    assert.notEqual(label(reason), label('unknown'));
    state.edit('A', 'files_allowed', true);
    assert.equal(state.drafts.size, 0);
    if (fields.configured === false || settings.registry_consistent === false) continue;
    state.merge(data(true));
    assert.deepEqual(state.fileControl(state.rows()[0]), { saved: true, disabled: false, status: reason });
    state.edit('A', 'files_allowed', false);
    assert.equal(state.snapshot().body.rooms[0].files_allowed, false);
    state.discard();
    assert.equal(state.rows()[0].files_allowed, true);
  }
});

test('a pending grant can be cancelled while its save is in flight', () => {
  const state = new RoomState(); state.merge(filePayload(false));
  state.edit('A', 'files_allowed', true);
  const sent = state.snapshot(); state.start('save', null);
  state.edit('A', 'managed', false);
  state.publish(filePayload(true, { revision: 'r2' }), sent); state.finish();
  assert.equal(state.confirmed.get('A').files_allowed, true);
  assert.equal(state.snapshot().body.rooms[0].files_allowed, false);
  state.discard(); assert.equal(state.rows()[0].files_allowed, true);
});

test('only captured field versions are acknowledged, later edits stay dirty without false conflict', () => {
  const state = new RoomState(); state.merge(payload([room('A'), room('B')]));
  state.edit('A', 'priority', 'high'); state.edit('A', 'managed', false);
  const sent = state.snapshot(); state.start('save', null); state.edit('A', 'priority', 'low');
  state.merge(payload([room('A', { priority: 'high', managed: false }), room('B')], 'r2'), sent); state.finish();
  assert.equal(state.rows()[0].priority, 'low'); assert.equal(state.drafts.get('A').managed, undefined);
  assert.equal(state.drafts.size, 1); assert.equal(state.conflicts.size, 0);
  assert.equal(state.snapshot().body.rooms.length, 1);
});

test('reverting to the pre-save confirmed value during save remains a draft after response', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  const sent = state.snapshot(); state.start('save', null); state.edit('A', 'priority', 'medium');
  state.merge(payload([room('A', { priority: 'high' })], 'r2'), sent); state.finish();
  assert.equal(state.rows()[0].priority, 'medium'); assert.equal(state.drafts.size, 1);
});

test('save failure changes neither snapshots nor drafts and explicit retry preserves revision', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'managed', false);
  const sent = state.snapshot(); state.start('save', null); state.finish();
  assert.deepEqual(state.snapshot(), sent); assert.equal(state.confirmed.get('A').managed, true);
  state.merge(payload([room('A', { managed: false })], 'r2'), sent);
  assert.equal(state.drafts.size, 0);
});

test('overlapping server edits require review and do not overwrite drafts', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  state.merge(payload([room('A', { priority: 'low' })], 'r2'));
  assert.equal(state.rows()[0].priority, 'high'); assert.equal(state.conflicts.has('A'), true);
  state.review(); assert.equal(state.conflicts.size, 0); assert.equal(state.snapshot().body.revision, 'r2');
  state.discard(); assert.equal(state.rows()[0].priority, 'low');
});

test('missing drafted rooms retain dirty state and cannot silently commit', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  state.merge(payload([], 'r2')); assert.equal(state.drafts.size, 1); assert.equal(state.conflicts.has('A'), true);
  assert.throws(() => state.snapshot(), /disappeared/);
});

test('stable operation and failures survive refreshed snapshots and other room successes', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.start('registration', 'B');
  for (let cycle = 0; cycle < 3; cycle++) { state.merge(payload([room('A')])); assert.equal(state.busy({}).room, 'B'); }
  assert.equal(state.start('scan', null), false); state.result('B', { status: 'failed', message: 'Refused' }); state.finish();
  state.result('C', { status: 'saved', message: 'Saved' }); state.merge(payload([room('C'), room('A')]));
  assert.equal(state.results.get('B')[0].message, 'Refused'); assert.equal(state.results.get('C')[0].status, 'saved');
  assert.equal(state.busy({ room_operation: { kind: 'scan', id: 'remote' } }).id, 'remote');
  assert.equal(state.busy({ manual_pending: true }).kind, 'collection');
  assert.equal(state.busy({ schedule: { running: true } }).kind, 'collection');
  assert.equal(state.busy({}), null);
});

test('NFC identity normalization and unknown kinds do not fabricate targets', () => {
  const state = new RoomState(); state.merge(payload([room('채팅', { kind: null, candidate_kinds: [] })]));
  state.edit(' 채팅 ', 'priority', 'high'); assert.equal(state.rows()[0].priority, 'high');
  assert.equal(state.rows()[0].kind, null); assert.deepEqual(state.rows()[0].candidate_kinds, []);
  assert.throws(() => state.edit('채팅', 'kind', 'group'), /Unknown/);
});

test('refresh during a save cannot erase a newer revert that matches the old server snapshot', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  const sent = state.snapshot(); state.start('save', null); state.edit('A', 'priority', 'medium');
  state.merge(payload([room('A')])); assert.equal(state.drafts.size, 1);
  state.merge(payload([room('A', { priority: 'high' })], 'r2'), sent); state.finish();
  assert.equal(state.rows()[0].priority, 'medium'); assert.equal(state.drafts.size, 1);
});

test('partial persistence and explicit registry repair never confirm unsubmitted drafts', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  state.merge({ ...payload([room('A', { priority: 'high' })], 'r2'), registry_consistent: false });
  assert.equal(state.registryConsistent, false); assert.equal(state.drafts.size, 1);
  state.merge({ ...payload([room('A', { priority: 'high' })], 'r2'), registry_consistent: true }, { body: { rooms: [] }, versions: {} });
  assert.equal(state.registryConsistent, true); assert.equal(state.drafts.size, 1);
  const sent = state.snapshot(); state.merge(payload([room('A', { priority: 'high' })], 'r2'), sent);
  assert.equal(state.drafts.size, 0);
});

test('a delayed pre-registration GET cannot replace published registration or its revision', () => {
  const state = new RoomState(); state.merge(payload([room('A')]));
  const stale = state.beginRead(); state.start('registration', 'B');
  state.publish(payload([room('A'), room('B')], 'r2')); state.finish();
  assert.equal(state.mergeRead(payload([room('A')], 'r1'), stale), false);
  assert.equal(state.revision, 'r2'); assert.equal(state.confirmed.has('B'), true);
});

test('GET started during Save is invalidated by the newer successful mutation response', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  const sent = state.snapshot(); state.start('save', null); const stale = state.beginRead();
  state.publish(payload([room('A', { priority: 'high' })], 'r2'), sent); state.finish();
  assert.equal(state.mergeRead(payload([room('A')], 'r1'), stale), false);
  assert.equal(state.confirmed.get('A').priority, 'high'); assert.equal(state.revision, 'r2'); assert.equal(state.drafts.size, 0);
});

test('out-of-order room GETs apply only the newest issued read and ignore obsolete failures', () => {
  const state = new RoomState(); const first = state.beginRead(), second = state.beginRead();
  assert.equal(state.mergeRead(payload([room('B')], 'r2'), second), true);
  assert.equal(state.mergeRead(payload([room('A')], 'r1'), first), false);
  assert.equal(state.currentRead(first), false); assert.equal(state.confirmed.has('B'), true); assert.equal(state.revision, 'r2');
});

test('partial registration refreshes are safe reads and expose recovery without drafts', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); const oldRead = state.beginRead();
  assert.equal(state.recover({ code: 'persistence_failed', committed: true }), true);
  assert.equal(state.drafts.size, 0); assert.equal(state.blocked(), true); assert.equal(state.recoveryRequired, true);
  assert.equal(state.mergeRead(payload([room('A')]), oldRead), false);
  const latest = state.beginRead();
  assert.equal(state.mergeRead({ ...payload([room('A'), room('B')], 'r2'), registry_consistent: false }, latest), true);
  assert.equal(state.recoveryUnknown, false); assert.equal(state.registryConsistent, false); assert.equal(state.confirmed.has('B'), true);
  state.review(); assert.equal(state.blocked(), true); // Explicit repair is still required.
});

test('unknown commit with failed readback remains conservatively blocked until explicit review succeeds', () => {
  const state = new RoomState(); state.merge(payload([room('A')]));
  assert.equal(state.recover({ code: 'operation_interrupted', committed: false, commit_outcome: 'unknown' }), true);
  assert.equal(state.recoveryUnknown, true); assert.equal(state.registryConsistent, false); assert.equal(state.review(), false);
  assert.equal(state.recoveryRequired, true); assert.equal(state.blocked(), true);
  const latest = state.beginRead(); state.mergeRead(payload([room('A'), room('B')], 'r2'), latest);
  assert.equal(state.registryConsistent, true); assert.equal(state.blocked(), true);
  assert.equal(state.review(), true); assert.equal(state.blocked(), false);
});

test('registry_inconsistent failure preserves every draft through readback and explicit repair', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'priority', 'high');
  assert.equal(state.recover({ code: 'registry_inconsistent', committed: false }), true);
  const latest = state.beginRead(); state.mergeRead({ ...payload([room('A', { priority: 'high' })], 'r2'), registry_consistent: false }, latest);
  assert.equal(state.drafts.size, 1); assert.equal(state.conflicts.has('A'), true);
  state.publish(payload([room('A', { priority: 'high' })], 'r2'), { body: { rooms: [] }, versions: {} });
  assert.equal(state.drafts.size, 1);
});

test('accepted mutations reconcile selected rooms using confirmed management, while stale GET is inert', () => {
  const state = new RoomState(); state.merge(payload([room('A'), room('B')])); const selected = new Set(['A', 'B']);
  const stale = state.beginRead(); state.edit('A', 'managed', false); const sent = state.snapshot();
  state.publish(payload([room('A', { managed: false }), room('B')], 'r2'), sent); state.reconcileSelection(selected);
  assert.deepEqual([...selected], ['B']);
  if (state.mergeRead(payload([room('A'), room('B')], 'r1'), stale)) state.reconcileSelection(selected);
  assert.deepEqual([...selected], ['B']); assert.equal(state.confirmed.get('A').managed, false);
  state.publish(payload([room('B', { managed: false })], 'r3')); state.reconcileSelection(selected);
  assert.equal(selected.size, 0);
});

test('completed own IDs stop stale status blocking next room without hiding foreign work or collection', () => {
  const state = new RoomState(); const own = { room_operation: { id: 'own-1', kind: 'registration', room: 'A' } };
  state.start('registration', 'A'); state.retireResponse({ operation_id: 'own-1' }); state.finish();
  assert.equal(state.busy(own), null);
  const late = state.beginStatusRead(); assert.equal(state.acceptStatus(own, late).room_operation, null);
  const old = state.beginStatusRead(), newer = state.beginStatusRead();
  const foreign = { room_operation: { id: 'foreign-2', kind: 'scan' } };
  assert.equal(state.acceptStatus(foreign, newer).room_operation.id, 'foreign-2');
  assert.equal(state.acceptStatus(own, old), null); assert.equal(state.currentStatusRead(old), false);
  assert.equal(state.busy(foreign).id, 'foreign-2');
  assert.equal(state.busy({ ...own, manual_pending: true }).kind, 'collection');
  assert.equal(state.busy({ ...own, schedule: { running: true } }).kind, 'collection');
  state.retireResponse({ operation_id: 'attempt-3', operation: { id: 'foreign-2' }, code: 'automation_busy' });
  assert.equal(state.busy(foreign).id, 'foreign-2');
  state.retireResponse({ operation_id: 'own-failed', committed: false });
  assert.equal(state.busy({ room_operation: { id: 'own-failed', kind: 'save' } }), null);
});

// Exercise the actual browser API implementation without a DOM dependency.
const vm = require('node:vm');
const fs = require('node:fs');
const appSource = fs.readFileSync(require('node:path').join(__dirname, '../src/static/app.js'), 'utf8');
const apiSource = appSource.slice(appSource.indexOf('const tokenInput ='), appSource.indexOf('\n// ---- tabs'));
const dashboard = require('../src/static/dashboard.js');
function browserClient(fetch, options = {}) {
  const input = { value: '' };
  const status = { textContent: '' };
  const stored = new Map(options.storageEntries || []);
  const storage = {
    getItem: key => stored.get(key) || null,
    removeItem: key => stored.delete(key),
    setItem: (key, value) => stored.set(key, value),
  };
  let refreshes = 0;
  const origin = options.origin || 'http://127.0.0.1:8787';
  const context = vm.createContext({
    fetch, URL, K: dashboard.ko,
    window: { location: { href: options.href || origin + '/', origin } },
    document: { getElementById: id => id === 'token' ? input : status },
    localStorage: storage,
    refreshStatus: () => { refreshes++; },
  });
  vm.runInContext(apiSource, context);
  vm.runInContext('initializeAuthentication()', context);
  const token = options.token === undefined ? 'synthetic-token' : options.token;
  if (token !== null) {
    input.value = token;
    vm.runInContext('applyAuthentication()', context);
  }
  return { api: context.api, context, input, status, stored, get refreshes() { return refreshes; } };
}
function browserApi(fetch, options) { return browserClient(fetch, options).api; }
function unknownOutcome(error) {
  assert.equal(error.code, 'mutation_outcome_unknown'); assert.equal(error.commit_outcome, 'unknown');
  assert.equal(error.committed, false); assert.equal(error.stage, 'response'); assert.equal(error.action, 'review_current_settings');
  return true;
}

test('startup clears the legacy stored token and does not poll before fresh input', async () => {
  let requests = 0;
  const nodes = new Map();
  const get = id => {
    if (!nodes.has(id)) nodes.set(id, {
      value: '', textContent: '', dataset: {}, classList: { contains: () => false, add() {}, remove() {} },
      setAttribute() {}, addEventListener() {}, replaceChildren() {},
    });
    return nodes.get(id);
  };
  const stored = new Map([['kakaoRelayToken', 'stale synthetic token']]);
  const intervals = [];
  const context = vm.createContext({
    RoomState, DashboardView: dashboard, URL,
    document: { getElementById: get, querySelectorAll: () => [], querySelector: get },
    window: { location: { href: 'http://127.0.0.1:8787/', origin: 'http://127.0.0.1:8787' }, addEventListener() {} },
    localStorage: { removeItem: key => stored.delete(key), getItem: key => stored.get(key) || null },
    fetch: async () => { requests++; throw new Error('should not run'); },
    setInterval: callback => { intervals.push(callback); },
  });
  vm.runInContext(appSource, context);
  assert.equal(stored.has('kakaoRelayToken'), false);
  assert.equal(get('token').value, '');
  assert.equal(get('token-status').textContent, dashboard.ko.tokenRequired);
  assert.equal(requests, 0);
  await intervals[0]();
  assert.equal(requests, 0);
});

test('entering a token clears the password field and keeps the bearer only in memory', async () => {
  let request;
  const client = browserClient(async (url, options) => {
    request = { url, options };
    return { ok: true, status: 200, json: async () => ({ ok: true }) };
  }, { token: null });
  client.input.value = 'synthetic bearer value';
  vm.runInContext('applyAuthentication()', client.context);
  assert.equal(client.input.value, '');
  assert.equal(client.status.textContent, dashboard.ko.tokenApplied);
  assert.equal(client.stored.has('kakaoRelayToken'), false);
  await client.api('/api/status');
  assert.equal(request.options.headers.Authorization, 'Bearer synthetic bearer value');
  assert.equal(request.options.redirect, 'error');
  assert.equal(request.options.credentials, 'omit');
  assert.equal(client.stored.has('kakaoRelayToken'), false);
});

test('a same-origin embedded page uses its own origin and does not follow redirects', async () => {
  let request;
  const client = browserClient(async (url, options) => {
    request = { url, options };
    return { ok: true, status: 200, json: async () => ({ ok: true }) };
  }, { href: 'http://127.0.0.1:8787/embed/dashboard', origin: 'http://127.0.0.1:8787' });
  await client.api('/api/status');
  assert.equal(new URL(request.url).origin, 'http://127.0.0.1:8787');
  assert.equal(new URL(request.url).pathname, '/api/status');
  assert.equal(request.options.redirect, 'error');
  assert.equal(request.options.headers.Authorization, 'Bearer synthetic-token');
  assert.equal(await vm.runInContext('new URL("/api/status", window.location.href).origin === window.location.origin', client.context), true);
});

test('API rejects a cross-origin path before sending its bearer', async () => {
  let requests = 0;
  const client = browserClient(async () => { requests++; throw new Error('should not run'); });
  await assert.rejects(client.api('//outside.example/api/status'), new RegExp(dashboard.ko.sameOriginApi));
  assert.equal(requests, 0);
});

test('a 401 clears the in-memory token and asks for fresh input without echoing it', async () => {
  let requests = 0;
  const client = browserClient(async () => { requests++; return { ok: false, status: 401 }; });
  await assert.rejects(client.api('/api/status'), error => error.httpStatus === 401 && error.message === '401');
  assert.equal(vm.runInContext('authToken', client.context), null);
  assert.equal(client.input.value, '');
  assert.equal(client.status.textContent, dashboard.ko.tokenRejected);
  assert.equal(client.status.textContent.includes('synthetic-token'), false);
  assert.equal(client.stored.has('kakaoRelayToken'), false);
  await assert.rejects(client.api('/api/status'), error => error.httpStatus === 401);
  assert.equal(requests, 1);
});

test('actual room POST api marks transport loss unknown without retry or exposing the cause message', async () => {
  let requests = 0;
  const api = browserApi(async () => { requests++; throw new TypeError('private token and host'); });
  await assert.rejects(api('/api/rooms/add', { method: 'POST' }), (error) => {
    unknownOutcome(error); assert.equal(error.detail, 'Request transport failed (TypeError)');
    assert.equal(error.unreachable, true);
    assert.equal(error.message.includes('private'), false); assert.equal(error.detail.includes('private'), false); return true;
  });
  assert.equal(requests, 1);
});

test('actual room POST api marks non-JSON 2xx success unknown for scan and save', async () => {
  for (const path of ['/api/rooms/scan', '/api/rooms/save']) {
    const api = browserApi(async () => ({ ok: true, status: 200, json: async () => { throw new SyntaxError('invalid server document'); } }));
    await assert.rejects(api(path, { method: 'POST' }), unknownOutcome);
  }
});

test('actual room POST api marks interrupted body reads unknown', async () => {
  const success = browserApi(async () => ({ ok: true, status: 200, json: async () => { throw new TypeError('body stream lost'); } }));
  await assert.rejects(success('/api/rooms/save', { method: 'POST' }), unknownOutcome);
  const unreadableFailure = browserApi(async () => ({ ok: false, status: 500, text: async () => { throw new TypeError('body stream lost'); } }));
  await assert.rejects(unreadableFailure('/api/rooms/add', { method: 'POST' }), unknownOutcome);
});

test('actual room POST api preserves a structured rejection and its known persistence result', async () => {
  const body = { code: 'revision_conflict', committed: false, stage: 'prepare', message: 'Settings changed', operation_id: 'attempt-42', action: 'review_latest_settings' };
  const api = browserApi(async () => ({ ok: false, status: 409, text: async () => JSON.stringify(body) }));
  await assert.rejects(api('/api/rooms/save', { method: 'POST' }), (error) => {
    for (const [field, value] of Object.entries(body)) assert.equal(error[field], value);
    assert.equal(error.commit_outcome, undefined); return true;
  });
});

test('actual GET api failures and unrelated POST failures retain their original error', async () => {
  const cause = new TypeError('read-only connection failed'); const api = browserApi(async () => { throw cause; });
  await assert.rejects(api('/api/rooms'), (error) => error === cause && error.commit_outcome === undefined);
  await assert.rejects(api('/api/collect', { method: 'POST' }), (error) => error === cause && error.commit_outcome === undefined);
  assert.equal(cause.unreachable, true);
  const decode = new TypeError('invalid response');
  const invalidGet = browserApi(async () => ({ ok: true, status: 200, json: async () => { throw decode; } }));
  await assert.rejects(invalidGet('/api/rooms'), (error) => error === decode && !error.unreachable && error.commit_outcome === undefined);
});


test('actual room POST api treats readable unstructured 5xx as unknown but preserves authoritative failures', async () => {
  for (const text of ['<html>gateway error with private details</html>', JSON.stringify({ message: 'Gateway error' })]) {
    const api = browserApi(async () => ({ ok: false, status: 502, text: async () => text }));
    await assert.rejects(api('/api/rooms/save', { method: 'POST' }), (error) => {
      unknownOutcome(error); assert.equal(error.detail, 'Unstructured server error (502) (Error)');
      assert.equal(error.message.includes('private'), false); return true;
    });
  }
  const body = { code: 'persistence_failed', committed: false, message: 'No settings changed', stage: 'persist' };
  const api = browserApi(async () => ({ ok: false, status: 500, text: async () => JSON.stringify(body) }));
  await assert.rejects(api('/api/rooms/save', { method: 'POST' }), (error) => error.code === body.code && error.committed === false && error.commit_outcome === undefined);
});

test('stopping one room sends its saved settings only and keeps every other draft', () => {
  const state = new RoomState(); state.merge(payload([room('A', { priority: 'low', send_allowed: true }), room('B'), room('C', { managed: false })]));
  state.edit('A', 'priority', 'high'); state.edit('B', 'managed', false);
  const sent = state.stopSnapshot('A');
  assert.deepEqual(sent.body, { rooms: [{ name: 'A', managed: false, send_allowed: true, priority: 'low' }], revision: 'r1' });
  state.publish(payload([room('A', { priority: 'low', send_allowed: true, managed: false }), room('B'), room('C', { managed: false })], 'r2'), sent);
  assert.equal(state.confirmed.get('A').managed, false);
  assert.equal(state.drafts.get('A').priority.value, 'high'); assert.equal(state.drafts.get('B').managed.value, false);
  assert.equal(state.conflicts.size, 0);
  assert.equal(state.stopSnapshot('A'), null); assert.equal(state.stopSnapshot('C'), null); assert.equal(state.stopSnapshot('missing'), null);
});

test('stopping a room acknowledges its own unsaved off draft', () => {
  const state = new RoomState(); state.merge(payload([room('A')])); state.edit('A', 'managed', false);
  const sent = state.stopSnapshot('A');
  state.publish(payload([room('A', { managed: false })], 'r2'), sent);
  assert.equal(state.drafts.size, 0);
});

test('paging preserves drafts and registration results across refresh and excludes ambiguous targets', () => {
  const state = new RoomState();
  const rows = [room('First'), ...Array.from({length: 101}, (_, i) => room('Target ' + i, {
    managed: false, configured: false, discovered: true, ambiguous: i === 0
  }))];
  state.merge(payload(rows));
  state.edit('First', 'priority', 'high');
  state.result('First', { status: 'saved' });
  const page = (filter, scope, p) => RoomState.page(state.rows(), rows.map((_,i) => i), filter, scope, '', p);
  assert.deepEqual(page('', 'managed', 0).indices, [0]);
  assert.equal(page('target', 'all', 1).indices.length, 50);
  assert.deepEqual(page('target', 'all', 3).indices, [101]);
  state.merge(payload(rows, 'r2'));
  assert.equal(state.rows()[0].priority, 'high');
  assert.equal(state.results.get('First')[0].status, 'saved');
  assert.equal(state.renameTargets().length, 100);
});

test('managed page keeps an unsaved disable visible and a pending rename blocks further mutations', () => {
  const state = new RoomState();
  state.merge(payload([room('First')]));
  state.edit('First', 'managed', false);
  const visible = () => RoomState.page(state.rows(), [0], '', 'managed', '', 0, state.confirmed).indices;
  assert.deepEqual(visible(), [0]);
  state.merge(payload([room('First')]));
  assert.deepEqual(visible(), [0]);
  assert.equal(state.busy({rename_pending:true}).kind, 'rename recovery');
});

test('select-all reflects only selectable rooms on the current page after a render', () => {
  const rows = [room('One'), room('Two'), room('Three', { managed: false }), room('Four')];
  const selected = new Set(['Four']);
  const header = () => RoomState.pageSelection(rows, [0, 1, 2], selected);
  assert.equal(header().checked, false);
  selected.add('One');
  assert.equal(header().indeterminate, true);
  selected.add('Two');
  assert.deepEqual(header(), { checked: true, indeterminate: false, disabled: false });
  selected.delete('One');
  selected.delete('Two');
  assert.deepEqual(header(), { checked: false, indeterminate: false, disabled: false });
  assert.equal(RoomState.pageSelection(rows, [2], selected).disabled, true);
});

test('plain HTTP refusals keep the full api error below the appropriate guidance', async () => {
  const view = require('../src/static/dashboard.js');
  const rename = fs.readFileSync(require.resolve('../src/room_rename.rs'), 'utf8')
    .match(/pub const BLOCK: &str = "([^"]+)";/)[1];
  for (const [status, body, hint] of [
    [409, 'collection cycle in progress; try again after it finishes', /기다리세요/],
    [409, 'automation is busy; its owner is unknown', /기다리세요/],
    [409, 'registration operation room-123-4 is in progress; wait for it to finish', /기다리세요/],
    [409, rename, /재시작/],
    [400, 'no managed rooms', /관리/],
    [400, 'room "A" is not a managed room', /관리/],
    [500, 'cannot read files.json: Permission denied', /권한/],
    [500, 'cannot open the capture manifest: Permission denied', /권한/],
  ]) {
    const api = browserApi(async () => ({ ok: false, status, text: async () => body }));
    await assert.rejects(api(status === 500 ? '/api/files' : '/api/collect', { method: status === 500 ? 'GET' : 'POST' }), error => {
      const raw = status + ' ' + body;
      assert.equal(error.message, raw);
      const shown = view.diagnostic(error.message);
      assert.match(shown.split('\n')[0], hint);
      assert.ok(shown.endsWith('\n' + raw));
      return true;
    });
  }
  assert.match(view.diagnostic('401'), /토큰 파일 또는 ui[.]token/);
});

test('send test separates an HTTP refusal from a lost, unreadable or failed response', async () => {
  const { ko: K, causeText, diagnostic } = require('../src/static/dashboard.js');
  const out = {};
  let send;
  const button = { addEventListener: (_, listener) => { send = listener; }, disabled: false };
  const document = { getElementById: id => id === 'send-test' ? button : out };
  const source = (from, to) => appSource.slice(appSource.indexOf(from), appSource.indexOf(to));
  const context = vm.createContext({
    document, K, causeText, diagnostic, statusData: { paused: true }, URL,
    window: { location: { href: 'http://127.0.0.1:8787/', origin: 'http://127.0.0.1:8787' } },
    localStorage: { getItem: () => null, removeItem() {} }, refreshStatus() {},
  });
  vm.runInContext(apiSource + "\nauthToken = 'synthetic-token';" +
    source('function errorMessage(', 'function appendResult(') +
    source('// ---- send test', '// ---- queue'), context);
  let requests = 0;
  context.fetch = async () => { requests++; return { ok: true, json: async () => ({ ok: true }) }; };
  await send();
  assert.equal(requests, 0);
  assert.match(appSource, /getElementById\("send-test"\)\.disabled = !!s\.paused/);
  context.statusData.paused = false;
  for (const [response, expected] of [
    [{ status: 401, ok: false }, K.sendFailed],
    [{ status: 500, ok: false, text: async () => '' }, K.checkSend],
    [{ ok: true, json: async () => { throw new SyntaxError(); } }, K.checkSend],
    [{ ok: true, json: async () => ({}) }, K.checkSend],
    [null, K.checkSend],
  ]) {
    vm.runInContext("authToken = 'synthetic-token'", context);
    context.fetch = async () => { if (!response) throw new TypeError(); return response; };
    await send();
    assert.ok(out.textContent.startsWith(expected.trim()), out.textContent);
    if (response?.status === 401) assert.match(out.textContent, /토큰 파일 또는 ui[.]token/);
  }
});

// Exercise the real tab, scan, rename and permission handlers with synthetic
// responses. Skip the startup timer and the unrelated table rendering.
function roomPage() {
  const nodes = new Map();
  const get = id => {
    if (!nodes.has(id)) nodes.set(id, {
      textContent: '', dataset: {}, classList: { contains: () => false, add() {}, remove() {} },
      setAttribute() {}, addEventListener(type, fn) { this[type] = fn; },
      replaceChildren(...items) { this.textContent = items.join(''); }, add() {}, showModal() {},
    });
    return nodes.get(id);
  };
  const tab = get('tab');
  tab.dataset.tab = 'rooms';
  const page = vm.createContext({
    RoomState, DashboardView: require('../src/static/dashboard.js'), URL,
    document: { getElementById: get, querySelectorAll: selector => selector === '.tab' ? [tab] : [] },
    window: { location: { href: 'http://127.0.0.1:8787/', origin: 'http://127.0.0.1:8787' }, addEventListener() {} }, localStorage: { getItem: () => null, removeItem() {} }, Option: class {}, confirm: () => true,
  });
  vm.runInContext(appSource.slice(0, appSource.indexOf('\n// ---- token ----')), page);
  vm.runInContext("authToken = 'synthetic-token'", page);
  page.renderRooms = page.updateRoomActions = page.renderNights = page.renderRoomCounts =
    page.refreshFiles = page.renderEscalated = () => {};
  return { page, get };
}

test('the setup guide shows a collection block until status clears it', async () => {
  const { page, get } = roomPage();
  const status = { kakao: { ready: true, block: 'collection blocked' }, sync_root_writable: true };
  page.api = async () => status;
  await page.refreshStatus();
  assert.equal(get('guide-status').textContent, '수집 차단 / Blocked');
  status.kakao.block = null;
  await page.refreshStatus();
  assert.equal(get('guide-status').textContent, '실행 중 / Running');
});

test('a room-list read recovers without clearing a scan failure', async () => {
  const { page, get } = roomPage();
  const feedback = () => get('scan-error').textContent + get('rooms-updated').textContent;
  page.api = async () => { throw new Error('load refused'); };
  get('tab').click();
  await new Promise(resolve => setImmediate(resolve));
  assert.match(feedback(), /load refused/);
  page.api = async () => payload([]);
  await page.loadRooms();
  assert.doesNotMatch(feedback(), /load refused/);
  page.apiPost = async () => { throw new Error('scan refused'); };
  await page.runScan();
  await page.loadRooms();
  assert.match(feedback(), /scan refused/);
});

test('discard restores the saved permission in the rendered room rows', () => {
  const { page, get } = roomPage();
  page.mergeRooms(payload([room('A', { send_allowed: true })]));
  vm.runInContext("roomState.edit('A', 'send_allowed', false); roomsData = roomState.rows()", page);
  assert.equal(vm.runInContext('roomsData[0].send_allowed', page), false);
  get('discard-room-drafts').click();
  assert.equal(vm.runInContext('roomsData[0].send_allowed', page), true);
  assert.equal(vm.runInContext('roomState.drafts.size', page), 0);
});

test('the disabled file control has a keyboard-reachable saved state and reason for its room', () => {
  const { page } = roomPage();
  const data = filePayload(false, { files_enabled: false });
  page.mergeRooms(data);
  const node = () => ({ dataset: {}, setAttribute(name, value) { this[name] = value; } });
  const input = node(), note = node();
  const tr = { querySelector: selector => selector === "[data-k='files_allowed']" ? input : note };
  page.renderFilePermission(tr, data.rooms[0], 0);
  assert.equal(input.disabled, true);
  assert.equal(input['aria-describedby'], note.id);
  assert.equal(note.tabIndex, 0);
  assert.match(note['aria-label'], /^A .*파일 다운로드 허용.*차단.*전체 다운로드 꺼짐/);
});

test('the Rooms page only posts explicit file changes to save, with refresh and discard restoring consent', async () => {
  const { page, get } = roomPage();
  const posts = [];
  page.api = async () => filePayload(false);
  page.apiPost = async (url, body) => {
    posts.push({ url, body });
    return filePayload(true, { revision: 'r2' });
  };
  await page.loadRooms();
  vm.runInContext("roomState.edit('A', 'files_allowed', true)", page);
  assert.equal(posts.length, 0);
  await get('save-rooms').click();
  assert.deepEqual(posts.map(post => post.url), ['/api/rooms/save']);
  assert.equal(posts[0].body.rooms.length, 1);
  assert.equal(posts[0].body.rooms[0].files_allowed, true);
  assert.equal(posts[0].body.revision, 'r1');
  assert.equal(vm.runInContext('roomState.drafts.size', page), 0);
  vm.runInContext("roomState.edit('A', 'files_allowed', false); roomsData = roomState.rows()", page);
  get('discard-room-drafts').click();
  assert.equal(vm.runInContext('roomsData[0].files_allowed', page), true);
  await page.loadRooms();
  assert.equal(vm.runInContext('roomsData[0].files_allowed', page), false);
  assert.equal(posts.length, 1);
});

async function renameRefusal(detail, action) {
  const { page, get } = roomPage();
  page.refreshStatus = () => {};
  page.mergeRooms(payload([room('A'), room('B', { discovered: true, configured: false, managed: false })]));
  page.apiPost = async () => { throw Object.assign(new Error('Room rename refused'), { code: 'rename_refused', action, detail }); };
  page.chooseRename('A');
  get('rename-target').value = 'B';
  const dialog = get('rename-dialog');
  dialog.returnValue = 'rename';
  await dialog.onclose();
  return get('rooms-save-result').textContent;
}

test('refused rename keeps the specific relay reason below the guidance', async () => {
  const detail = 'The destination kind could not be verified';
  const text = await renameRefusal(detail);
  assert.match(text, /rename_refused.*이름/);
  assert.ok(text.endsWith('\nRoom rename refused\n' + detail), text);
});

test('a shared slug calls for one room scan and keeps the English refusal', async () => {
  const detail = 'Invalid or shared source slug';
  const text = await renameRefusal(detail, 'scan_room_list_then_retry');
  assert.match(text, /rename_refused.*목록 갱신.*다시 시도/);
  assert.match(text, /잘못.*중복/);
  assert.doesNotMatch(text, /새 이름과 대화방 유형|관리 목록을 복구/);
  assert.ok(text.endsWith('\nRoom rename refused\n' + detail), text);
});

test('permission card lists causes without pointing back to itself', () => {
  const { page, get } = roomPage();
  const detail = 'agent-kakao-driver is not granted Accessibility';
  const guard = 'chats-tab guard: execution error: System Events (-1743)';
  page.updateTccAlert({ kakao: { detail }, errors: [guard] });
  const text = get('tcc-alert-detail').textContent;
  assert.match(text, /손쉬운 사용/);
  assert.match(text, /자동화/);
  assert.doesNotMatch(text, /현황|안내/);
  for (const raw of [detail, guard]) assert.match(page.DashboardView.diagnostic(raw), /현황/);
});

test('KakaoTalk waits neutrally for its first check and reports subsequent probe results', async () => {
  const { page, get } = roomPage();
  const badge = get('kakao-state');
  async function probe(ready, detail = null) {
    page.api = async () => ({ kakao: { ready, detail, block: null } });
    await page.refreshStatus();
    assert.equal(get('error-tail').textContent, '');
  }
  await probe(null);
  assert.equal(badge.textContent, '확인 전');
  assert.equal(badge.className.trim(), 'badge');
  assert.equal(get('kakao-detail').textContent, '');
  await probe(false, 'KakaoTalk is locked');
  assert.match(badge.className, /bad/);
  assert.match(get('kakao-detail').textContent, /KakaoTalk is locked/);
  await probe(true);
  assert.match(badge.className, /ok/);
  await probe(null, 'running, no main window');
  assert.equal(badge.textContent, '확인 불가');
  assert.match(get('kakao-detail').textContent, /no main window/);
});

test('room list keeps the HTTP response and gives exactly one next step', async () => {
  const { page, get } = roomPage();
  for (const [status, body, hint] of [
    [500, '', /릴레이가 실행 중인지.*주소.*탭을 다시/],
    [404, '', /릴레이가 실행 중인지.*주소.*탭을 다시/],
    [401, '', /토큰 파일 또는 ui[.]token/],
    [500, 'permission denied', /저장/],
  ]) {
    vm.runInContext("authToken = 'synthetic-token'", page);
    page.fetch = async () => ({ ok: false, status, text: async () => body });
    get('tab').click();
    await new Promise(resolve => setImmediate(resolve));
    const shown = get('rooms-updated').textContent;
    assert.match(shown, hint);
    assert.ok(shown.includes(String(status) + (body ? ' ' + body : '')), String(status) + ' response text missing: ' + shown);
    if (status === 401 || body) assert.doesNotMatch(shown, /탭을 다시/);
  }
});
