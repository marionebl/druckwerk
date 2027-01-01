"""Plates inbox: a fake GitHub API on a loopback port, the real hub app and queue."""
import base64
import hashlib
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote

import pytest

from hubfakes import ADMIN, GCODE, SERIAL, SERIAL2, USER, make_3mf
from test_review_routes import FACTS, make_variant
from rustlink import call

REPO, TOKEN = "fake-owner/fake-plates", "fake-token-123"
MAX_BYTES = 100 << 20


def sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def plate_message(*fields):
    return call("peers.plate_message", *fields)


def request_message(*fields):
    return call("peers.request_message", *fields)


def sign(secret, message):
    return call("peers.sign", secret, message)


class PlatesInbox:
    """The hub's plates inbox after a restart with these options."""

    def __init__(self, hub, repo, token, api):
        self.hub = hub
        with open(os.path.join(hub.app.data_dir, "options.json"), "w") as f:
            json.dump({"plates_repo": repo, "plates_token": token}, f)
        hub.restart(HUB_GITHUB_URL=api)

    def poll(self):
        return self.hub.app.hook("inbox_poll")

    def status(self):
        return self.hub.req("GET", "/api/setup", user=ADMIN)[1]["plates_inbox"]

    @property
    def last_error(self):
        return self.status()["last_error"]


