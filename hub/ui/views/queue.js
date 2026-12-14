// Queue: jobs grouped by printer, approvals separate, drag or buttons to reorder. #/queue/<job id> is one job.
// Finished jobs live in History (one list for cloud tasks and jobs).
import { api } from '../api.js';
import { h, clear, icon, btn, pill, empty, field, attempt, dateTime, money, loading, durSec, toast, staleNote } from '../util.js';
import * as D from './detail.js';
import { stepsView } from './progress.js';
import { reviewCard } from './review.js';
import { WAITING, stateOf, jobRow, clearRow, startCard, confirmCancel, cancelledText } from './jobrow.js';

export async function mount(ctx, root, parts = []) {
  if (parts[0]) return detailView(ctx, root, decodeURIComponent(parts[0]));
  const state = { dragging: null };
  const list = h('div', { class: 'stack' }, loading());
  let data = null, names = {}, printers = [], last = '';

  root.append(h('div', { class: 'page-head' }, h('div', null, h('h1', null, 'Queue'),
    h('div', { class: 'sub' }, ctx.isAdmin() ? 'All jobs' : 'Jobs on your printers', ' · finished prints are under ', h('a', { href: '#/history' }, 'History'))),
    h('div', { class: 'row' }, btn([icon('plus', 18), 'New print'], () => ctx.go('#/new'), 'primary'))), h('div', { class: 'stale-host' }, staleNote(), list));

  const label = (target) => (target === 'any' ? 'Any compatible printer' : names[target] || target);
  const rowOpts = (group, idx) => ({ ctx, printers, jobs: data.jobs, plates: data.plates, refresh, group, idx, order: state, list });
  const row = (j, group, idx) => jobRow(j, rowOpts(group, idx));

  function draw() {
    if (!data) return;
    const pending = data.jobs.filter((j) => j.state === 'pending_approval');
    const groups = new Map();
    for (const j of data.jobs) {
      if (j.state === 'pending_approval') continue;
      (groups.get(j.target) || groups.set(j.target, []).get(j.target)).push(j);
    }
    const out = [];
    if (pending.length) out.push(h('section', { class: 'group' },
      h('div', { class: 'section-note' }, `${pending.length} job${pending.length > 1 ? 's' : ''} waiting for approval`),
      pending.map((j, i) => row(j, pending, i))));
    const order = [...groups.keys()].sort((a, b) => (a === 'any') - (b === 'any'));
    for (const t of order) {
      const g = groups.get(t), waitingOnly = g.filter((j) => j.state === 'queued');
      out.push(h('section', { class: 'group' }, h('h3', null, label(t), pill(String(g.length))),
        g.map((j) => [clearRow(j, rowOpts(waitingOnly, waitingOnly.indexOf(j))), row(j, waitingOnly, waitingOnly.indexOf(j))])));
    }
    clear(list, out.length ? out : empty('The queue is empty. Slice something under New print.'));
  }

  async function refresh() {
    try {
      const [q, ps] = await Promise.all([api.queue(), api.printers()]);
      names = Object.fromEntries(ps.map((p) => [p.serial, p.name]));
      const sig = JSON.stringify([q.jobs, q.plates, names, ps.map((p) => [p.serial, p.model, p.nozzle?.diameter, p.start_job, p.start])]);
      if (sig === last || state.dragging || document.querySelector('dialog[open]')) return;
      last = sig; data = q; printers = ps; draw();
    } catch (e) { if (!data) clear(list, empty('Could not load the queue: ' + e.message)); }
  }
  ctx.every(8000, refresh);
}

