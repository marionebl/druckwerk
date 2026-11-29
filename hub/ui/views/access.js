// Access grants (HA admins).
import { api } from '../api.js';
import { h, clear, icon, btn, field, pill, empty, attempt, dateTime, loading, toast } from '../util.js';
import { ago } from './remote.js';

let ghCache = null;  // the last GitHub state, so the card draws at once on the next visit

export async function mount(ctx, root) {
  const tableBox = h('div', null, loading()), formBox = h('div'), githubBox = h('div'), peersBox = h('div'), remotesBox = h('div');
  let users = [], printers = [], entities = [], grants = [], peers = [], remotes = [], issued = null;  // issued: the pairing code, shown once
  let gh = ghCache, repos = [], ghTimer = null;
  root.append(h('div', { class: 'page-head' }, h('div', null, h('h1', null, 'Access'), h('div', { class: 'sub' }, 'Who may use which printer, and when')), h('a', { class: 'btn', href: '#/setup' }, icon('gear', 18), 'Setup wizard')),
    h('div', { class: 'stack' }, tableBox, formBox, githubBox, peersBox, remotesBox));
  const pname = (s) => (s === '*' ? 'All printers' : printers.find((p) => p.serial === s)?.name || s);

  async function load() {
    try {
      [grants, users, printers, entities, peers, remotes] = await Promise.all([api.grants(), api.haUsers(), api.printers(),
        api.haEntities(['schedule', 'input_boolean', 'binary_sensor', 'person']), api.peers(), api.remotes()]);
    } catch (e) { clear(tableBox, empty(e.message)); return; }
    draw();
    refreshGh();
  }

  // The GitHub card: its state comes from its own route, polled every 3 s while a login code waits.
  async function refreshGh() {
    clearTimeout(ghTimer);
    const sig = () => JSON.stringify([gh?.connected, gh?.queue_repo, gh?.own_token, repos]), before = sig();
    try { gh = ghCache = await api.github(); } catch { return; }
    if (gh.connected && !gh.own_token) { try { repos = await api.githubRepos(); } catch { repos = []; } }
    clear(githubBox, githubCard());
    if (before !== sig()) { clear(peersBox, peersCard()); clear(formBox, form()); clear(remotesBox, remotesCard()); }
    if (gh.pending) ghTimer = setTimeout(() => { if (root.isConnected) refreshGh(); }, 3000);
  }

  const hostSteps = () => gh?.configured && gh.connected && !gh.own_token;

  function githubCard() {
    if (!gh?.configured) return null;
    let body;
    if (gh.pending) {
      body = [h('div', { class: 'row', style: 'flex-wrap:nowrap;align-items:center' },
        h('b', { 'aria-label': 'Login code', style: 'font:600 32px/1.2 ui-monospace,monospace;letter-spacing:.1em' }, gh.pending.user_code),
        btn('Copy', () => navigator.clipboard?.writeText(gh.pending.user_code).then(() => toast('Copied', 'ok'), () => toast('Copy failed', 'error')), 'sm')),
      h('p', { style: 'margin:8px 0' }, h('a', { href: gh.pending.verification_uri, target: '_blank', rel: 'noopener' }, 'Open github.com/login/device'), ' and enter the code.'),
      h('p', { class: 'muted', style: 'margin:0;min-height:1.4em' }, 'Waiting for GitHub…')];
    } else if (gh.connected) {
      body = [h('div', { class: 'row', style: 'flex-wrap:nowrap;align-items:center;justify-content:space-between' },
        h('span', null, 'Logged in as ', h('b', null, gh.login)),
        btn('Log out', async () => { if (await attempt(() => api.githubLogout())) refreshGh(); }, 'sm')),
      h('p', { class: 'muted', style: 'margin:8px 0 0;min-height:1.4em' }, gh.error || '')];
    } else {
      body = [h('p', { class: 'muted', style: 'margin:0 0 8px' }, 'Log in to share a printer queue without GitHub tokens.'),
        h('div', null, btn('Log in with GitHub', async () => { if (await attempt(() => api.githubLogin())) refreshGh(); }, 'primary')),
        h('p', { class: 'muted', style: 'margin:8px 0 0;min-height:1.4em', role: 'status' }, gh.error || '')];
    }
    return h('section', { class: 'card', id: 'github-card' }, h('h2', null, 'GitHub'), body);
  }

  function hostStepsView() {
    const link = (href, text) => h('a', { href, target: '_blank', rel: 'noopener' }, text);
    const pick = h('select', { 'aria-label': 'Shared repo' }, h('option', { value: '' }, 'Choose a repo'),
      repos.filter((r) => r.push).map((r) => h('option', { value: r.full_name, selected: r.full_name === gh.queue_repo }, r.full_name)));
    return h('div', { class: 'stack-sm', id: 'host-steps' },
      h('b', null, 'Set up the shared repo'),
      h('ol', { style: 'margin:0;padding-left:20px' },
        h('li', null, link(gh.new_repo_url, 'Create the repo'), ' (private).'),
        h('li', null, link(gh.install_url, 'Install the app on it'), '.'),
        h('li', null, 'Pick the repo here.')),
      h('div', { class: 'row', style: 'flex-wrap:nowrap' }, pick,
        btn('Refresh', async () => { repos = await attempt(() => api.githubRepos()) || repos; clear(peersBox, peersCard()); }, 'sm'),
        btn('Save', async () => { if (await attempt(() => api.setQueueRepo(pick.value), 'Saved')) refreshGh(); }, 'sm')),
      h('p', { class: 'muted', style: 'margin:0;min-height:1.4em' }, gh.queue_repo ? 'Saved repo: ' + gh.queue_repo : 'No repo saved yet.'));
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
    clear(githubBox, githubCard());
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
    const ghUser = hostSteps() && h('input', { type: 'text', maxlength: 39, placeholder: 'GitHub user name', autocomplete: 'off', spellcheck: 'false' });
    const invite = issued?.invite && ({ invited: `Invited ${issued.invite.user} to the repo.`, member: `${issued.invite.user} already has access to the repo.` }[issued.invite.status]
      || `Could not invite ${issued.invite.user}: ${issued.invite.message}. Invite them on GitHub.`);
    const code = issued && h('div', { class: 'stack-sm' },
      h('b', null, 'Pairing code for ' + issued.name),
      invite && h('p', { class: 'muted', style: 'margin:0' }, invite),
      h('p', { class: 'muted', style: 'margin:0' }, 'Shown once. Give it to them; they paste it into their Druckwerk. Then add a grant for the peer above.'),
      h('div', { class: 'row', style: 'flex-wrap:nowrap' }, h('input', { type: 'text', readonly: true, value: issued.code, style: 'flex:1;min-width:0', 'aria-label': 'Pairing code' }),
        btn('Copy', () => navigator.clipboard?.writeText(issued.code).then(() => toast('Copied', 'ok'), () => toast('Copy failed', 'error')), 'sm'),
        btn('Done', () => { issued = null; draw(); }, 'sm')));
    return h('section', { class: 'card' }, h('h2', null, 'Peers'),
      h('p', { class: 'muted', style: 'margin:0 0 8px' }, 'Other Druckwerk installs that share a printer queue through the plates repo. A peer is never an admin; grants decide what it may do.'),
      hostSteps() ? hostStepsView() : null,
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
        ghUser ? field('Their GitHub user name', ghUser, 'Optional. They get an invitation to the repo.') : null,
        h('div', null, btn([icon('plus', 18), 'Add peer'], async () => {
          const made = await attempt(() => api.addPeer(name.value, ghUser ? ghUser.value.trim() : ''), 'Peer added');
          if (made) { issued = made; load(); }
        }, 'primary'))));
  }

  function remotesCard() {
    const code = h('input', { type: 'text', placeholder: 'dwpeer1.…', autocomplete: 'off', spellcheck: 'false' });
    const token = h('input', { type: 'password', placeholder: 'GitHub token with contents read and write on the repo', autocomplete: 'off' });
    const loggedIn = gh?.configured && gh.connected;
    const note = h('p', { class: 'muted', style: 'margin:0;min-height:1.4em', role: 'status' });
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
      h('div', { class: 'form' }, field('Pairing code', code), field('GitHub token', token, loggedIn ? 'Not needed: your GitHub login is used.' : 'Stored on this install only. It is never shown again.'),
        note,
        h('div', null, btn([icon('plus', 18), 'Connect'], async () => {
          clear(note);
          const done = await attempt(() => api.addRemote(code.value, token.value).catch((e) => {
            const url = /https:\/\/github\.com\/\S+\/invitations/.exec(e.message)?.[0];
            if (url) note.append('Accept the invitation on GitHub, then press Connect again: ', h('a', { href: url, target: '_blank', rel: 'noopener' }, url));
            throw e;
          }), 'Connected');
          if (done) load();
        }, 'primary'))));
  }
  load();
}
