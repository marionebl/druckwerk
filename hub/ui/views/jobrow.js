// One queue job as a row, shared by the queue list, the job page and the printer page, so every place shows the same facts.
import { api } from '../api.js';
import { h, icon, btn, pill, modal, field, attempt, dateTime, clock, toDate, money, thumb } from '../util.js';
import { stepsView, watchStart } from './progress.js';
import { resliceForPlate } from './detail.js';

export const WAITING = ['queued', 'pending_approval'];
const STARTED = ['starting', 'printing'];
// A cancel during the upload ends the job when the send returns; the print is stopped if the file arrived.
const STOPS = ['sending', ...STARTED];
export const cancelledText = (j) => (j.state === 'sending' ? 'Cancelling' : STARTED.includes(j.state) ? 'Print stopped' : 'Cancelled');
// A started job's cancel stops the print on the printer, which cannot be undone.
export function confirmCancel(j) {
  if (!STOPS.includes(j.state)) return Promise.resolve(true);
  const what = j.state === 'sending' ? 'is being sent to the printer. Cancel stops the print as soon as the file has arrived.' : 'has started. Cancel stops the print on the printer.';
  return modal('Stop this print?', (close) => h('div', { class: 'body' },
    h('p', { style: 'margin:0' }, `${j.name || j.file} ${what} A stopped print cannot be resumed.`),
    h('div', { class: 'row', style: 'gap:8px' }, btn('Stop print', () => close(true), 'danger'), btn('Keep printing', () => close(false)))));
}
export const STATE = { pending_approval: ['Needs approval', 'warn'], queued: ['Queued', ''], sending: ['Sending', 'ok'], starting: ['Starting', 'ok'], printing: ['Printing', 'ok'], drying: ['Drying', 'ok'], done: ['Done', 'ok'], failed: ['Failed', 'err'], cancelled: ['Cancelled', ''] };
export const stateOf = (j) => (j.cancel_requested ? ['Cancelling', 'warn'] : j.review && j.state === 'pending_approval' ? ['Needs review', 'warn'] : STATE[j.state] || [j.state, '']);
export const PLATES = ['Textured PEI Plate', 'Cool Plate', 'Engineering Plate', 'High Temp Plate', 'Supertack Plate'];
export const shortPlate = (name) => String(name || '').replace(/ Plate$/, '');
// The "Plate in the printer" choice of a start: Camera (the default) or a plate that overrides the camera. All lines share
// grid cells, so the height is the same in every state.
export function platePicker(want, have, manual, onChange) {
  const sel = h('select', { 'data-plate-select': '' }, h('option', { value: '' }, 'Camera'), PLATES.map((x) => h('option', { value: x }, x)));
  sel.value = manual ? have || '' : '';
  const camera = h('small', { 'data-plate-camera': '', class: 'muted' }, 'The camera checks the build plate before the start.');
  const same = h('small', { 'data-plate-same': '' }, want ? `Sliced for the ${want}.` : 'The file does not say which plate it needs.');
  const swap = h('small', { 'data-plate-swap': '', style: 'color:var(--warn)' }, `This job is sliced for the ${want}. Swap the plate, then choose it here.`);
  const grid = h('div', { style: 'display:grid' }, same, swap);
  for (const s of [same, swap]) s.style.gridArea = '1 / 1';
  const line = h('div', { style: 'display:grid;gap:2px' }, camera, grid);
  const ok = () => !sel.value || !want || sel.value === want;
  const draw = () => {
    const bad = !!want && !!sel.value && sel.value !== want;
    same.style.visibility = bad ? 'hidden' : '';
    swap.style.visibility = bad ? '' : 'hidden';
  };
  sel.addEventListener('change', () => { draw(); onChange?.(); });
  draw();
  return { sel, line, ok, draw };
}
// The plate for a start request. "Camera" ends an override first; a plate name sets one (the start route saves it).
export async function plateForStart(serial, value, manual) {
  if (!value && manual) await api.setPlate(serial, null);
  return value || undefined;
}
// The waiting jobs that one job's reorder call counts: all of one printer (or every printer for "any"), and a user sees only their own.
const poolOf = (e, jobs, x0) => jobs.filter((x) => WAITING.includes(x.state) && (x0.target === 'any' || x.target === x0.target) && (e.isAdminFor(x0) || e.isOwn(x)));
// Where a waiting job sits, as the reorder call takes it. null when it is not in its own pool.
export function slotOf(ctx, printers, jobs, j) {
  const at = poolOf(env(ctx, printers), jobs, j).findIndex((x) => x.id === j.id);
  return at < 0 ? null : j.target === 'any' ? { position: at } : { position: at, scope: j.target };
}
// Open requests for a nozzle or spool change block a job; the hub sends them with the job.
const waitText = (j) => (j.requests?.length ? 'Waiting for ' + j.requests.map((r) => r.wait).join(' and ') : '');
const askedBy = (j) => (j.requests || []).map((r) => r.user_name + (r.note ? ': ' + r.note : '')).join('; ');
const AUTO_HINT = 'Start by itself when the printer is free; a print starts only after a camera check finds the plate empty.';
const unitName = (d) => (d.ams_id < 128 ? 'AMS ' + (d.ams_id + 1) : 'AMS HT');

