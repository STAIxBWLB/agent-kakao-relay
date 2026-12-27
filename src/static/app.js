/* agent-kakao-relay dashboard */
"use strict";
const { ko: K, label, resultLabel, causeText, diagnostic, shortTime } = DashboardView;
for (const el of document.querySelectorAll("[data-i18n]")) el.textContent = K[el.dataset.i18n];
for (const attr of ["aria-label", "placeholder", "title"]) {
  for (const el of document.querySelectorAll("[data-" + attr + "]")) {
    el.setAttribute(attr, K[el.getAttribute("data-" + attr)]);
  }
}

function time(value) {
  const node = element("time", shortTime(value, Date.now(), statusData?.schedule?.timezone));
  node.title = value || "";
  return node;
}

let statusData = null;
let roomsData = [];
const roomState = new RoomState();
let roomsUpdatedAt = null;
let lastActivitySort = "none"; // none | desc | asc
const selectedRooms = new Set();
let collectRequest = null;
let registrationInputVersion = 0;
document.getElementById("room-add-name").addEventListener("input", () => { registrationInputVersion++; });

const tokenInput = document.getElementById("token");
const tokenStatus = document.getElementById("token-status");
let authToken = null;
let authGeneration = 0;

function initializeAuthentication() {
  authToken = null;
  authGeneration++;
  tokenInput.value = "";
  tokenStatus.textContent = K.tokenRequired;
  try { localStorage.removeItem("kakaoRelayToken"); } catch (_) {}
}

function applyAuthentication() {
  const supplied = tokenInput.value;
  tokenInput.value = "";
  if (!supplied) {
    clearAuthentication(K.tokenRequired);
    return false;
  }
  authToken = supplied;
  authGeneration++;
  tokenStatus.textContent = K.tokenApplied;
  refreshStatus();
  return true;
}

function clearAuthentication(message) {
  authToken = null;
  authGeneration++;
  tokenInput.value = "";
  tokenStatus.textContent = message;
}

async function api(path, opts) {
  if (!authToken) throw Object.assign(new Error("401"), { httpStatus: 401 });
  const requestToken = authToken;
  const requestGeneration = authGeneration;
  let requestUrl;
  try { requestUrl = new URL(path, window.location.href); }
  catch (_) { throw new Error(K.sameOriginApi); }
  if (requestUrl.origin !== window.location.origin || !requestUrl.pathname.startsWith("/api/")) {
    throw new Error(K.sameOriginApi);
  }
  opts = Object.assign({}, opts || {});
  opts.headers = Object.assign({}, opts.headers || {}, { "Authorization": "Bearer " + requestToken });
  opts.redirect = "error";
  opts.credentials = "omit";
  const roomMutation = opts.method === 'POST' && /^\/api\/rooms\/(add|scan|save|rename)$/.test(path);
  function responseFailure(cause, stage) {
    if (!roomMutation) return cause;
    const error = new Error('The room operation response was lost or unreadable. Its persistence outcome is unknown.');
    const causeName = ['TypeError', 'SyntaxError', 'AbortError', 'Error'].includes(cause && cause.name) ? cause.name : 'Error';
    Object.assign(error, {
      code: 'mutation_outcome_unknown', commit_outcome: 'unknown', stage: 'response', committed: false,
      action: 'review_current_settings', detail: stage + ' (' + causeName + ')'
    });
    return error;
  }
  let res;
  try { res = await fetch(requestUrl.href, opts); }
  catch (cause) {
    const error = responseFailure(cause, 'Request transport failed');
    if (cause?.name === 'TypeError') error.unreachable = true;
    throw error;
  }
  if (res.status === 401) {
    // The relay checks the token before dispatching to any handler.
    if (authGeneration === requestGeneration) clearAuthentication(K.tokenRejected);
    throw Object.assign(new Error('401'), { httpStatus: res.status });
  }
  if (!res.ok) {
    let text;
    try { text = await res.text(); }
    catch (cause) { throw responseFailure(cause, 'Error response body could not be read'); }
    let detail;
    try { detail = JSON.parse(text); } catch (_) { /* legacy text response */ }
    const knownOutcome = detail && (typeof detail.committed === 'boolean' || detail.commit_outcome === 'unknown');
    if (roomMutation && res.status >= 500 && !knownOutcome) {
      throw responseFailure(new Error(), 'Unstructured server error (' + res.status + ')');
    }
    const error = new Error(detail && detail.message || res.status + ' ' + text);
    if (detail) Object.assign(error, detail);
    if (path === "/api/collect") error.httpStatus = res.status;
    throw error;
  }
  try { return await res.json(); }
  catch (cause) { throw responseFailure(cause, 'Successful response body could not be decoded'); }
}

async function apiPost(path, body) {
  return api(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: body === undefined ? "{}" : JSON.stringify(body),
  });
}

// ---- tabs ----
// Keep list read failures separate from scan feedback. An accepted read
// replaces this status with the latest timestamp.
const listStatus = document.getElementById("rooms-updated");
listStatus.setAttribute("role", "status");

document.querySelectorAll(".tab").forEach((btn) => {
  btn.setAttribute("aria-pressed", String(btn.classList.contains("active")));
  btn.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((b) => b.classList.remove("active"));
    document.querySelectorAll(".panel").forEach((p) => p.classList.remove("active"));
    btn.classList.add("active");
    document.querySelectorAll(".tab").forEach(tab => tab.setAttribute("aria-pressed", String(tab === btn)));
    document.getElementById("tab-" + btn.dataset.tab).classList.add("active");
    if (btn.dataset.tab === "rooms") loadRooms().catch(e => {
      listStatus.textContent = K.listError + errorMessage(e, K.listLoadStep);
    });
    if (btn.dataset.tab === "queue") loadQueue().catch(e => badge(document.getElementById("queue-send-state"), errorMessage(e), "bad"));
  });
});

// ---- dashboard ----
function badge(el, text, cls) {
  el.textContent = text;
  el.className = "badge " + cls;
}

function element(tag, text, cls) {
  const el = document.createElement(tag);
  if (text !== undefined) el.textContent = text;
  if (cls) el.className = cls;
  return el;
}

// Repeat the table headings beside values in the narrow layout.
function labelCells(body) {
  const headings = body.closest("table").tHead.rows[0].cells;
  for (const row of body.rows) {
    for (const cell of row.cells) cell.dataset.heading = headings[cell.cellIndex].textContent.trim();
  }
}

