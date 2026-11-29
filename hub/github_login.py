"""GitHub login by device flow (a GitHub App), so the shared queue needs no pasted tokens. See hub/SHARED_QUEUE.md.

Device flow is the only OAuth flow that works behind Home Assistant ingress: it needs no callback URL and no client secret.
The app owner opts out of token expiry, so there is no refresh; a 401 means the login is gone and the user logs in again.
"""
import json
import os
import threading
import time
import urllib.error
import urllib.request
from urllib.parse import quote

from queue_registry import read_json, write_json

CLIENT_ID = "Iv23lidrOaU8tkFOlqDp"  # of the GitHub App; empty turns the feature off
APP_SLUG = "druckwerk-queue"  # the App's name in github.com/apps/<slug>
WEB = "https://github.com"
API = "https://api.github.com"
GRANT = "urn:ietf:params:oauth:grant-type:device_code"
EXPIRED = "GitHub login expired, log in again"


class GitHubError(Exception):
    """The text is safe to show; it never holds a token."""

    def __init__(self, text, code=None):
        super().__init__(text)
        self.code = code


class GitHubLogin:
    def __init__(self, data_dir, clock=time.time, web=WEB, api=API, log=lambda msg: None, sleep=time.sleep):
        self.clock, self.web, self.api, self.log, self.sleep = clock, web.rstrip("/"), api.rstrip("/"), log, sleep
        self.client_id, self.app_slug = CLIENT_ID, APP_SLUG
        self.path = os.path.join(data_dir, "github_login.json")
        self.repo_path = os.path.join(data_dir, "github_queue_repo.json")
        self.lock = threading.RLock()
        self.pending, self.error = None, None
        self.gen = 0  # a login or logout bumps it, so an older poll thread stops

    @property
    def configured(self):
        return bool(self.client_id)

    # -- stored login --
    def _saved(self):
        d = read_json(self.path, {})
        return d if isinstance(d, dict) and d.get("token") else {}

    def token(self):
        return self._saved().get("token") or ""

    def queue_repo(self):
        d = read_json(self.repo_path, {})
        return str(d.get("repo") or "") if isinstance(d, dict) else ""

    def status(self):
        """Never the token or the device code."""
        saved = self._saved()
        with self.lock:
            p = self.pending
            return {"configured": self.configured, "app_slug": self.app_slug, "connected": bool(saved), "login": saved.get("login") or "",
                    "pending": {k: p[k] for k in ("user_code", "verification_uri", "expires_at")} if p else None, "error": self.error}

    def logout(self):
        with self.lock:
            self.gen += 1
            self.pending = self.error = None
            for p in (self.path, self.repo_path):
                try:
                    os.remove(p)
                except FileNotFoundError:
                    pass

    # -- http --
    def _http(self, method, url, body=None, token=None):
        """(status, parsed JSON or None). A status of 400 and up is returned, not raised."""
        headers = {"Accept": "application/json", "User-Agent": "druckwerk", "X-GitHub-Api-Version": "2022-11-28"}
        if token:
            headers["Authorization"] = "Bearer " + token
        if body is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, method=method, data=json.dumps(body).encode() if body is not None else None, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                code, raw = r.status, r.read()
        except urllib.error.HTTPError as e:
            code, raw = e.code, e.read()
            e.close()
        except (urllib.error.URLError, OSError) as e:
            raise GitHubError("GitHub not reachable: %s" % getattr(e, "reason", e))
        try:
            return code, json.loads(raw or b"null")
        except ValueError:
            return code, None

    def _api(self, method, path, body=None, ok=(200,)):
        token = self.token()
        if not token:
            raise GitHubError("Log in with GitHub first", 401)
        code, data = self._http(method, self.api + path, body, token)
        if code == 401:
            raise GitHubError(EXPIRED, 401)
        if code not in ok:
            raise GitHubError("GitHub answered %d for %s %s" % (code, method, path.split("?")[0]), code)
        return code, data

    # -- device flow --
    def start(self):
        if not self.configured:
            raise ValueError("GitHub login is not set up in this build")
        with self.lock:
            if self.pending:
                return self.status()
            code, d = self._http("POST", self.web + "/login/device/code", {"client_id": self.client_id})
            if code != 200 or not isinstance(d, dict) or not d.get("device_code"):
                raise GitHubError("GitHub did not start the login: %s" % ((d or {}).get("error_description") or code))
            self.gen += 1
            self.error = None
            self.pending = {"user_code": d["user_code"], "verification_uri": d["verification_uri"], "device_code": d["device_code"],
                            "expires_at": int(self.clock() + int(d.get("expires_in") or 900))}
            threading.Thread(target=self._poll, args=(self.gen, self.pending, int(d.get("interval") or 5)), daemon=True,
                             name="github-login").start()
            return self.status()

    def _poll(self, gen, pending, interval):
        fails = 0
        while True:
            self.sleep(interval)
            if self.gen != gen:
                return
            if self.clock() >= pending["expires_at"]:
                return self._end(gen, "The code expired. Log in again.")
            try:
                code, d = self._http("POST", self.web + "/login/oauth/access_token",
                                     {"client_id": self.client_id, "device_code": pending["device_code"], "grant_type": GRANT})
                fails = 0
            except GitHubError as e:
                fails += 1
                if fails >= 5:
                    return self._end(gen, str(e))
                continue
            d = d if isinstance(d, dict) else {}
            if d.get("access_token"):
                return self._done(gen, d["access_token"])
            err = d.get("error")
            if err == "slow_down":
                interval += 5
            elif err != "authorization_pending":
                return self._end(gen, {"access_denied": "Login was denied on GitHub.", "expired_token": "The code expired. Log in again."}.get(
                    err, "GitHub refused the login: %s" % (err or code)))

    def _end(self, gen, text):
        with self.lock:
            if self.gen == gen:
                self.pending, self.error = None, text

    def _done(self, gen, token):
        try:
            code, u = self._http("GET", self.api + "/user", token=token)
            if code != 200 or not isinstance(u, dict) or not u.get("login"):
                return self._end(gen, "GitHub did not say who logged in.")
        except GitHubError as e:
            return self._end(gen, str(e))
        with self.lock:
            if self.gen != gen:
                return
            write_json(self.path, {"token": token, "login": u["login"], "at": int(self.clock())})
            self.pending = self.error = None

    # -- repos --
    def repos(self):
        """Repos that the user and the app installation both reach: [{full_name, private, push}]."""
        out = {}
        _, inst = self._api("GET", "/user/installations?per_page=100")
        for i in (inst or {}).get("installations") or []:
            _, d = self._api("GET", "/user/installations/%d/repositories?per_page=100" % int(i["id"]))
            for r in (d or {}).get("repositories") or []:
                out[r["full_name"]] = {"full_name": r["full_name"], "private": bool(r.get("private")),
                                       "push": bool((r.get("permissions") or {}).get("push"))}
        return sorted(out.values(), key=lambda r: r["full_name"].lower())

    def set_queue_repo(self, repo):
        r = next((r for r in self.repos() if r["full_name"] == repo), None)
        if not r:
            raise ValueError("this repo is not reachable: install the app on it first")
        if not r["push"]:
            raise ValueError("the login needs write access to this repo")
        write_json(self.repo_path, {"repo": repo})
        return repo

    # -- shared queue steps --
    def invite(self, repo, user):
        """Invite a GitHub user as a collaborator with push. Never raises: the answer says what happened."""
        try:
            code, _ = self._api("PUT", "/repos/%s/collaborators/%s" % (repo, quote(user, safe="")), {"permission": "push"}, ok=(201, 204))
        except GitHubError as e:
            return {"user": user, "status": "error", "message": str(e)}
        return {"user": user, "status": "invited" if code == 201 else "member"}

    def accept_invitation(self, repo):
        """'accepted', 'none' (no pending invitation) or 'refused' (GitHub does not let this token do it)."""
        try:
            _, invites = self._api("GET", "/user/repository_invitations?per_page=100")
            inv = next((i for i in invites or [] if (i.get("repository") or {}).get("full_name", "").lower() == repo.lower()), None)
            if not inv:
                return "none"
            self._api("PATCH", "/user/repository_invitations/%d" % int(inv["id"]), ok=(200, 204))
            return "accepted"
        except GitHubError as e:
            if e.code == 401:
                raise
            return "refused"
