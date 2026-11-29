"""Shared queue, peer side: a host install and a peer install (two real hub apps) talk through one fake GitHub repo."""
import json
import os
import threading
from http.server import ThreadingHTTPServer

import pytest

from hubfakes import ADMIN, SERIAL, SERIAL2, USER, Hub
from plates_inbox import PlatesInbox
from shared_queue import decode_code
from test_plates_inbox import REPO, TOKEN, FakeGitHub, plate_bytes, reset_fake


class OwnInbox(FakeGitHub):
    """The peer's own plates inbox: another repo on the same fake server."""
    repo = "peer-owner/peer-plates"


def serve(cls, port_holder):
    server = ThreadingHTTPServer(("127.0.0.1", 0), cls)
    threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
    port_holder.append(server)
    return "http://127.0.0.1:%d" % server.server_address[1]


class Pair:
    def __init__(self, tmp_path, api, own_api):
        for d in ("peer", "host"):
            (tmp_path / d).mkdir()
        self.peer, self.host = Hub(tmp_path / "peer"), Hub(tmp_path / "host")
        self.api, self.own_api = api, own_api
        self.host.setup_printers()
        with open(os.path.join(self.host.app.data_dir, "options.json"), "w") as f:
            json.dump({"plates_repo": REPO, "plates_token": TOKEN}, f)
        self.box = PlatesInbox(self.host.app, REPO, TOKEN, self.host.app.data_dir, api=api, clock=lambda: self.host.now)
        self.remotes = self.peer.app.remotes
        self.remotes.api = api

    def pair(self, approval=True):
        """The host adds the peer and a grant, the peer pastes the code; returns the peer's id."""
        st, made = self.host.req("POST", "/api/peers", {"name": "Mario"}, user=ADMIN)
        assert st == 200
        self.host.app.grants.add("peer:mario", SERIAL, needs_approval=approval)
        st, r = self.peer.req("POST", "/api/remotes", {"code": made["code"], "token": TOKEN}, user=ADMIN)
        assert st == 200, r
        return made

    def host_poll(self):
        self.host.now += 61
        self.peer.now = self.host.now
        self.box.poll()

    def peer_poll(self):
        self.remotes.poll()

    def shown(self):
        st, out = self.peer.req("GET", "/api/remote-printers", user=ADMIN)
        assert st == 200
        return out

    def send(self, user=ADMIN, target=SERIAL, name="Cube"):
        return self.peer.req("POST", "/api/jobs/%s/queue" % self.peer.sliced(owner=user), {"target": target, "name": name}, user=user)


@pytest.fixture
def pair(tmp_path, monkeypatch):
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    reset_fake()
    reset_fake(OwnInbox)
    servers = []
    p = Pair(tmp_path, serve(FakeGitHub, servers), serve(OwnInbox, servers))
    yield p
    for s in servers:
        s.shutdown()
    for h in (p.peer, p.host):
        h.server.shutdown()
        h.bridge.shutdown()


