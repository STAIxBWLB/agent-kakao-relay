const test = require('node:test');
const assert = require('node:assert/strict');
const View = require('../src/static/dashboard.js');

const count = (chat, fields = {}) => ({ chat, read: 30, new: 0, files: 0, files_failed: 0, files_awaiting: 0, error: null, truncated: false, ...fields });
const names = (rows) => rows.map((row) => row.chat);

test('blocked rooms come first, escalated ones on top, then news, then the rest', () => {
  const groups = View.rooms({
    room_counts: [count('A'), count('B', { new: 1 }), count('C', { error: 'x' }), count('D', { new: 5 }), count('E', { files_failed: 1 }), count('F')],
    room_blockers: [{ chat: 'C', count: 9, escalated: false, detail: 'x' }, { chat: 'G', count: 3, escalated: true, detail: 'y' }, { chat: null, count: 1 }],
  });
  assert.deepEqual(names(groups.blocked), ['G', 'C', 'E']);
  assert.equal(groups.blocked[0].tried, false);
  assert.deepEqual(names(groups.news), ['D', 'B']);
  assert.deepEqual(names(groups.unchanged), ['A', 'F']);
});

test('a room without new messages still counts as news for a file or a truncated read', () => {
  const groups = View.rooms({ room_counts: [count('A', { files: 1 }), count('B', { truncated: true })] });
  assert.deepEqual(names(groups.news), ['A', 'B']);
  assert.deepEqual(View.rooms({}), { blocked: [], news: [], unchanged: [] });
});

const night = (date, fields = {}) => ({ date, outcome: 'completed', finished_at: date + 'T04:31:00+09:00', rooms_read: 5, rooms_failed: 0, new_messages: 2, files_captured: 1, duration_seconds: 65, ...fields });

test('token guidance explains in-memory entry, reload and rejected credentials without echoing a token', () => {
  assert.match(View.ko.tokenHelp, /~\/.agent-kakao-relay\/ui[.]token/);
  assert.match(View.ko.tokenHelp, /ui[.]token/);
  assert.match(View.ko.tokenHelp, /메모리.*새로고침.*다시 입력/);
  assert.match(View.ko.tokenRequired, /자동 저장되지 않습니다/);
  assert.match(View.ko.tokenRejected, /다시 입력/);
  const refused = View.diagnostic('401');
  const denied = "chat 'Garden' is no longer in the enabled send_allowed allowlist; not sent";
  assert.equal(View.diagnostic(denied), View.ko.outboundDenied + '\n' + denied);
  assert.match(refused, /토큰 파일 또는 ui[.]token 설정/);
  assert.doesNotMatch(refused, /Bearer |[A-F0-9]{32,}/);
});

test('the summary falls back to the last night after a restart', () => {
  assert.equal(View.summary({ schedule: { mode: 'daily' }, last_cycle_summary: null, nights: [] }), null);
  const last = View.summary({ schedule: { mode: 'daily' }, last_cycle_summary: null, nights: [night('2026-12-22'), night('2026-12-23', { rooms_failed: 1 })] });
  assert.equal(last.at, '2026-12-23T04:31:00+09:00');
  assert.equal(last.duration, '1분 5초');
  assert.equal(last.bad, true);
  const cycle = { outcome: 'completed', rooms_read: 3, rooms_failed: 0, rooms_truncated: 1, duration_seconds: 9, finished_at: 't', kind: 'manual' };
  const shown = View.summary({ schedule: { mode: 'daily' }, last_cycle_summary: cycle, last_cycle_new_messages: 4, last_cycle_files: 2, nights: [night('2026-12-22')] });
  assert.deepEqual([shown.read, shown.messages, shown.files, shown.bad], [3, 4, 2, false]);
});