function renderSummary(status) {
  const shown = DashboardView.summary(status);
  document.getElementById("last-cycle-title").textContent = K.lastCycle + " (" + (status.schedule?.timezone || "Asia/Seoul") + ")";
  const state = document.getElementById("cycle-result");
  const text = document.getElementById("cycle-summary");
  const detail = document.getElementById("cycle-summary-detail");
  if (!shown) {
    badge(state, status.nights_error ? K.resultUnknown : K.noCycle, "");
    text.textContent = detail.textContent = "";
    return;
  }
  if (shown.missed) badge(state, K.latest + label(shown.missed.outcome), "bad");
  else badge(state, resultLabel(shown.result, shown.failed, shown.read), shown.bad ? "bad" : "ok");
  text.textContent = K.totals(shown);
  const cycle = status.last_cycle_summary;
  detail.replaceChildren();
  if (shown.missed) detail.append(time(shown.missed.at), K.older);
  detail.append(label(shown.kind), K.finished, time(shown.at));
  if (shown.truncated != null && (shown.truncated || shown.peakTruncated)) detail.append(K.truncated(shown.truncated));
  if (shown.peakTruncated != null) detail.append(" · ", K.peakTruncated(shown.peakTruncated));
  if (shown.truncated || shown.peakTruncated) detail.append(" ", element("strong", K.coverageHelp));
  for (const [code, count] of Object.entries(cycle?.causes || {})) {
    detail.append(" · ", causeText(code), " (" + count + ")");
  }
  if (cycle?.files_deferred) {
    detail.append(K.deferred, element("span", diagnostic(cycle.files_deferred), "diagnostic"));
  }
}

function renderNights(status) {
  const strip = DashboardView.nights(status.nights, Date.now(), status.schedule?.timezone);
  const empty = document.getElementById("nights-empty");
  const warning = strip.some(day => day.peakTruncated > 0);
  empty.hidden = strip.length > 0 && !warning;
  empty.textContent = warning ? K.partialLegend + K.coverageHelp : DashboardView.nightsEmptyText(status);
  document.getElementById("nights").replaceChildren(...strip.map((day) => {
    const cell = element("li", undefined, "night " + day.state);
    cell.title = day.date;
    const result = day.night ? resultLabel(day.night.outcome, day.night.rooms_failed, day.night.rooms_read) : K.none;
    cell.append(element("span", day.date.slice(5), "night-date"), element("strong", result));
    if (day.night) {
      cell.append(element("span", K.failedCount(day.night.rooms_failed)), element("span", K.newCount(day.night.new_messages)));
      if (day.peakTruncated != null) {
        cell.title += " · " + K.peakTruncated(day.peakTruncated);
        cell.append(element(day.peakTruncated ? "strong" : "span", K.partialCount(day.peakTruncated)));
      }
    }
    return cell;
  }));
}

function roomRow(row) {
  const tr = element("tr");
  const files = element("td", row.tried === false ? "" : row.files || 0);
  if (row.files_failed > 0) files.append(element("span", K.failedFiles(row.files_failed), "files-failed"));
  const awaiting = row.awaiting || row.files_awaiting;
  if (awaiting > 0) files.append(element("span", K.waitingFiles(awaiting), "files-failed"));
  tr.append(
    element("td", row.chat),
    element("td", row.tried === false ? K.notTried : row.read),
    // The read may have missed older messages.
    element("td", row.tried === false ? "" : row.new + (row.truncated ? K.cut : "")),
    files,
    element("td", row.problem, "diagnostic"),
  );
  return tr;
}

function renderRoomCounts(status) {
  const groups = DashboardView.rooms(status);
  const shown = [...groups.blocked, ...groups.news];
  document.querySelector("#room-counts tbody").replaceChildren(...shown.map(roomRow));
  document.getElementById("room-counts").hidden = !shown.length;
  const empty = document.getElementById("room-counts-empty");
  empty.hidden = shown.length > 0;
  empty.textContent = DashboardView.emptyText(status, groups.unchanged.length);
  // The details element itself stays, and with it whether it is open.
  document.getElementById("rooms-unchanged").hidden = !groups.unchanged.length;
  document.getElementById("rooms-unchanged-count").textContent = K.quiet(groups.unchanged.length);
  document.querySelector("#rooms-unchanged tbody").replaceChildren(...groups.unchanged.map(roomRow));
  labelCells(document.querySelector("#room-counts tbody"));
  labelCells(document.querySelector("#rooms-unchanged tbody"));
}

// The Files panel is read again only when a cycle or a pending file changed.
// The newest request wins: an older answer that arrives late is dropped.
let filesKey = null;
let filesRead = 0;
async function refreshFiles(status) {
  const key = JSON.stringify([status.schedule?.timezone, status.sync_root, status.last_cycle_finished, status.files_captured_last_cycle, status.files_awaiting_confirmation]);
  if (key === filesKey) return;
  filesKey = key;
  const read = ++filesRead;
  const note = document.getElementById("files-note");
  try {
    const { files } = await api("/api/files");
    if (read !== filesRead) return;
    note.textContent = files.length ? "" : K.noFiles;
    document.getElementById("files").hidden = !files.length;
    document.querySelector("#files tbody").replaceChildren(...files.map((file) => {
      const tr = element("tr");
      const state = element("td");
      state.append(element("span", label(file.state), "badge " + (file.state === "captured" ? "ok" : file.state === "downloading" ? "" : "bad")));
      tr.append(element("td", file.room), element("td", file.sender || ""), element("td", file.name), state,
        element("td", file.linked ? K.linked : K.unlinked), element("td", undefined, "mono"));
      tr.lastChild.append(time(file.at));
      return tr;
    }));
    labelCells(document.querySelector("#files tbody"));
  } catch (error) {
    if (read !== filesRead) return;
    filesKey = null;
    note.textContent = K.filesError + errorMessage(error);
  }
}