// The old parts a job prints beside, from the placement the hub froze or planned. [] without placement.
const leftoversOf = (j) => (j.placement?.status === 'ready' ? j.placement.leftovers || [] : []);
const partNames = (left) => [...new Set(left.map((l) => l.name || 'unknown part'))].join(', ');
// One short line under the title; '' when the placement says nothing the row needs. y = 0 is the front edge.
export function placementText(j) {
  const p = j.placement;
  if (!p) return '';
  const waiting = WAITING.includes(j.state);
  if (p.status === 'measuring') return waiting ? 'Measuring the footprint…' : '';
  if (p.status === 'clear_first') return waiting ? 'Starts after the plate is cleared' : '';
  const left = leftoversOf(j);
  if (!left.length) return '';
  const dx = Math.round(p.dx || 0), dy = Math.round(p.dy || 0);
  const moved = [dx && `${Math.abs(dx)} mm ${dx > 0 ? 'right' : 'left'}`, dy && `${Math.abs(dy)} mm ${dy > 0 ? 'back' : 'front'}`].filter(Boolean);
  return `Prints beside ${left.length} part${left.length > 1 ? 's' : ''} of ${partNames(left)}${moved.length ? '; moved ' + moved.join(', ') : ''}`;
}
// The "plate is clear" checkbox text of a manual start: with old parts on the plate, only those may stay.
export function plateSure(j, plain) {
  const left = leftoversOf(j);
  return left.length
    ? ['Only the listed old parts are on the plate', `Old parts that may stay: ${partNames(left)}. Everything else is removed and the right filament is loaded.`]
    : ['Plate is clear', plain];
}

// Local time, with the weekday (or the date, past a week) when it is not today.
function when(sec, now) {
  const d = toDate(sec);
  if (d.toDateString() === new Date(now).toDateString()) return clock(sec);
  if (d.getTime() - now < 6 * 864e5) return d.toLocaleString([], { weekday: 'short', hour: '2-digit', minute: '2-digit' });
  return dateTime(sec);
}
// The unknown start keeps its line, so rows do not change height when the hub learns the time.
export function expectedText(j, now = Date.now()) {
  if (j.state !== 'queued') return '';
  if (j.expected_start == null) return 'Start time unknown';
  const soon = j.expected_start * 1000 <= now + 60000, auto = j.auto_start && !j.auto_hold;
  if (j.auto_start && j.auto_hold && j.auto_recheck_at) return soon ? 'Starts when the plate is clear' : `Starts about ${when(j.expected_start, now)} if the plate is clear`;
  if (auto) return soon ? (j.auto_wait ? `Starts when ${j.auto_wait}` : 'Starts now') : `Starts about ${when(j.expected_start, now)}`;
  return soon ? 'Ready now (start by hand)' : `Ready about ${when(j.expected_start, now)} (start by hand)`;
}

