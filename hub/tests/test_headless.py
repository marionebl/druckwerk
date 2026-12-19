"""A positioned plate, the engine boundary and the review-only workflow."""
import base64
import io
import json
import time
import unittest
from unittest.mock import patch
import zipfile

import headless
from hubfakes import ADMIN, SERIAL, USER


def model(x=50):
    points = [(0, 0, 0), (12, 0, 0), (0, 12, 0), (0, 0, 12)]
    vertices = "".join('<vertex x="%d" y="%d" z="%d"/>' % v for v in points)
    triangles = "".join('<triangle v1="%d" v2="%d" v3="%d"/>' % t for t in [(0, 2, 1), (0, 1, 3), (0, 3, 2), (1, 2, 3)])
    build = "".join('<item objectid="1" transform="1 0 0 0 1 0 0 0 1 %s 25 0"/>' % a for a in (25, x))
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as z:
        z.writestr("3D/3dmodel.model", '<model><resources><object id="1"><mesh><vertices>' + vertices +
                   '</vertices><triangles>' + triangles + '</triangles></mesh></object></resources><build>' + build + '</build></model>')
        z.writestr("Metadata/model_settings.config", '<config><object id="1"><metadata key="wall_loops" value="6"/></object></config>')
        z.writestr("Metadata/project_settings.config", json.dumps({"brim_width": "5", "machine_start_gcode": "ignored"}))
    return out.getvalue()


MACHINE = {"name": "H2S", "printable_area": ["0x0", "340x0", "340x320", "0x320"], "printable_height": "340"}


class Geometry(unittest.TestCase):
    def test_positions_and_settings(self):
        objects, process = headless.plate(io.BytesIO(model()), MACHINE)
        self.assertEqual([o["mesh"]["positions"][:3] for o in objects], [[25, 25, 0], [50, 25, 0]])
        self.assertEqual(objects[0]["config"], {"wall_loops": "6"})
        self.assertEqual(process, {"brim_width": "5"})

    def test_bad_positions(self):
        for x in (26, -1, 340, "nan"):
            with self.assertRaises(ValueError):
                headless.plate(io.BytesIO(model(x)), MACHINE)


def test_plate_review(hub):
    hub.setup_printers()
    presets = {"machine": MACHINE, "process": {"better": {"name": "0.2", "layer_height": "0.2"}},
               "filaments": [{"name": "Generic PETG", "type": "PETG", "config": {}, "n": 1}]}
    output = b"; simulated\nG1 X25 Y25 Z0.2 E1\n", {"printTimeSeconds": 90, "filamentG": 2, "filamentMm": 850}, []

    def tool(name, args, user=ADMIN):
        return hub.req("POST", "/api/tools/druckwerk_" + name, args, secret=True, headers={"X-Druckwerk-Act-As": user})

    data = {"printer": SERIAL, "file": "plate.3mf", "material": "PETG", "model_base64": base64.b64encode(model()).decode()}
    with patch.object(hub.s, "presets_of", return_value=presets), patch.object(headless, "run_engine", return_value=output):
        status, response = tool("slice", data)
        assert status == 200
        query = {"slice_id": response["result"]["slice_id"]}
        assert tool("get_slice_results", query, USER)[0] == 403
        for _ in range(200):
            result = tool("get_slice_results", query)[1]["result"]
            if result["state"] != "slicing":
                break
            time.sleep(.01)
    assert result["state"] == "review" and result["review_path"].endswith("/queue/" + result["job_id"])
    job = hub.app.queue.get_job(result["job_id"])
    assert job["state"] == "pending_approval" and job["review"] and job["source_model"]
    assert not hub.sent()