def test_a_peer_sends_a_plate_and_cancels_it_end_to_end(pair):
    code = pair.pair()
    pair.host_poll()  # the host writes state.json
    pair.peer_poll()
    [rp] = pair.shown()
    assert (rp["serial"], rp["host"], rp["repo"], rp["state"]["model"], rp["sent"], rp["requests"]) == (SERIAL, "Druckwerk", REPO, "H2S", [], [])
    assert rp["peer"] == "mario" and rp["state"]["queue"] == [] and code["code"] not in json.dumps(rp)
    assert pair.peer.s.extra_printers() == pair.peer.app.remote_slicer_printers()  # the slicer lists it, so the profile follows its model
    [shared] = pair.peer.app.remote_slicer_printers()
    assert (shared["model"], shared["trays"], shared["online"]) == ("H2S", [], rp["state"]["online"] is True) and shared["bed"]

    st, sent = pair.send()
    assert st == 200 and sent["remote"] is True and sent["printer"] == SERIAL and sent["host"] == "Druckwerk" and len(sent["folder"]) == 12
    assert [s["folder"] for s in pair.shown()[0]["sent"]] == [sent["folder"]]  # sent, waiting for the host

    assert pair.box.poll() == 1
    [job] = pair.host.app.queue.jobs
    assert job["state"] == "pending_approval" and job["owner_user_id"] == "peer:mario" and job["name"] == "Cube"
    pair.host_poll()
    assert json.loads(FakeGitHub.tree["printers/%s/state.json" % SERIAL])["queue"][0]["peer"] == "mario"
    pair.peer_poll()
    [rp] = pair.shown()
    assert rp["sent"] == [] and [(j["id"], j["peer"], j["state"]) for j in rp["state"]["queue"]] == [(job["id"], "mario", "pending_approval")]

    st, req = pair.peer.req("POST", "/api/remote-printers/%s/jobs/%s/cancel" % (SERIAL, job["id"]), user=ADMIN)
    assert st == 200 and len(req["id"]) == 12
    assert [(r["id"], r["action"]) for r in pair.shown()[0]["requests"]] == [(req["id"], "cancel")]
    pair.box.poll()  # applies it
    assert pair.host.app.queue.jobs == [] and pair.host.app.queue.history[-1]["state"] == "cancelled"
    pair.host_poll()
    state = json.loads(FakeGitHub.tree["printers/%s/state.json" % SERIAL])
    assert [(r["id"], r["peer"], r["ok"]) for r in state["requests"]] == [(req["id"], "mario", True)]
    assert [(d["id"], d["state"], d["peer"]) for d in state["done"]] == [(job["id"], "cancelled", "mario")]
    pair.peer_poll()
    [rp] = pair.shown()
    assert rp["sent"] == [] and rp["requests"] == []


def test_plate_and_job_json_arrive_in_one_commit(pair):
    pair.pair()
    pair.host_poll()
    pair.peer_poll()
    before = len(FakeGitHub.made)
    st, sent = pair.send()
    assert st == 200
    assert FakeGitHub.made[before:] == [sorted(["plates/%s/job.json" % sent["folder"], "plates/%s/Cube.gcode.3mf" % sent["folder"]])]
    meta = json.loads(FakeGitHub.tree["plates/%s/job.json" % sent["folder"]])
    assert meta["printer"] == SERIAL and meta["peer"] == "mario" and len(meta["sig"]) == 64 and meta["name"] == "Cube"


def test_a_ref_that_moved_is_retried(pair):
    pair.pair()
    pair.host_poll()
    pair.peer_poll()

    def host_writes():
        FakeGitHub.tree["printers/%s/other.json" % SERIAL] = b"{}"
        FakeGitHub.commit_now(["printers/%s/other.json" % SERIAL])
    before = len(FakeGitHub.made)
    FakeGitHub.before_ref_update = host_writes
    st, sent = pair.send()
    assert st == 200, sent
    assert "plates/%s/job.json" % sent["folder"] in FakeGitHub.tree and "printers/%s/other.json" % SERIAL in FakeGitHub.tree
    assert len(FakeGitHub.made[before:]) == 2  # the other writer's commit, then ours, on top of it
    assert pair.box.poll() == 1


def test_only_an_admin_of_the_peer_can_send_or_ask(pair):
    pair.pair()
    pair.host_poll()
    pair.peer_poll()
    n = len(FakeGitHub.made)
    st, r = pair.send(user=USER)
    assert st == 403 and "admin" in r["error"]
    assert pair.peer.req("POST", "/api/remote-printers/%s/jobs/aaaaaaaaaaaa/cancel" % SERIAL, user=USER)[0] == 403
    assert pair.peer.req("POST", "/api/remote-printers/%s/jobs/aaaaaaaaaaaa/move" % SERIAL, {"position": 0}, user=USER)[0] == 403
    for method, path in (("GET", "/api/remote-printers"), ("GET", "/api/remotes")):
        assert pair.peer.req(method, path, user=USER)[0] == 403
    assert len(FakeGitHub.made) == n and pair.remotes.sent == [] and pair.remotes.asked == []