// What a job needs from the rest of the page, read from the printer list (api.printers()).
function env(ctx, printers) {
  const names = {}, models = {}, installed = {}, starts = {}, plates = {}, manual = {};
  for (const p of printers || []) {
    names[p.serial] = p.name; models[p.serial] = p.model; installed[p.serial] = p.nozzle?.diameter; plates[p.serial] = p.plate || ''; manual[p.serial] = !!p.plate_manual;
    if (p.start && p.start_job) starts[p.start_job] = p.start;
  }
  const label = (target) => (target === 'any' ? 'Any compatible printer' : names[target] || target);
  const isAdminFor = (j) => ctx.me.is_admin || (j.target === 'any' ? ctx.managesAny() : ctx.canManage(j.target));
  const isOwn = (j) => j.owner_user_id === ctx.me.user_id;
  // Why a waiting job cannot start: its nozzle is not the one in the printer. An unknown installed nozzle never blocks.
  function nozzleWhy(j) {
    if (!j.nozzle || j.kind === 'dry') return '';
    const serials = j.target === 'any' ? Object.keys(models).filter((s) => models[s] === j.model) : [j.target];
    const have = serials.map((s) => installed[s]);
    if (!have.length || have.some((d) => !d || Number(d) === Number(j.nozzle))) return '';
    return `This job needs a ${j.nozzle} mm nozzle; the printer has ${have[0]} mm.`;
  }
  // Why a waiting job may not fit the printer's plate. An unknown plate shows nothing here; the start dialog asks for it.
  function plateWhy(j) {
    if (!j.bed || j.kind === 'dry') return '';
    const serials = j.target === 'any' ? Object.keys(models).filter((s) => models[s] === j.model) : [j.target];
    const have = serials.map((s) => plates[s]);
    if (!have.length || have.some((x) => !x || x === j.bed)) return '';
    return `This job is sliced for the ${j.bed}; the printer has the ${have[0]}.`;
  }
  // yes: a candidate printer has the job's plate; no: all have another one; unknown: the plate of a printer is not set.
  function plateState(j) {
    if (!j.bed || j.kind === 'dry') return '';
    const serials = j.target === 'any' ? Object.keys(models).filter((s) => models[s] === j.model) : [j.target];
    if (!serials.length) return '';
    return serials.some((s) => plates[s] === j.bed) ? 'yes' : plateWhy(j) ? 'no' : 'unknown';
  }
  // One click to reslice for the plate the printer has. It always takes its place in the row (hidden when it does not apply), so the row keeps its height.
  function resliceButton(j) {
    if (!j.slice_job || !j.bed || j.kind === 'dry' || !(isAdminFor(j) || isOwn(j))) return null;
    const bad = plateState(j) === 'no', plate = bad ? plates[j.target === 'any' ? Object.keys(models).find((s) => models[s] === j.model) : j.target] : j.bed;
    const b = btn('Reslice for ' + shortPlate(plate), () => resliceForPlate(ctx, j, plate), 'sm', { 'data-reslice-plate': '' });
    if (!bad) { b.style.visibility = 'hidden'; b.disabled = true; b.tabIndex = -1; b.setAttribute('aria-hidden', 'true'); }
    return b;
  }
  return { names, models, starts, plates, manual, label, isAdminFor, isOwn, nozzleWhy, plateWhy, plateState, resliceButton };
}

// A failed call puts the box back, because the unchanged list is not redrawn.
export function autoToggle(j, refresh) {
  const box = h('input', { type: 'checkbox', checked: !!j.auto_start, 'data-auto-start': '' });
  box.addEventListener('change', async () => {
    const on = box.checked;
    if (await attempt(() => api.jobAction(j.id, 'auto-start', { on }), on ? 'Auto-start on' : 'Auto-start off')) refresh(); else box.checked = !on;
  });
  return h('label', { class: 'check-inline', title: AUTO_HINT }, box, 'Auto-start');
}