test('the nightly peak survives a clean retry, a block and a restart, separate from the live count', () => {
  const recorded = night('2026-12-23', { outcome: 'blocked', peak_rooms_truncated: 1 });
  const cycle = { ...night(recorded.date), kind: 'scheduled', rooms_truncated: 0, finished_at: '2026-12-23T04:25:00+09:00' };
  for (const mode of ['daily', 'legacy_interval']) {
    const summary = last_cycle_summary => View.summary({ schedule: { mode }, nights: [recorded], last_cycle_summary });
    const live = summary(cycle);
    assert.deepEqual([live.truncated, live.peakTruncated, live.missed.outcome], [0, 1, 'blocked']);
    const restarted = summary(null);
    assert.deepEqual([restarted.truncated, restarted.peakTruncated, restarted.result], [null, 1, 'blocked']);
    const manual = summary({ ...cycle, kind: 'manual', rooms_truncated: 2 });
    assert.deepEqual([manual.truncated, manual.peakTruncated], [2, null]);
    assert.equal(summary({ ...cycle, finished_at: '2026-12-23T05:00:00+09:00' }).peakTruncated, null);
  }
  assert.match(View.ko.peakTruncated(1), /일부만 읽은 방.*회차당 최대 1개/);
  assert.match(View.ko.coverageHelp, /이전 메시지.*누락.*카카오톡.*비교/);
});

test('old and unattempted nights have no peak and a measured zero stays visible', () => {
  const recorded = [
    night('2026-12-20'),
    night('2026-12-21', { outcome: 'blocked', rooms_read: 0 }),
    night('2026-12-22', { peak_rooms_truncated: 0 }),
    night('2026-12-23', { outcome: 'paused', peak_rooms_truncated: 2 }),
  ];
  const strip = View.nights(recorded, Date.parse(recorded.at(-1).finished_at));
  assert.deepEqual(strip.map(day => day.peakTruncated), [null, null, 0, 2]);
  assert.deepEqual(recorded.map(entry => View.summary({ nights: [entry] }).peakTruncated), [null, null, 0, 2]);
  assert.equal(strip.at(-1).state, 'paused');
  assert.equal(View.ko.partialCount(2), '일부 2');
  assert.match(View.ko.partialLegend, /회차.*방 수.*최댓값/);
});

test('the strip shows 14 KST dates, a missed night as a gap, and not a night that is still ahead', () => {
  const all = Array.from({ length: 15 }, (_, i) => night('2025-12-' + String(9 + i).padStart(2, '0')));
  // 01:00 KST on the 24th is still the 23rd in UTC.
  const now = Date.parse('2025-12-24T01:00:00+09:00');
  let strip = View.nights(all, now);
  assert.equal(strip.length, 14);
  assert.equal(strip.at(-1).date, '2025-12-23');
  strip = View.nights([night('2025-12-20', { outcome: 'blocked' }), night('2025-12-22', { rooms_failed: 1 }), night('2025-12-24')], now);
  assert.deepEqual(strip.map((day) => day.state), ['blocked', 'none', 'failed', 'none', 'ok']);
  assert.deepEqual(View.nights([], now), []);
});

test('a room turned off since its failure is not listed, tried or not', () => {
  const blocker = (chat, managed) => ({ chat, count: 2, escalated: false, detail: 'x', managed });
  const groups = View.rooms({
    room_counts: [count('Off', { error: 'x' }), count('On', { error: 'x' })],
    room_blockers: [blocker('Off', false), blocker('On', true), blocker('Off untried', false), blocker('On untried', true)],
  });
  assert.deepEqual(names(groups.blocked), ['On', 'On untried']);
  assert.deepEqual([groups.news, groups.unchanged], [[], []]);
});

test('the empty text claims no unread rooms after a cycle has read some', () => {
  assert.match(View.emptyText({ last_cycle_summary: null }, 0), /아직 읽은 방/);
  assert.match(View.emptyText({ last_cycle_summary: { rooms_read: 40 } }, 0), /현재 또는 최근/);
  assert.match(View.emptyText({ last_cycle_summary: null }, 3), /새 소식/);
});

