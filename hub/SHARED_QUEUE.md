# Shared queue through a GitHub repo

Two Druckwerk installs share one printer queue without Home Assistant access to each other.

- The **host** install owns the printer. It has the printer cloud login, runs the queue and starts prints.
- A **peer** install sends jobs and cancel or move requests. It shows the host's queue for that printer.
- Both installs talk only through one private GitHub repo: the host's plates inbox repo (`plates_repo`, or the repo saved with the GitHub login).
- Both installs make outgoing calls only. A change shows on the other side within about 60 s.

## Pairing

Both sides can use a GitHub login or a pasted token. The login replaces the tokens; a token still works.

With the GitHub login (device flow of a GitHub App, no tokens to create):

1. Both admins log in on the Access page (GitHub card, "Log in with GitHub"). They open github.com/login/device and enter the shown code.
2. The host admin follows the steps in the Peers card: create a private repo, install the GitHub App on it, pick the repo and save it. The inbox then uses the login and that repo.
3. The host admin adds a peer with a display name and, optionally, the peer's GitHub user name. The host makes a secret, shows a pairing code once and invites that user to the repo (push).
4. The host admin gives the code to the peer (out of band) and adds a grant for the peer on the printer.
5. A peer admin pastes the code and presses Connect. No token is needed: the install accepts the invitation and reads the repo with the login. When GitHub does not let the app accept it, accept it at `https://github.com/<repo>/invitations` and press Connect again.

With tokens:

1. A host admin adds a peer on the Access page with a display name. The host makes a secret and shows a pairing code once. The host uses the option `plates_token` and `plates_repo`.
2. The host admin gives the code to the peer (out of band) and adds a grant for the peer on the printer.
3. A peer admin pastes the code and a GitHub token with contents read and write on the repo.

The option `plates_token` wins on the host: with it set, the login is not used for the inbox.

Pairing code: `dwpeer1.` + base64url (no padding) of the JSON `{"repo", "host", "peer", "secret"}`.

- `repo`: `owner/name` of the shared repo.
- `host`: a label for the host install, shown on the peer.
- `peer`: the peer id, `[a-z0-9-]{1,32}`. On the host, the peer acts as the user id `peer:<peer>`.
- `secret`: 32 random bytes, base64url. The host keeps it in `peers.json`, the peer in `remotes.json`.

Neither a token nor the login goes into the pairing code.

## Identity

The repo token gives write access to the whole repo, so the token does not tell who wrote a file.
Each peer file has `sig`: lowercase hex HMAC-SHA256 with the peer secret over the fields below, joined with `\n`.

- Plate: `plate`, peer, folder id, file name, SHA-256 hex of the file bytes, printer serial, job name.
- Request: `request`, peer, request id, action, job id, position (empty when none), created_at (integer seconds).

On a host with at least one peer:

- A plate whose `job.json` has `peer` must have a valid `sig`. The job then belongs to `peer:<peer>`, and the grant rules apply (approval, end date, condition).
- A plate without `peer` is rejected. Otherwise a peer could skip its grant rules with an unsigned plate.
- The `owner` field of `job.json` is ignored.

A host without peers keeps the old plates inbox rules.

## Repo layout

```
plates/<id>/<name>.gcode.3mf          peer, one commit with job.json
plates/<id>/job.json                  {"printer", "name", "peer", "sig"}
printers/<serial>/state.json          host
printers/<serial>/requests/<rid>.json peer: {"id", "peer", "action", "job_id", "position", "created_at", "sig"}
```

- A peer writes a plate and its `job.json` in one commit (Git Data API), so the host never sees a plate without its signature.
- `<id>` and `<rid>`: 12 lowercase hex characters.
- `action`: `cancel` or `move`. For `move`, `position` is the 0-based place among the peer's own waiting jobs.
- The host deletes a request file after it applies it. It keeps the last 500 request ids and ignores a repeated id.

## state.json

The host writes one file for each printer that has a grant for a peer.

```
{"v": 1, "host": "...", "serial": "...", "name": "...", "model": "...", "nozzle": "0.4", "plate_type": "...",
 "updated_at": 1764400000, "online": true, "status": "idle", "progress": 40, "remaining_min": 75,
 "queue": [{"id", "name", "state", "owner_name", "peer", "position", "expected_start", "error", "grams", "print_seconds"}],
 "done": [{"id", "name", "state", "peer", "finished_at", "error"}],
 "requests": [{"id", "peer", "ok", "error", "at"}],
 "rejected": [{"folder", "file", "peer", "error", "at"}]}
```

- `queue`: all waiting and active jobs on the printer. `peer` is the peer id of the job owner, or null.
- `done`: the last 10 finished peer jobs. `requests` and `rejected`: the last 20 of each.
- `progress` is rounded to 5 %. The host writes the file when the content changes, at most once a minute, and every 15 minutes without a change.

## Peer side notes

These do not change the protocol.

- The peer keeps `remotes.json` (`repo`, `token` or `login: true`, `host`, `peer`, `secret`, `added_at`) and `remote_sent.json` (plates and requests the host has not answered yet) in its data folder.
- It reads `printers/` and each `printers/<serial>/state.json` every 60 s and keeps the last good read while GitHub is unreachable.
- A plate is sent with the Git Data API: blobs, a tree on the current head, one commit, then the ref update. When the ref moved, the tree is built again on the new head (up to 5 tries). The file name is the job name made safe for the host's name rule.
- A sent plate counts as seen when `rejected` has its folder, or `queue` or `done` has a job of this peer with the same name that was not listed at send time (`queue` has no folder). A request counts as answered when `requests` has its id. Both are dropped after 24 h.
- A printer with a local serial is never a shared one.

## GitHub login

- The login is the device flow of a GitHub App with repository permissions Contents and Administration (read and write). The App's token does not expire. A 401 shows "GitHub login expired, log in again".
- The token is stored in `github_login.json` (`token`, `login`, `at`) and is never returned by the API. The host's repo is in `github_queue_repo.json`.
- The login reaches only repos that the user and the App installation both reach. Administration lets the host invite a collaborator.
