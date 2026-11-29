"""GitHub login by device flow: a fake GitHub (web and API) on a loopback port, the real hub app."""
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from hubfakes import ADMIN, USER
from plates_inbox import PlatesInbox
from shared_queue import encode_code, new_secret
from test_plates_inbox import REPO, TOKEN, FakeGitHub, plate_bytes, reset_fake

OTHER_REPO = "fake-owner/not-pushable"


class FakeLogin(BaseHTTPRequestHandler):
    answers = []  # access_token answers, one per poll; the last one repeats
    seen = []  # (method, path, authorization, body)
    accept_status = 204
    invite_status = 201
    invitations = []

    def reply(self, code, body):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def handle_any(self):
        t = type(self)
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        auth = self.headers.get("Authorization")
        t.seen.append((self.command, self.path, auth, body))
        path = self.path.split("?")[0]
        if path == "/login/device/code":
            assert body["client_id"] == "test-client" and self.headers.get("Accept") == "application/json"
            return self.reply(200, {"device_code": "dev-secret-1", "user_code": "ABCD-1234", "verification_uri": "https://github.com/login/device",
                                    "expires_in": 900, "interval": 0})
        if path == "/login/oauth/access_token":
            assert body["device_code"] == "dev-secret-1" and body["grant_type"] == "urn:ietf:params:oauth:grant-type:device_code"
            a = t.answers[0] if len(t.answers) == 1 else t.answers.pop(0)
            return self.reply(200, a)
        if auth != "Bearer " + TOKEN:
            return self.reply(401, {"message": "Bad credentials"})
        if path == "/user":
            return self.reply(200, {"login": "mario-test"})
        if path == "/user/installations":
            return self.reply(200, {"installations": [{"id": 7}]})
        if path == "/user/installations/7/repositories":
            return self.reply(200, {"repositories": [{"full_name": REPO, "private": True, "permissions": {"push": True}},
                                                     {"full_name": OTHER_REPO, "private": True, "permissions": {"push": False}}]})
        if path == "/user/repository_invitations" and self.command == "GET":
            if t.accept_status == 403:
                return self.reply(403, {"message": "Resource not accessible by integration"})
            return self.reply(200, t.invitations)
        if path.startswith("/user/repository_invitations/") and self.command == "PATCH":
            return self.reply(t.accept_status, {})
        if path.startswith("/repos/") and "/collaborators/" in path and self.command == "PUT":
            return self.reply(t.invite_status, {} if t.invite_status == 201 else {"message": "Not Found"})
        self.reply(404, {})

    do_GET = do_POST = do_PUT = do_PATCH = handle_any

    def log_message(self, *a):
        pass


@pytest.fixture
def login(hub, monkeypatch):
    monkeypatch.setenv("NO_PROXY", "127.0.0.1")
    monkeypatch.setenv("no_proxy", "127.0.0.1")
    reset_fake()
    FakeLogin.answers, FakeLogin.seen, FakeLogin.accept_status, FakeLogin.invite_status = [{"access_token": TOKEN}], [], 204, 201
    FakeLogin.invitations = [{"id": 5, "repository": {"full_name": REPO}}]
    servers = []
    for cls in (FakeLogin, FakeGitHub):
        s = ThreadingHTTPServer(("127.0.0.1", 0), cls)
        threading.Thread(target=s.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True).start()
        servers.append(s)
    base = "http://127.0.0.1:%d" % servers[0].server_address[1]
    gh = hub.app.github
    gh.web = gh.api = base
    gh.client_id, gh.app_slug = "test-client", "test-app"
    gh.sleep = lambda s: time.sleep(0.01)
    hub.gh_url = "http://127.0.0.1:%d" % servers[1].server_address[1]
    hub.app.remotes.api = hub.gh_url
    yield hub
    for s in servers:
        s.shutdown()


def state(hub):
    st, body = hub.req("GET", "/api/github", user=ADMIN)
    assert st == 200
    return body


def wait(hub, until):
    for _ in range(300):
        b = state(hub)
        if until(b):
            return b
        time.sleep(0.01)
    raise AssertionError(b)


def log_in(hub):
    st, b = hub.req("POST", "/api/github/login", user=ADMIN)
    assert st == 200, b
    return wait(hub, lambda b: b["connected"])