class FakeGitHub(BaseHTTPRequestHandler):
    tree = {}  # "plates/<id>/<name>" -> bytes: the files at the head of main
    sizes = {}  # path -> size to announce instead of the real one
    requests = []  # (method, path, authorization)
    delete_fail = False
    puts = []  # paths written through PUT
    blobs, trees, commits = {}, {}, {}  # git objects made through the Git Data API: sha -> bytes, files, {"tree", "parents"}
    repo = REPO
    head = "c0"  # the commit main points to
    made = []  # one entry (the paths it changed) per commit, whichever API made it
    before_ref_update = None  # called once just before the ref update: lets a test move main in between

    def reply(self, code, body, raw=False):
        data = body if raw else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    @classmethod
    def tree_sha(cls, id):
        """Changes when a file of the folder is added, removed or changed, as GitHub's tree id does."""
        return hashlib.sha1(b"".join(hashlib.sha1(d).digest() + p.encode() for p, d in sorted(cls.tree.items()) if p.startswith("plates/%s/" % id))).hexdigest()

    @classmethod
    def commit_now(cls, paths):
        """The files changed by a commit through the contents API; main moves to a new commit."""
        sha = "c%d" % (len(cls.commits) + 1)
        cls.commits[sha] = {"tree": dict(cls.tree), "parents": [cls.head]}
        cls.head = sha
        cls.made.append(sorted(paths))

    def blob(self, sha):
        return next((d for d in list(self.tree.values()) + list(self.blobs.values()) if hashlib.sha1(d).hexdigest() == sha), None)

    def listing(self, path):
        """GitHub's directory listing: the entries one level below path, folders as dirs."""
        kids = {}
        for p, d in sorted(self.tree.items()):
            if p.startswith(path + "/"):
                rest = p[len(path) + 1:]
                kids.setdefault(rest.split("/")[0], []).append((p, d, "/" in rest))
        out = []
        for name, items in kids.items():
            if items[0][2]:
                sub = path + "/" + name
                out.append({"type": "dir", "name": name, "path": sub, "sha": self.tree_sha(name) if path == "plates" else "d" + name})
            else:
                p, d, _ = items[0]
                out.append({"type": "file", "name": name, "path": p, "sha": hashlib.sha1(d).hexdigest(), "size": self.sizes.get(p, len(d))})
        return out

    def do_GET(self):
        t = type(self)
        t.requests.append(("GET", self.path, self.headers.get("Authorization")))
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            return self.reply(401, {"message": "Bad credentials"})
        base = "/repos/%s" % t.repo
        path = unquote(self.path[len(base):]).lstrip("/")
        if path == "":
            return self.reply(200, {"default_branch": "main", "permissions": {"push": True}})
        if path.startswith("git/blobs/"):
            data = self.blob(path.rsplit("/", 1)[1])
            return self.reply(200, data, raw=True) if data is not None else self.reply(404, {})
        if path in ("git/ref/heads/main", "git/refs/heads/main"):
            return self.reply(200, {"ref": "refs/heads/main", "object": {"sha": t.head}})
        if path.startswith("git/commits/"):
            return self.reply(200, {"sha": path[12:], "tree": {"sha": "t:" + path[12:]}})
        path = path[len("contents/"):]
        if path in t.tree:  # one file: an object, as GitHub answers
            if "raw" in (self.headers.get("Accept") or ""):
                return self.reply(200, t.tree[path], raw=True)
            return self.reply(200, {"type": "file", "name": path.rsplit("/", 1)[1], "path": path, "sha": hashlib.sha1(t.tree[path]).hexdigest()})
        out = self.listing(path)
        return self.reply(200, out) if out else self.reply(404, {})

    def do_POST(self):
        t = type(self)
        t.requests.append(("POST", self.path, self.headers.get("Authorization")))
        if self.headers.get("Authorization") != "Bearer " + TOKEN:
            return self.reply(401, {"message": "Bad credentials"})
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        path = self.path[len("/repos/%s/" % t.repo):]
        if path == "git/blobs":
            data = base64.b64decode(body["content"])
            t.blobs[hashlib.sha1(data).hexdigest()] = data
            return self.reply(201, {"sha": hashlib.sha1(data).hexdigest()})
        if path == "git/trees":
            base = body["base_tree"]
            files = dict(t.trees.get(base) or (t.commits[base[2:]]["tree"] if base[2:] in t.commits else t.tree))
            for e in body["tree"]:
                files[e["path"]] = next(d for k, d in t.blobs.items() if k == e["sha"])
            sha = "tree%d" % (len(t.trees) + 1)
            t.trees[sha] = files
            return self.reply(201, {"sha": sha})
        if path == "git/commits":
            sha = "c%d" % (len(t.commits) + 1)
            t.commits[sha] = {"tree": t.trees[body["tree"]], "parents": body["parents"]}
            return self.reply(201, {"sha": sha})
        self.reply(404, {})

    def do_PATCH(self):
        t = type(self)
        t.requests.append(("PATCH", self.path, self.headers.get("Authorization")))
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        if t.before_ref_update:
            hook, t.before_ref_update = t.before_ref_update, None
            hook()
        commit = t.commits[body["sha"]]
        if t.head not in commit["parents"]:
            return self.reply(422, {"message": "Update is not a fast forward"})
        changed = {p for p in set(commit["tree"]) | set(t.tree) if commit["tree"].get(p) != t.tree.get(p)}
        t.tree = dict(commit["tree"])
        t.head = body["sha"]
        t.made.append(sorted(changed))
        self.reply(200, {"object": {"sha": body["sha"]}})

    def do_DELETE(self):
        t = type(self)
        t.requests.append(("DELETE", self.path, self.headers.get("Authorization")))
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        path = unquote(self.path[len("/repos/%s/contents/" % t.repo):])
        if t.delete_fail:
            return self.reply(500, {"message": "boom"})
        if path not in t.tree or not body.get("sha") or not body.get("message"):
            return self.reply(422, {})
        del t.tree[path]
        t.commit_now([path])
        self.reply(200, {"commit": {}})

    def do_PUT(self):
        t = type(self)
        t.requests.append(("PUT", self.path, self.headers.get("Authorization")))
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        path = unquote(self.path[len("/repos/%s/contents/" % t.repo):])
        old = t.tree.get(path)
        if not body.get("message") or (old is not None and body.get("sha") != hashlib.sha1(old).hexdigest()):
            return self.reply(409, {"message": "sha does not match"})
        t.tree[path] = base64.b64decode(body["content"])
        t.puts.append(path)
        t.commit_now([path])
        self.reply(200, {"content": {"sha": hashlib.sha1(t.tree[path]).hexdigest()}})

    def log_message(self, *a):
        pass


def reset_fake(cls=FakeGitHub):
    cls.tree, cls.sizes, cls.requests, cls.delete_fail, cls.puts = {}, {}, [], False, []
    cls.blobs, cls.trees, cls.commits, cls.head, cls.made = {}, {}, {}, "c0", []
    cls.before_ref_update = None


@pytest.fixture
def gh(monkeypatch):
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    reset_fake()
    server = ThreadingHTTPServer(("127.0.0.1", 0), FakeGitHub)
    threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
    yield "http://127.0.0.1:%d" % server.server_address[1]
    server.shutdown()


def plate_bytes(tmp_path, gcode=GCODE):
    return open(make_3mf(tmp_path / "p.gcode.3mf", gcode=gcode), "rb").read()


def inbox(hub, gh, token=TOKEN):
    if not hub.app.registry.all():
        hub.setup_printers()
    return PlatesInbox(hub, REPO, token, gh)