test('a room waiting for a Save answer stays a room to act on in later cycles', () => {
  const waiting = (room, awaiting) => ({ room, name: 'a.zip', awaiting, pressed_at: 't' });
  const status = {
    room_counts: [count('Quiet'), count('Asked'), count('Off', { error: 'old' })],
    room_blockers: [{ chat: 'Off', count: 1, escalated: false, detail: 'old', managed: false }],
    files_awaiting_confirmation: [waiting('Asked', 'confirmation'), waiting('Asked', 'press-result-unknown'), waiting('Off', 'confirmation'), waiting('Not read', 'confirmation')],
  };
  const groups = View.rooms(status);
  assert.deepEqual(names(groups.blocked), ['Asked', 'Off', 'Not read']);
  assert.deepEqual(names(groups.unchanged), ['Quiet']);
  assert.match(groups.blocked[0].problem, /카카오톡.*파일 2개/);
  assert.doesNotMatch(groups.blocked[1].problem, /old/);
  assert.equal(groups.blocked[2].tried, false);
  // Answered, the room is quiet again.
  assert.deepEqual(View.rooms({ ...status, files_awaiting_confirmation: [] }).blocked, []);
});

test('a newer night that did not complete is not hidden by the older green summary', () => {
  const cycle = { outcome: 'completed', rooms_read: 3, rooms_failed: 0, rooms_truncated: 0, duration_seconds: 9, finished_at: '2026-12-23T04:31:00+09:00', kind: 'scheduled' };
  const missed = (nights) => View.summary({ schedule: { mode: 'daily' }, last_cycle_summary: cycle, nights }).missed;
  assert.equal(missed([night('2026-12-23')]), null);
  assert.equal(missed([night('2026-12-22', { outcome: 'blocked' })]), null);
  assert.deepEqual(missed([night('2026-12-23'), night('2026-12-24', { outcome: 'blocked' })]), { outcome: 'blocked', at: '2026-12-24T04:31:00+09:00' });
});

test('a history that cannot be read is not shown as an empty one', () => {
  assert.equal(View.nightsEmptyText({ nights: [], nights_error: null }), '아직 예약 수집 기록이 없습니다.');
  assert.match(View.nightsEmptyText({ nights: [], nights_error: 'cannot read x' }), /상태 폴더의 읽기 권한/);
});

test('a retry shows the entire scheduled night both before and after restart', () => {
  const recorded = night('2026-12-23', { new_messages: 10, files_captured: 3, duration_seconds: 130 });
  const cycle = { kind: 'scheduled', outcome: 'completed', finished_at: recorded.finished_at, duration_seconds: 8 };
  const summary = last_cycle_summary => View.summary({ schedule: { mode: 'daily' }, nights: [recorded], last_cycle_summary,
    last_cycle_new_messages: 0, last_cycle_files: 0 });
  for (const s of [summary(cycle), summary(null)]) {
    assert.deepEqual([s.messages, s.files, s.duration], [10, 3, '2분 10초']);
  }
  assert.equal(summary({ ...cycle, kind: 'manual' }).messages, 0);
  // A cycle spanning midnight is recorded on the date it started.
  recorded.finished_at = '2026-12-24T00:00:05+09:00';
  assert.equal(summary({ ...cycle, finished_at: recorded.finished_at }).messages, 10);
  assert.equal(summary({ ...cycle, finished_at: '2026-12-24T00:01:05+09:00' }).messages, 0);
});

test('the relay zone controls calendar labels, midnight retries and DST strips', () => {
  const zone = 'America/New_York';
  const now = Date.parse('2026-03-09T04:15:00Z');
  assert.equal(View.shortTime('2026-03-08T06:59:00Z', now, zone), '03-08 01:59');
  assert.equal(View.shortTime('2026-03-08T07:00:00Z', now, zone), '03-08 03:00');
  assert.equal(View.shortTime('2026-03-09T04:15:00Z', now, zone), '03-09 00:15');
  assert.equal(View.shortTime('2025-12-31', Date.parse('2026-01-01T01:00:00Z'), zone), '12-31');
  const finished_at = '2026-03-09T00:01:00-04:00';
  const recorded = night('2026-03-08', { finished_at, new_messages: 7 });
  const summary = View.summary({ schedule: { mode: 'daily', timezone: zone }, nights: [recorded],
    last_cycle_summary: { kind: 'scheduled', finished_at, duration_seconds: 120 } });
  assert.equal(summary.messages, 7);
  const labels = (start, at) => View.nights([night(start)], at, zone).map(row => row.date);
  assert.deepEqual(labels('2026-03-07', now), ['2026-03-07', '2026-03-08']);
  assert.deepEqual(labels('2026-10-31', Date.parse('2026-11-02T05:01:00Z')), ['2026-10-31', '2026-11-01']);
});

