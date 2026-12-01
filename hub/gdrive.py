"""Google Drive archive of finished prints. A done job's sliced file moves to the owner's Drive folder "Druckwerk" and
is fetched back into a small cache on demand, so the share (part of the HA backup) stays small.
Sign-in is the OAuth device flow for "TVs and Limited Input devices" clients with the drive.file scope only.
"""
import json
import os
import shutil
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request

from queue_registry import write_json

SCOPE = "https://www.googleapis.com/auth/drive.file"
URLS = {"device": "https://oauth2.googleapis.com/device/code", "token": "https://oauth2.googleapis.com/token",
        "api": "https://www.googleapis.com/drive/v3", "upload": "https://www.googleapis.com/upload/drive/v3"}
FOLDER_NAME = "Druckwerk"
EVERY = 60  # seconds between archive runs
PER_TICK = 3  # uploads per run: a slow link must not hold the ticker's thread for long
KEEP, MAX_BYTES = 10, 500 * 1024 * 1024  # fetched files kept in data/drive: the newest ones up to both limits
SLOW_DOWN_STEP = 5  # seconds Google asks for on slow_down
TIMEOUT = 120
EXT = ".gcode.3mf"


class DriveError(Exception):
    def __init__(self, msg, status=None):
        super().__init__(msg)
        self.status = status


def log(msg):
    print("druckwerk: drive: " + msg, file=sys.stderr, flush=True)