// The lines under the title that say when and whether a waiting job starts. o: { ctx, printers, refresh }
export function startLines(j, o) {
  const e = env(o.ctx, o.printers), waiting = j.state === 'queued';
  const ex = expectedText(j), place = placementText(j);
  const waitsInLine = j.auto_start && !j.auto_hold && j.expected_start != null && j.expected_start * 1000 <= Date.now() + 60000;
  return {
    lines: [
      ex && h('small', { class: 'expected', 'data-expected': '' }, ex),
      // One line that never wraps, so a row keeps its height when measuring turns into ready.
      place && h('small', { class: 'placement', 'data-placement': j.placement.status, title: place }, place),
      waiting && j.auto_hold && h('small', { class: 'auto-hold', 'data-auto-hold': '' }, j.auto_recheck_at
        ? `Next plate check ${when(j.auto_recheck_at, Date.now())}. ${j.auto_hold}` : `Auto-start stopped: ${j.auto_hold}`),
      waiting && j.auto_start && !j.auto_hold && j.auto_wait && !waitsInLine && h('small', { class: 'auto-wait', 'data-auto-wait': '' }, `Auto-start waits: ${j.auto_wait}`),
    ],
    // Admins switch it; everyone else sees whether it is on.
    toggle: waiting && e.isAdminFor(j) ? autoToggle(j, o.refresh) : null,
    tag: waiting && !e.isAdminFor(j) && j.auto_start ? h('span', { class: 'auto-tag', title: AUTO_HINT, 'data-auto-tag': '' }, 'Auto-start') : null,
  };
}

// A computed queue row, not a job: the plate must be emptied before `j` can start. o: { ctx, printers, jobs, plates (snapshot), refresh, group, idx }
// It shows while the plate has parts or an unknown state, or when earlier waiting or running jobs of the plan will leave parts.
// The row keeps both lines and the button slot in every state, so it never changes height.
export function clearRow(j, o) {
  if (j.state !== 'queued' || j.placement?.status !== 'clear_first') return null;
  const e = env(o.ctx, o.printers), snap = o.plates || {};
  const serials = j.target === 'any' ? Object.keys(e.models).filter((s) => e.models[s] === j.model) : [j.target];
  const dirty = serials.filter((s) => snap[s] && snap[s].state !== 'empty');
  const earlier = o.idx > 0 || (o.jobs || []).some((x) => STARTED.includes(x.state) && serials.includes(x.printer || x.target));
  if (!dirty.length && !earlier) return null;
  const what = (s) => (snap[s].state === 'parts' && snap[s].parts?.length ? partNames(snap[s].parts) : 'unknown parts');
  const text = dirty.length ? dirty.map((s) => `${e.label(s)}: take off ${what(s)}`).join('; ')
    : `${e.label(j.target)}: parts of the jobs before this one will be on the plate`;
  const admin = e.isAdminFor(j);
  const clear = (s, name) => btn(name, async () => { if (await attempt(() => api.clearPlate(s), 'Plate marked clear')) o.refresh(); }, 'sm primary', { 'data-clear-plate': s });
  const buttons = !admin ? [] : dirty.length ? dirty.map((s) => clear(s, dirty.length > 1 ? `Plate is clear: ${e.label(s)}` : 'Plate is clear'))
    : [clear(serials[0], 'Plate is clear')];
  if (admin && !dirty.length) { const b = buttons[0]; b.style.visibility = 'hidden'; b.disabled = true; b.tabIndex = -1; b.setAttribute('aria-hidden', 'true'); }
  return h('div', { class: 'clearrow', 'data-clear-row': j.id, role: 'status' },
    h('div', { class: 'main' }, h('b', null, 'Clear the plate'), h('small', { title: text }, text)), buttons.length ? h('div', { class: 'acts' }, buttons) : null);
}