test('KST dates are independent of the browser time zone', () => {
  assert.equal(View.shortTime('2026-12-22T18:53:19Z'), '12-23 03:53');
  assert.equal(View.shortTime('2026-12-23T03:53:19+09:00'), '12-23 03:53');
  assert.equal(View.shortTime('2026-12-23', Date.parse('2026-12-23T00:00:00Z')), '12-23');
  assert.equal(View.shortTime(null), '');
});

test('each relay blocker retains its code and explains the next step in Korean', () => {
  const source = require('node:fs').readFileSync(require.resolve('../src/kakao.rs'), 'utf8');
  const variants = source.split('pub enum BlockerCause {')[1].split('}')[0];
  const codes = [...variants.matchAll(/^ +([A-Z][a-zA-Z]+),/gm)].map(([, variant]) =>
    variant.replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase());
  assert.ok(codes.includes('search_miss'));
  for (const code of codes) {
    assert.ok(View.causeText(code).startsWith(code));
    assert.match(View.causeText(code), /[가-힣]/);
  }
  assert.match(View.diagnostic('[SEARCH_MISS] no matching row'), /^SEARCH_MISS .*이름/);
  assert.equal(View.causeText('FUTURE_CODE'), 'FUTURE_CODE');
  assert.equal(View.diagnostic('[FUTURE_CODE] technical detail'), '[FUTURE_CODE] technical detail');
  assert.match(View.causeText('rename_pending'), /재시작/);
  const photoReview = 'Photo review pending. Room input and queued sends are held.';
  for (const code of ['photo_review_required', 'review_photo_pending', undefined]) {
    const shown = View.diagnostic(photoReview, code);
    assert.match(shown, /메뉴.*다운로드 폴더.*state\/photo-pending\.json/);
    assert.ok(shown.endsWith('\n' + photoReview));
  }
  const raw = 'cannot verify existing message: another message occupies the same path';
  const storage = View.diagnostic(raw, 'message_storage_failed');
  assert.match(storage, /저장.*권한.*공간/);
  assert.ok(storage.endsWith('\n' + raw));
});

test('page labels and scripted copy all have catalog entries', () => {
  const read = file => require('node:fs').readFileSync(require.resolve('../src/static/' + file), 'utf8');
  for (const [, key] of read('index.html').matchAll(/data-(?:i18n|aria-label|placeholder|title)="(\w+)"/g)) {
    assert.equal(typeof View.ko[key], 'string', key);
  }
  for (const [, key] of read('app.js').matchAll(/\bK\.(\w+)/g)) assert.ok(Object.hasOwn(View.ko, key), key);
});

test('diagnostics preserve the entire line and do not classify a room title', () => {
  const prefix = '2026-12-23T04:31:00+09:00 read failed for [AI] SAMPLE_ROOM: ';
  const line = prefix + 'agent-kakao-driver read: [SEARCH_MISS] no match';
  assert.match(View.diagnostic(line), /^SEARCH_MISS .*이름/);
  assert.match(View.diagnostic(prefix + 'driver refused: [SEARCH_MISS] no match'), /^SEARCH_MISS .*이름/);
  assert.equal(View.diagnostic('read failed for [SEARCH_MISS] Sample: no match'), 'read failed for [SEARCH_MISS] Sample: no match');
  assert.ok(View.diagnostic(line).endsWith('\n' + line));
  for (const raw of [prefix + 'no match', prefix + '[OTHER] detail', 'unrecognised error']) {
    assert.equal(View.diagnostic(raw), raw);
  }
  const wrong = 'the driver opened "A" instead of "B"';
  assert.ok(View.diagnostic(wrong).endsWith(wrong));
  const files = 'files Busy Bees: 3 file(s) failed to capture';
  assert.ok(View.diagnostic(files).endsWith(files));
  assert.doesNotMatch(View.diagnostic(files), /작업이 진행/);
  const focused = '[NOT_FRONTMOST] focused: Sample';
  assert.ok(View.diagnostic(focused).endsWith(focused));
  for (const value of [null, undefined, '']) assert.equal(View.diagnostic(value), '');
});

