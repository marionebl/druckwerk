"""Shared printers of other installs, peer side of hub/SHARED_QUEUE.md.

A remote is a host's plates repo plus this install's pairing. Every 60 s the poller reads the host's state.json of each shared
printer; sending a plate and asking for a cancel or move are signed writes into the same repo.
"""
import base64
import json
import os
import re
import secrets
import threading
import time
import urllib.error
import urllib.request
from urllib.parse import quote

import github_login
import shared_queue
from queue_registry import read_json, write_json

API = "https://api.github.com"
EVERY = 60  # seconds between polls
DAY = 24 * 3600  # a sent plate or request is dropped after this, seen or not
SERIAL = re.compile(r"[A-Za-z0-9_-]{1,40}")
PUSH_TRIES = 5


class RemoteError(Exception):
    """GitHub did not do what a send or a request needed; the text is safe to show (it never holds the token)."""


class Remotes:
    def __init__(self, data_dir, clock=time.time, is_local=lambda serial: False, api=API, log=lambda msg: None, login=None):
        self.clock, self.is_local, self.api, self.log = clock, is_local, api.rstrip("/"), log
        self.login = login  # the GitHub login (github_login.GitHubLogin): its token serves remotes stored with "login": true
        self.lock = threading.RLock()
        self.path = os.path.join(data_dir, "remotes.json")
        self.sent_path = os.path.join(data_dir, "remote_sent.json")
        self.items = read_json(self.path, [])
        kept = read_json(self.sent_path, {})
        self.sent, self.asked = list(kept.get("sent") or []), list(kept.get("asked") or [])
        self.states = {}  # repo -> serial -> {"state", "read_at"}: the last good read, kept while GitHub is unreachable
        self.errors = {}  # repo -> last poll error or None
        self.polled = {}  # repo -> time of the last poll that reached GitHub

    # -- store --
    def _save(self):
        write_json(self.sent_path, {"sent": self.sent, "asked": self.asked})

    def add(self, code, token):
        pair = shared_queue.decode_code(code)
        token = str(token or "").strip()
        if not token and not (self.login and self.login.token()):
            raise ValueError("a GitHub token is required, or log in with GitHub first")
        with self.lock:
            if any(r["repo"] == pair["repo"] for r in self.items):
                raise ValueError("this repo is already connected")
        remote = dict(pair, token=token, added_at=int(self.clock())) if token else dict(pair, login=True, added_at=int(self.clock()))
        if remote.get("login"):
            try:
                self.login.accept_invitation(pair["repo"])
            except Exception as e:  # noqa: BLE001 - the read check below says what is wrong
                self.log("remote %s: invitation: %s" % (pair["repo"], e))
        try:
            info = self._call(remote, "GET", "")
        except RemoteError as e:
            if remote.get("login") and getattr(e, "code", None) != 401:
                raise ValueError("your GitHub login cannot read %s. Accept the invitation on GitHub, then press Connect again: "
                                 "https://github.com/%s/invitations" % (pair["repo"], pair["repo"]))
            raise ValueError("the %s cannot read %s: %s" % ("login" if remote.get("login") else "token", pair["repo"], e))
        if (info.get("permissions") or {}).get("push") is False:
            raise ValueError("the %s needs contents write access to %s" % ("login" if remote.get("login") else "token", pair["repo"]))
        with self.lock:
            self.items.append(remote)
            write_json(self.path, self.items)
        self.poll_one(remote)
        return self.view(remote)

    def remove(self, key):
        """key: the repo (owner/name) or the position in the list."""
        with self.lock:
            r = next((r for r in self.items if r["repo"] == key), None)
            if r is None and key.isdigit() and int(key) < len(self.items):
                r = self.items[int(key)]
            if r is None:
                return None
            self.items = [x for x in self.items if x is not r]
            write_json(self.path, self.items)
            self.states.pop(r["repo"], None)
            self.errors.pop(r["repo"], None)
            self.sent = [s for s in self.sent if s["repo"] != r["repo"]]
            self.asked = [a for a in self.asked if a["repo"] != r["repo"]]
            self._save()
            return r

    def view(self, r):
        """Never the token or the secret."""
        return {"login": bool(r.get("login")), "repo": r["repo"], "host": r["host"], "peer": r["peer"], "added_at": r["added_at"],
                "last_poll": self.polled.get(r["repo"]), "last_error": self.errors.get(r["repo"]),
                "printers": len(self.states.get(r["repo"], {}))}

    def views(self):
        return [self.view(r) for r in list(self.items)]

    # -- github --
    def _call(self, remote, method, path, body=None, accept="application/vnd.github+json", raw=False):
        token = remote.get("token") or (self.login.token() if remote.get("login") and self.login else "")
        if not token:
            raise RemoteError("Log in with GitHub first")
        url = "%s/repos/%s%s" % (self.api, remote["repo"], "/" + quote(path, safe="/") if path else "")
        req = urllib.request.Request(url, method=method, data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Authorization": "Bearer " + token, "Accept": accept,
                                              "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "druckwerk"})
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                data = r.read()
        except urllib.error.HTTPError as e:
            e.close()
            err = RemoteError(github_login.EXPIRED if e.code == 401 and remote.get("login") else
                              "GitHub answered %d for %s %s" % (e.code, method, path.split("?")[0] or remote["repo"]))
            err.code = e.code
            raise err
        except (urllib.error.URLError, OSError) as e:
            raise RemoteError("GitHub not reachable: %s" % getattr(e, "reason", e))
        return data if raw else json.loads(data or b"null")

    def _optional(self, remote, path, **kw):
        """The answer, or None when the path does not exist (404)."""
        try:
            return self._call(remote, "GET", "contents/" + path, **kw)
        except RemoteError as e:
            if getattr(e, "code", None) == 404:
                return None
            raise

    # -- reading --
    def run(self, stop):
        while True:
            self.poll()
            if stop.wait(EVERY):
                return

    def poll(self):
        """Never raises."""
        for r in list(self.items):
            self.poll_one(r)

    def poll_one(self, r):
        repo = r["repo"]
        try:
            listing = self._optional(r, "printers") or []
            old = self.states.get(repo, {})
            new = {}
            for d in listing:
                serial = d.get("name", "")
                if d.get("type") != "dir" or not SERIAL.fullmatch(serial):
                    continue
                try:
                    raw = self._optional(r, "printers/%s/state.json" % serial, accept="application/vnd.github.raw+json", raw=True)
                    state = self._parse(raw, serial)
                except (RemoteError, ValueError) as e:
                    state = None
                    self.log("remote %s %s: %s" % (repo, serial, e))
                if state:
                    new[serial] = {"state": state, "read_at": self.clock()}
                elif serial in old:
                    new[serial] = old[serial]
            with self.lock:
                self.states[repo], self.errors[repo], self.polled[repo] = new, None, self.clock()
        except Exception as e:  # noqa: BLE001 - one remote must not stop the others
            self.errors[repo] = str(e)
            self.log("remote %s: %s" % (repo, e))
        self.settle()

    @staticmethod
    def _parse(raw, serial):
        if raw is None:
            return None
        state = json.loads(raw)
        if not isinstance(state, dict) or state.get("v") != 1 or state.get("serial") != serial:
            raise ValueError("not a version 1 state.json of this printer")
        return state

    # -- what is waiting for the host --
    def settle(self):
        """Drop sent plates and requests that the host's state.json answers, and those older than a day."""
        now, claimed = self.clock(), set()
        with self.lock:
            sent = []
            for s in self.sent:
                st = (self.states.get(s["repo"], {}).get(s["serial"]) or {}).get("state") or {}
                if now - s["sent_at"] < DAY and not self._answered(s, st, claimed):
                    sent.append(s)
            asked = []
            for a in self.asked:
                st = (self.states.get(a["repo"], {}).get(a["serial"]) or {}).get("state") or {}
                if now - a["created_at"] < DAY and not any(x.get("id") == a["id"] for x in st.get("requests") or []):
                    asked.append(a)
            if (sent, asked) != (self.sent, self.asked):
                self.sent, self.asked = sent, asked
                self._save()

    def _answered(self, s, st, claimed):
        """The plate shows as rejected (by folder), or as a job of this peer with its name that was not there at send time."""
        if any(x.get("folder") == s["folder"] for x in st.get("rejected") or []):
            return True
        peer = next((r["peer"] for r in self.items if r["repo"] == s["repo"]), None)
        for j in (st.get("queue") or []) + (st.get("done") or []):
            if j.get("peer") == peer and j.get("name") == s["name"] and j.get("id") not in s["known"] and j.get("id") not in claimed:
                claimed.add(j.get("id"))
                return True
        return False

    def printers(self):
        self.settle()
        out = []
        with self.lock:
            for r in self.items:
                for serial, e in self.states.get(r["repo"], {}).items():
                    if self.is_local(serial):
                        continue
                    mine = lambda x: x["repo"] == r["repo"] and x["serial"] == serial  # noqa: E731
                    out.append({"host": r["host"], "repo": r["repo"], "peer": r["peer"], "serial": serial, "state": e["state"],
                                "read_at": e["read_at"], "error": self.errors.get(r["repo"]),
                                "sent": [{k: s[k] for k in ("folder", "name", "sent_at")} for s in self.sent if mine(s)],
                                "requests": [{k: a[k] for k in ("id", "action", "job_id", "position", "created_at")} for a in self.asked if mine(a)]})
        return out

    def find(self, serial):
        """The remote that has a shared printer with this serial; None for a local printer or an unknown serial."""
        if not isinstance(serial, str) or self.is_local(serial):
            return None
        return next((r for r in list(self.items) if serial in self.states.get(r["repo"], {})), None)

    def model(self, serial):
        r = self.find(serial)
        return r and self.states[r["repo"]][serial]["state"].get("model") or ""

    # -- writing --
    def send(self, path, serial, name):
        """Push a sliced file to the host as a signed plate: the plate and its job.json in one commit."""
        from plates_inbox import MAX_BYTES  # the host's limit
        remote = self.find(serial)
        if not remote:
            raise ValueError("unknown shared printer")
        if os.path.getsize(path) > MAX_BYTES:
            raise ValueError("too large: the limit is %d MB" % (MAX_BYTES >> 20))
        with open(path, "rb") as f:
            data = f.read()
        name = " ".join(str(name or "").split())[:80] or "print"
        file = (re.sub(r"[^A-Za-z0-9_-]+", "_", name).strip("_")[:60] or "print") + ".gcode.3mf"
        folder = secrets.token_hex(6)
        sig = shared_queue.sign(remote["secret"], shared_queue.plate_message(
            remote["peer"], folder, file, shared_queue.sha256_hex(data), serial, name))
        meta = {"printer": serial, "name": name, "peer": remote["peer"], "sig": sig}
        known = self._ids(remote, serial, name)
        self._commit(remote, {"plates/%s/%s" % (folder, file): data, "plates/%s/job.json" % folder: json.dumps(meta).encode()},
                     "Druckwerk plate " + folder)
        with self.lock:
            self.sent = (self.sent + [{"folder": folder, "repo": remote["repo"], "serial": serial, "name": name, "known": known,
                                       "sent_at": self.clock()}])[-50:]
            self._save()
        return {"remote": True, "folder": folder, "printer": serial, "host": remote["host"], "name": name}

    def _ids(self, remote, serial, name):
        st = (self.states.get(remote["repo"], {}).get(serial) or {}).get("state") or {}
        return [j.get("id") for j in (st.get("queue") or []) + (st.get("done") or []) if j.get("name") == name]

    def _commit(self, remote, files, message):
        """Several files in one commit (Git Data API); when main moved in between, the same tree is built on the new head."""
        blobs = [(p, self._call(remote, "POST", "git/blobs", {"content": base64.b64encode(d).decode(), "encoding": "base64"})["sha"])
                 for p, d in files.items()]
        branch = self._call(remote, "GET", "")["default_branch"]
        for _ in range(PUSH_TRIES):
            head = self._call(remote, "GET", "git/ref/heads/" + branch)["object"]["sha"]
            tree = self._call(remote, "GET", "git/commits/" + head)["tree"]["sha"]
            tree = self._call(remote, "POST", "git/trees", {"base_tree": tree, "tree": [
                {"path": p, "mode": "100644", "type": "blob", "sha": sha} for p, sha in blobs]})["sha"]
            commit = self._call(remote, "POST", "git/commits", {"message": message, "tree": tree, "parents": [head]})["sha"]
            try:
                self._call(remote, "PATCH", "git/refs/heads/" + branch, {"sha": commit})
                return
            except RemoteError as e:
                if getattr(e, "code", None) != 422:
                    raise
        raise RemoteError("GitHub kept moving the branch; try again")

    def request(self, serial, action, job_id, position=None):
        """Write a signed cancel or move request; the host deletes it after it applied it."""
        remote = self.find(serial)
        if not remote:
            raise ValueError("unknown shared printer")
        if action == "move" and (isinstance(position, bool) or not isinstance(position, int) or position < 0):
            raise ValueError("position must be a whole number from 0")
        if action == "cancel":
            position = None
        rid, at = secrets.token_hex(6), int(self.clock())
        sig = shared_queue.sign(remote["secret"], shared_queue.request_message(remote["peer"], rid, action, job_id, position, at))
        body = {"id": rid, "peer": remote["peer"], "action": action, "job_id": job_id, "position": position, "created_at": at, "sig": sig}
        self._call(remote, "PUT", "contents/printers/%s/requests/%s.json" % (serial, rid),
                   {"message": "Druckwerk request " + rid, "content": base64.b64encode(json.dumps(body).encode()).decode()})
        with self.lock:
            self.asked = (self.asked + [{"id": rid, "repo": remote["repo"], "serial": serial, "action": action, "job_id": job_id,
                                         "position": position, "created_at": at}])[-50:]
            self._save()
        return {"id": rid}