// Rooms that failed several nights in a row, the longest first. Rebuilt
// only when something shown changed, so a refresh does not take the focus.
let escalatedShown = "";
function renderEscalated() {
  const rooms = ((statusData && statusData.room_blockers) || []).filter((b) => b.escalated)
    .sort((a, b) => b.nights - a.nights);
  const disabled = !!roomState.busy(statusData) || roomState.blocked();
  const shown = JSON.stringify([rooms, disabled]);
  if (shown === escalatedShown) return;
  escalatedShown = shown;
  document.getElementById("escalated").hidden = !rooms.length;
  const list = document.getElementById("escalated-rooms");
  const focused = list.contains(document.activeElement) ? document.activeElement.dataset.room : null;
  list.replaceChildren(...rooms.map((room) => {
    const row = document.createElement("div");
    row.className = "escalated-room";
    const line = (text, cls) => {
      const p = document.createElement("p"); p.textContent = text; if (cls) p.className = cls; row.appendChild(p);
    };
    line(K.streak(room.chat, room.nights));
    line(diagnostic(room.detail, room.cause), "diagnostic");
    row.append(K.first, time(room.first_seen));

    const stop = document.createElement("button");
    stop.textContent = K.stop; stop.dataset.room = room.chat; stop.disabled = disabled;
    stop.setAttribute("aria-label", room.chat + " " + K.stop);
    stop.addEventListener("click", () => stopCollecting(room.chat));
    row.appendChild(stop);
    return row;
  }));
  if (focused) {
    const target = [...list.querySelectorAll("button")].find((button) => button.dataset.room === focused);
    if (target) target.focus({ preventScroll: true });
  }
}

// Turns the room off through the same save as the Rooms tab, from freshly
// read settings, so only this room changes and drafts stay drafts.
async function stopCollecting(name) {
  if (roomState.busy(statusData) || roomState.blocked()) return;
  if (!confirm(K.stopConfirm(name))) return;
  const out = document.getElementById("escalated-result");
  if (!roomState.start("save", null)) return;
  out.textContent = name + K.stopping; renderEscalated(); updateRoomActions();
  try {
    if (!await loadRooms()) throw new Error("revision_conflict");
    if (roomState.blocked()) throw new Error("registry_inconsistent");
    const snapshot = roomState.stopSnapshot(name);
    if (!snapshot) { out.textContent = name + K.alreadyOff; return; }
    mergeRooms(await apiPost("/api/rooms/save", snapshot.body), snapshot);
    out.textContent = roomState.registryConsistent ? name + K.stopped :
      name + K.partial;
    roomState.result(name, { status: "saved", message: out.textContent });
  } catch (error) {
    out.textContent = name + K.stopFailed + errorMessage(error);
    roomState.result(name, { status: "failed", message: out.textContent, error });
    await syncRoomFailure(error, out);
  } finally {
    roomState.finish(); renderRooms(); await refreshStatus(); renderEscalated();
  }
}

async function refreshStatus() {
  if (!authToken) return;
  const generation = roomState.beginStatusRead();
  try {
    const response = await api("/api/status");
    const s = roomState.acceptStatus(response, generation);
    if (!s) return;
    statusData = s;
    const guide = document.getElementById("guide-status");
    if (guide) {
      guide.textContent = s.rename_pending || s.sync_root_writable === false || s.kakao?.block ? "수집 차단 / Blocked"
        : s.paused ? "일시 정지 / Paused" : "실행 중 / Running";
    }
    if (collectRequest?.id) collectRequest.message = DashboardView.manualNote(collectRequest.id, s);
    document.getElementById("send-test").disabled = !!s.paused;
    document.getElementById("rename-alert").hidden = !s.rename_pending;
    badge(document.getElementById("pause-state"), s.rename_pending ? K.blocked : s.paused ? K.paused : K.running,
      s.rename_pending ? "bad" : s.paused ? "paused" : "ok");
    document.getElementById("pause-toggle").textContent = s.paused ? K.resume : K.pause;
    updateTccAlert(s);

    // kakao.ready from the driver's status, and why a cycle is blocked.
    const { ready, block, detail } = s.kakao;
    const kakao = document.getElementById("kakao-state");
    if (ready === null && !block && !detail) badge(kakao, K.unchecked, "");
    else badge(kakao, ready === null ? K.unknown : ready ? K.ready : K.notReady, ready ? "ok" : "bad");
    document.getElementById("kakao-detail").textContent = block || !ready ? diagnostic(block || detail) : "";
    badge(document.getElementById("sync-state"),
      s.sync_root_writable ? K.writable : K.readonly,
      s.sync_root_writable ? "ok" : "bad");
    document.getElementById("sync-root").textContent = s.sync_root;
    document.getElementById("self-chat").textContent = s.self_chat;

    document.getElementById("last-cycle").replaceChildren(
      K.lastRun, s.last_cycle_finished ? time(s.last_cycle_finished) : K.never,
      " · ", s.send_enabled ? K.sendOn : K.sendOff,
      s.cycle_kind ? " (" + label(s.cycle_kind) + ")" : "");

    tickCountdown();
    renderSummary(s);
    renderNights(s);
    renderRoomCounts(s);
    refreshFiles(s);
    renderEscalated();
    if (document.getElementById("tab-rooms").classList.contains("active") && roomsData.length) {
      renderRooms();
    }
    if (document.getElementById("collect-all")) updateRoomActions();

    document.getElementById("error-tail").textContent = (s.errors || []).slice(-15)
      .map(line => diagnostic(line)).join("\n\n");
  } catch (e) {
    if (!roomState.currentStatusRead(generation)) return;
    const guide = document.getElementById("guide-status");
    if (guide) guide.textContent = "상태 확인 불가 / Status unavailable";
    document.getElementById("error-tail").textContent = errorMessage(e);
  }
}

// A rebuild's ad-hoc signature invalidates both the Accessibility grant
// the driver needs and the Automation grant the chats-tab guard's osascript
// needs. Surface either denial as one red card instead of a
// generic error the operator has to decode from the log tail.
function updateTccAlert(s) {
  const card = document.getElementById("tcc-alert");
  const detail = (s.kakao && s.kakao.detail) || "";
  const accessibilityBlocked = detail.includes("not granted Accessibility");
  const errors = s.errors || [];
  const automationBlocked = errors.some((e) =>
    e.includes("chats-tab guard") &&
    (e.includes("signal: 9") || e.includes("-1743") || e.includes("not allowed assistive access"))
  );
  if (!accessibilityBlocked && !automationBlocked) {
    card.hidden = true;
    return;
  }
  card.hidden = false;
  const parts = [];
  if (accessibilityBlocked) parts.push(K.accessCause);
  if (automationBlocked) parts.push(K.automationCause);

  document.getElementById("tcc-alert-detail").textContent = parts.join(" · ");
}