def push(tmp_path, id="p1", name="cube.gcode.3mf", meta=None, data=None):
    FakeGitHub.tree["plates/%s/%s" % (id, name)] = data if data is not None else plate_bytes(tmp_path)
    if meta is not None:
        FakeGitHub.tree["plates/%s/job.json" % id] = json.dumps(meta).encode()


def test_new_folder_becomes_one_waiting_job_and_is_deleted(hub, gh, tmp_path):
    push(tmp_path)
    box = inbox(hub, gh)
    assert box.poll() == 1
    jobs = hub.app.queue.jobs
    assert len(jobs) == 1 and jobs[0]["state"] == "queued"
    assert jobs[0]["target"] == "any" and jobs[0]["model"] == "H2S" and jobs[0]["name"] == "cube"
    assert jobs[0]["owner_user_id"] is None and jobs[0]["owner_name"] == "Plates inbox"
    assert os.path.isfile(os.path.join(hub.s.SHARE, jobs[0]["file"])) and jobs[0]["grams"] == 75.22
    assert FakeGitHub.tree == {}  # one DELETE per file, the folder is gone
    assert [m for m, _, _ in FakeGitHub.requests if m == "DELETE"] == ["DELETE"]
    assert hub.sent() == []  # nothing started
    assert box.status()["last_error"] is None and box.status()["last_poll"]


def test_job_json_picks_printer_owner_and_name(hub, gh, tmp_path):
    hub.setup_printers()
    hub.grant(USER, SERIAL)
    push(tmp_path, meta={"printer": SERIAL, "owner": "Ben", "name": "Bracket"})
    assert inbox(hub, gh).poll() == 1
    job = hub.app.queue.jobs[0]
    assert (job["target"], job["name"], job["owner_user_id"]) == (SERIAL, "Bracket", USER)


def test_unknown_or_ungranted_owner_falls_back_to_printer_owner_then_inbox(hub, gh, tmp_path):
    hub.setup_printers()
    hub.owner("u-other", SERIAL)
    push(tmp_path, "a", meta={"owner": "Ben"})  # Ben exists but has no grant
    push(tmp_path, "b", meta={"owner": "nobody"})
    assert inbox(hub, gh).poll() == 2
    assert [j["owner_user_id"] for j in hub.app.queue.jobs] == ["u-other", "u-other"]


def test_same_id_twice_gives_one_job_even_when_the_delete_failed(hub, gh, tmp_path):
    push(tmp_path)
    box = inbox(hub, gh)
    FakeGitHub.delete_fail = True
    assert box.poll() == 1
    assert "500" in box.status()["last_error"] and TOKEN not in box.status()["last_error"]
    assert len(FakeGitHub.tree) == 1
    assert box.poll() == 0  # still listed, taken: no second job
    FakeGitHub.delete_fail = False
    box2 = PlatesInbox(hub, REPO, TOKEN, gh)  # a restart keeps the taken ids
    assert box2.poll() == 0
    assert len(hub.app.queue.jobs) == 1 and FakeGitHub.tree == {}


def test_file_over_the_limit_is_skipped_without_download(hub, gh, tmp_path):
    push(tmp_path, "big")
    FakeGitHub.sizes["plates/big/cube.gcode.3mf"] = MAX_BYTES + 1
    push(tmp_path, "ok", name="ok.gcode.3mf")
    box = inbox(hub, gh)
    assert box.poll() == 1
    assert [j["name"] for j in hub.app.queue.jobs] == ["ok"]
    assert "plates/big/cube.gcode.3mf" in FakeGitHub.tree  # not deleted
    assert not any("git/blobs" in p for _, p, _ in FakeGitHub.requests if "big" in p)
    assert "too large" in box.status()["last_error"]
    n = len(FakeGitHub.requests)
    assert box.poll() == 0 and len(FakeGitHub.requests) == n + 1  # the folder is not listed again: its id is the same


@pytest.mark.parametrize("data,meta,text", [
    (b"not a zip", None, "not a sliced"),
    (None, {"printer": SERIAL2}, "P1S"),  # H2S file for the P1S: the model check
    (None, {"printer": "NOPE"}, "unknown printer"),
])
def test_bad_files_are_skipped_and_kept_in_the_repo(hub, gh, tmp_path, data, meta, text):
    push(tmp_path, data=data, meta=meta)
    box = inbox(hub, gh)
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert text in box.status()["last_error"]
    assert "plates/p1/cube.gcode.3mf" in FakeGitHub.tree