export function startDialog(ctx, j, o) {
  const e = env(ctx, o.printers);
  if (j.kind === 'dry') {
    const d = j.dry;
    return modal('Start drying?', (close) => h('div', { class: 'body' },
      h('p', { style: 'margin:0' }, `${e.label(j.target)}, ${unitName(d)}: ${d.filament || 'any filament'} at ${d.temp}°C for ${d.hours} h.`),
      h('p', { class: 'muted', style: 'margin:0' }, 'The AMS heats up. Prints on this printer wait until the drying ends or you stop it.'),
      h('div', { class: 'row', style: 'gap:8px' },
        btn('Start drying', async () => { if (await attempt(() => api.startJob(j.target, j.id), 'Drying started')) { close(true); o.refresh(); } }, 'primary'),
        btn('Cancel', () => close(false)))));
  }
  const candidates = Object.entries(e.names).filter(([s]) => ctx.canManage(s) && (j.target === 'any' ? e.models[s] === j.model : s === j.target));
  return modal('Start this job now', (close) => {
    const sure = h('input', { type: 'checkbox' });
    const sel = h('select', null, candidates.map(([s, n]) => h('option', { value: s }, n)));
    const steps = h('div');  // the steps of the start while the request runs
    const sureText = plateSure(j, 'The last print is removed and the right filament is loaded.');
    const sync = () => (go.disabled = !sure.checked || !pick.ok());
    const pick = platePicker(j.bed, e.plates[sel.value], e.manual[sel.value], sync);
    const go = btn('Start print', async () => {
      go.disabled = true;
      const stop = watchStart(sel.value, steps);
      const done = await attempt(async () => api.startJob(sel.value, j.id, await plateForStart(sel.value, pick.sel.value, e.manual[sel.value])), 'Starting');
      stop();
      if (done) { close(true); o.refresh(); } else sync();
    }, 'primary', { disabled: true });
    sure.addEventListener('change', sync);
    sel.addEventListener('change', () => { pick.sel.value = e.manual[sel.value] ? e.plates[sel.value] || '' : ''; pick.draw(); sync(); });
    return h('div', { class: 'body' }, h('p', { class: 'muted', style: 'margin:0' }, j.name || j.source),
      j.target === 'any' && field('Printer', sel),
      j.target !== 'any' && h('p', { style: 'margin:0' }, 'Printer: ', h('b', null, e.label(j.target)), h('span', { hidden: true }, sel)),
      field('Plate in the printer', pick.sel), pick.line,
      h('label', { class: 'check', 'data-plate-sure': '' }, sure, h('span', null, h('b', null, sureText[0]), h('br'), h('small', null, sureText[1]))), go, steps);
  });
}

function moveDialog(ctx, j, o) {
  const e = env(ctx, o.printers);
  return modal('Move job', (close) => {
    const opts = [['any:' + j.model, 'Any compatible ' + (j.model || 'printer')], ...Object.entries(e.names)];
    const sel = h('select', null, opts.map(([v, n]) => h('option', { value: v, selected: v === j.target }, n)));
    return h('div', { class: 'body' }, field('Target printer', sel),
      btn('Move', async () => {
        const v = sel.value, any = v.startsWith('any:');
        if (await attempt(() => api.jobAction(j.id, 'move', any ? { target: 'any', model: v.slice(4) } : { target: v, model: e.models[v] }), 'Job moved')) { close(true); o.refresh(); }
      }, 'primary'));
  });
}

// The plate of the job. The mark has a fixed width, so the text is the same length whether the plate matches or not.
const BED_STATE = { yes: ['var(--accent)', 'The printer has this plate'], no: ['var(--warn)', ''], unknown: ['', 'The build plate of the printer is not set'] };
function bedTag(j, state, why) {
  const [color, title] = BED_STATE[state] || ['', j.bed];
  return h('span', { 'data-bed': '', 'data-plate-match': state || null, title: state === 'no' ? why : title, style: color ? `color:${color}` : null },
    h('span', { style: 'display:inline-block;width:1.1em', 'aria-hidden': 'true' }, state === 'yes' ? '✓' : ''), shortPlate(j.bed));
}