function tickCountdown() {
  if (!statusData) {
    document.getElementById("next-poll").textContent = "…";
    return;
  }
  const schedule = statusData.schedule || {};
  if (statusData.paused && schedule.due) {
    document.getElementById("next-poll").textContent = K.pausedDue;
    return;
  }
  const nextValue = schedule.mode === "legacy_interval" ? statusData.next_poll_at : statusData.next_run_at;
  if (!nextValue) {
    document.getElementById("next-poll").textContent = "…";
    return;
  }
  if (schedule.running) {
    document.getElementById("next-poll").textContent = label(statusData.cycle_kind) + K.inProgress;
    return;
  }
  const next = new Date(nextValue).getTime();
  const secs = Math.round((next - Date.now()) / 1000);
  const days = Math.floor(Math.max(0, secs) / 86400);
  const hours = Math.floor((Math.max(0, secs) % 86400) / 3600);
  const minutes = Math.floor((Math.max(0, secs) % 3600) / 60);
  const seconds = Math.max(0, secs) % 60;
  document.getElementById("next-poll").replaceChildren(time(nextValue), " · ",
    secs <= 0 ? K.due : K.remaining(days, hours, minutes, seconds));
}

document.getElementById("pause-toggle").addEventListener("click", async () => {
  const paused = statusData && statusData.paused;
  try { await apiPost(paused ? "/api/resume" : "/api/pause"); }
  catch (e) {
    const alert = document.getElementById("pause-error");
    const reason = e.message.trim() === "500" ? K.pauseStorage + " (500)" : errorMessage(e);
    alert.textContent = (paused ? K.resumeFailed : K.pauseFailed) + reason;
    alert.hidden = false;
    return;
  }
  document.getElementById("pause-error").hidden = true;
  refreshStatus();
});

// ---- rooms ----
function updateScanNote(data) {
  const note = document.getElementById("rooms-scan-note");
  note.textContent = data.unnamed_rows > 0
    ? K.unnamed(data.unnamed_rows, data.scan_passes)
    : "";
}

function mergeRooms(data, submitted, readToken) {
  if (readToken) { if (!roomState.mergeRead(data, readToken)) return false; }
  else { roomState.publish(data, submitted); roomState.retireResponse(data); }
  roomState.reconcileSelection(selectedRooms);
  roomsData = roomState.rows();
  roomsUpdatedAt = data.updated_at || roomsUpdatedAt;
  return true;
}
function errorMessage(error, fallback = '') {
  let message;
  if (error.unreachable) message = K.unreachable;
  else if (error.code === 'mutation_outcome_unknown') message = causeText(error.code);
  else if (error.code === 'rename_refused' && error.action === 'scan_room_list_then_retry') {
    message = error.code + ' · ' + K.renameSlug + '\n' + error.message;
  } else message = diagnostic(error.message, error.code, fallback);
  return message + (error.committed === true ? '\n' + K.partialCommit :
    error.commit_outcome === "unknown" ? '\n' + K.unknownCommit : "");
}
function appendResult(target, result) {
  const message = document.createElement('div');
  message.className = result.status === 'failed' ? 'room-error' : 'dim';
  message.textContent = result.message;
  target.appendChild(message);
  if (result.error && (result.error.code || result.error.detail || result.error.operation_id)) {
    const details = document.createElement('details'), summary = document.createElement('summary');
    summary.textContent = K.details; details.appendChild(summary);
    const text = document.createElement('pre');
    const { code, action, stage, operation_id, detail } = result.error;
    text.textContent = [code, action, stage, operation_id, detail && diagnostic(detail)].filter(Boolean).join(' | ');
    details.appendChild(text); target.appendChild(details);
  }
}
function updateRoomActions() {
  const busy = roomState.busy(statusData), dirty = roomState.drafts.size;
  const inconsistent = !roomState.registryConsistent;
  const recovery = roomState.recoveryRequired;
  document.getElementById('rooms-consistency-note').textContent = roomState.recoveryUnknown ? K.unconfirmed :
    inconsistent ? K.inconsistent : recovery ? K.reviewFirst : "";
  const repair = document.getElementById('repair-room-registry');
  repair.hidden = !inconsistent; repair.disabled = !!busy || !roomState.revision || roomState.recoveryUnknown;
  const pendingFiles = statusData && statusData.files_awaiting_confirmation || [];
  document.getElementById('room-operation-note').textContent = busy ?
    K.busy(busy.kind === "scan" ? K.scanOperation : label(busy.kind), busy.room) : pendingFiles.length ? K.pendingFiles : "";

  for (const id of ['add-room', 'scan', 'save-rooms']) document.getElementById(id).disabled = !!busy || inconsistent || recovery ||
    (id === 'save-rooms' && (!dirty || roomState.conflicts.size > 0 || !roomState.revision));
  document.querySelectorAll('[data-rename]').forEach(button => {
    button.disabled = !!busy || roomState.blocked() || dirty > 0 || pendingFiles.length > 0;
  });
  document.querySelectorAll('[data-register]').forEach((button) => { button.disabled = !!busy || inconsistent || recovery || button.dataset.ambiguous === 'true'; });
  document.getElementById('rooms-draft-note').textContent = dirty ? K.drafts(dirty) +
    (roomState.conflicts.size ? K.conflicts : "") : recovery || inconsistent ? K.noDrafts : K.saved;

  document.getElementById('discard-room-drafts').hidden = !dirty;
  document.getElementById('discard-room-drafts').disabled = !!busy;
  document.getElementById('review-room-drafts').disabled = !!busy;
  document.getElementById('review-room-drafts').hidden = !recovery && !inconsistent && (!dirty || !roomState.conflicts.size);
  const history = document.getElementById('room-result-history');
  const historyCount = [...roomState.results.values()].reduce((count, results) => count + results.length, 0);
  if (history.dataset.count !== String(historyCount)) {
    history.replaceChildren(); history.dataset.count = String(historyCount);
    for (const [name, results] of roomState.results) for (const result of results) appendResult(history, { ...result, message: name + ': ' + result.message });
  }
  updateCollectUi();
}