test('send test and permission edits give different next steps', () => {
  const raw = 'send test blocked: send.enabled is false';
  assert.match(View.diagnostic(raw), /config[.]yaml.*send[.]enabled.*true/);
  assert.ok(View.diagnostic(raw).endsWith(raw));
  assert.match(View.causeText('sending_disabled'), /기존 전송 권한/);
});

test('legacy intervals report just the collecting cycle and partial nights stay completed', () => {
  const recorded = night('2026-12-23', { rooms_failed: 1 });
  const summary = View.summary({ schedule: { mode: 'legacy_interval' }, nights: [recorded],
    last_cycle_summary: { ...recorded, kind: 'scheduled', duration_seconds: 6 },
    last_cycle_new_messages: 1, last_cycle_files: 0 });
  assert.deepEqual([summary.messages, summary.files, summary.duration], [1, 0, '0분 6초']);
  for (const mode of ['legacy_interval', undefined]) {
    const restart = View.summary({ schedule: { mode }, nights: [recorded] });
    assert.equal(restart.result, 'completed');
    assert.equal(restart.at, recorded.finished_at);
    assert.match(View.ko.totals(restart), /읽은 방 5개 · 실패 1개/);
    assert.doesNotMatch(View.ko.totals(restart), /undefined|새 메시지|파일|분/);
    assert.equal(restart.messages, undefined);
    assert.equal(restart.files, undefined);
    assert.equal(restart.duration, undefined);
  }
  assert.match(View.resultLabel(summary.result, summary.failed), /완료.*실패/);
  assert.equal(View.resultLabel('completed', 0), '완료');
  assert.equal(View.resultLabel('blocked', 1), '차단됨');
  assert.equal(View.label('failed'), '실패');
});

test('a blocked interval after a successful read stays visible through restart', () => {
  const blocked = night('2026-12-23', { outcome: 'blocked', new_messages: 99 });
  const status = { schedule: { mode: 'legacy_interval' }, nights: [blocked],
    last_cycle_new_messages: 3, last_cycle_files: 0,
    last_cycle_summary: { ...blocked, outcome: 'completed', kind: 'scheduled',
      duration_seconds: 8, finished_at: '2026-12-23T04:11:00+09:00' } };
  const current = View.summary(status);
  assert.deepEqual(current.missed, { outcome: 'blocked', at: blocked.finished_at });
  assert.equal(current.messages, 3);
  assert.equal(current.duration, '0분 8초');
  const restarted = View.summary({ ...status, last_cycle_summary: null });
  assert.equal(restarted.bad, true);
  assert.equal(restarted.result, 'blocked');
  assert.equal(restarted.at, blocked.finished_at);
  assert.equal(restarted.messages, undefined);
});

const windowSource = require('node:fs').readFileSync(require.resolve('../src/kakao_window.rs'), 'utf8');

test('guard dialogs take precedence over generic chat and permission hints', () => {
  const [, dialog] = windowSource.match(/pub const DIALOG_OPEN: &str = "([^"]+)";/);
  const line = 'chats-tab guard: 1:2: execution error: ' + dialog + ' (-2700)';
  const hint = View.diagnostic(line);
  assert.match(hint, /^DIALOG_OPEN .*대화상자.*닫/);
  assert.ok(hint.endsWith(line));
});

for (const [name, hint] of [
  ['READ_FAILED', /드라이버.*손쉬운 사용 권한/],
  ['INVALID_REPLY', /릴레이.*드라이버.*함께 업데이트/],
  ['OPEN_CHAT', /카카오톡에서 채팅.*선택/],
  ['UNKNOWN_TAB', /카카오톡에서 채팅.*선택.*버전.*지원/],
  ['OTHER_TAB', /카카오톡에서 채팅.*선택/],
  ['PRESS_FAILED', /카카오톡에서 채팅.*선택/],
]) {
  test('tab diagnostic preserves the original message and explains ' + name, () => {
    const [, message] = windowSource.match(new RegExp('const ' + name + ': &str =\\s*"([^"]+)";'));
    for (const raw of [message, '503 ' + message]) {
      const shown = View.diagnostic(raw);
      assert.match(shown.split('\n')[0], hint);
      assert.ok(!shown.includes(View.ko.storage));
      assert.ok(shown.endsWith('\n' + raw));
    }
  });
}

