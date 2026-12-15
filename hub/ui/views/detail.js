// One layout for a print and its Druckwerk job: used by the history and the queue detail views.
// Every block is optional; a block with nothing to show is left out.
import { api } from '../api.js';
import { h, clear, icon, btn, pill, field, swatch, attempt, toast, dateTime, durSec, money, thumb } from '../util.js';
import { gcodePreview } from './preview.js';

export const OPTION_LABELS = {
  timelapse: 'Timelapse', use_ams: 'Use AMS', bed_leveling: 'Bed leveling', flow_cali: 'Flow dynamics calibration',
  vibration_cali: 'Vibration calibration', layer_inspect: 'First layer inspection', nozzle_offset_cali: 'Nozzle offset calibration',
  bed_type: 'Build plate in the printer', ext_change_assist: 'External spool change assist', quiet: 'Quiet mode',
};
const TRI = ['bed_leveling', 'flow_cali', 'nozzle_offset_cali'];
const BED_TYPES = [['auto', 'Auto'], ['cool_plate', 'Cool Plate'], ['eng_plate', 'Engineering Plate'], ['hot_plate', 'High Temp Plate'], ['textured_plate', 'Textured PEI Plate'], ['supertack_plate', 'Supertack Plate'], ['3d_effect_plate', '3D Effect Plate']];
const QUALITY = { good: 'Good', better: 'Better', best: 'Best' };
const shown = (k, v) => (k === 'bed_type' ? BED_TYPES.find(([x]) => x === v)?.[1] || v : v === true ? 'On' : v === false ? 'Off' : v === 'auto' ? 'Auto' : String(v));

// The source model of a job as a download link; the row always shows, so the facts do not move when it is missing.
export function sourceModel(j) {
  if (!j || j.kind === 'dry' || !j.file) return null;
  if (!j.source_model) return h('span', { class: 'muted', 'data-no-source': '' }, 'No source model stored');
  const name = j.source_model.replace(/_[0-9a-f]{6}(?=\.[^.]+$)/, '');
  return h('a', { href: api.queueSourceUrl(j.id), download: name, 'data-source-model': '' }, name);
}

// A definition list that skips rows without a value.
export function facts(rows) {
  const rs = rows.filter(([, v]) => v != null && v !== false && v !== '' && !(Array.isArray(v) && !v.length));
  return rs.length ? h('dl', { class: 'kv' }, rs.map(([k, v]) => [h('dt', null, k), h('dd', null, v)])) : null;
}

export function card(title, ...body) {
  const kids = body.flat(Infinity).filter(Boolean);
  return kids.length ? h('section', { class: 'card stack', style: 'gap:10px' }, h('h2', { style: 'margin:0' }, title), kids) : null;
}

const tray = (t) => t && (t.ams != null && t.id != null ? `AMS ${+t.ams + 1}·${+t.id + 1}` : '') + (t.type ? ` ${t.type}` : '');

// Print options and slice of a job, as the person chose them.
export function settingsCards(job) {
  if (!job) return [];
  const sl = job.slice || {};
  const opts = job.options && Object.keys(job.options).length ? facts(Object.entries(job.options).filter(([k]) => OPTION_LABELS[k]).map(([k, v]) => [OPTION_LABELS[k], shown(k, v)])) : null;
  const fil = (sl.filaments || []).map((f) => h('span', { class: 'row', style: 'gap:6px;justify-content:flex-end' }, swatch(f.colour, 14), `${f.type} · ${(+f.grams || 0).toFixed(1)} g`));
  const slice = facts([
    ['Quality', QUALITY[sl.quality] || sl.quality], ['Process', sl.process], ['Filament preset', sl.filament], ['Build plate', sl.bed],
    ['Tray', tray(sl.tray)], ['Print time', sl.seconds ? durSec(sl.seconds) : null], ['Filament', fil], ['Model', sl.model]]);
  return [card('Print options', opts), card('Slice', slice)];
}

export function plateImage(...srcs) {
  return thumb(srcs, 'detail-img', { loading: 'eager' });
}

// The 3D preview of a queue job's own file. The card shows at once with a note, so the page does not move when the G-code arrives.
// placement: the job's plan (shift, old parts, keep-out) when it has one; the G-code file itself is unshifted.
export function previewCard(jobId, placement) {
  if (!jobId) return null;
  const note = h('p', { class: 'muted', style: 'margin:0' }, 'Loading the 3D preview…');
  const box = h('section', { class: 'card stack', style: 'gap:10px' }, h('h2', { style: 'margin:0' }, '3D preview'), note);
  const prev = gcodePreview();
  api.queueGcode(jobId).then((t) => { note.remove(); box.append(prev); return prev.load(t, { placement }); })
    .catch((e) => { note.textContent = 'The 3D preview could not be loaded: ' + e.message; });
  return box;
}

// The slice job as the slicer still keeps it (model and result); null when it is gone.
export async function sliceSource(job) {
  if (!job?.slice_job) return null;
  try { const s = await api.job(job.slice_job); return s.state === 'done' ? s : null; } catch { return null; }
}

// Reslice: New print opens with the same model and settings. The model is the slicer job that is still stored.
export function reslice(ctx, job, source) {
  const sl = job.slice || {};
  ctx.reslice = { slice_job: job.slice_job, model: sl.model || source?.filename, name: job.name, options: job.options, target: job.target,
    printer_model: job.model, quality: sl.quality, tray: sl.tray, bed: sl.bed };
  ctx.go('#/new');
}