def test_gcode_guard_refuses_a_plate_that_prints_air(hub, gh, tmp_path):
    push(tmp_path, data=plate_bytes(tmp_path, GCODE.replace("M620 S0A\nT0\nM621 S0A\n", "")))
    box = inbox(hub, gh)
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "AMS" in box.status()["last_error"]


def test_no_token_means_no_requests(hub, gh, tmp_path):
    push(tmp_path)
    box = inbox(hub, gh, token="")
    assert box.status()["enabled"] is False
    assert box.poll() == 0 and FakeGitHub.requests == [] and hub.app.queue.jobs == []


def test_github_down_or_wrong_token_is_an_error_not_a_crash(hub, gh, tmp_path):
    box = PlatesInbox(hub, REPO, "wrong", gh)
    assert box.poll() == 0 and "401" in box.status()["last_error"] and "wrong" not in box.status()["last_error"]
    box = PlatesInbox(hub, REPO, TOKEN, "http://127.0.0.1:9")
    assert box.poll() == 0 and box.status()["last_error"]


def test_empty_repo_is_fine(hub, gh):
    box = inbox(hub, gh)
    assert box.poll() == 0 and box.status()["last_error"] is None


def test_options_come_from_options_json(tmp_path):
    assert call("inbox.options", str(tmp_path)) == {"repo": "marionebl/druckwerk-plates", "token": ""}
    (tmp_path / "options.json").write_text(json.dumps({"plates_repo": "a/b", "plates_token": "t"}))
    assert call("inbox.options", str(tmp_path)) == {"repo": "a/b", "token": "t"}


def test_setup_shows_inbox_status(hub, gh):
    inbox(hub, gh)
    st, body = hub.req("GET", "/api/setup", user="u-admin")
    assert body["plates_inbox"]["enabled"] is True and "token" not in json.dumps(body["plates_inbox"])


def test_a_rejected_folder_costs_no_call_until_its_commit_id_changes(hub, gh, tmp_path):
    push(tmp_path, data=b"not a zip", meta={"name": "x"})
    box = inbox(hub, gh)
    assert box.poll() == 0
    n = len(FakeGitHub.requests)
    assert box.poll() == 0 and box.poll() == 0
    assert [p for _, p, _ in FakeGitHub.requests[n:]].count("/repos/%s/contents/plates" % REPO) == 2
    assert len(FakeGitHub.requests) == n + 2  # the list of plates/ only: no folder listing, no job.json
    push(tmp_path, data=plate_bytes(tmp_path))  # the sender fixed the file: another id
    assert box.poll() == 1 and FakeGitHub.tree == {}


def test_a_name_with_a_space_does_not_break_the_delete(hub, gh, tmp_path):
    push(tmp_path)
    FakeGitHub.tree["plates/p1/read me.txt"] = b"hi"
    box = inbox(hub, gh)
    assert box.poll() == 1
    assert box.status()["last_error"] is None and FakeGitHub.tree == {}


# -- shared queue, host side (hub/SHARED_QUEUE.md) --
PEER = "tillmann"
FOLDER = "a1b2c3d4e5f6"
STATE = "printers/%s/state.json" % SERIAL


def host_with_peer(hub, gh, approval=False, grant=True):
    """An inbox on a host that has the peer Tillmann (and by default a grant for him on the first printer)."""
    box = inbox(hub, gh)
    peer = hub.app.peers.add("Tillmann")
    if grant:
        hub.app.grants.add("peer:" + peer["peer"], SERIAL, needs_approval=approval)
    return box, peer


def push_signed(tmp_path, peer, id=FOLDER, name="cube.gcode.3mf", printer=SERIAL, job="Cube", secret=None, data=None, extra=None):
    data = data if data is not None else plate_bytes(tmp_path)
    sig = sign(secret or peer["secret"], plate_message(peer["peer"], id, name, sha256_hex(data), printer, job))
    meta = {"printer": printer, "name": job, "peer": peer["peer"], "sig": sig, **(extra or {})}
    push(tmp_path, id=id, name=name, meta=meta, data=data)


def put_request(peer, action="cancel", job_id="", position=None, rid="c0ffee000001", at=1000, secret=None, serial=SERIAL):
    sig = sign(secret or peer["secret"], request_message(peer["peer"], rid, action, job_id, position, at))
    FakeGitHub.tree["printers/%s/requests/%s.json" % (serial, rid)] = json.dumps(
        {"id": rid, "peer": peer["peer"], "action": action, "job_id": job_id, "position": position, "created_at": at, "sig": sig}).encode()