async function loadRooms() {
  const token = roomState.beginRead();
  let data;
  try { data = await api('/api/rooms'); }
  catch (error) { if (!roomState.currentRead(token)) return false; throw error; }
  if (!mergeRooms(data, undefined, token)) return false;
  roomsUpdatedAt = data.updated_at || null;
  listStatus.replaceChildren(K.updated, data.updated_at ? time(data.updated_at) : K.notUpdated);

  updateScanNote(data); renderRooms();
  return true;
}

async function syncRoomFailure(error, target) {
  roomState.retireResponse(error);
  if (!roomState.recover(error)) return;
  updateRoomActions();
  try {
    if (!await loadRooms()) target.textContent += '\n' + K.superseded;
  } catch (readError) {
    target.textContent += '\n' + K.loadError + errorMessage(readError) + '\n' + K.reviewFirst;
  }
}

// Unknown last_activity sorts last regardless of direction.
function compareLastActivity(a, b, dir) {
  const av = roomsData[a].last_activity;
  const bv = roomsData[b].last_activity;
  if (!av && !bv) return 0;
  if (!av) return 1;
  if (!bv) return -1;
  if (av === bv) return 0;
  const cmp = av < bv ? -1 : 1;
  return dir === "desc" ? -cmp : cmp;
}

function sortedRoomIndices() {
  const indices = roomsData.map((_, i) => i);
  if (lastActivitySort === "none") return indices;
  return indices.sort((a, b) => compareLastActivity(a, b, lastActivitySort));
}

