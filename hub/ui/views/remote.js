// A shared printer: another install's printer, as that host last wrote it (state.json). Read-only except for this install's own jobs.
import { api } from '../api.js';
import { h, icon, btn, pill, attempt, dur } from '../util.js';
import { statusPill } from './common.js';

const STATE = { pending_approval: ['Needs approval', 'warn'], queued: ['Queued', ''], sending: ['Sending', 'ok'], starting: ['Starting', 'ok'], printing: ['Printing', 'ok'], drying: ['Drying', 'ok'],
  done: ['Done', 'ok'], failed: ['Failed', 'err'], cancelled: ['Cancelled', ''] };
const STALE_READ = 3 * 60;  // the app reads every minute: three minutes without a read means GitHub or this install had trouble
const STALE_HOST = 20 * 60;  // the host writes at least every 15 minutes

export function ago(sec, now = Date.now() / 1000) {
  const s = Math.max(0, Math.round(now - sec));
  return s < 60 ? 'just now' : s < 3600 ? Math.floor(s / 60) + ' min ago' : s < 86400 ? Math.floor(s / 3600) + ' h ago' : Math.floor(s / 86400) + ' d ago';
}
// Labels that count up are redrawn in place, on a timer, so the card keeps its shape.
export const tickAgo = (root) => root.querySelectorAll('[data-ago]').forEach((el) => { el.textContent = el.dataset.prefix + ago(+el.dataset.ago); });
const when = (sec, prefix = '') => h('span', { 'data-ago': sec, 'data-prefix': prefix }, prefix + ago(sec));

// Own jobs first in the order the host would start them; position is the place among the host's waiting jobs.
const ownWaiting = (rp) => rp.state.queue.filter((j) => j.peer === rp.peer && j.position != null).sort((a, b) => a.position - b.position);

function queueRow(rp, j, o) {
  const own = j.peer === rp.peer, mine = ownWaiting(rp), at = mine.indexOf(j);
  const asked = rp.requests.find((r) => r.job_id === j.id);
  const [label, cls] = STATE[j.state] || [j.state, ''];
  const ask = async (fn, text) => {
    if (await attempt(fn, text + ' ' + rp.host)) o.refresh();
  };
  const acts = own && h('div', { class: 'acts' },
    j.position != null && h('button', { class: 'icon-btn', 'aria-label': 'Move up', disabled: !!asked || at < 1, onclick: () => ask(() => api.remoteMove(rp.serial, j.id, at - 1), 'Move requested, waiting for') }, icon('up')),
    j.position != null && h('button', { class: 'icon-btn', 'aria-label': 'Move down', disabled: !!asked || at < 0 || at === mine.length - 1, onclick: () => ask(() => api.remoteMove(rp.serial, j.id, at + 1), 'Move requested, waiting for') }, icon('down')),
    btn('Cancel', () => ask(() => api.remoteCancel(rp.serial, j.id), 'Cancel requested, waiting for'), 'sm danger', { disabled: !!asked }));
  return h('div', { class: 'rjob' + (own ? ' own' : ''), 'data-id': j.id },
    h('div', { class: 'pos' }, j.position != null ? j.position + 1 : ''),
    h('div', { class: 'main' },
      h('div', { class: 'row between' }, h('span', { class: 'title' }, j.name), pill(label, cls)),
      h('small', { class: 'muted' }, own ? 'Yours' : j.owner_name || 'Another user', asked ? ` · ${asked.action} requested, waiting for ${rp.host}` : ''),
      j.error && h('small', { style: 'color:var(--err)' }, j.error)),
    acts || null);
}

// Results of this install's own jobs and requests, newest first.
function recent(rp) {
  const mine = (x) => x.peer === rp.peer;
  const items = [
    ...rp.state.done.filter(mine).map((d) => ({ at: d.finished_at, text: d.name, pill: STATE[d.state] || [d.state, ''], note: d.error })),
    ...rp.state.rejected.filter(mine).map((r) => ({ at: r.at, text: r.file, pill: ['Rejected', 'err'], note: r.error })),
    ...rp.state.requests.filter((r) => mine(r) && !r.ok).map((r) => ({ at: r.at, text: 'Request', pill: ['Refused', 'err'], note: r.error })),
  ].sort((a, b) => (b.at || 0) - (a.at || 0)).slice(0, 4);
  return items.map((i) => h('div', { class: 'rres' },
    h('div', { class: 'row between' }, h('span', { class: 'title' }, i.text), pill(...i.pill)),
    h('small', { class: 'muted' }, i.at ? when(i.at) : '', i.note ? ' · ' + i.note : '')));
}

export function remoteCard(rp, o) {
  const s = rp.state, now = Date.now() / 1000;
  const late = now - rp.read_at > STALE_READ || rp.error, quiet = !late && now - s.updated_at > STALE_HOST;
  const pct = s.progress ?? 0, busy = s.online && (s.status === 'running' || s.status === 'pause');
  const waiting = rp.sent.map((x) => h('div', { class: 'rjob sent', 'data-folder': x.folder },
    h('div', { class: 'pos' }, icon('upload', 14)),
    h('div', { class: 'main' }, h('div', { class: 'row between' }, h('span', { class: 'title' }, x.name), pill('Sent', 'warn')),
      h('small', { class: 'muted' }, `sent, waiting for ${rp.host} · `, when(x.sent_at)))));
  const queue = s.queue.map((j) => queueRow(rp, j, o));
  const res = recent(rp);
  return h('section', { class: 'card rcard', 'data-serial': rp.serial, 'aria-label': `${s.name}, shared by ${rp.host}` },
    h('div', { class: 'rhead' },
      h('div', null, h('h2', { style: 'margin:0' }, s.name), h('small', null, `${s.model}${s.nozzle ? ' · ' + s.nozzle + ' mm' : ''}`)),
      h('div', { class: 'rpills' }, pill([icon('link', 14), ' Shared'], 'shared'), statusPill({ online: s.online, status: s.status }))),
    h('small', { class: 'muted' }, 'Host: ', h('b', null, rp.host)),
    h('div', { class: 'pbar' },
      h('div', { class: 'top' }, h('b', null, busy ? pct + '%' : s.online ? 'Not printing' : 'Offline'), h('small', null, busy && s.remaining_min != null ? dur(s.remaining_min) + ' left' : '')),
      h('div', { class: 'bar' }, h('i', { style: `width:${busy ? pct : 0}%` }))),
    h('small', { class: 'rupd' + (late || quiet ? ' late' : ' muted'), title: rp.error || null },
      late ? ['Last read ', when(rp.read_at), ' · host updated ', when(s.updated_at)]
        : [quiet ? 'No update from the host app since ' : '', when(s.updated_at, quiet ? '' : 'updated ')]),
    h('div', { class: 'rqueue' },
      h('div', { class: 'tag' }, 'Queue'),
      waiting.length + queue.length ? [...queue, ...waiting] : h('small', { class: 'muted' }, 'Nothing waiting.')),
    res.length > 0 && h('div', { class: 'rqueue' }, h('div', { class: 'tag' }, 'Recent'), res));
}