def state_file():
    return json.loads(FakeGitHub.tree[STATE])


def test_unsigned_plate_on_a_host_with_a_peer_is_rejected(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    push(tmp_path, meta={"printer": SERIAL})  # no peer
    push(tmp_path, "b", meta={"printer": SERIAL, "peer": PEER})  # a peer but no sig
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "plates/p1/cube.gcode.3mf" in FakeGitHub.tree and "plates/b/cube.gcode.3mf" in FakeGitHub.tree


def test_a_plate_without_job_json_is_rejected_on_a_host_with_a_peer(hub, gh, tmp_path):
    box, _ = host_with_peer(hub, gh)
    push(tmp_path)
    assert box.poll() == 0 and hub.app.queue.jobs == []


@pytest.mark.parametrize("how", ["tampered file", "wrong secret", "unknown peer", "changed name"])
def test_a_forged_plate_is_rejected(hub, gh, tmp_path, how):
    box, peer = host_with_peer(hub, gh)
    if how == "tampered file":  # signed for other bytes than the ones in the repo
        sig = sign(peer["secret"], plate_message(PEER, FOLDER, "cube.gcode.3mf", sha256_hex(b"other"), SERIAL, "Cube"))
        push(tmp_path, FOLDER, meta={"printer": SERIAL, "name": "Cube", "peer": PEER, "sig": sig})
    elif how == "wrong secret":
        push_signed(tmp_path, peer, secret="x" * 43)
    elif how == "unknown peer":
        push_signed(tmp_path, dict(peer, peer="mallory"))
    else:
        push_signed(tmp_path, peer)
        meta = json.loads(FakeGitHub.tree["plates/%s/job.json" % FOLDER])
        FakeGitHub.tree["plates/%s/job.json" % FOLDER] = json.dumps(dict(meta, name="Other")).encode()
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "plates/%s/cube.gcode.3mf" % FOLDER in FakeGitHub.tree
    assert "signature" in box.status()["last_error"]


def test_a_signed_plate_belongs_to_the_peer_and_waits_for_approval(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh, approval=True)
    hub.owner("u-other", SERIAL)  # the printer's owner must not become the job's owner
    push_signed(tmp_path, peer, extra={"owner": "Ben"})  # owner is ignored
    assert box.poll() == 1
    job = hub.app.queue.jobs[0]
    assert (job["owner_user_id"], job["owner_name"], job["state"], job["name"]) == ("peer:tillmann", "Tillmann", "pending_approval", "Cube")
    assert FakeGitHub.tree.get("plates/%s/cube.gcode.3mf" % FOLDER) is None


def test_a_signed_plate_without_approval_is_queued(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    push_signed(tmp_path, peer)
    assert box.poll() == 1
    assert hub.app.queue.jobs[0]["state"] == "queued" and hub.app.queue.jobs[0]["owner_user_id"] == "peer:tillmann"


def test_a_signed_plate_for_a_printer_without_a_peer_grant_is_rejected(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    hub.owner("u-other", SERIAL)  # a fallback to the printer owner would accept it
    hub.app.grants.clear()
    push_signed(tmp_path, peer)
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "plates/%s/cube.gcode.3mf" % FOLDER in FakeGitHub.tree


def test_a_rejected_peer_plate_is_listed_in_state_json(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    push_signed(tmp_path, peer, printer=SERIAL2)  # no grant on the second printer
    push_signed(tmp_path, peer, id="b1b2c3d4e5f6", secret="x" * 43)
    box.poll()
    rejected = state_file()["rejected"]
    assert {r["folder"] for r in rejected} == {FOLDER, "b1b2c3d4e5f6"} and all(r["peer"] == PEER and r["error"] for r in rejected)
    box.poll()
    assert len(state_file()["rejected"]) == 2  # a second poll does not list them again


def refresh(hub, box):
    """Past the one-minute limit of state.json, so that a change shows in it."""
    hub.now += 61
    box.poll()


def queue_peer_job(hub, gh, box, peer, tmp_path, id=FOLDER):
    push_signed(tmp_path, peer, id=id)
    assert box.poll() == 1
    return hub.app.queue.jobs[-1]


def test_cancel_request_for_the_peers_own_job(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    job = queue_peer_job(hub, gh, box, peer, tmp_path)
    put_request(peer, "cancel", job["id"])
    box.poll()
    refresh(hub, box)
    assert hub.app.queue.jobs == [] and hub.app.queue.history[-1]["state"] == "cancelled"
    assert "printers/%s/requests/c0ffee000001.json" % SERIAL not in FakeGitHub.tree
    assert [(r["id"], r["peer"], r["ok"]) for r in state_file()["requests"]] == [("c0ffee000001", PEER, True)]


def test_cancel_request_for_another_users_job_is_refused(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    other = hub.queue_job(user=ADMIN)
    put_request(peer, "cancel", other["id"])
    box.poll()
    refresh(hub, box)
    assert [j["id"] for j in hub.app.queue.jobs] == [other["id"]] and hub.app.queue.jobs[0]["state"] == "queued"
    r = state_file()["requests"][0]
    assert r["ok"] is False and "own jobs" in r["error"]
    assert "printers/%s/requests/c0ffee000001.json" % SERIAL not in FakeGitHub.tree


def test_a_replayed_request_id_is_ignored(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    first = queue_peer_job(hub, gh, box, peer, tmp_path)
    put_request(peer, "cancel", first["id"])
    box.poll()
    second = queue_peer_job(hub, gh, box, peer, tmp_path, id="b1b2c3d4e5f6")
    put_request(peer, "cancel", second["id"])  # the same request id again, e.g. written back by a stale client
    box.poll()
    refresh(hub, box)
    assert [j["id"] for j in hub.app.queue.jobs] == [second["id"]]
    assert len(state_file()["requests"]) == 1


def test_a_request_with_a_bad_signature_does_nothing(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    job = queue_peer_job(hub, gh, box, peer, tmp_path)
    put_request(peer, "cancel", job["id"], secret="x" * 43)
    box.poll()
    assert len(hub.app.queue.jobs) == 1 and state_file()["requests"] == []


def test_move_request_reorders_among_the_peers_own_jobs(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    a = queue_peer_job(hub, gh, box, peer, tmp_path)
    b = queue_peer_job(hub, gh, box, peer, tmp_path, id="b1b2c3d4e5f6")
    put_request(peer, "move", b["id"], position=0)
    box.poll()
    refresh(hub, box)
    assert [j["id"] for j in hub.app.queue.jobs] == [b["id"], a["id"]]
    assert state_file()["requests"][0]["ok"] is True


def test_state_json_has_the_printer_and_its_queue(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh, approval=True)
    job = queue_peer_job(hub, gh, box, peer, tmp_path)
    mine = hub.queue_job(user=ADMIN)
    refresh(hub, box)
    s = state_file()
    assert (s["v"], s["host"], s["serial"], s["name"], s["model"]) == (1, "Druckwerk", SERIAL, "Lab", "H2S")
    assert s["updated_at"] == 1061 and s["online"] is True and s["status"] == "running"
    assert s["progress"] == 40 and s["remaining_min"] == 73  # 42 % rounded to 5
    by_id = {q["id"]: q for q in s["queue"]}
    assert by_id[job["id"]]["peer"] == PEER and by_id[job["id"]]["owner_name"] == "Tillmann" and by_id[job["id"]]["state"] == "pending_approval"
    assert by_id[mine["id"]]["peer"] is None and by_id[mine["id"]]["position"] == 1
    assert {"id", "name", "state", "owner_name", "peer", "position", "expected_start", "error", "grams", "print_seconds"} <= set(by_id[job["id"]])
    assert s["done"] == [] and s["requests"] == [] and "printers/%s/state.json" % SERIAL2 not in FakeGitHub.tree


def test_state_json_lists_finished_peer_jobs(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    job = queue_peer_job(hub, gh, box, peer, tmp_path)
    put_request(peer, "cancel", job["id"])
    box.poll()
    refresh(hub, box)
    assert [(d["id"], d["state"], d["peer"]) for d in state_file()["done"]] == [(job["id"], "cancelled", PEER)]


def test_state_json_is_written_at_most_once_a_minute_and_every_15_minutes(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    box.poll()
    assert FakeGitHub.puts == [STATE]
    hub.now += 59
    box.poll()
    assert FakeGitHub.puts == [STATE]  # unchanged
    hub.set_print(mc_percent=60)  # a change inside the minute waits for it
    box.poll()
    assert FakeGitHub.puts == [STATE]
    hub.now += 2
    box.poll()
    assert FakeGitHub.puts == [STATE, STATE] and state_file()["updated_at"] == 1061 and state_file()["progress"] == 60
    hub.now += 14 * 60
    box.poll()
    assert len(FakeGitHub.puts) == 2  # 14 min without a change
    hub.now += 60
    box.poll()
    assert len(FakeGitHub.puts) == 3 and state_file()["updated_at"] == 1061 + 15 * 60


def test_state_json_is_replaced_with_the_current_sha_after_a_restart(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    box.poll()
    box2 = PlatesInbox(hub, REPO, TOKEN, gh)  # forgets the sha it had
    box2.poll()
    assert FakeGitHub.puts == [STATE, STATE]


def test_no_peers_means_no_state_and_no_request_listing(hub, gh, tmp_path):
    box = inbox(hub, gh)
    hub.app.grants.add("peer:ghost", SERIAL)
    push(tmp_path, meta={"owner": "Ben"})
    assert box.poll() == 1 and FakeGitHub.puts == []
    assert not any("/printers/" in p for _, p, _ in FakeGitHub.requests)


def test_peers_api_never_returns_the_secret_and_needs_an_ha_admin(hub):
    st, made = hub.req("POST", "/api/peers", {"name": "Tillmann"}, user="u-admin")
    assert st == 200 and made["peer"] == "tillmann" and made["code"].startswith("dwpeer1.")
    code = call("peers.decode_code", made["code"])
    assert code["peer"] == "tillmann" and code["host"] == "Druckwerk" and code["repo"] == "marionebl/druckwerk-plates" and code["secret"]
    st, listed = hub.req("GET", "/api/peers", user="u-admin")
    assert st == 200 and [p["peer"] for p in listed] == ["tillmann"] and code["secret"] not in json.dumps(listed) and "secret" not in listed[0]
    assert code["secret"] not in json.dumps(hub.req("GET", "/api/grants", user="u-admin")[1])
    for method, path, body in (("GET", "/api/peers", None), ("POST", "/api/peers", {"name": "X"}), ("DELETE", "/api/peers/tillmann", None)):
        assert hub.req(method, path, body, user=USER)[0] == 403
    assert hub.req("POST", "/api/peers", {"name": "tillmann!"}, user="u-admin")[0] == 400  # the same id
    assert hub.req("POST", "/api/peers", {"name": "!!!"}, user="u-admin")[0] == 400


def test_deleting_a_peer_removes_it_and_its_grants(hub):
    hub.req("POST", "/api/peers", {"name": "Tillmann"}, user="u-admin")
    hub.setup_printers()
    st, g = hub.req("POST", "/api/grants", {"user_id": "peer:tillmann", "printer": SERIAL, "role": "user"}, user="u-admin")
    assert st == 200 and g["user_name"] == "Tillmann (peer)"
    assert hub.req("POST", "/api/grants", {"user_id": "peer:nobody", "printer": SERIAL, "role": "user"}, user="u-admin")[0] == 400
    assert hub.req("DELETE", "/api/peers/tillmann", user="u-admin")[0] == 200
    assert hub.req("GET", "/api/peers", user="u-admin")[1] == [] and hub.app.grants.items == []
    assert hub.req("DELETE", "/api/peers/tillmann", user="u-admin")[0] == 404


def test_a_peer_is_never_an_admin(hub):
    peer = hub.app.peers.add("Tillmann")
    assert hub.app.hook("is_global_admin", "peer:" + peer["peer"]) is False


# plate review: variants in job.json
def test_a_plates_inbox_folder_with_variants_is_one_review_job(hub, gh, tmp_path):
    for v, (sec, g, lh) in FACTS.items():
        make_variant(tmp_path / ("in_%s.gcode.3mf" % v), sec, g, lh)
        FakeGitHub.tree["plates/p1/in_%s.gcode.3mf" % v] = (tmp_path / ("in_%s.gcode.3mf" % v)).read_bytes()
    make_variant(tmp_path / "extra.gcode.3mf", 100, "1.00", "0.2")
    FakeGitHub.tree["plates/p1/extra.gcode.3mf"] = (tmp_path / "extra.gcode.3mf").read_bytes()
    FakeGitHub.tree["plates/p1/job.json"] = json.dumps({
        "review": True, "name": "Clip", "default": "better",
        "variants": {"good": "in_good.gcode.3mf", "better": "in_better.gcode.3mf", "best": "in_best.gcode.3mf"}}).encode()
    box = inbox(hub, gh)
    assert box.poll() == 2  # one review job, and the extra file as its own job
    reviews = [j for j in hub.app.queue.jobs if j.get("review")]
    plain = [j for j in hub.app.queue.jobs if not j.get("review")]
    assert len(reviews) == 1 and len(plain) == 1 and plain[0]["state"] == "queued"
    r = reviews[0]
    assert r["state"] == "pending_approval" and r["name"] == "Clip" and r["review"]["default"] == "better"
    assert [(v["id"], v["seconds"]) for v in r["review"]["variants"]] == [("good", 6300), ("better", 7440), ("best", 9000)]
    assert all(os.path.isfile(os.path.join(hub.s.SHARE, v["file"])) for v in r["review"]["variants"])
    assert r["file"] == next(v["file"] for v in r["review"]["variants"] if v["id"] == "better")
    assert FakeGitHub.tree == {}, box.last_error


def test_a_variant_that_is_not_in_the_folder_is_rejected_and_nothing_is_queued(hub, gh, tmp_path):
    make_variant(tmp_path / "a.gcode.3mf", 1, "1.00", "0.2")
    FakeGitHub.tree["plates/p1/a.gcode.3mf"] = (tmp_path / "a.gcode.3mf").read_bytes()
    FakeGitHub.tree["plates/p1/job.json"] = json.dumps({"review": True, "variants": {"good": "a.gcode.3mf", "better": "gone.gcode.3mf"}}).encode()
    box = inbox(hub, gh)
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "gone.gcode.3mf" in box.last_error and "plates/p1/a.gcode.3mf" in FakeGitHub.tree


def test_a_signed_peer_plate_with_variants_is_refused(hub, gh, tmp_path):
    box, peer = host_with_peer(hub, gh)
    push_signed(tmp_path, peer, extra={"review": True, "variants": {"good": "cube.gcode.3mf"}})
    assert box.poll() == 0 and hub.app.queue.jobs == []
    assert "variants" in box.last_error
    assert FakeGitHub.tree  # kept in the repo



def test_a_model_in_the_folder_becomes_the_source_model_of_the_job(hub, gh, tmp_path):
    push(tmp_path)
    FakeGitHub.tree["plates/p1/cube.stl"] = b"solid cube\nendsolid cube\n"
    box = inbox(hub, gh)
    assert box.poll() == 1
    job = hub.app.queue.jobs[0]
    assert job["source_model"].startswith("cube_") and job["source_model"].endswith(".stl")
    assert open(os.path.join(hub.s.SHARE, job["source_model"]), "rb").read() == b"solid cube\nendsolid cube\n"
    assert FakeGitHub.tree == {} and box.last_error is None


def test_job_json_source_picks_one_of_several_models(hub, gh, tmp_path):
    push(tmp_path, meta={"source": "b.3mf"})
    FakeGitHub.tree["plates/p1/a.stl"] = b"solid a\n"
    FakeGitHub.tree["plates/p1/b.3mf"] = b"PK model b"
    box = inbox(hub, gh)
    assert box.poll() == 1
    job = hub.app.queue.jobs[0]
    assert job["source_model"].startswith("b_") and job["source_model"].endswith(".3mf")
    assert open(os.path.join(hub.s.SHARE, job["source_model"]), "rb").read() == b"PK model b"


def test_several_models_without_a_choice_take_none_and_leave_a_note(hub, gh, tmp_path):
    push(tmp_path)
    FakeGitHub.tree["plates/p1/a.stl"] = b"solid a\n"
    FakeGitHub.tree["plates/p1/b.stl"] = b"solid b\n"
    box = inbox(hub, gh)
    assert box.poll() == 1  # the plate is not refused
    assert not hub.app.queue.jobs[0].get("source_model")
    assert "source" in box.last_error and "job.json" in box.last_error


def test_a_review_folder_gives_its_one_source_model_to_the_review_job(hub, gh, tmp_path):
    for v, (sec, g, lh) in [(v, FACTS[v]) for v in ("good", "better")]:
        make_variant(tmp_path / ("in_%s.gcode.3mf" % v), sec, g, lh)
        FakeGitHub.tree["plates/p1/in_%s.gcode.3mf" % v] = (tmp_path / ("in_%s.gcode.3mf" % v)).read_bytes()
    FakeGitHub.tree["plates/p1/clip.stl"] = b"solid clip\n"
    FakeGitHub.tree["plates/p1/job.json"] = json.dumps({
        "review": True, "default": "better", "variants": {"good": "in_good.gcode.3mf", "better": "in_better.gcode.3mf"}}).encode()
    box = inbox(hub, gh)
    assert box.poll() == 1
    job = hub.app.queue.jobs[0]
    assert job["review"] and job["source_model"].startswith("clip_") and job["source_model"].endswith(".stl")
    assert open(os.path.join(hub.s.SHARE, job["source_model"]), "rb").read() == b"solid clip\n"