let roomPage = 0;
function chooseRename(old) {
  const dialog = document.getElementById("rename-dialog");
  const select = document.getElementById("rename-target");
  const revision = roomState.revision;
  const result = document.getElementById("rooms-save-result");
  const targets = roomState.renameTargets();
  if (!targets.length) { result.textContent = K.scanFirst; return; }
  select.replaceChildren(new Option(K.pick, ""));
  for (const row of targets) select.add(new Option(row.name, row.name));
  document.getElementById("rename-source").textContent = K.current + old;
  dialog.returnValue = "";
  dialog.onclose = async () => {
    if (dialog.returnValue !== "rename" || !select.value) return;
    const next = select.value;
    if (roomState.busy(statusData) || roomState.blocked() || roomState.drafts.size || revision !== roomState.revision ||
        !roomState.renameTargets().some(row => row.name === next)) {
      result.textContent = K.settingsChanged; return;
    }
    roomState.start("rename", old); updateRoomActions();
    try {
      mergeRooms(await apiPost("/api/rooms/rename", { old, new: next, revision }));
      result.textContent = K.renamed(old, next);
    } catch (error) {
      result.textContent = errorMessage(error);
      if (error.code === "rename_refused" && error.detail) result.textContent += '\n' + diagnostic(error.detail);
      await syncRoomFailure(error, result);
    } finally {
      roomState.finish(); renderRooms(); await refreshStatus();
    }
  };
  dialog.showModal();
}
function renderFilePermission(tr, room, index) {
  const file = roomState.fileControl(room);
  const permission = tr.querySelector("[data-k='files_allowed']");
  const explanation = tr.querySelector(".room-files .dim");
  permission.checked = !!room.files_allowed;
  permission.disabled = file.disabled;
  explanation.id = "file-permission-" + index;
  const saved = !room.configured ? K.discoveredOnly : file.saved ? K.fileSavedOn : K.fileSavedOff;
  explanation.textContent = saved + " · " + label(file.status);
  permission.setAttribute("aria-describedby", explanation.id);
  if (file.disabled) {
    // Disabled inputs are skipped by Tab. Keep the reason and room reachable.
    explanation.tabIndex = 0;
    explanation.dataset.room = room.name;
    explanation.dataset.focus = "files-reason";
    explanation.setAttribute("aria-label", room.name + " " + K.files_allowed + " " + explanation.textContent);
  }
}
function renderRooms() {
  const filter = document.getElementById("room-filter").value.toLowerCase();
  const scope = document.getElementById("room-scope-filter").value;
  const since = document.getElementById("room-since").value;
  const sendEnabled = !!(statusData && statusData.send_enabled);
  const tbody = document.querySelector("#rooms-table tbody");
  const focused = tbody.contains(document.activeElement) ? { name: document.activeElement.dataset.room, field: document.activeElement.dataset.k, action: document.activeElement.dataset.focus } : null;
  tbody.innerHTML = "";
  const page = RoomState.page(roomsData, sortedRoomIndices(), filter, scope, since, roomPage, roomState.confirmed);
  roomPage = page.page;
  document.getElementById("room-page").textContent = K.page(roomPage + 1, page.pages, page.total);
  document.getElementById("th-last-activity").setAttribute("aria-sort",
    lastActivitySort === "none" ? "none" : lastActivitySort === "desc" ? "descending" : "ascending");
  document.getElementById("room-prev").disabled = roomPage === 0;
  document.getElementById("room-next").disabled = roomPage + 1 >= page.pages;
  function updatePageSelection() {
    Object.assign(document.getElementById("select-all-rooms"),
      RoomState.pageSelection(roomsData, page.indices, selectedRooms));
  }
  updatePageSelection();
  page.indices.forEach((i) => {
    const room = roomsData[i];
    const tr = document.createElement("tr");
    tr.innerHTML =
      "<td class='name'><label><input type='checkbox' data-i='" + i + "' data-k='selected'" +
        (selectedRooms.has(room.name) ? " checked" : "") +
        (room.managed && room.configured ? "" : " disabled") +
        "> <span class='room-name'></span></label></td>" +
      "<td class='mono last-activity'></td>" +
      "<td><input type='checkbox' data-i='" + i + "' data-k='managed'" + (room.managed ? " checked" : "") +
        (room.configured ? "" : " disabled") + "></td>" +
      "<td><select data-i='" + i + "' data-k='priority'" + (room.configured ? "" : " disabled") + ">" +
        ["high", "medium", "low"].map((p) =>
          "<option value='" + p + "'" + (room.priority === p ? " selected" : "") + ">" + label(p) + "</option>").join("") +
      "</select></td>" +
      "<td class='room-status'></td>" +
      "<td><input type='checkbox' data-i='" + i + "' data-k='send_allowed'" +
        (room.send_allowed ? " checked" : "") + (sendEnabled && room.configured && room.managed ? "" : " disabled") +
        " title='" + K.requiresSend + "'></td>" +
      "<td class='room-files'><input type='checkbox' data-i='" + i + "' data-k='files_allowed'>" +
        "<div class='dim' role='note'></div></td>" +
      "<td class='room-actions'></td>";
    tr.querySelector(".room-name").textContent = room.name;
    renderFilePermission(tr, room, i);
    tr.querySelector(".last-activity").append(room.last_activity ? time(room.last_activity) : "?");
    const status = tr.querySelector(".room-status");
    // Why the room is blocked and what clears it, from rooms-failing.json.
    const ofRoom = (list) => ((statusData && statusData[list]) || []).find((b) => b.chat === room.name);
    const blocker = ofRoom("room_blockers");
    const resolved = ofRoom("room_resolved");
    if (blocker) {
      status.innerHTML = "<span class='badge bad'></span><div class='dim'></div><div class='dim'></div><div class='dim room-error'></div>";
      const [cause, step, seen, detail] = status.children;
      cause.textContent = K.blocked;
      step.textContent = causeText(blocker.cause);
      seen.append(K.first, time(blocker.first_seen), K.last, time(blocker.last_seen), K.failures(blocker.count));
      detail.textContent = blocker.detail || "";
      if (room.last_error && room.last_error !== blocker.detail) {
        status.append(element("div", diagnostic(room.last_error), "dim room-error"));
      }

      if (room.managed && room.configured && blocker.cause === "search_miss") {
        const rename = element("button", K.rename);
        rename.dataset.rename = room.name;
        rename.setAttribute("aria-label", room.name + " " + K.rename);
        rename.addEventListener("click", () => chooseRename(room.name));
        tr.querySelector(".room-actions").appendChild(rename);
      }
    } else if (room.last_error) {
      status.innerHTML = "<span class='badge bad'>" + K.error + "</span><div class='dim room-error'></div>";
      status.querySelector(".room-error").textContent = diagnostic(room.last_error);
    } else if (!room.configured) {
      status.append(element("span", K.discoveredOnly, "badge"), element("div", K.notManaged, "dim"));
      const btn = document.createElement("button");
      btn.textContent = room.ambiguous ? K.chooseKind : K.register;
      btn.dataset.register = room.name; btn.dataset.room = room.name; btn.dataset.focus = "register"; btn.dataset.ambiguous = String(!!room.ambiguous);
      btn.setAttribute("aria-label", room.name + " " + K.register);
      btn.title = K.registerHint;
      btn.addEventListener("click", () => registerRoom(room.name, "medium", room.kind || ""));
      const kindNote = document.createElement("div"); kindNote.className = "dim";
      kindNote.textContent = K.observed + ((room.candidate_kinds || []).map(label).join(" / ") || label(room.kind)) +
        (room.ambiguous ? K.ambiguous : "");
      status.appendChild(kindNote);
      if (room.ambiguous) for (const kind of room.candidate_kinds || []) {
        if (!["direct", "group"].includes(kind)) continue;
        const choose = document.createElement("button"); choose.textContent = label(kind) + " " + K.register; choose.dataset.register = room.name; choose.dataset.room = room.name; choose.dataset.focus = "register-" + kind;
        choose.setAttribute("aria-label", room.name + " " + label(kind) + " " + K.register);
        choose.addEventListener("click", () => registerRoom(room.name, "medium", kind)); tr.querySelector(".room-actions").appendChild(choose);
      }
      tr.querySelector(".room-actions").appendChild(btn);
    } else if (room.discovered) {
      status.append(element("span", K.discovered, "badge ok"));
    } else if (room.configured && !room.discovered && roomsUpdatedAt) {
      status.append(element("span", K.unseen, "badge"), element("div", K.refreshHint, "dim"));
    } else {
      status.append(element("span", K.configured, "badge"));
    }
    if (resolved) {
      const note = document.createElement("div");
      note.className = "dim";
      note.append(K.resolved, time(resolved.resolved_at), " · ", causeText(resolved.cause), K.first,
        time(resolved.blocked_since), K.readCount(resolved.read));

      status.appendChild(note);
    }
    tr.querySelectorAll('[data-k]').forEach((control) => {
      control.dataset.room = room.name;
      control.setAttribute('aria-label', room.name + ': ' + label(control.dataset.k));
    });
    if (roomState.drafts.has(RoomState.key(room.name))) {
      const draft = document.createElement('div'); draft.className = 'dim'; draft.textContent = K.unsaved; status.appendChild(draft);
    }
    const results = roomState.results.get(RoomState.key(room.name)) || [];
    if (roomState.local && roomState.local.room === room.name) appendResult(status, { message: K.validating, status: 'pending' });
    if (results.length) appendResult(status, results[results.length - 1]);
    tbody.appendChild(tr);
  });
  labelCells(tbody);
  tbody.querySelectorAll("input[type=checkbox]").forEach((cb) => {
    cb.addEventListener("change", () => {
      if (cb.dataset.k === "selected") {
        const name = roomsData[+cb.dataset.i].name;
        if (cb.checked) selectedRooms.add(name); else selectedRooms.delete(name);
        updatePageSelection();
        updateCollectUi();
      } else {
        roomState.edit(cb.dataset.room, cb.dataset.k, cb.checked);
        roomsData = roomState.rows();
        if (cb.dataset.k === 'managed' || cb.dataset.k === 'files_allowed') renderRooms();
        else updateRoomActions();
      }
    });
  });
  tbody.querySelectorAll("select").forEach((sel) => {
    sel.addEventListener("change", () => { roomState.edit(sel.dataset.room, sel.dataset.k, sel.value); roomsData = roomState.rows(); updateRoomActions(); });
  });
  updateRoomActions();
  if (focused) {
    const target = [...tbody.querySelectorAll('[data-k], [data-focus]')].find((el) => el.dataset.room === focused.name && (focused.action ? el.dataset.focus === focused.action : el.dataset.k === focused.field));
    if (target && !target.closest('tr').classList.contains('hidden')) target.focus({ preventScroll: true });
  }
}