// o: { ctx, printers, jobs (the queue, for reordering), refresh, group (waiting jobs of this list), idx,
//      order: { dragging } when the row can be dragged and moved up or down (the queue list only), list,
//      tl: true for the History item layout (no position column, one-line title, date first), as on the printer page }
export function jobRow(j, o) {
  const { ctx, group, idx, order, tl } = o, e = env(ctx, o.printers);
  const [stl, cls] = stateOf(j);
  const waiting = j.state === 'queued', pending = j.state === 'pending_approval';
  const admin = e.isAdminFor(j), own = e.isOwn(j);
  const canOrder = !!order && (waiting || pending) && (admin || own);
  const act = async (action, body, ok) => { if (await attempt(() => api.jobAction(j.id, action, body), ok)) o.refresh(); };
  // Position is 0-based among the waiting jobs of the same printer (scope), or of all printers for "any" jobs; a user's pool holds only their own jobs.
  const pool = (x0) => poolOf(e, o.jobs, x0);
  const moveTo = (x0, neighbour) => {
    const at = pool(x0).findIndex((x) => x.id === neighbour.id);
    if (at < 0 || neighbour.id === x0.id) return;
    return attempt(() => api.jobAction(x0.id, 'reorder', x0.target === 'any' ? { position: at } : { position: at, scope: x0.target }), undefined).then((ok) => ok && o.refresh());
  };
  const step = (dir) => {
    const scope = group.filter((x) => admin || e.isOwn(x));
    const n = scope[scope.findIndex((x) => x.id === j.id) + dir];
    if (n) moveTo(j, n);
  };
  const acts = [];
  if (canOrder && waiting) acts.push(
    h('button', { class: 'icon-btn', 'aria-label': 'Move up', disabled: idx === 0, onclick: () => step(-1) }, icon('up')),
    h('button', { class: 'icon-btn', 'aria-label': 'Move down', disabled: idx === group.length - 1, onclick: () => step(1) }, icon('down')));
  // A review job is decided on its page: the choice needs the variants and the comments.
  if (pending && admin && j.review) acts.push(btn('Review', () => ctx.go('#/queue/' + j.id), 'sm primary'));
  else if (pending && admin) acts.push(btn('Approve', () => act('approve', undefined, 'Approved'), 'sm primary'), btn('Reject', () => act('reject', undefined, 'Rejected'), 'sm danger'));
  const blocked = waiting ? waitText(j) : '';
  const why = blocked ? blocked + '.' : waiting ? e.nozzleWhy(j) : '';
  const plateWhy = waiting ? e.plateWhy(j) : '';
  if (waiting && admin) acts.push(btn('Start', () => startDialog(ctx, j, o), 'sm', { disabled: !!why, title: why || null }), btn('Skip', () => act('skip', undefined, 'Skipped'), 'sm'),
    j.kind !== 'dry' && btn('Move…', () => moveDialog(ctx, j, o), 'sm'));
  const { lines, toggle, tag } = startLines(j, o);
  const reslicing = waiting && e.resliceButton(j);
  if (reslicing) acts.push(reslicing);
  if (toggle) acts.push(toggle);
  if (j.state === 'drying' && admin) acts.push(btn('Stop drying', () => act('stop', undefined, 'Drying stopped'), 'sm danger'));
  if (['queued', 'pending_approval', 'sending', 'starting', 'printing'].includes(j.state) && (admin || own)) acts.push(btn('Cancel', async () => { if (await confirmCancel(j)) await act('cancel', undefined, cancelledText(j)); }, 'sm danger'));
  const who = tl ? h('span', { class: 'who-tag' }, icon('user', 14), j.owner_name, own && ' (you)')
    : h('span', { class: 'row', style: 'gap:6px' }, h('span', { class: 'avatar' }, (j.owner_name || '?')[0].toUpperCase()), j.owner_name, own && ' (you)');
  const date = h('span', null, dateTime(j.finished_at || j.created_at));
  const el = h('div', { class: 'job' + (tl ? ' tl' : '') + (pending ? ' pending' : ''), draggable: canOrder && waiting ? 'true' : null, 'data-id': j.id },
    tl ? null : canOrder && waiting ? h('div', { class: 'grip', title: 'Drag to reorder', 'aria-hidden': 'true' }, icon('grip')) : h('div', { class: 'pos' }, waiting ? idx + 1 : ''),
    j.kind === 'dry' ? h('div', { class: 'thumb' }, '♨') : thumb(j.plate_png),
    h('div', { class: 'main' },
      h('div', { class: 'row between' }, h('span', { class: 'title', title: j.name || j.source || j.file }, h('a', { href: '#/queue/' + j.id }, j.name || j.source || j.file)),
        h('span', { class: 'row', style: 'gap:6px' }, blocked ? h('span', { title: why, 'data-blocked-pill': '' }, pill('Blocked', 'warn'))
          : why && h('span', { title: why, 'data-nozzle-pill': j.nozzle }, pill(`needs ${j.nozzle} nozzle`, 'warn')),
        plateWhy && h('span', { title: plateWhy, 'data-plate-pill': j.bed, style: 'display:inline-flex' }, pill('Wrong plate', 'warn')), pill(stl, cls))),
      h('div', { class: 'sub' },
        tl ? date : who,
        j.grams != null && h('span', null, j.grams.toFixed(0) + ' g'),
        j.cost != null && h('span', null, money(j.cost)),
        // The blocked text takes what is left of the line, so it never adds a line.
        blocked && h('span', { 'data-blocked': '', title: `${blocked} · asked by ${askedBy(j)}`, style: 'flex:1 1 0;min-width:0;color:var(--warn);overflow:hidden;text-overflow:ellipsis;white-space:nowrap' }, `${blocked} · asked by ${askedBy(j)}`),
        j.bed && j.kind !== 'dry' && bedTag(j, waiting ? e.plateState(j) : '', plateWhy),
        j.kind === 'dry' && h('span', null, `${unitName(j.dry)} · ${j.dry.temp}°C · ${j.dry.hours} h`),
        j.options?.timelapse && h('span', null, 'timelapse'),
        j.options?.quiet && h('span', null, 'quiet'),
        tl && who,
        tag,
        j.name && j.file && j.name !== j.file.replace(/\.gcode\.3mf$/, '') && h('span', null, j.source || j.file),
        !tl && date),
      lines,
      e.starts[j.id] && stepsView(e.starts[j.id]),
      j.error && h('small', { style: 'color:var(--err)' }, j.error)),
    acts.length ? h('div', { class: 'acts' }, acts) : null);
  el.addEventListener('click', (ev) => { if (!ev.target.closest('button, a, input, select, label')) ctx.go('#/queue/' + j.id); });
  if (order) {
    if (canOrder && waiting) {
      el.addEventListener('dragstart', (ev) => { order.dragging = j; el.classList.add('dragging'); ev.dataTransfer.effectAllowed = 'move'; ev.dataTransfer.setData('text/plain', j.id); });
      el.addEventListener('dragend', () => { order.dragging = null; el.classList.remove('dragging'); o.list.querySelectorAll('.over').forEach((x) => x.classList.remove('over')); });
    }
    el.addEventListener('dragover', (ev) => { if (order.dragging && order.dragging.id !== j.id && order.dragging.target === j.target && waiting) { ev.preventDefault(); el.classList.add('over'); } });
    el.addEventListener('dragleave', () => el.classList.remove('over'));
    el.addEventListener('drop', (ev) => { ev.preventDefault(); el.classList.remove('over'); const d = order.dragging; order.dragging = null; if (d) moveTo(d, j); });
  }
  return el;
}