// One job: what it is, how it was sliced, and (while it waits) the things that can still change.
async function detailView(ctx, root, id) {
  const box = h('div');
  root.append(D.back('#/queue', 'Queue'), h('div', { class: 'stale-host' }, staleNote(), box));
  box.append(loading());
  let job = null, review = null, start = null, names = {}, models = {}, printers = [], spools = [], sig = '', dirty = false, source = null, sourceFor = null;
  const label = (target) => (target === 'any' ? 'Any compatible printer' : names[target] || target);
  const isAdminFor = (j) => ctx.me.is_admin || (j.target === 'any' ? ctx.managesAny() : ctx.canManage(j.printer || j.target));

  // Nozzle and spool changes this job waits for, and where to ask for them; the job is blocked until they happen.
  function changesCard(j, admin, own) {
    const reqs = j.requests || [], p = printers.find((x) => x.serial === j.target), nozzle = reqs.find((r) => r.kind === 'nozzle'), loadReq = reqs.find((r) => r.kind === 'load');
    const canAsk = (admin || own) && p;
    const ask = (call, ok) => async () => { if (await attempt(call, ok)) await load(true); };
    const nNote = h('input', { type: 'text', id: 'req-nozzle-note', maxlength: 200, placeholder: 'Note (optional)' }), lNote = h('input', { type: 'text', id: 'req-load-note', maxlength: 200, placeholder: 'Note (optional)' });
    const loadable = spools.filter((x) => !(x.printer === j.target && x.in_printer)), pick = h('select', { id: 'req-spool' }, loadable.map((x) => h('option', { value: x.id }, `${x.brand} ${x.type} ${x.name}`.trim())));
    const wantNozzle = canAsk && !nozzle && j.nozzle && p.nozzle && Number(p.nozzle.diameter) !== Number(j.nozzle);
    const wantLoad = canAsk && !loadReq && p.ams?.length && loadable.length > 0;
    if (!reqs.length && !wantNozzle && !wantLoad) return null;
    return D.card('Waiting for a change', h('div', { class: 'stack', style: 'gap:10px' },
      reqs.map((r) => h('div', { class: 'row between', 'data-request': r.id }, h('span', null, h('b', null, 'Waiting for ' + r.wait), ` · asked by ${r.user_name}`, r.note && `: ${r.note}`),
        (admin || r.user_id === ctx.me.user_id) && btn('Cancel request', async () => { if (await attempt(() => (r.kind === 'nozzle' ? api.cancelNozzle(r.id) : api.cancelLoad(r.id)), 'Request cancelled')) await load(true); }, 'sm'))),
      wantNozzle && h('div', { class: 'row', style: 'gap:8px;flex-wrap:wrap' }, nNote,
        btn(`Ask owner to change to ${j.nozzle} mm nozzle`, ask(() => api.askNozzle(j.target, { diameter: j.nozzle, type: (p.nozzles || []).find((n) => n.diameter === j.nozzle)?.type || '', note: nNote.value.trim(), job_id: j.id }), 'Request sent'), 'sm', { id: 'req-nozzle' })),
      wantLoad && h('div', { class: 'row', style: 'gap:8px;flex-wrap:wrap' }, pick, lNote,
        btn('Ask owner to load', ask(() => api.askLoad(pick.value, j.target, lNote.value.trim(), j.id), 'Request sent'), 'sm', { id: 'req-load' })),
      reqs.length > 0 && h('small', { class: 'muted' }, 'The job starts when the change has happened, or when the request is cancelled.')));
  }

  // One Review card per job page: it keeps its 3D view and an open composer when the page redraws.
  function reviewOf(j, admin, own) {
    if (!review || review.id !== j.id) review = { id: j.id, ...reviewCard(ctx, j, { admin, own, refresh: load }) };
    review.update(j);
    return review.node;
  }

  function draw() {
    const j = job, [stl, cls] = stateOf(j);
    const waiting = WAITING.includes(j.state), admin = isAdminFor(j), own = j.owner_user_id === ctx.me.user_id;
    const editable = waiting && j.kind !== 'dry' && (admin || own);
    const name = h('input', { type: 'text', maxlength: 80, value: j.name, oninput: () => (dirty = true) });
    const target = h('select', { 'data-field': 'target', onchange: () => (dirty = true) },
      [['any:' + j.model, 'Any compatible ' + (j.model || 'printer')], ...Object.entries(names)].map(([v, n]) =>
        h('option', { value: v, selected: v === j.target || (j.target === 'any' && v === 'any:' + j.model) }, n)));
    const opts = editable ? D.optionsEditor(j.options || {}, () => (dirty = true)) : null;
    const save = btn('Save changes', async () => {
      const body = {}, nm = name.value.trim(), changed = opts.get();
      if (nm && nm !== j.name) body.name = nm;
      if (Object.keys(changed).length) body.options = changed;
      const v = target.value, any = v.startsWith('any:');
      const moved = admin && v !== (j.target === 'any' ? 'any:' + j.model : j.target);
      if (!Object.keys(body).length && !moved) return;
      if (moved && !await attempt(() => api.jobAction(j.id, 'move', any ? { target: 'any', model: v.slice(4) } : { target: v, model: models[v] }))) return;
      if (Object.keys(body).length && !await attempt(() => api.jobAction(j.id, 'edit', body))) return;
      dirty = false; toast('Saved', 'ok'); await load(true);
    }, 'primary');
    const act = (action, ok, to) => async () => { if (await attempt(() => api.jobAction(j.id, action), ok)) { dirty = false; await load(true); if (to) ctx.go(to); } };
    const secs = j.print_seconds || j.slice?.seconds, [optCard, sliceCard] = D.settingsCards(j);
    clear(box, D.page({
      title: j.name || j.source || j.file, sub: j.name && j.file && j.name !== j.file.replace(/\.gcode\.3mf$/, '') ? j.source || j.file : null,
      pills: [pill(stl, cls)],
      image: D.plateImage(j.plate_png),
      facts: D.facts([
        ['Printer', label(j.printer || j.target)], ['Owner', j.owner_name && j.owner_name + (own ? ' (you)' : '')], ['Added', dateTime(j.created_at)],
        ['Started', j.started_at ? dateTime(j.started_at) : null], ['Finished', j.finished_at ? dateTime(j.finished_at) : null],
        ['Print time', secs ? durSec(secs) : null], ['Filament', j.grams != null ? Math.round(j.grams) + ' g' : null],
        ['Cost', j.cost != null ? money(j.cost) : null], ['File', j.source || j.file], ['Source model', D.sourceModel(j)],
        ['Error', j.error && h('span', { style: 'color:var(--err)' }, j.error)]]),
      blocks: [
        j.review && reviewOf(j, admin, own),  // the decision is the point of this page: first
        startCard(j, { ctx, printers, refresh: () => load(true) }),
        editable ? D.card('Change this job', h('div', { class: 'form' }, field('Name', name), admin && field('Target printer', target)), opts.node, h('div', null, save)) : optCard,
        waiting && j.kind !== 'dry' && changesCard(j, admin, own),
        start && D.card('Starting the print', stepsView(start)),
        sliceCard, j.review ? null : D.previewCard(j.kind !== 'dry' && j.file && j.id, j.placement)],
      actions: [
        source && btn('Reslice', () => D.reslice(ctx, j, source), 'primary'),
        j.state === 'pending_approval' && admin && !j.review && btn('Approve', act('approve', 'Approved'), 'primary'),
        j.state === 'pending_approval' && admin && !j.review && btn('Reject', act('reject', 'Rejected'), 'danger'),
        ['queued', 'pending_approval', 'sending', 'starting', 'printing'].includes(j.state) && (admin || own) && btn('Cancel job', async () => { if (await confirmCancel(j)) await act('cancel', cancelledText(j))(); }, 'danger'),
        ['failed', 'cancelled'].includes(j.state) && admin && j.kind !== 'dry' && btn('Retry', act('retry', 'Requeued')),
      ],
    }));
  }

  async function load(force) {
    try {
      const [q, ps] = await Promise.all([api.queue(), api.printers()]);
      names = Object.fromEntries(ps.map((p) => [p.serial, p.name]));
      models = Object.fromEntries(ps.map((p) => [p.serial, p.model]));
      printers = ps;
      const found = [...q.jobs, ...q.history].find((j) => j.id === id) || await api.queueOne(id).catch(() => null);
      if (!found) return clear(box, empty('This job is not in the queue (any more). Finished prints are under History.'));
      start = ps.find((p) => p.start && p.start_job === id)?.start || null;
      if (WAITING.includes(found.state) && found.kind !== 'dry' && !spools.length) spools = await api.spools().catch(() => []);  // the spools to ask for
      const s = JSON.stringify([found, names, start, ps.map((p) => [p.serial, p.nozzle, p.ams?.length, p.model])]);
      if (!force && (s === sig || dirty || document.querySelector('dialog[open]'))) return;
      sig = s; job = found;
      if (sourceFor !== job.slice_job) { sourceFor = job.slice_job; source = await D.sliceSource(job); }
      draw();
    } catch (e) { if (!job) clear(box, empty('Could not load this job: ' + e.message)); }
  }
  ctx.every(8000, load);
}
