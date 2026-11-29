// Access grants (HA admins).
import { api } from '../api.js';
import { h, clear, icon, btn, field, pill, empty, attempt, dateTime, loading, toast } from '../util.js';
import { ago } from './remote.js';

export async function mount(ctx, root) {
  const tableBox = h('div', null, loading()), formBox = h('div'), peersBox = h('div'), remotesBox = h('div');
  let users = [], printers = [], entities = [], grants = [], peers = [], remotes = [], issued = null;  // issued: the pairing code, shown once
  root.append(h('div', { class: 'page-head' }, h('div', null, h('h1', null, 'Access'), h('div', { class: 'sub' }, 'Who may use which printer, and when')), h('a', { class: 'btn', href: '#/setup' }, icon('gear', 18), 'Setup wizard')),
    h('div', { class: 'stack' }, tableBox, formBox, peersBox, remotesBox));
  const pname = (s) => (s === '*' ? 'All printers' : printers.find((p) => p.serial === s)?.name || s);

  async function load() {
    try {
      [grants, users, printers, entities, peers, remotes] = await Promise.all([api.grants(), api.haUsers(), api.printers(),
        api.haEntities(['schedule', 'input_boolean', 'binary_sensor', 'person']), api.peers(), api.remotes()]);
    } catch (e) { clear(tableBox, empty(e.message)); return; }
    draw();
  }

  function draw() {
    const ent = (id) => entities.find((e) => e.entity_id === id);
    clear(tableBox, h('section', { class: 'card' }, h('h2', null, 'Grants'),
      grants.length ? h('table', { class: 'stack-sm' },
        h('thead', null, h('tr', null, ['User', 'Printer', 'Role', 'Until', 'Condition', 'Approval', 'Status', ''].map((t) => h('th', null, t)))),
        h('tbody', null, grants.map((g) => h('tr', null,
          h('td', { 'data-l': 'User' }, h('b', null, g.user_name)),
          h('td', { 'data-l': 'Printer' }, pname(g.printer)),
          h('td', { 'data-l': 'Role' }, g.role),
          h('td', { 'data-l': 'Until' }, g.until ? dateTime(g.until) : 'No end'),
          h('td', { 'data-l': 'Condition' }, g.condition_entity ? h('span', null, ent(g.condition_entity)?.name || g.condition_entity, h('br'), h('small', null, g.condition_entity)) : '–'),
          h('td', { 'data-l': 'Approval' }, g.needs_approval ? pill('needed', 'warn') : '–'),
          h('td', { 'data-l': 'Status' }, pill(g.active ? 'Active' : 'Inactive', g.active ? 'ok' : '')),
          h('td', null, h('button', { class: 'icon-btn', 'aria-label': 'Remove grant for ' + g.user_name, onclick: async () => {
            if (confirm(`Remove access for ${g.user_name} on ${pname(g.printer)}?`) && await attempt(() => api.deleteGrant(g.id), 'Grant removed')) load();
          } }, icon('trash')))))))
        : empty('No grants yet. HA admins always have access.')));
    clear(formBox, form());
    clear(peersBox, peersCard());
    clear(remotesBox, remotesCard());
  }

  function form() {
    const user = h('select', null, users.map((u) => h('option', { value: u.id }, u.name + (u.is_admin ? ' (admin)' : ''))),
      peers.map((p) => h('option', { value: 'peer:' + p.peer }, p.name + ' (peer)')));
    const printer = h('select', null, h('option', { value: '*' }, 'All printers'), printers.map((p) => h('option', { value: p.serial }, p.name)));
    const role = h('select', null, h('option', { value: 'user' }, 'User (own jobs)'));
    const until = h('input', { type: 'datetime-local' });
    const cond = h('input', { type: 'text', list: 'cond-ents', placeholder: 'Search schedule, helper, sensor or person', autocomplete: 'off' });
    const dl = h('datalist', { id: 'cond-ents' }, entities.map((e) => h('option', { value: e.entity_id }, `${e.name} (${e.state})`)));
    const appr = h('input', { type: 'checkbox' });
    cond.style.cssText = 'flex:1;min-width:0';
    const mkSwitch = btn([icon('plus', 18), 'Create switch'], async () => {
      const made = await attempt(() => api.createSwitch(user.value, printer.value), 'Switch created');
      if (!made) return;
      // HA lists the new entity a moment later, so the form adds it itself; the add-grant check needs it in `entities`.
      if (!entities.some((e) => e.entity_id === made.entity_id)) {
        entities.push(made);
        dl.append(h('option', { value: made.entity_id }, `${made.name} (${made.state})`));
      }
      cond.value = made.entity_id;
    });
    return h('section', { class: 'card' }, h('h2', null, 'Add grant'),
      h('div', { class: 'form' },
        h('div', { class: 'form two' }, field('User or peer', user), field('Printer', printer), field('Role', role),
          field('Until', until, 'Leave empty for no end date.')),
        field('Only while this entity is on', h('div', { class: 'row', style: 'flex-wrap:nowrap' }, cond, mkSwitch), 'Optional. A schedule, helper, binary sensor or person decides when the grant applies. Create switch makes a new helper switch for the chosen user and printer.'), dl,
        h('label', { class: 'check' }, appr, h('span', null, h('b', null, 'Jobs need approval'), h('br'), h('small', null, 'An admin approves each job before it can print.'))),
        h('div', null, btn([icon('plus', 18), 'Add grant'], async () => {
          if (cond.value && !entities.some((e) => e.entity_id === cond.value)) return attempt(() => { throw new Error('Pick the condition from the list, or clear it.'); });
          const body = { user_id: user.value, printer: printer.value, role: role.value, needs_approval: appr.checked };
          if (until.value) body.until = new Date(until.value).toISOString();
          if (cond.value) body.condition_entity = cond.value;
          if (await attempt(() => api.addGrant(body), 'Grant added')) load();
        }, 'primary'))));
  }

  function peersCard() {
    const name = h('input', { type: 'text', maxlength: 40, placeholder: 'Name of the other install, e.g. Tillmann', autocomplete: 'off' });
    const code = issued && h('div', { class: 'stack-sm' },
      h('b', null, 'Pairing code for ' + issued.name),
      h('p', { class: 'muted', style: 'margin:0' }, 'Shown once. Give it to them; they paste it into their Druckwerk. Then add a grant for the peer above.'),
      h('div', { class: 'row', style: 'flex-wrap:nowrap' }, h('input', { type: 'text', readonly: true, value: issued.code, style: 'flex:1;min-width:0', 'aria-label': 'Pairing code' }),
        btn('Copy', () => navigator.clipboard?.writeText(issued.code).then(() => toast('Copied', 'ok'), () => toast('Copy failed', 'error')), 'sm'),
        btn('Done', () => { issued = null; draw(); }, 'sm')));
    return h('section', { class: 'card' }, h('h2', null, 'Peers'),
      h('p', { class: 'muted', style: 'margin:0 0 8px' }, 'Other Druckwerk installs that share a printer queue through the plates repo. A peer is never an admin; grants decide what it may do.'),
      code,
      peers.length ? h('table', { class: 'stack-sm' },
        h('thead', null, h('tr', null, ['Name', 'Added', ''].map((t) => h('th', null, t)))),
        h('tbody', null, peers.map((p) => h('tr', null,
          h('td', { 'data-l': 'Name' }, h('b', null, p.name)),
          h('td', { 'data-l': 'Added' }, dateTime(p.created_at)),
          h('td', null, h('button', { class: 'icon-btn', 'aria-label': 'Remove peer ' + p.name, onclick: async () => {
            if (confirm(`Remove peer ${p.name} and its grants?`) && await attempt(() => api.deletePeer(p.peer), 'Peer removed')) load();
          } }, icon('trash')))))))
        : empty('No peers yet.'),
      h('div', { class: 'form' }, field('Add a peer', name),
        h('div', null, btn([icon('plus', 18), 'Add peer'], async () => {
          const made = await attempt(() => api.addPeer(name.value), 'Peer added');
          if (made) { issued = made; load(); }
        }, 'primary'))));
  }

  function remotesCard() {
    const code = h('input', { type: 'text', placeholder: 'dwpeer1.…', autocomplete: 'off', spellcheck: 'false' });
    const token = h('input', { type: 'password', placeholder: 'GitHub token with contents read and write on the repo', autocomplete: 'off' });
    return h('section', { class: 'card', id: 'remotes-card' }, h('h2', null, 'Shared printers'),
      h('p', { class: 'muted', style: 'margin:0 0 8px' }, 'Printers of another Druckwerk install, shared with you through its plates repo. Ask its admin for a pairing code. They show on the Printers page and in New print.'),
      remotes.length ? h('table', { class: 'stack-sm' },
        h('thead', null, h('tr', null, ['Host', 'Repo', 'Printers', 'Last read', ''].map((t) => h('th', null, t)))),
        h('tbody', null, remotes.map((r) => h('tr', null,
          h('td', { 'data-l': 'Host' }, h('b', null, r.host)),
          h('td', { 'data-l': 'Repo' }, r.repo),
          h('td', { 'data-l': 'Printers' }, String(r.printers)),
          h('td', { 'data-l': 'Last read' }, r.last_error ? [pill('Cannot read', 'err'), h('br'), h('small', { class: 'muted' }, r.last_error)] : r.last_poll ? ago(r.last_poll) : 'Not yet'),
          h('td', null, h('button', { class: 'icon-btn', 'aria-label': 'Remove ' + r.host, onclick: async () => {
            if (confirm(`Stop using the printers of ${r.host}? Jobs already sent stay in its queue.`) && await attempt(() => api.deleteRemote(r.repo), 'Removed')) load();
          } }, icon('trash')))))))
        : empty('No shared printers yet.'),
      h('div', { class: 'form' }, field('Pairing code', code), field('GitHub token', token, 'Stored on this install only. It is never shown again.'),
        h('div', null, btn([icon('plus', 18), 'Connect'], async () => {
          if (await attempt(() => api.addRemote(code.value, token.value), 'Connected')) load();
        }, 'primary'))));
  }
  load();
}