test('storage diagnostics keep their hint even for similar file names', () => {
  for (const raw of ['Cannot read the KakaoTalk tab settings file.', 'Cannot read the KakaoTalk tab.json',
    'cannot persist state', 'permission denied']) {
    assert.equal(View.diagnostic(raw), View.ko.storage + '\n' + raw);
  }
  const raw = 'read failed for OpenChat is selected. Sample: no match';
  assert.equal(View.diagnostic(raw), raw);
});

test('an older history entry cannot replace a newer completed cycle with blocked totals', () => {
  const previous = night('2026-12-23', { finished_at: '2026-12-23T03:00:00+09:00',
    outcome: 'blocked', new_messages: 0, files_captured: 0 });
  const cycle = { ...night(previous.date), kind: 'scheduled', duration_seconds: 18 };
  const shown = View.summary({ schedule: { mode: 'daily' }, nights: [previous],
    last_cycle_summary: cycle, last_cycle_new_messages: 9, last_cycle_files: 4 });
  assert.deepEqual([shown.result, shown.messages, shown.files, shown.duration], ['completed', 9, 4, '0분 18초']);
});

test('queue and permission hints work outside the dashboard and retain the raw error', () => {
  for (const [raw, hint] of [
    ['send failed: driver refused: agent-kakao-driver send: [SEARCH_MISS] no match', /이름/],
    ['agent-kakao-driver is not granted Accessibility', /현황/],
    ['maru-kakao-driver is not granted Accessibility', /현황/],
    ['chats-tab guard: execution error: System Events (-1743)', /현황/],
    ['cannot open the capture manifest: Permission denied', /권한/],
  ]) {
    const shown = View.diagnostic(raw);
    assert.match(shown.split('\n')[0], hint);
    assert.ok(shown.endsWith('\n' + raw));
  }
});

test('a later blocked night leaves the previous daily retry totals intact', () => {
  const collected = night('2026-12-23', { new_messages: 10, files_captured: 3, duration_seconds: 130 });
  const blocked = night('2026-12-24', { outcome: 'blocked', new_messages: 0, files_captured: 0 });
  const shown = View.summary({ schedule: { mode: 'daily' }, nights: [collected, blocked],
    last_cycle_summary: { ...collected, kind: 'scheduled', duration_seconds: 8 },
    last_cycle_new_messages: 0, last_cycle_files: 0 });
  assert.deepEqual(shown.missed, { outcome: 'blocked', at: blocked.finished_at });
  assert.deepEqual([shown.messages, shown.files, shown.duration], [10, 3, '2분 10초']);
});

test('source builds explain driver location and permission renewal', () => {
  assert.match(View.ko.signing, /릴레이 옆의 agent-kakao-driver/);
  assert.match(View.ko.signing, /권한을 다시 허용/);
});

test('missing driver guidance calls for installation, not an Accessibility grant', () => {
  const raw = 'agent-kakao-driver not installed';
  for (const shown of [View.diagnostic(raw), View.causeText('driver_unavailable')]) {
    assert.ok(shown.includes('helpers/agent-kakao-driver/build.sh --no-install'));
    assert.ok(shown.includes('helpers/agent-kakao-driver/target/agent-kakao-driver'));
    assert.match(shown, /실행 파일 옆/);
    assert.doesNotMatch(shown, /손쉬운 사용/);
  }
  assert.ok(View.diagnostic(raw).endsWith('\n' + raw));
});

test('completed collection distinguishes no successful read from partial failure', () => {
  assert.match(View.resultLabel('completed', 3, 0), /전체 실패/);
  assert.match(View.resultLabel('completed', 3, 1), /일부 실패/);
  assert.equal(View.resultLabel('completed', 0, 0), '완료');
  assert.equal(View.resultLabel('blocked', 3, 0), '차단됨');
});