// The same start facts for the job page: why it waits, when it starts and the auto-start switch. null for a job that is not waiting.
export function startCard(j, o) {
  if (j.state !== 'queued') return null;
  const e = env(o.ctx, o.printers), { lines, toggle, tag } = startLines(j, o);
  const blocked = waitText(j), why = blocked ? blocked + '.' : e.nozzleWhy(j), plateWhy = e.plateWhy(j), state = e.plateState(j), reslice = e.resliceButton(j);
  return h('section', { class: 'card stack', style: 'gap:6px', 'data-start-card': '' }, h('div', { class: 'row between' }, h('h2', { style: 'margin:0' }, 'Start'),
    h('span', { class: 'row', style: 'gap:6px' }, blocked ? pill('Blocked', 'warn') : why && pill(`needs ${j.nozzle} nozzle`, 'warn'),
      plateWhy && pill('Wrong plate', 'warn'))),
  state && h('small', { 'data-plate-match': state, style: `color:${plateWhy ? 'var(--warn)' : state === 'yes' ? 'var(--accent)' : 'var(--muted)'};overflow-wrap:anywhere` },
    plateWhy || (state === 'yes' ? `The printer has the ${j.bed}.` : 'The build plate of the printer is not set.')),
  reslice && h('div', null, reslice),
  why && h('small', { style: 'color:var(--warn);overflow-wrap:anywhere' }, blocked ? `${blocked} · asked by ${askedBy(j)}` : why),
  lines, toggle, tag);
}