// Reslice for the plate the printer has: New print slices the old quality by itself, queues it in the old place and cancels the old job.
export async function resliceForPlate(ctx, job, plate) {
  const source = await sliceSource(job), sl = job.slice || {};
  if (!source) return toast('The model is no longer stored. Choose it again.', 'error');
  const key = BED_TYPES.find(([, label]) => label === plate)?.[0], opts = job.options || {};
  ctx.reslice = { slice_job: job.slice_job, model: sl.model || source.filename, name: job.name, target: job.target, printer_model: job.model,
    options: key && opts.bed_type && opts.bed_type !== 'auto' ? { ...opts, bed_type: key } : opts,
    quality: sl.quality || 'better', tray: sl.tray, bed: plate, auto: true, replace: job.id };
  ctx.go('#/new');
}

// New print job with the same settings: the stored file goes into the queue again with the print's target and options.
export async function sameJob(ctx, id) {
  const r = await attempt(() => api.historyQueue(id), 'Added to the queue');
  if (r) ctx.go('#/queue/' + r.id);
}

const FROM = { slice: 'Read from the sliced file.', saved: 'Saved when the job was queued.', cloud: 'Read from the file of the printer cloud task.' };
const TASK_FACTS = [['title', 'Title'], ['design_title', 'Design title'], ['plate', 'Plate'], ['status_code', 'Status code'], ['model_id', 'modelId'],
  ['profile_id', 'profileId'], ['design_id', 'designId']];

// All slicing settings of a print: the curated groups, then every key. `data` is GET /api/history/{id}/settings.
export function slicingCard(data, job) {
  if (!data.available) {
    const rec = facts(TASK_FACTS.map(([k, l]) => [l, data.task?.[k]]));
    return card('Slicing settings', h('p', { class: 'muted', style: 'margin:0' }, 'No slicing settings for this print. ' + (data.reason || '')),
      rec && h('h3', { style: 'margin:6px 0 0' }, 'What the printer cloud record has'), rec);
  }
  const groups = data.groups.map((g) => h('section', { class: 'sgroup' }, h('h3', null, g.title),
    facts(g.rows.map((r) => [r.label, r.unit ? `${r.value} ${r.unit}` : r.value]))));
  const q = h('input', { type: 'search', placeholder: 'Find a setting', 'aria-label': 'Find a setting' });
  const list = h('dl', { class: 'kv allkeys' });
  const draw = () => {
    const f = q.value.trim().toLowerCase();
    clear(list, data.all.filter(([k, v]) => !f || k.includes(f) || v.toLowerCase().includes(f)).map(([k, v]) => [h('dt', null, k), h('dd', null, v)]));
  };
  q.addEventListener('input', draw);
  let drawn = false;
  const all = h('details', { class: 'allsettings', ontoggle: (e) => { if (e.target.open && !drawn) { drawn = true; draw(); } } },
    h('summary', null, `All settings (${data.all.length})`), q, list);
  const gone = !data.can_reprint && job ? 'The sliced file is gone. The button below opens New print with the same printer and options; choose the model again.' : null;
  return card('Slicing settings', h('div', { class: 'sgroups' }, groups), all,
    h('p', { class: 'muted', style: 'margin:0;font-size:13px' }, [FROM[data.source], gone].filter(Boolean).join(' ')));
}

// Editable print options; get() returns the options that differ from `options`.
export function optionsEditor(options, onInput) {
  const keys = Object.keys(OPTION_LABELS).filter((k) => k in options), now = { ...options };
  const set = (k, v) => { now[k] = v; onInput?.(); };
  const rows = keys.map((k) => {
    if (TRI.includes(k) || k === 'bed_type') {
      const opts = k === 'bed_type' ? BED_TYPES : [['true', 'On'], ['false', 'Off'], ['auto', 'Auto']];
      const cur = String(now[k]);
      return field(OPTION_LABELS[k], h('select', { 'data-opt': k, onchange: (e) => set(k, k === 'bed_type' || e.target.value === 'auto' ? e.target.value : e.target.value === 'true') },
        opts.map(([v, l]) => h('option', { value: v, selected: v === cur }, l))));
    }
    return h('label', { class: 'check' }, h('input', { type: 'checkbox', 'data-opt': k, checked: now[k], onchange: (e) => set(k, e.target.checked) }), h('span', null, h('b', null, OPTION_LABELS[k])));
  });
  return { node: h('div', { class: 'form two' }, rows), get: () => Object.fromEntries(Object.entries(now).filter(([k, v]) => v !== options[k])) };
}

export const back = (href, label) => h('a', { class: 'btn sm', href, style: 'margin-bottom:12px;align-self:start' }, icon('back', 16), label);

// The page: heading with pills, then the cards, then the actions.
export function page({ title, sub, pills, facts: f, image, blocks, actions }) {
  return h('div', { class: 'stack detail' },
    h('div', { class: 'page-head', style: 'margin:0' }, h('div', null, h('h1', { style: 'overflow-wrap:anywhere' }, title), sub && h('div', { class: 'sub' }, sub)),
      h('div', { class: 'row' }, pills)),
    h('div', { class: 'detail-top' }, image, card('Details', f)),
    blocks,
    actions && actions.filter(Boolean).length ? h('div', { class: 'row', style: 'gap:8px' }, actions) : null);
}

export { btn, pill, dateTime, durSec, money, clear };