document.getElementById("select-all-rooms").addEventListener("change", (e) => {
  const checked = e.target.checked;
  document.querySelectorAll("#rooms-table tbody tr").forEach((tr) => {
    if (tr.classList.contains("hidden")) return;
    const cb = tr.querySelector("input[data-k='selected']");
    if (!cb || cb.disabled) return;
    const name = roomsData[+cb.dataset.i].name;
    if (checked) selectedRooms.add(name); else selectedRooms.delete(name);
  });
  renderRooms();
  updateCollectUi();
});
function firstRoomPage() { roomPage = 0; renderRooms(); }
document.getElementById("room-prev").addEventListener("click", () => { roomPage--; renderRooms(); });
document.getElementById("room-next").addEventListener("click", () => { roomPage++; renderRooms(); });
document.getElementById("room-filter").addEventListener("input", (event) => {
  document.getElementById("room-scope-filter").value = event.target.value ? "all" : "managed";
  firstRoomPage();
});
document.getElementById("room-scope-filter").addEventListener("change", firstRoomPage);
document.getElementById("room-since").addEventListener("input", firstRoomPage);
document.getElementById("th-last-activity").addEventListener("click", () => {
  lastActivitySort = lastActivitySort === "none" ? "desc" : lastActivitySort === "desc" ? "asc" : "none";
  renderRooms();
});

async function registerRoom(rawName, priority, kind) {
  const name = RoomState.key(rawName), result = document.getElementById('room-add-result');
  if (!name) { result.textContent = K.enterName; document.getElementById('room-add-name').focus(); return; }
  if (roomState.busy(statusData) || roomState.blocked()) return;
  const configured = roomState.confirmed.get(name);
  const existing = configured && configured.configured;
  const blocked = statusData && statusData.kakao && statusData.kakao.detail;
  const pendingFiles = statusData && statusData.files_awaiting_confirmation || [];
  let preflight = '';
  if (!existing && pendingFiles.length) preflight = K.pendingFiles;
  else if (!existing && blocked && /not granted Accessibility/.test(blocked)) preflight = K.accessDenied;
  else if (!existing && statusData && statusData.kakao && statusData.kakao.ready === false) preflight = K.openKakao;
  if (preflight) {
    roomState.result(name, { status: 'failed', message: preflight }); result.textContent = name + ': ' + preflight; renderRooms(); return;
  }
  const inputVersion = registrationInputVersion;
  roomState.start('registration', name); result.textContent = existing ? K.checking + name : K.validate(name); renderRooms();
  try {
    const data = await apiPost('/api/rooms/add', { name, priority, ...(kind ? { kind } : {}) });
    mergeRooms(data);
    const message = !roomState.registryConsistent ? K.inconsistent :
      data.registration?.status === 'already_registered' ? K.already : K.registered;
    roomState.result(name, { status: 'saved', message }); result.textContent = name + ': ' + message;
    if (registrationInputVersion === inputVersion && RoomState.key(document.getElementById('room-add-name').value) === name) document.getElementById('room-add-name').value = '';
  } catch (error) {
    const message = K.registrationFailed + errorMessage(error);
    roomState.result(name, { status: 'failed', message, error }); result.textContent = name + ': ' + message;
    await syncRoomFailure(error, result);
  } finally {
    roomState.finish(); renderRooms();
    if (document.getElementById('tab-rooms').classList.contains('active')) document.getElementById('room-add-name').focus();
  }
}
document.getElementById('room-add-form').addEventListener('submit', (event) => {
  event.preventDefault(); registerRoom(document.getElementById('room-add-name').value,
    document.getElementById('room-add-priority').value, document.getElementById('room-add-kind').value);
});

// One scan at a time, wherever it was triggered from. Failures surface inline
// instead of alert() so the error stays next to the toolbar.
async function runScan() {
  if (roomState.busy(statusData) || roomState.blocked()) return;
  roomState.start("scan", null); updateRoomActions();
  const btn = document.getElementById("scan");
  const errorEl = document.getElementById("scan-error");
  btn.disabled = true;
  btn.textContent = K.scanning;
  try {
    const data = await apiPost("/api/rooms/scan");
    mergeRooms(data);
    roomsUpdatedAt = data.updated_at || null;
    listStatus.replaceChildren(K.updated, data.updated_at ? time(data.updated_at) : K.notUpdated);
    updateScanNote(data);
    errorEl.textContent = "";
    renderRooms();
  } catch (e) {
    errorEl.textContent = K.scanFailed + errorMessage(e);
    roomState.result(K.scan, { status: 'failed', message: errorEl.textContent, error: e });
    await syncRoomFailure(e, errorEl);
  } finally {
    roomState.finish(); updateRoomActions();
    btn.textContent = K.scan;
  }
}

document.getElementById("scan").addEventListener("click", runScan);

// Keep the local reservation until a fresh status reports the collection queue.
async function runCollect(names) {
  if (roomState.busy(statusData) || roomState.blocked()) return;
  collectRequest = { message: K.queuing };
  roomState.start("collection", null); updateRoomActions();
  const selBtn = document.getElementById("collect-selected");
  const allBtn = document.getElementById("collect-all");
  const btn = names.length ? selBtn : allBtn;
  const note = document.getElementById("collect-note");
  const original = btn.textContent;
  selBtn.disabled = true;
  allBtn.disabled = true;
  btn.textContent = K.queuing;
  try {
    const data = await apiPost("/api/collect", { rooms: names });
    collectRequest = DashboardView.manualResponse(data);
  } catch (e) {
    collectRequest = DashboardView.manualResponse(null, e.httpStatus, errorMessage(e));
  } finally {
    note.textContent = collectRequest.message;
    btn.textContent = original;
    await refreshStatus();
    roomState.finish(); updateRoomActions();
  }
}

function updateCollectUi() {
  const selBtn = document.getElementById("collect-selected");
  const allBtn = document.getElementById("collect-all");
  const note = document.getElementById("collect-note");
  const busy = !!roomState.busy(statusData);
  allBtn.disabled = busy || roomState.blocked();
  selBtn.disabled = busy || roomState.blocked() || selectedRooms.size === 0;
  if (collectRequest) {
    note.textContent = collectRequest.message;
  } else if (statusData?.manual_active) {
    note.textContent = DashboardView.manualNote(statusData.manual_active.id, statusData);
  } else if (statusData && statusData.schedule && statusData.schedule.running) {
    const done = (statusData.room_counts || []).length;
    note.textContent = K.progress(label(statusData.cycle_kind), done, "?");
  } else {
    note.textContent = "";
  }
}