def test_without_a_client_id_the_feature_is_off(login):
    login.app.github.client_id = ""
    b = state(login)
    assert b["configured"] is False and b["connected"] is False
    st, _ = login.req("POST", "/api/github/login", user=ADMIN)
    assert st == 400


def test_device_flow_waits_slows_down_and_connects_without_leaking_the_token(login):
    FakeLogin.answers = [{"error": "authorization_pending"}, {"error": "slow_down"}, {"error": "authorization_pending"}, {"access_token": TOKEN, "token_type": "bearer"}]
    slept = []
    login.app.github.sleep = lambda s: (slept.append(s), time.sleep(0.01))
    st, b = login.req("POST", "/api/github/login", user=ADMIN)
    assert st == 200 and b["pending"]["user_code"] == "ABCD-1234" and b["pending"]["verification_uri"].endswith("/login/device")
    assert b["pending"]["expires_at"] == int(login.now) + 900 and b["connected"] is False
    done = wait(login, lambda b: b["connected"])
    assert done["login"] == "mario-test" and done["pending"] is None and done["error"] is None
    assert 5 in slept  # slow_down adds 5 s to the interval
    saved = json.load(open(os.path.join(login.app.data_dir, "github_login.json")))
    assert saved["token"] == TOKEN and saved["login"] == "mario-test" and saved["at"]
    for path in ("/api/github", "/api/github/repos", "/api/setup"):
        st, body = login.req("GET", path, user=ADMIN)
        assert TOKEN not in json.dumps(body) and "dev-secret-1" not in json.dumps(body), path


def test_access_denied_shows_an_error_and_stays_logged_out(login):
    FakeLogin.answers = [{"error": "authorization_pending"}, {"error": "access_denied"}]
    login.req("POST", "/api/github/login", user=ADMIN)
    b = wait(login, lambda b: b["error"])
    assert b["connected"] is False and b["pending"] is None and "denied" in b["error"]
    assert not os.path.exists(os.path.join(login.app.data_dir, "github_login.json"))


def test_logout_deletes_the_login(login):
    log_in(login)
    st, b = login.req("DELETE", "/api/github", user=ADMIN)
    assert st == 200 and b["connected"] is False
    assert not os.path.exists(os.path.join(login.app.data_dir, "github_login.json"))


def test_only_ha_admins_reach_the_routes(login):
    for method, path in (("GET", "/api/github"), ("POST", "/api/github/login"), ("DELETE", "/api/github"), ("GET", "/api/github/repos"),
                         ("PUT", "/api/github/queue-repo")):
        st, _ = login.req(method, path, {"repo": REPO} if method == "PUT" else None, user=USER)
        assert st == 403, path


def test_repos_and_queue_repo_validation(login):
    st, _ = login.req("GET", "/api/github/repos", user=ADMIN)
    assert st == 502  # not logged in
    log_in(login)
    st, repos = login.req("GET", "/api/github/repos", user=ADMIN)
    assert st == 200 and [r["full_name"] for r in repos] == [REPO, OTHER_REPO] and [r["push"] for r in repos] == [True, False]
    for bad in ("nobody/nothing", OTHER_REPO, ""):
        st, _ = login.req("PUT", "/api/github/queue-repo", {"repo": bad}, user=ADMIN)
        assert st == 400, bad
    st, b = login.req("PUT", "/api/github/queue-repo", {"repo": REPO}, user=ADMIN)
    assert st == 200 and b["queue_repo"] == REPO and b["own_token"] is False
    assert b["install_url"] == "https://github.com/apps/test-app/installations/new" and "druckwerk-queue" in b["new_repo_url"]


def test_a_401_from_github_asks_for_a_new_login(login):
    log_in(login)
    with open(os.path.join(login.app.data_dir, "github_login.json"), "w") as f:
        json.dump({"token": "fake-old-token", "login": "x", "at": 1}, f)
    st, b = login.req("GET", "/api/github/repos", user=ADMIN)
    assert st == 502 and "log in again" in b["error"]


