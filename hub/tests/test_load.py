"""Constant load: how often the hub's own polling reaches the bridge and Home Assistant."""
import http.client
import threading
import time
from collections import Counter

from hubfakes import ADMIN, SERIAL, SERIAL2, FakeBridge



def count_bridge(hub):
    """Counter of (method, path without query) for every bridge call of the app."""
    calls = Counter()

    def count(method, path):
        calls[(method, path.split("?")[0])] += 1
    FakeBridge.before = count
    return calls


def printing(hub):
    hub.setup_printers()
    hub.queue_job()
    hub.set_print(gcode_state="IDLE")
    assert hub.req("POST", "/api/printers/%s/start-next" % SERIAL, {"plate_clear": True}, user=ADMIN)[0] == 200
    hub.set_print(gcode_state="RUNNING", stg_cur=0)
    hub.now += 30


def test_a_ticker_pass_reads_each_printer_status_once(hub):
    printing(hub)
    calls = count_bridge(hub)
    hub.app.tick_all()
    print("bridge calls per ticker pass:", sum(calls.values()), dict(calls))
    assert calls[("GET", "/api/status/" + SERIAL)] == 1
    assert calls[("GET", "/api/status/" + SERIAL2)] <= 1


def test_the_integration_and_the_ui_share_one_printer_list_read(hub):
    hub.setup_printers()
    hub.app.printer_status(SERIAL)
    calls = count_bridge(hub)
    assert hub.req("GET", "/api/integration/state", secret=True)[0] == 200
    assert hub.req("GET", "/api/printers", user=ADMIN)[0] == 200
    print("bridge calls per integration poll plus UI poll:", sum(calls.values()), dict(calls))
    assert calls[("GET", "/api/printers")] == 1
    hub.now += 6
    assert hub.req("GET", "/api/integration/state", secret=True)[0] == 200
    assert calls[("GET", "/api/printers")] == 2


def test_a_reused_status_is_never_older_than_the_callers_max_age(hub):
    hub.setup_printers()
    calls = count_bridge(hub)
    path = ("GET", "/api/status/" + SERIAL)
    hub.app.printer_status(SERIAL)
    hub.now += 1.5
    hub.app.printer_status(SERIAL)
    assert calls[path] == 1  # inside 2 s: reused
    hub.app.printer_status(SERIAL, max_age=1)
    assert calls[path] == 2  # a view of 1.5 s is too old for max_age 1
    hub.now += 2.5
    hub.app.printer_status(SERIAL)
    assert calls[path] == 3


def test_eight_parallel_requests_make_one_call_to_home_assistant(hub):
    hub.app.clear_cache()
    real, calls = hub.ha.command, Counter()

    def slow(type_, **kw):
        calls[type_] += 1
        time.sleep(0.3)
        return real(type_, **kw)
    hub.ha.command = slow
    ts = [threading.Thread(target=hub.app.get_user, args=(ADMIN,)) for _ in range(8)]
    [t.start() for t in ts]
    [t.join(10) for t in ts]
    assert dict(calls) == {"config/auth/list": 1}


def get(hub, path, headers=None):
    c = http.client.HTTPConnection("127.0.0.1", hub.port, timeout=20)
    c.request("GET", path, headers=headers or {})
    r = c.getresponse()
    body = r.read()
    c.close()
    return r.status, dict(r.getheaders()), body


def test_vendor_files_carry_an_etag_and_answer_304(hub):
    path = "/vendor/three.module.min.js"
    status, head, body = get(hub, path)
    assert status == 200 and body and head["Cache-Control"] == "no-cache" and head["ETag"]
    status, head2, body = get(hub, path, {"If-None-Match": head["ETag"]})
    assert (status, body) == (304, b"") and head2["ETag"] == head["ETag"]
    assert get(hub, path, {"If-None-Match": '"other"'})[0] == 200


def test_the_app_code_stays_no_store(hub):
    for path in ("/", "/app.js"):
        status, head, _ = get(hub, path, {"If-None-Match": "*"})
        assert status == 200 and head["Cache-Control"] == "no-store"
