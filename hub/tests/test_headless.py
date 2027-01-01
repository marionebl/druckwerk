"""A positioned plate, the engine boundary and the review-only workflow."""
import base64
import json
import time

import pytest

from hubfakes import ADMIN, SERIAL, USER
from plate3mf import model
from rustlink import call


MACHINE = {"name": "H2S", "printable_area": ["0x0", "340x0", "340x320", "0x320"], "printable_height": "340"}


# The engine host as the bundled one answers, without a slicer behind it.
HOST = """
const { parentPort } = require('node:worker_threads');
parentPort.on('message', m => parentPort.postMessage({ id: m.id, kind: 'result', result: m.op !== 'slice' ? {} :
  { gcode: '; simulated\\nG1 X25 Y25 Z0.2 E1\\n', stats: { printTimeSeconds: 90, filamentG: 2, filamentMm: 850 } } }));
"""


def plate(tmp_path, x=50):
    (tmp_path / "m.3mf").write_bytes(model(x))
    return call("headless.plate", str(tmp_path / "m.3mf"), MACHINE)


def test_positions_and_settings(tmp_path):
    objects, process = plate(tmp_path)
    assert [o["mesh"]["positions"][:3] for o in objects] == [[25, 25, 0], [50, 25, 0]]
    assert objects[0]["config"] == {"wall_loops": "6"}
    assert process == {"brim_width": "5"}


@pytest.mark.parametrize("x", [26, -1, 340, "nan"])
def test_bad_positions(tmp_path, x):
    with pytest.raises(ValueError):
        plate(tmp_path, x)


def test_plate_review(hub):
    hub.setup_printers()
    presets = {"machine": MACHINE, "process": {"better": {"name": "0.2", "layer_height": "0.2"}},
               "filaments": [{"name": "Generic PETG", "type": "PETG", "config": {}, "n": 1}]}
    engine = hub.tmp / "engine"
    for path, text in (("presets/H2S.json", json.dumps(presets)), ("version.json", '{"tag": "t"}'),
                       ("t/manifest.json", '{"host": {"file": "host.cjs"}}'), ("t/host.cjs", HOST)):
        (engine / path).parent.mkdir(parents=True, exist_ok=True)
        (engine / path).write_text(text)

    def tool(name, args, user=ADMIN):
        return hub.req("POST", "/api/tools/druckwerk_" + name, args, secret=True, headers={"X-Druckwerk-Act-As": user})

    data = {"printer": SERIAL, "file": "plate.3mf", "material": "PETG", "model_base64": base64.b64encode(model()).decode()}
    status, response = tool("slice", data)
    assert status == 200
    query = {"slice_id": response["result"]["slice_id"]}
    assert tool("get_slice_results", query, USER)[0] == 403
    for _ in range(500):
        result = tool("get_slice_results", query)[1]["result"]
        if result["state"] != "slicing":
            break
        time.sleep(.02)
    assert result["state"] == "review" and result["review_path"].endswith("/queue/" + result["job_id"])
    job = hub.app.queue.get_job(result["job_id"])
    assert job["state"] == "pending_approval" and job["review"] and job["source_model"]
    assert not hub.sent()