def test_the_host_inbox_switches_to_the_login_without_a_restart(login, tmp_path):
    login.setup_printers()
    box = PlatesInbox(login.app, "", "", login.app.data_dir, api=login.gh_url, creds=login.app.queue_creds)
    FakeGitHub.tree["plates/p1/cube.gcode.3mf"] = plate_bytes(tmp_path)
    assert box.poll() == 0 and box.status()["enabled"] is False
    log_in(login)
    assert box.poll() == 0 and box.status()["enabled"] is False  # no repo yet
    login.req("PUT", "/api/github/queue-repo", {"repo": REPO}, user=ADMIN)
    assert box.poll() == 1 and box.status()["enabled"] is True and box.status()["repo"] == REPO


def test_an_options_token_wins_over_the_login(login):
    log_in(login)
    login.req("PUT", "/api/github/queue-repo", {"repo": REPO}, user=ADMIN)
    with open(os.path.join(login.app.data_dir, "options.json"), "w") as f:
        json.dump({"plates_repo": "own/plates", "plates_token": "fake-own-token"}, f)
    assert login.app.queue_creds() == ("own/plates", "fake-own-token")
    assert state(login)["own_token"] is True


def test_adding_a_peer_invites_the_github_user_and_codes_the_used_repo(login):
    log_in(login)
    login.req("PUT", "/api/github/queue-repo", {"repo": REPO}, user=ADMIN)
    st, made = login.req("POST", "/api/peers", {"name": "Tilman", "github_user": "tilman-gh"}, user=ADMIN)
    assert st == 200 and made["invite"] == {"user": "tilman-gh", "status": "invited"}
    from shared_queue import decode_code
    assert decode_code(made["code"])["repo"] == REPO
    put = [s for s in FakeLogin.seen if s[0] == "PUT"][0]
    assert put[1] == "/repos/%s/collaborators/tilman-gh" % REPO and put[3] == {"permission": "push"} and put[2] == "Bearer " + TOKEN
    FakeLogin.invite_status = 204
    st, made = login.req("POST", "/api/peers", {"name": "Second", "github_user": "tilman-gh"}, user=ADMIN)
    assert made["invite"]["status"] == "member"
    FakeLogin.invite_status = 404
    st, made = login.req("POST", "/api/peers", {"name": "Third", "github_user": "nobody-here"}, user=ADMIN)
    assert st == 200 and made["invite"]["status"] == "error" and made["code"]
    st, _ = login.req("POST", "/api/peers", {"name": "Fourth", "github_user": "bad name!"}, user=ADMIN)
    assert st == 400


def test_a_peer_without_a_repo_choice_is_refused_when_logged_in(login):
    log_in(login)
    st, b = login.req("POST", "/api/peers", {"name": "Tilman"}, user=ADMIN)
    assert st == 400 and "repo" in b["error"]


def pairing(host_repo=REPO):
    return encode_code(host_repo, "Host", "mario", new_secret())


def test_a_peer_connects_with_the_login_and_accepts_the_invitation(login):
    log_in(login)
    FakeGitHub.tree["printers/S1/state.json"] = b"{}"
    st, r = login.req("POST", "/api/remotes", {"code": pairing()}, user=ADMIN)
    assert st == 200 and r["login"] is True and r["repo"] == REPO
    assert ("PATCH", "/user/repository_invitations/5") in [(s[0], s[1]) for s in FakeLogin.seen]
    stored = json.load(open(os.path.join(login.app.data_dir, "remotes.json")))
    assert "token" not in json.dumps(stored) or stored[0].get("token") == ""
    assert stored[0]["login"] is True
    assert ("GET", "/repos/%s" % REPO, "Bearer " + TOKEN) in [(m, p, a) for m, p, a in FakeGitHub.requests]


def test_a_refused_invitation_answer_names_the_invitations_link(login):
    log_in(login)
    FakeLogin.accept_status = 403
    FakeGitHub.repo = "somebody/else"  # the repo cannot be read until the invitation is accepted
    try:
        st, b = login.req("POST", "/api/remotes", {"code": pairing("fake-owner/other")}, user=ADMIN)
    finally:
        FakeGitHub.repo = REPO
    assert st == 400
    assert "Accept the invitation on GitHub, then press Connect again" in b["error"]
    assert "https://github.com/fake-owner/other/invitations" in b["error"]


def test_a_remote_without_token_and_login_is_refused(login):
    st, b = login.req("POST", "/api/remotes", {"code": pairing()}, user=ADMIN)
    assert st == 400 and "token" in b["error"]