test('manual feedback follows the acknowledged operation through all outcomes', () => {
  const base = { id: 'op', selected: 2, attempted: 0, failed: 0 };
  const active = state => View.manualNote('op', { manual_active: { ...base, state } });
  assert.match(active('queued'), /대기 중.*선택 2개/);
  assert.match(active('running'), /수집 중.*시도 0개/);
  const result = data => View.manualNote('op', {
    last_manual: { ...base, cycle_id: 'run', ...data },
    schedule: { running: true }, cycle_kind: 'scheduled', errors: ['unrelated'],
    last_cycle_summary: { outcome: 'completed' },
  });
  const failed = result({ state: 'failed_to_start', cycle_id: null, error: 'synthetic failure' });
  assert.match(failed, /시작 실패.*시도 0개.*\n.*확인.*\nsynthetic failure$/);
  assert.match(result({ state: 'blocked' }), /차단됨.*시도 0개/);
  assert.match(result({ state: 'partial', attempted: 2, failed: 1 }), /일부 실패.*시도 2개.*실패 1개/);
  assert.match(result({ state: 'completed', attempted: 2 }), /수동 수집 완료/);
  assert.equal(result({ state: 'completed', attempted: 2, id: 'other' }), View.ko.manualUnavailable);
  assert.equal(result({ state: 'completed', attempted: 0 }), View.ko.manualUnavailable);
  assert.equal(View.manualResponse({ queued: true, rooms: ['A'] }).message, View.ko.manualUnknown);
});

test('manual collection ignores late status and never resubmits after lost evidence', async () => {
  const vm = require('node:vm');
  const source = require('node:fs').readFileSync(require.resolve('../src/static/app.js'), 'utf8');
  const note = {};
  const node = { addEventListener() {}, setAttribute() {}, replaceChildren() {}, classList: { contains: () => false } };
  const page = vm.createContext({
    RoomState: require('../src/static/room-state.js'), DashboardView: View, URL,
    document: { querySelectorAll: () => [], getElementById: id => id === 'collect-note' ? note : node },
    window: { location: new URL('http://127.0.0.1/'), addEventListener() {} },
  });
  vm.runInContext(source.slice(0, source.indexOf('\n// ---- token ----')), page);
  vm.runInContext("authToken = 'synthetic-token'", page);
  page.tickCountdown = page.updateTccAlert = page.renderSummary = page.renderNights =
    page.renderRoomCounts = page.refreshFiles = page.renderEscalated = () => {};
  page.updateRoomActions = page.updateCollectUi;
  let posts = 0;
  const idle = { kakao: {}, schedule: { running: false } };
  const queued = { ...idle, manual_pending: true, manual_active: { id: 'op', state: 'queued', selected: 1 } };
  let status = queued;
  page.fetch = async (url, options) => {
    if (options.method === 'POST') {
      posts++;
      if (posts === 2) throw new TypeError('lost response');
      if (posts === 3) return { ok: false, status: 409, text: async () => 'automation is busy' };
      return { ok: true, json: async () => ({ queued: true, rooms: ['A'], operation_id: 'op' }) };
    }
    const reply = status;
    return { ok: true, json: () => reply };
  };
  await page.runCollect(['A']);
  assert.match(note.textContent, /수동 수집 대기/);
  let release;
  status = new Promise(resolve => { release = resolve; });
  const late = page.refreshStatus();
  status = { ...idle, last_manual: { id: 'op', state: 'failed_to_start', selected: 1, attempted: 0, failed: 0 } };
  await page.refreshStatus();
  release(queued);
  await late;
  assert.match(note.textContent, /시작 실패.*시도 0개/);
  status = idle;
  await page.refreshStatus();
  assert.equal(note.textContent, View.ko.manualUnavailable);
  assert.equal(posts, 1);
  status = { ...idle, last_manual: { id: 'op', state: 'completed', selected: 1, attempted: 1, failed: 0, cycle_id: 'c' } };
  await page.runCollect(['A']);
  await page.refreshStatus();
  assert.match(note.textContent, /접수 여부를 확인할 수 없습니다/);
  assert.equal(posts, 2);
  await page.runCollect(['A']);
  assert.match(note.textContent, /거절됐습니다/);
  assert.equal(posts, 3);
});