def test_remotes_route_never_returns_token_or_secret(pair):
    made = pair.pair()
    secret = decode_code(made["code"])["secret"]
    st, listed = pair.peer.req("GET", "/api/remotes", user=ADMIN)
    text = json.dumps(listed)
    assert st == 200 and [(r["repo"], r["host"], r["peer"]) for r in listed] == [(REPO, "Druckwerk", "mario")]
    assert TOKEN not in text and secret not in text and "token" not in listed[0] and "secret" not in listed[0]
    assert TOKEN not in json.dumps(pair.shown()) and secret not in json.dumps(pair.shown())
    for bad in ({"code": "nonsense", "token": TOKEN}, {"code": made["code"], "token": "wrong"}, {"code": made["code"], "token": TOKEN}):
        assert pair.peer.req("POST", "/api/remotes", bad, user=ADMIN)[0] == 400  # not a code, a token GitHub refuses, already connected
    assert pair.peer.req("DELETE", "/api/remotes/%s" % REPO.replace("/", "%2F"), user=ADMIN)[0] == 200
    assert pair.peer.req("GET", "/api/remotes", user=ADMIN)[1] == [] and pair.shown() == []


def test_a_plates_inbox_plate_for_a_shared_printer_is_forwarded_signed(pair, tmp_path):
    pair.pair()
    pair.host_poll()
    pair.peer_poll()
    push_own = lambda: OwnInbox.tree.update({  # noqa: E731
        "plates/aa11/cube.gcode.3mf": plate_bytes(tmp_path), "plates/aa11/job.json": json.dumps({"printer": SERIAL, "name": "Agent cube"}).encode()})
    push_own()
    inbox = PlatesInbox(pair.peer.app, OwnInbox.repo, TOKEN, pair.peer.app.data_dir, api=pair.own_api)
    assert inbox.poll() == 1, inbox.last_error
    assert OwnInbox.tree == {} and pair.peer.app.queue.jobs == []  # removed from its own inbox, nothing queued locally
    [folder] = {p.split("/")[1] for p in FakeGitHub.tree if p.startswith("plates/")}
    assert pair.box.poll() == 1
    [job] = pair.host.app.queue.jobs
    assert job["owner_user_id"] == "peer:mario" and job["name"] == "Agent cube" and folder
    assert [s["name"] for s in pair.shown()[0]["sent"]] == ["Agent cube"]


def test_sent_records_end_after_24_hours_and_rejected_plates_show_up(pair):
    pair.pair()
    pair.host_poll()
    pair.peer_poll()
    st, sent = pair.send(name="Stuck")
    assert st == 200 and len(pair.shown()[0]["sent"]) == 1
    pair.peer.now += 24 * 3600 + 1
    assert pair.shown()[0]["sent"] == []
    # A plate the host refuses (an H2S file for its P1S) is answered by `rejected` in state.json, which ends the record.
    pair.host.app.grants.add("peer:mario", SERIAL2)
    pair.host_poll()
    pair.peer_poll()
    st, sent = pair.send(name="Refused", target=SERIAL2)
    assert pair.box.poll() == 0
    pair.host_poll()
    pair.peer_poll()
    rp = next(x for x in pair.shown() if x["serial"] == SERIAL2)
    assert rp["sent"] == [] and [r["folder"] for r in rp["state"]["rejected"]] == [sent["folder"]]


def test_a_move_request_reorders_the_peers_own_jobs_and_a_bad_position_is_refused(pair):
    pair.pair(approval=False)
    pair.host_poll()
    pair.peer_poll()
    for name in ("First", "Second"):
        assert pair.send(name=name)[0] == 200
    assert pair.box.poll() == 2
    first, second = (j["id"] for j in pair.host.app.queue.jobs)
    url = "/api/remote-printers/%s/jobs/%s/move" % (SERIAL, second)
    assert pair.peer.req("POST", url, {"position": -1}, user=ADMIN)[0] == 400
    assert pair.peer.req("POST", url, {}, user=ADMIN)[0] == 400
    assert pair.peer.req("POST", url, {"position": 0}, user=ADMIN)[0] == 200
    pair.box.poll()
    assert [j["id"] for j in pair.host.app.queue.jobs] == [second, first]
