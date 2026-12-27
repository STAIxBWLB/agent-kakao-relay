/* Confirmed snapshots and field drafts are separate; no API or DOM dependencies. */
(function (root, factory) {
  if (typeof module === 'object' && module.exports) module.exports = factory();
  else root.RoomState = factory();
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';
  const requiredFields = ['managed', 'send_allowed', 'priority'];
  const fields = [...requiredFields, 'files_allowed'];
  const key = (name) => name.trim().normalize('NFC');
  class RoomState {
    static pageSelection(rows, indices, selected) {
      const names = indices.map(i => rows[i]).filter(r => r.configured && r.managed).map(r => r.name);
      const count = names.filter(name => selected.has(name)).length;
      return { checked: count > 0 && count === names.length, indeterminate: count > 0 && count < names.length,
        disabled: names.length === 0 };
    }
    static page(rows, order, filter, scope, since, page, confirmed) {
      const matches = order.filter(i => {
        const row = rows[i];
        const managed = confirmed ? confirmed.get(key(row.name)).managed : row.managed;
        return (!filter || row.name.toLowerCase().includes(filter)) &&
          (scope === 'all' || managed === (scope === 'managed')) &&
          (!since || !row.last_activity || row.last_activity >= since);
      });
      const pages = Math.max(1, Math.ceil(matches.length / 50));
      page = Math.max(0, Math.min(page, pages - 1));
      return { page, pages, total: matches.length, indices: matches.slice(page * 50, page * 50 + 50) };
    }
    renameTargets() {
      return [...this.confirmed.values()].filter(row =>
        row.discovered && !row.configured && !row.ambiguous && !row.managed);
    }
    constructor() {
      this.confirmed = new Map(); this.drafts = new Map(); this.results = new Map();
      this.readGeneration = 0; this.statusReadGeneration = 0; this.retiredOperations = new Set(); this.mutationEpoch = 0; this.recoveryRequired = false; this.recoveryUnknown = false;
      this.revision = null; this.registryConsistent = true; this.version = 0; this.local = null; this.conflicts = new Set();
    }
    merge(data, submitted) {
      this.registryConsistent = data.registry_consistent !== false;
      this.filesEnabled = data.files_enabled === true;
      this.filesDirectory = data.files_download_dir_configured === true;
      const next = new Map((data.rooms || []).map((r) => [key(r.name), { ...r }]));
      for (const [name, draft] of this.drafts) {
        const previous = this.confirmed.get(name), room = next.get(name);
        for (const field of Object.keys(draft)) {
          const sent = submitted && submitted.versions[name] && submitted.versions[name][field];
          if (this.registryConsistent && sent === draft[field].version && room && room[field] === draft[field].value) delete draft[field];
          else if (!room || (previous && previous[field] !== room[field] && room[field] !== draft[field].value &&
            !(submitted && submitted.body.rooms.some((r) => key(r.name) === name && r[field] === room[field])))) this.conflicts.add(name);
        }
        if (!Object.keys(draft).length) { this.drafts.delete(name); this.conflicts.delete(name); }
      }
      this.confirmed = next; this.revision = data.revision || null;
    }
    beginRead() { return { generation: ++this.readGeneration, epoch: this.mutationEpoch }; }
    currentRead(token) { return token.generation === this.readGeneration && token.epoch === this.mutationEpoch; }
    invalidateReads() { this.mutationEpoch++; }
    mergeRead(data, token) {
      if (!this.currentRead(token)) return false;
      this.merge(data); this.recoveryUnknown = false;
      return true;
    }
    publish(data, submitted) { this.invalidateReads(); this.merge(data, submitted); this.recoveryUnknown = false; }
    recover(error) {
      if (!(error.committed === true || error.commit_outcome === 'unknown' ||
        ['registry_inconsistent', 'rollback_failed', 'operation_interrupted'].includes(error.code))) return false;
      this.invalidateReads(); this.recoveryRequired = true; this.recoveryUnknown = true; this.registryConsistent = false;
      for (const name of this.drafts.keys()) this.conflicts.add(name);
      return true;
    }
    reconcileSelection(selected) {
      for (const name of selected) {
        const room = this.confirmed.get(key(name));
        if (!room || !room.configured || !room.managed) selected.delete(name);
      }
    }
    retireResponse(response) {
      const id = response && (response.operation_id || (response.registration || {}).operation_id);
      if (typeof id === 'string' && id) this.retiredOperations.add(id);
    }
    beginStatusRead() { return ++this.statusReadGeneration; }
    currentStatusRead(generation) { return generation === this.statusReadGeneration; }
    filterStatus(status) {
      const operation = status && status.room_operation;
      return operation && this.retiredOperations.has(operation.id) ? { ...status, room_operation: null } : status;
    }
    acceptStatus(status, generation) { return this.currentStatusRead(generation) ? this.filterStatus(status) : null; }
    blocked() { return !this.registryConsistent || this.recoveryRequired; }
    fileControl(row) {
      const room = this.confirmed.get(key(row.name));
      const saved = room.files_allowed === true;
      const block = !room.configured ? 'fileRegister' : room.ambiguous ? 'fileAmbiguous' :
        !this.registryConsistent ? 'fileRepair' : !this.filesEnabled ? 'fileGlobalOff' :
        !room.managed ? 'fileEnableRoom' : null;
      const reason = block || (!row.managed && !saved ? 'fileEnableRoom' : null);
      // Never lock a saved permission or a pending grant that can be unchecked.
      return { saved, disabled: !saved && !row.files_allowed && !!reason,
        status: reason || (!this.filesDirectory ? 'fileNoDirectory' : saved ? 'fileAvailable' : 'fileDenied') };
    }
    rows() {
      return [...this.confirmed].map(([name, room]) => {
        const row = { ...room }; const draft = this.drafts.get(name) || {};
        for (const field of Object.keys(draft)) row[field] = draft[field].value;
        return row;
      });
    }
    edit(name, field, value) {
      name = key(name); if (!fields.includes(field)) throw new Error('Unknown room field');
      const room = this.confirmed.get(name); if (!room || !room.configured) return;
      const draft = this.drafts.get(name) || {};
      const managed = draft.managed ? draft.managed.value : room.managed;
      if (field === 'send_allowed' && value && !managed) return;
      if (field === 'files_allowed' && value && this.fileControl({ ...room, managed }).disabled) return;
      if (field === 'managed' && !value && draft.send_allowed?.value === true && !room.send_allowed) {
        delete draft.send_allowed;
      }
      if (field === 'managed' && !value && draft.files_allowed?.value && !room.files_allowed) {
        if (this.local) draft.files_allowed = { value: false, version: ++this.version };
        else delete draft.files_allowed;
      }
      // Keep the new version even when reverting during an in-flight save.
      if (value === room[field] && !this.local) delete draft[field];
      else draft[field] = { value, version: ++this.version };
      if (Object.keys(draft).length) this.drafts.set(name, draft); else { this.drafts.delete(name); this.conflicts.delete(name); }
    }
    snapshot() {
      const versions = {}, rooms = [];
      for (const [name, draft] of this.drafts) {
        const room = this.confirmed.get(name); if (!room) throw new Error('A drafted room disappeared; review or discard drafts.');
        versions[name] = Object.fromEntries(Object.entries(draft).map(([f, d]) => [f, d.version]));
        const row = { name: room.name };
        for (const field of requiredFields) row[field] = draft[field] ? draft[field].value : room[field];
        // File consent is opt-in. Other edits and stopSnapshot never submit it.
        if (draft.files_allowed) row.files_allowed = draft.files_allowed.value;
        rooms.push(row);
      }
      return { body: { rooms, revision: this.revision }, versions };
    }
    // Turn one room off with its saved settings; other drafts are not sent.
    // Null when the room is not registered or already off.
    stopSnapshot(name) {
      name = key(name);
      const room = this.confirmed.get(name);
      if (!room || !room.configured || !room.managed) return null;
      const draft = (this.drafts.get(name) || {}).managed;
      const versions = draft && draft.value === false ? { [name]: { managed: draft.version } } : {};
      const row = { name: room.name };
      for (const field of requiredFields) row[field] = field === 'managed' ? false : room[field];
      return { body: { rooms: [row], revision: this.revision }, versions };
    }
    busy(status) {
      status = this.filterStatus(status);
      return this.local || (status && status.rename_pending && { kind: "rename recovery", room: null }) || (status && status.room_operation) ||
        (status && (status.manual_pending || (status.schedule || {}).running) ? { kind: 'collection', room: null } : null);
    }
    start(kind, room) { if (this.local) return false; this.invalidateReads(); this.local = { kind, room }; return true; }
    finish() { this.local = null; }
    result(name, result) { name = key(name); this.results.set(name, [...(this.results.get(name) || []), result]); }
    discard() { this.drafts.clear(); this.conflicts.clear(); }
    review() { if (this.recoveryUnknown) return false; this.conflicts.clear(); this.recoveryRequired = false; return true; }
  }
  RoomState.key = key;
  return RoomState;
});
