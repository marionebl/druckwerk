"""Plates inbox: a private GitHub repo that cloud agents push sliced plates to, polled into the print queue.

Layout: plates/<id>/<name>.gcode.3mf, optionally plates/<id>/job.json. A plate that is added to the queue is removed from
the repo. Nothing here starts a print.

With peers (hub/SHARED_QUEUE.md) the same repo is also the mailbox to other installs: only signed plates are taken, signed
cancel and move requests are applied, and the state of each shared printer is written back.
"""
import base64
import hashlib
import json
import os
import re
import shutil
import tempfile
import time
import urllib.error
import urllib.request
from urllib.parse import quote

from app import log
from gcode_guard import check_gcode_3mf, file_model, same_model
import shared_queue
from queue_access import Caller, Forbidden
from queue_engine import BUSY, WAITING, QueueError
from queue_registry import write_json

API = "https://api.github.com"
DEFAULT_REPO = "marionebl/druckwerk-plates"
EVERY = 60  # seconds between polls
MAX_BYTES = 100 * 1024 * 1024
MAX_META = 64 * 1024
TAKEN_KEEP = 500
STATE_MIN_GAP = 60  # seconds between two writes of a changed state.json
STATE_REFRESH = 15 * 60  # an unchanged state.json is rewritten so that its age shows the host is alive
KEEP_LISTED = 20
KEEP_DONE = 10
SAFE = re.compile(r"[A-Za-z0-9._-]{1,100}")
REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+")


class Rejected(Exception):
    """This file will never be accepted as it is; it stays in the repo and is not fetched again."""


class GitHubError(Exception):
    pass


def load_options(data_dir):
    """The app's options (Supervisor writes them to <data>/options.json); a missing file means the defaults."""
    try:
        with open(os.path.join(data_dir, "options.json")) as f:
            o = json.load(f)
    except (OSError, ValueError):
        o = {}
    return {"repo": str(o.get("plates_repo") or DEFAULT_REPO).strip(), "token": str(o.get("plates_token") or "").strip()}