test('last activity keeps the year outside the current KST year', () => {
  const midnight = Date.parse('2026-12-31T15:00:00Z');
  assert.equal(View.shortTime('2026-12-20', midnight - 1), '12-20');
  assert.equal(View.shortTime('2026-12-20', midnight), '2026-12-20');
  assert.equal(View.shortTime('2027-12-20', midnight), '12-20');
  assert.equal(View.shortTime('2027-12-20', midnight - 1), '2027-12-20');
});

test('the READMEs use no retired room labels', () => {
  const read = file => require('node:fs').readFileSync(require.resolve('../' + file), 'utf8');
  const readme = read('README.md');
  for (const doc of [readme, read('README.ko.md')]) assert.doesNotMatch(doc, /as Rooms\.|Rooms scan/);
  // Any bold Korean in the English README must be a dashboard label (it has none
  // now). In README.ko.md bold is plain emphasis, so only the check above applies.
  for (const [, label] of readme.matchAll(/\*\*([^*\n]*[가-힣][^*\n]*)\*\*/g)) {
    assert.ok(Object.values(View.ko).includes(label), label);
  }
});

test('only a validated receipt can show success and uncertain delivery keeps the raw reason', () => {
  const sent_at = '2026-05-01T09:00:00+09:00';
  const success = { ok: true, error: null, sent_at };
  const row = (receipt_state, result) => View.receipt({ receipt_state, result });
  assert.equal(row('success', success).label, View.ko.successful);
  for (const result of [
    { ok: 'false' }, { ok: true }, { ...success, ok: 'true' }, { ok: true, sent_at },
    { ...success, sent_at: 'invalid' }, { ...success, error: 'contradiction' }, null,
  ]) assert.equal(row('success', result).label, '결과 확인 불가');
  for (const state of ['unavailable', undefined]) assert.notEqual(row(state, success).label, View.ko.successful);
  assert.equal(row('failure', { ok: false, error: 'refused', sent_at }).label, View.ko.failed);
  for (const error of ['[SEND_UNVERIFIED] sample', 'the relay stopped in the middle of this send: sample']) {
    const view = row('unverified', { ok: false, error, sent_at });
    assert.equal(view.label, '전송 여부 불명');
    assert.match(view.detail, /대화방을 확인/);
    assert.ok(view.detail.endsWith(error));
  }
  assert.equal(new Set(['empty', 'ok', 'partial', 'unavailable'].map(View.queueNotice)).size, 4);
  assert.match(View.diagnostic('Cannot read rooms/rooms.json (test).'), /복구/);
});

test('the outbox table keeps good rows alongside damaged entries and clears stale success', async () => {
  const source = require('node:fs').readFileSync(require.resolve('../src/static/app.js'), 'utf8');
  const table = () => ({ rows: [], replaceChildren() { this.rows = []; }, appendChild(row) { this.rows.push(row.cells); } });
  const done = table(), pending = table(), notices = {};
  const page = {
    DashboardView: View, K: View.ko, badge() {}, labelCells() {},
    document: {
      querySelector: selector => selector.startsWith('#done') ? done : pending,
      getElementById: id => notices[id] ??= {},
      createElement: () => ({ cells: [{}, {}, {}, {}] }),
    },
    api: async () => ({
      pending_state: 'partial', done_state: 'partial',
      pending: [{ request: { text: { toString: 1 } } }, { request: { text: 'ready' } }],
      done: [
        { result: { ok: 'false' } }, { result: { ok: true } }, { receipt_state: 'unavailable' },
        { receipt_state: 'success', result: { ok: true, error: null, sent_at: '2026-05-01T00:00:00Z' } },
      ],
    }),
  };
  require('node:vm').runInNewContext(source.slice(source.indexOf('async function loadQueue'), source.indexOf('// ---- token ----')), page);
  await page.loadQueue();
  assert.equal(pending.rows[1][2].textContent, 'ready');
  assert.deepEqual(done.rows.map(row => row[2].textContent), ['결과 확인 불가', '결과 확인 불가', '결과 확인 불가', View.ko.successful]);
  assert.match(notices['done-state'].textContent, /일부/);
  page.api = async () => ({ pending_state: 'empty', done_state: 'unavailable' });
  await page.loadQueue();
  assert.equal(done.rows.length, 0);
  assert.match(notices['done-state'].textContent, /확인할 수 없/);
  assert.match(notices['pending-state'].textContent, /비어/);
});