class Drive:
    def __init__(self, app, urls=None):
        self.app = app
        self.urls = dict(URLS, **(urls or {}))
        self.token_path = os.path.join(app.data_dir, "drive.json")
        self.map_path = os.path.join(app.data_dir, "drive_map.json")
        self.dir = os.path.join(app.data_dir, "drive")
        self.lock = threading.RLock()  # the map and the token file
        self.fetch_locks = {}
        self.busy = False
        self.ran = float("-inf")
        self.flow = None  # the sign-in waiting for the person: {user_code, verification_url, expires_at, stop}
        self.error = ""
        self.map = {"folder": None, "files": {}}
        try:
            with open(self.map_path) as f:
                self.map.update(json.load(f))
        except (OSError, ValueError):
            pass

    # -- options and state --
    def options(self):
        try:
            with open(os.path.join(self.app.data_dir, "options.json")) as f:
                o = json.load(f)
        except (OSError, ValueError):
            o = {}
        return str(o.get("drive_client_id") or "").strip(), str(o.get("drive_client_secret") or "").strip()

    def configured(self):
        return all(self.options())

    def _tokens(self):
        try:
            with open(self.token_path) as f:
                t = json.load(f)
            return t if t.get("refresh_token") else None
        except (OSError, ValueError):
            return None

    def connected(self):
        return self._tokens() is not None

    def _save_tokens(self, t):
        fd = os.open(self.token_path + ".tmp", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)  # the refresh token is a secret
        with os.fdopen(fd, "w") as f:
            json.dump(t, f)
        os.replace(self.token_path + ".tmp", self.token_path)

    def _save_map(self):
        os.makedirs(self.app.data_dir, exist_ok=True)
        write_json(self.map_path, self.map)

    def status(self):
        flow = self.flow
        return {"configured": self.configured(), "connected": self.connected(),
                "pending": {k: flow[k] for k in ("user_code", "verification_url", "expires_at")} if flow else None,
                "archived": len(self.map["files"]), "error": self.error}

    # -- HTTP --
    @staticmethod
    def _call(req, timeout=TIMEOUT):
        """(status, headers, body); an HTTP error status is an answer too."""
        try:
            with urllib.request.urlopen(req, timeout=timeout) as r:
                return r.status, r.headers, r.read()
        except urllib.error.HTTPError as e:
            return e.code, e.headers, e.read()
        except (urllib.error.URLError, OSError) as e:
            raise DriveError("Google Drive is not reachable (%s)" % e)

    def _form(self, url, fields):
        req = urllib.request.Request(url, urllib.parse.urlencode(fields).encode(), method="POST",
                                     headers={"Content-Type": "application/x-www-form-urlencoded"})
        status, _, raw = self._call(req)
        try:
            return status, json.loads(raw or b"{}")
        except ValueError:
            return status, {}

    # -- sign-in --
    def start(self):
        """Begin the device flow; the person enters the code at the address. Returns what the page shows."""
        cid, secret = self.options()
        if not cid or not secret:
            raise DriveError("drive_client_id and drive_client_secret are not set in the app configuration")
        status, body = self._form(self.urls["device"], {"client_id": cid, "scope": SCOPE})
        if status != 200 or not body.get("device_code"):
            raise DriveError("Google did not start the sign-in: %s" % (body.get("error_description") or body.get("error") or status), 502)
        self.cancel_flow()
        flow = {"device_code": body["device_code"], "user_code": body["user_code"],
                "verification_url": body.get("verification_url") or body.get("verification_uri") or "",
                "expires_at": self.app.clock() + int(body.get("expires_in") or 1800),
                "interval": max(0, int(body.get("interval", 5))), "stop": threading.Event()}
        self.flow, self.error = flow, ""
        threading.Thread(target=self._poll, args=(flow,), name="druckwerk-drive-login", daemon=True).start()
        return {"user_code": flow["user_code"], "verification_url": flow["verification_url"],
                "expires_in": int(body.get("expires_in") or 1800)}

    def cancel_flow(self):
        if self.flow:
            self.flow["stop"].set()
            self.flow = None

    def _poll(self, flow):
        cid, secret = self.options()
        interval = flow["interval"]
        try:
            while not flow["stop"].wait(interval):
                if self.app.clock() >= flow["expires_at"]:
                    self.error = "The sign-in code expired. Connect again."
                    return
                try:
                    _, body = self._form(self.urls["token"], {
                        "client_id": cid, "client_secret": secret, "device_code": flow["device_code"],
                        "grant_type": "urn:ietf:params:oauth:grant-type:device_code"})
                except DriveError as e:
                    log("sign-in poll: %s" % e)  # a network gap: ask again
                    continue
                err = body.get("error")
                if body.get("access_token") and body.get("refresh_token"):
                    with self.lock:
                        self._save_tokens({"access_token": body["access_token"], "refresh_token": body["refresh_token"],
                                           "expires_at": self.app.clock() + int(body.get("expires_in") or 3600)})
                    self.error = ""
                    log("connected")
                    return
                if err == "authorization_pending":
                    continue
                if err == "slow_down":
                    interval += SLOW_DOWN_STEP
                    continue
                self.error = {"access_denied": "Google sign-in was refused.",
                              "expired_token": "The sign-in code expired. Connect again."}.get(err, "Google sign-in failed: %s" % (err or "no token"))
                return
        finally:
            if self.flow is flow:
                self.flow = None

    def disconnect(self):
        self.cancel_flow()
        with self.lock:
            try:
                os.remove(self.token_path)
            except OSError:
                pass
        self.error = ""

    def _access_token(self, force=False):
        with self.lock:
            t = self._tokens()
            if not t:
                raise DriveError("not connected")
            if not force and t.get("access_token") and t.get("expires_at", 0) - 60 > self.app.clock():
                return t["access_token"]
            cid, secret = self.options()
            status, body = self._form(self.urls["token"], {"client_id": cid, "client_secret": secret,
                                                           "refresh_token": t["refresh_token"], "grant_type": "refresh_token"})
            if body.get("error") == "invalid_grant":  # revoked or expired: the person must sign in again
                self.disconnect()
                self.error = "Google no longer accepts the sign-in. Connect again."
                raise DriveError("not connected")
            if not body.get("access_token"):
                raise DriveError("Google gave no access token (%s)" % (body.get("error") or status))
            t.update(access_token=body["access_token"], expires_at=self.app.clock() + int(body.get("expires_in") or 3600))
            self._save_tokens(t)
            return t["access_token"]

    def _authed(self, make):
        """Run make(token) -> (status, headers, body); one retry with a fresh token after a 401."""
        out = make(self._access_token())
        if out[0] == 401:
            out = make(self._access_token(force=True))
        return out

    def _json_call(self, method, url, body=None):
        def make(token):
            data = json.dumps(body).encode() if body is not None else None
            req = urllib.request.Request(url, data, method=method, headers={"Authorization": "Bearer " + token,
                                                                             "Content-Type": "application/json; charset=UTF-8"})
            return self._call(req)
        status, _, raw = self._authed(make)
        if status >= 300:
            raise DriveError("Google Drive answered %s" % status, status)
        return json.loads(raw or b"{}")

    # -- Drive --
    def folder(self):
        with self.lock:
            if not self.map["folder"]:
                made = self._json_call("POST", self.urls["api"] + "/files", {"name": FOLDER_NAME, "mimeType": "application/vnd.google-apps.folder"})
                self.map["folder"] = made["id"]
                self._save_map()
            return self.map["folder"]

    def upload(self, path, name):
        """A resumable upload into the folder; returns the new file id."""
        folder = self.folder()
        size = os.path.getsize(path)

        def start(token):
            meta = json.dumps({"name": name, "parents": [folder]}).encode()
            return self._call(urllib.request.Request(
                self.urls["upload"] + "/files?uploadType=resumable", meta, method="POST",
                headers={"Authorization": "Bearer " + token, "Content-Type": "application/json; charset=UTF-8",
                         "X-Upload-Content-Length": str(size), "X-Upload-Content-Type": "application/octet-stream"}))
        status, headers, _ = self._authed(start)
        if status == 404:  # the folder is gone (another account signed in): make it again next time
            with self.lock:
                self.map["folder"] = None
                self._save_map()
        if status >= 300 or not headers.get("Location"):
            raise DriveError("Google Drive refused the upload (%s)" % status, status)
        with open(path, "rb") as f:
            req = urllib.request.Request(headers["Location"], f, method="PUT", headers={
                "Content-Length": str(size), "Content-Type": "application/octet-stream"})
            status, _, raw = self._call(req, timeout=600)
        if status >= 300:
            raise DriveError("Google Drive refused the file (%s)" % status, status)
        return json.loads(raw)["id"]

    def download(self, file_id, dest):
        tmp = dest + ".tmp"

        def make(token):
            req = urllib.request.Request("%s/files/%s?alt=media" % (self.urls["api"], urllib.parse.quote(file_id)),
                                         headers={"Authorization": "Bearer " + token})
            try:
                r = urllib.request.urlopen(req, timeout=TIMEOUT)
            except urllib.error.HTTPError as e:
                return e.code, e.headers, None
            except (urllib.error.URLError, OSError) as e:
                raise DriveError("Google Drive is not reachable (%s)" % e)
            return r.status, r.headers, r
        status, _, r = self._authed(make)
        if status != 200:
            raise DriveError("Google Drive answered %s" % status, status)
        try:
            with r, open(tmp, "wb") as f:
                shutil.copyfileobj(r, f, 1 << 20)
            os.replace(tmp, dest)
        finally:
            if os.path.exists(tmp):
                os.remove(tmp)

    # -- archive --
    def tick(self):
        """From the app's ticker: archive in a thread, at most once a minute and one run at a time."""
        now = self.app.clock()
        if self.busy or now - self.ran < EVERY or not self.connected():
            return
        self.ran, self.busy = now, True
        threading.Thread(target=self._run, name="druckwerk-drive", daemon=True).start()

    def _run(self):
        try:
            self.archive_once()
        except Exception as e:  # noqa: BLE001 - Drive or the network down: the files stay local until the next run
            log("archive: %s" % e)
        finally:
            self.busy = False

    def _last_sent(self):
        return {os.path.realpath(r["last_path"]) for r in list(self.app.sender.results.values()) if r.get("last_path")}

    def archive_once(self):
        """Upload up to PER_TICK finished jobs' files and remove their share copies; returns how many were archived."""
        if not self.connected():
            return 0
        with self.app.queue.lock:
            history = list(self.app.queue.history)
        done = 0
        for job in history:
            if done >= PER_TICK:
                break
            if job.get("state") != "done" or job.get("kind") == "dry" or not job.get("file") or job["id"] in self.map["files"]:
                continue
            path = self.app.share_path(job)
            if not os.path.isfile(path) or os.path.realpath(path) in self._last_sent():
                continue  # the integration's printer picture still reads a last sent file
            name, size = os.path.basename(path), os.path.getsize(path)
            try:
                file_id = self.upload(path, name)
            except DriveError as e:
                self.error = str(e)
                log("archive %s: %s" % (name, e))
                break
            with self.lock:
                self.map["files"][job["id"]] = {"file_id": file_id, "name": name, "size": size, "archived_at": self.app.clock()}
                self._save_map()
            self.error = ""
            self.app.remove(path)
            log("archived %s (%d bytes)" % (name, size))
            done += 1
        return done

    # -- fetch back --
    def has(self, job):
        return job.get("id") in self.map["files"]

    def cache_path(self, job):
        return os.path.join(self.dir, job["id"] + EXT)

    def fetch(self, job):
        """Local path of an archived job's file (cached, else downloaded), or None when it is not on Drive or cannot be fetched."""
        entry = self.map["files"].get(job.get("id"))
        if not entry:
            return None
        with self.fetch_locks.setdefault(job["id"], threading.Lock()):
            dest = self.cache_path(job)
            if os.path.isfile(dest):
                os.utime(dest)  # the newest-used files are the ones prune keeps
                return dest
            if not self.connected():
                return None
            os.makedirs(self.dir, exist_ok=True)
            try:
                self.download(entry["file_id"], dest)
            except DriveError as e:
                log("fetch %s: %s" % (entry["name"], e))
                return None
            self.prune(dest)
            return dest

    def prune(self, keep):
        found = []
        for n in os.listdir(self.dir):
            if n.endswith(EXT):
                try:
                    st = os.stat(os.path.join(self.dir, n))
                except OSError:
                    continue
                found.append((st.st_mtime, st.st_size, os.path.join(self.dir, n)))
        total = 0
        for i, (_, size, path) in enumerate(sorted(found, reverse=True)):
            total += size
            if path != keep and (i >= KEEP or total > MAX_BYTES):
                self.app.remove(path)

    def forget(self, job):
        """The job left the history: its map entry and cached copy go; the file stays on Drive."""
        with self.lock:
            if self.map["files"].pop(job.get("id"), None):
                self._save_map()
        self.app.remove(self.cache_path(job))