class PlatesInbox:
    def __init__(self, app, repo, token, data_dir, api=API, clock=time.time, creds=None):
        self.app, self.repo, self.token, self.api, self.clock = app, repo, token, api.rstrip("/"), clock
        self.creds = creds  # returns (repo, token) and is read at each poll: a new GitHub login needs no restart
        self.dir = os.path.join(data_dir, "plates-inbox")
        self.taken_path = os.path.join(data_dir, "plates_taken.json")
        self.taken = []  # "<id>/<file>" of plates that became a job, so a failed delete cannot make a second one
        try:
            with open(self.taken_path) as f:
                self.taken = list(json.load(f))
        except (OSError, ValueError):
            pass
        self.seen_path = os.path.join(data_dir, "peer_requests.json")
        self.seen = []  # ids of peer requests already applied, so a request that stays in the repo is not applied twice
        try:
            with open(self.seen_path) as f:
                self.seen = list(json.load(f))
        except (OSError, ValueError):
            pass
        self.results, self.refused = [], []  # peer request results and rejected peer plates, for state.json
        self.published = {}  # serial -> {"body", "at", "sha"} of the last state.json written
        self.rejected = {}  # (key, blob sha) -> reason, in memory: a changed file or a restart looks again
        self.rejected_dirs = {}  # folder -> its id (GitHub's tree sha) when every file in it was rejected: skipped until the id changes
        self.last_poll, self.last_error = None, None
        self.enabled = False
        self._refresh()

    @classmethod
    def from_options(cls, app, data_dir):
        o = load_options(data_dir)
        return cls(app, o["repo"], o["token"], data_dir, creds=app.queue_creds)

    def _refresh(self):
        if self.creds:
            repo, token = self.creds()
            if repo != self.repo:  # what was learned about the old repo does not apply to the new one
                self.published, self.rejected, self.rejected_dirs = {}, {}, {}
            self.repo, self.token = repo, token
        self.enabled = bool(self.token) and bool(REPO.fullmatch(self.repo or ""))

    def status(self):
        """For the Setup view; never the token."""
        return {"enabled": self.enabled, "repo": self.repo if self.enabled else "", "last_poll": self.last_poll,
                "last_error": self.last_error, "taken": len(self.taken)}

    def run(self, stop):
        if not self.enabled and not self.creds:
            return log("plates inbox is off (no plates_token)")
        log("plates inbox polls %s every %d s" % (self.repo, EVERY) if self.enabled else "plates inbox is off until a token or a GitHub login and repo is set")
        while True:
            self.poll()
            if stop.wait(EVERY):
                return

    # -- github --
    def _open(self, method, path, accept, body=None, timeout=30):
        req = urllib.request.Request(self.api + "/repos/%s/%s" % (self.repo, quote(path, safe="/?=&")), method=method,
                                     data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Authorization": "Bearer " + self.token, "Accept": accept,
                                              "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "druckwerk"})
        try:
            return urllib.request.urlopen(req, timeout=timeout)
        except urllib.error.HTTPError as e:
            e.close()
            raise GitHubError("GitHub answered %d for %s %s" % (e.code, method, path.split("?")[0]))
        except (urllib.error.URLError, OSError) as e:
            raise GitHubError("GitHub not reachable: %s" % getattr(e, "reason", e))  # the message never holds the token

    def _list(self, path):
        try:
            with self._open("GET", "contents/" + path, "application/vnd.github+json") as r:
                data = json.loads(r.read())
        except GitHubError as e:
            if " 404 " in str(e):
                return []  # no plates/ yet, or the folder was just deleted
            raise
        return data if isinstance(data, list) else []

    def _blob(self, entry, dest):
        """Write the file's content to dest; the blobs API serves up to 100 MB, which the contents API does not."""
        with self._open("GET", "git/blobs/" + entry["sha"], "application/vnd.github.raw+json", timeout=120) as r, \
                open(dest, "wb") as out:
            n = 0
            while chunk := r.read(1 << 20):
                n += len(chunk)
                if n > MAX_BYTES:
                    raise Rejected("too large: over %d MB" % (MAX_BYTES >> 20))
                out.write(chunk)

    def _sha(self, path):
        try:
            with self._open("GET", "contents/" + path, "application/vnd.github+json") as r:
                return json.loads(r.read()).get("sha")
        except GitHubError as e:
            if " 404 " in str(e):
                return None
            raise

    def _put(self, path, data, sha):
        body = {"message": "Druckwerk state", "content": base64.b64encode(data).decode()}
        if sha:
            body["sha"] = sha
        with self._open("PUT", "contents/" + path, "application/vnd.github+json", body) as r:
            return (json.loads(r.read()).get("content") or {}).get("sha")

    def _delete(self, entry):
        self._open("DELETE", "contents/" + entry["path"], "application/vnd.github+json",
                   {"message": "Druckwerk took %s" % entry["path"], "sha": entry["sha"]}).close()

    # -- one poll --
    def poll(self):
        """One pass over plates/. Returns the number of jobs added. Never raises."""
        self._refresh()
        if not self.enabled:
            return 0
        added, errors = 0, []
        now = self.last_poll = self.clock()
        try:
            for d in self._list("plates"):
                if d.get("type") != "dir" or not SAFE.fullmatch(d.get("name", "")):
                    continue
                if d.get("sha") and self.rejected_dirs.get(d["name"]) == d["sha"]:
                    continue
                try:
                    added += self._folder(d["name"], errors, d.get("sha"))
                except Exception as e:  # noqa: BLE001 - one bad folder must not stop the others
                    errors.append("plates/%s: %s" % (d["name"], e))
        except Exception as e:  # noqa: BLE001
            errors.append(str(e))
        if self.app.peers.items:
            self._peers(now, errors)
        self.last_error = errors[0] if errors else None
        for e in errors:
            log("plates inbox: " + e)
        return added

    def _folder(self, id, errors, tree_id):
        files = [f for f in self._list("plates/" + id) if f.get("type") == "file"]
        plates = [f for f in files if f["name"].endswith(".gcode.3mf") and SAFE.fullmatch(f["name"])]
        if not plates:
            return 0  # an upload still in progress, or only job.json
        meta = self._meta(next((f for f in files if f["name"] == "job.json"), None))
        added, keep = 0, False
        for f in plates:
            key = "%s/%s" % (id, f["name"])
            memo = (key, f["sha"])
            if key in self.taken:
                continue
            if memo in self.rejected:
                keep = True
                continue
            try:
                self._add(f, meta, id)
            except Rejected as e:
                self.rejected[memo] = str(e)
                self._note_refused(id, f["name"], meta, e)
                errors.append("%s: %s" % (key, e))
                keep = True
                continue
            self.taken = (self.taken + [key])[-TAKEN_KEEP:]
            write_json(self.taken_path, self.taken)
            added += 1
            log("plates inbox: queued %s" % key)
        if keep and tree_id:
            self.rejected_dirs[id] = tree_id
        if not keep:
            for f in files:  # the folder disappears with its last file
                try:
                    self._delete(f)
                except GitHubError as e:
                    errors.append("%s: %s (taken, deleted at the next poll)" % (id, e))
                    break
        return added

    def _meta(self, entry):
        if not entry or entry.get("size", 0) > MAX_META:
            return {}
        os.makedirs(self.dir, exist_ok=True)
        fd, tmp = tempfile.mkstemp(dir=self.dir)
        os.close(fd)
        try:
            self._blob(entry, tmp)
            with open(tmp) as f:
                m = json.load(f)
            return m if isinstance(m, dict) else {}
        except (Rejected, ValueError, OSError):
            return {}  # a broken job.json does not block the plate; defaults apply
        finally:
            os.remove(tmp)

    def _peer_of(self, meta):
        """The peer a plate claims to be from when this host has peers; None without peers. A plate without a known peer is refused."""
        if not self.app.peers.items:
            return None
        peer = self.app.peers.get(meta.get("peer")) if isinstance(meta.get("peer"), str) else None
        if not peer or not isinstance(meta.get("sig"), str):
            raise Rejected("invalid signature: this host takes signed plates from its peers only")
        return peer

    def _check_sig(self, peer, path, entry, folder, meta):
        digest = hashlib.sha256()  # of the bytes just downloaded, not of what GitHub lists
        with open(path, "rb") as f:
            while chunk := f.read(1 << 20):
                digest.update(chunk)
        sha = digest.hexdigest()
        try:
            msg = shared_queue.plate_message(peer["peer"], folder, entry["name"], sha, str(meta.get("printer") or ""), str(meta.get("name") or ""))
        except ValueError:
            raise Rejected("invalid signature")
        if not shared_queue.verify(peer["secret"], msg, meta["sig"]):
            raise Rejected("invalid signature: it does not match the file and job.json")

    def _note_refused(self, folder, file, meta, why):
        peer = meta.get("peer") if self.app.peers.get(meta.get("peer")) else None
        if peer and not any((r["folder"], r["file"], r["error"]) == (folder, file, str(why)) for r in self.refused):  # a restart looks again
            self.refused = (self.refused + [{"folder": folder, "file": file, "peer": peer, "error": str(why), "at": int(self.clock()),
                                             "printer": meta.get("printer")}])[-KEEP_LISTED:]

    def _add(self, entry, meta, folder=""):
        peer = self._peer_of(meta)
        if entry.get("size", 0) > MAX_BYTES:
            raise Rejected("too large: %d MB, the limit is %d MB" % (entry["size"] >> 20, MAX_BYTES >> 20))
        work = tempfile.mkdtemp(dir=(os.makedirs(self.dir, exist_ok=True) or self.dir))
        try:
            path = os.path.join(work, entry["name"])
            self._blob(entry, path)
            if peer:
                self._check_sig(peer, path, entry, folder, meta)
            try:
                self.app.check_sliced(path)
            except ValueError as e:
                raise Rejected(str(e))
            target, model = self._target(path, meta)
            problems = check_gcode_3mf(path, model)  # the guard that also runs at the print start
            if problems:
                raise Rejected(" ".join(problems))
            body = {"target": target, "model": model if target == "any" else "", "name": str(meta.get("name") or "")[:80] or None}
            # A peer's job never falls back to another owner, or its grant rules (approval, end date, condition) would not apply.
            for caller in [self._peer_caller(peer)] if peer else self._callers(target, model, meta):
                try:
                    return self.app.queue_sliced(self.app.access.bind(self.app.queue, caller), path, body)
                except Forbidden as e:
                    if peer:
                        raise Rejected(str(e))
                    continue  # this owner may not use that printer; the next candidate may
                except (ValueError, QueueError) as e:
                    raise Rejected(str(e))
            raise Rejected("no owner may add jobs for this printer")
        finally:
            shutil.rmtree(work, ignore_errors=True)

    def _target(self, path, meta):
        """(target, model): job.json printer serial (a local or a shared printer), else job.json model, else the model in the G-code header."""
        registry = self.app.registry
        if meta.get("printer"):
            serial = str(meta["printer"])
            p = registry.get(serial)
            if p:
                return serial, p["model"]
            if self.app.remotes.find(serial):  # a shared printer: queue_sliced forwards the plate to its host
                return serial, self.app.remotes.model(serial)
            raise Rejected("unknown printer in job.json")
        want = str(meta.get("model") or file_model(path) or "")
        for p in registry.all():
            if want and same_model(p["model"], want):
                return "any", p["model"]
        raise Rejected("no registered printer of model '%s'" % want)

    def _callers(self, target, model, meta):
        """Who the job belongs to, first match: job.json owner (an HA user), the owner of the printer, then nobody (admin)."""
        out = []
        user = self.app.find_user(meta.get("owner")) if meta.get("owner") else None
        if user:
            out.append(Caller(user[0], user[1]))
        for p in self.app.registry.all():
            if p.get("owner") and (p["serial"] == target if target != "any" else same_model(p["model"], model)):
                u = self.app.get_user(p["owner"])
                out.append(Caller(p["owner"], (u or {}).get("name", "")))
                break
        out.append(Caller("", "", "Plates inbox", internal=True))
        return out

    # -- shared queue: requests and state.json --
    @staticmethod
    def _peer_caller(peer):
        return Caller("peer:" + peer["peer"], peer["name"], peer["name"])

    def _shared_serials(self):
        """Printers that a peer has a grant on (a grant for all printers covers every printer)."""
        ids = {"peer:" + p["peer"] for p in self.app.peers.items}
        serials = {g["printer"] for g in list(self.app.grants.items) if g["user_id"] in ids}
        if "*" in serials:
            serials = {p["serial"] for p in self.app.registry.all()}
        return sorted(s for s in serials if self.app.registry.get(s))

    def _peers(self, now, errors):
        try:
            serials = self._shared_serials()
            for serial in serials:
                try:
                    self._requests(serial, now, errors)
                except Exception as e:  # noqa: BLE001 - one printer's folder must not stop the others
                    errors.append("printers/%s/requests: %s" % (serial, e))
            self._publish(serials, now, errors)
        except Exception as e:  # noqa: BLE001
            errors.append(str(e))

    def _requests(self, serial, now, errors):
        for f in self._list("printers/%s/requests" % serial):
            m = re.fullmatch(r"([0-9a-f]{12})\.json", f.get("name", ""))
            if f.get("type") != "file" or not m:
                continue
            rid = m.group(1)
            if rid not in self.seen:
                body = self._meta(f)
                peer = self._signed_request(body, rid)
                if not peer:
                    errors.append("printers/%s/requests/%s: ignored, not a signed request of a peer" % (serial, f["name"]))
                else:
                    self._apply(serial, peer, body, now)
                    self.seen = (self.seen + [rid])[-TAKEN_KEEP:]
                    write_json(self.seen_path, self.seen)
            try:
                self._delete(f)
            except GitHubError as e:
                errors.append("%s: %s (applied, deleted at the next poll)" % (f["name"], e))

    def _signed_request(self, b, rid):
        peer = self.app.peers.get(b.get("peer")) if isinstance(b.get("peer"), str) else None
        ints = isinstance(b.get("created_at"), int) and not isinstance(b.get("created_at"), bool)
        if not peer or b.get("id") != rid or not ints or not all(isinstance(b.get(k), str) for k in ("action", "job_id", "sig")):
            return None
        try:
            msg = shared_queue.request_message(peer["peer"], rid, b["action"], b["job_id"], b.get("position"), b["created_at"])
        except ValueError:
            return None
        return peer if shared_queue.verify(peer["secret"], msg, b["sig"]) else None

    def _apply(self, serial, peer, b, now):
        """The queue's own rules decide: a peer may cancel or move only its own jobs."""
        api = self.app.access.bind(self.app.queue, self._peer_caller(peer))
        try:
            if b["action"] == "cancel":
                api.cancel(b["job_id"])
            elif b["action"] == "move":
                pos = b.get("position")
                if isinstance(pos, bool) or not isinstance(pos, int) or pos < 0:
                    raise ValueError("position must be a whole number from 0")
                api.reorder(b["job_id"], pos, scope=serial)
            else:
                raise ValueError("action must be cancel or move")
            ok, error = True, None
        except (QueueError, ValueError) as e:  # Forbidden and NotFound are QueueErrors
            ok, error = False, str(e)
        self.results = (self.results + [{"id": b["id"], "peer": peer["peer"], "ok": ok, "error": error, "at": int(now), "serial": serial}])[-KEEP_LISTED:]

    def _state(self, serial, serials, host, starts):
        # expected_start is rounded to 5 min: it moves with the clock, and the file is rewritten on every change.
        a, q = self.app, self.app.queue
        p = a.registry.get(serial)
        v = a.printer_view(p, "user")
        nozzle = (v.get("nozzle") or {}).get("diameter")
        mine = [j for j in list(q.jobs) if j["state"] in WAITING + BUSY and serial in a.access.serials_of(j)]
        waiting = [j["id"] for j in mine if j["state"] in WAITING]

        def peer_of(j):
            owner = str(j.get("owner_user_id") or "")
            return owner[5:] if owner.startswith("peer:") else None
        done = [j for j in reversed(list(q.history)) if peer_of(j) and serial in a.access.serials_of(j)][:KEEP_DONE]
        pct = v.get("progress")
        return {"v": 1, "host": host, "serial": serial, "name": p["name"], "model": p["model"], "nozzle": nozzle,
                "plate_type": p.get("plate_type") or "", "online": v.get("online") is True, "status": v.get("status"),
                "progress": None if pct is None else 5 * int(pct / 5 + 0.5), "remaining_min": v.get("remaining_min"),
                "queue": [{"id": j["id"], "name": j["name"], "state": j["state"], "owner_name": j.get("owner_name"), "peer": peer_of(j),
                           "position": waiting.index(j["id"]) if j["id"] in waiting else None,
                           "expected_start": None if starts.get(j["id"]) is None else 300 * round(starts[j["id"]] / 300),
                           "error": j.get("error"), "grams": j.get("grams"), "print_seconds": j.get("print_seconds")} for j in mine],
                "done": [{"id": j["id"], "name": j["name"], "state": j["state"], "peer": peer_of(j),
                          "finished_at": None if j.get("finished_at") is None else int(j["finished_at"]), "error": j.get("error")} for j in done],
                "requests": [{k: r[k] for k in ("id", "peer", "ok", "error", "at")} for r in self.results if r["serial"] == serial],
                "rejected": [{k: r[k] for k in ("folder", "file", "peer", "error", "at")} for r in self.refused
                             if r["printer"] in (None, "", serial) or r["printer"] not in serials][-KEEP_LISTED:]}

    def _publish(self, serials, now, errors):
        """Write state.json of each shared printer: a change at most once a minute, no change every 15 minutes."""
        if not serials:
            return
        host, starts = self.app.host_label(), self.app.queue.expected_starts()
        for serial in serials:
            try:
                state = self._state(serial, serials, host, starts)
                body = json.dumps(state, sort_keys=True)
                last = self.published.get(serial)
                if last and now - last["at"] < (STATE_MIN_GAP if body != last["body"] else STATE_REFRESH):
                    continue
                path = "printers/%s/state.json" % serial
                data = json.dumps(dict(state, updated_at=int(now)), separators=(",", ":")).encode()
                try:
                    sha = self._put(path, data, last["sha"] if last else self._sha(path))
                except GitHubError:
                    sha = self._put(path, data, self._sha(path))  # the file changed on GitHub: its current id
                self.published[serial] = {"body": body, "at": now, "sha": sha}
            except Exception as e:  # noqa: BLE001 - one printer's state must not stop the others
                errors.append("printers/%s/state.json: %s" % (serial, e))