document.getElementById("collect-selected").addEventListener("click", () => runCollect([...selectedRooms]));
document.getElementById("collect-all").addEventListener("click", () => runCollect([]));

document.getElementById('save-rooms').addEventListener('click', async () => {
  if (roomState.busy(statusData) || roomState.blocked() || roomState.conflicts.size || !roomState.drafts.size) return;
  const out = document.getElementById('rooms-save-result');
  let snapshot;
  try { snapshot = roomState.snapshot(); } catch (error) { out.textContent = K.draftError; return; }
  if (!snapshot.body.revision) { out.textContent = K.reload; return; }
  roomState.start('save', null); updateRoomActions(); out.textContent = K.saving;
  try {
    const data = await apiPost('/api/rooms/save', snapshot.body);
    mergeRooms(data, snapshot); out.textContent = roomState.registryConsistent ? K.savedCount(snapshot.body.rooms.length) : K.inconsistent;
  } catch (error) {
    out.textContent = K.saveFailed + errorMessage(error) + '\n' + K.retained;
    roomState.result(K.save, { status: 'failed', message: out.textContent, error });
    await syncRoomFailure(error, out);
    if (error.code === 'revision_conflict' || error.code === 'conflict' || error.code === 'revision_required') {
      for (const name of roomState.drafts.keys()) roomState.conflicts.add(name);
    }
  } finally { roomState.finish(); renderRooms(); }
});
document.getElementById('repair-room-registry').addEventListener('click', async () => {
  if (roomState.busy(statusData) || roomState.registryConsistent || roomState.recoveryUnknown || !roomState.revision) return;
  const out = document.getElementById('rooms-save-result');
  roomState.start('save', null); updateRoomActions(); out.textContent = K.repairing;
  try {
    const data = await apiPost('/api/rooms/save', { rooms: [], revision: roomState.revision });
    // Empty captured versions prevents repair from acknowledging user drafts.
    mergeRooms(data, { body: { rooms: [] }, versions: {} });
    if (roomState.registryConsistent) roomState.recoveryRequired = false;
    out.textContent = roomState.registryConsistent ? K.repaired : K.inconsistent;
  } catch (error) {
    out.textContent = K.repairFailed + errorMessage(error) + '\n' + K.retained;
    roomState.result(K.repair, { status: 'failed', message: out.textContent, error });
    await syncRoomFailure(error, out);
  } finally { roomState.finish(); renderRooms(); }
});
document.getElementById('discard-room-drafts').addEventListener('click', () => {
  if (roomState.busy(statusData) || !confirm(K.discardAll)) return;
  roomState.discard(); roomsData = roomState.rows(); renderRooms();
});
document.getElementById('review-room-drafts').addEventListener('click', async () => {
  if (roomState.busy(statusData)) return;
  const out = document.getElementById('rooms-save-result');
  try {
    if (!await loadRooms()) { out.textContent = K.reviewAgain; return; }
    const changes = [...roomState.drafts].map(([name, draft]) => {
      const saved = roomState.confirmed.get(name);
      return name + ': ' + Object.entries(draft).map(([field, value]) =>
        K.diff(label(field), saved ? label(saved[field]) : K.missing, label(value.value))).join(' · ');
    }).join('\n');
    const savedSummary = roomsData.map(room => K.settings(room.name, label(!!room.configured),
      label(roomState.confirmed.get(RoomState.key(room.name)).managed))).join('\n');
    if (confirm(K.confirmReview(savedSummary, changes))) roomState.review();

    renderRooms();
  } catch (error) { out.textContent = K.reviewFailed + errorMessage(error); }
});
window.addEventListener('beforeunload', (event) => {
  if (!roomState.drafts.size && !roomState.local) return;
  event.preventDefault(); event.returnValue = '';
});

// ---- send test ----
document.getElementById("send-test").addEventListener("click", async () => {
  if (statusData?.paused) return;
  const out = document.getElementById("send-result");
  out.textContent = K.sending;
  try {
    const text = document.getElementById("send-text").value;
    const res = await apiPost("/api/send-test", { text: text || null });
    if (typeof res?.ok !== "boolean") out.textContent = K.checkSend.trim();
    else out.textContent = res.ok ? K.sent : K.sendFailed + diagnostic(res.error);
  } catch (e) {
    out.textContent = (e.httpStatus === 401 ? K.sendFailed : K.checkSend) + errorMessage(e);
  }
});

// ---- queue ----
async function loadQueue() {
  for (const name of ["pending", "done"]) {
    document.querySelector("#" + name + "-table tbody").replaceChildren();
    document.getElementById(name + "-state").textContent = "";
  }
  const data = await api("/api/outbox");
  // A malformed request must not prevent later rows from rendering.
  const field = value => typeof value === "string" ? value : "";
  document.getElementById("pending-state").textContent = DashboardView.queueNotice(data.pending_state);
  document.getElementById("done-state").textContent = DashboardView.queueNotice(data.done_state);
  badge(document.getElementById("queue-send-state"),
    data.send_enabled ? K.sendOn : K.sendOff,
    data.send_enabled ? "ok" : "paused");
  const ptbody = document.querySelector("#pending-table tbody");
  (data.pending || []).forEach((p) => {
    const tr = document.createElement("tr");
    tr.innerHTML = "<td></td><td></td><td></td>";
    tr.cells[0].textContent = p.file || "";
    tr.cells[1].textContent = field(p.request?.chat);
    tr.cells[2].textContent = p.unreadable ? K.queueUnreadable : field(p.request?.text).slice(0, 60);
    ptbody.appendChild(tr);
  });
  const dtbody = document.querySelector("#done-table tbody");
  (data.done || []).forEach((d) => {
    const tr = document.createElement("tr");
    tr.innerHTML = "<td></td><td></td><td></td><td></td>";
    tr.cells[0].textContent = field(d?.id) || field(d?.file);
    tr.cells[1].textContent = field(d?.chat);
    const receipt = DashboardView.receipt(d);
    tr.cells[2].textContent = receipt.label;
    tr.cells[3].textContent = receipt.detail;
    dtbody.appendChild(tr);
  });
  labelCells(ptbody);
  labelCells(dtbody);
}

// ---- token ----
initializeAuthentication();
document.getElementById("token-save").addEventListener("click", applyAuthentication);

setInterval(() => { if (authToken) refreshStatus(); }, 5000);
setInterval(tickCountdown, 1000);
