"""Single-plate slicing for integration callers. Every result goes to plate review."""
import base64
import collections
import json
import math
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import threading
import xml.etree.ElementTree as ET
import zipfile

MAX_BYTES = 16 << 20
OBJECT = {
    "wall_loops": r"[1-9]|1[0-2]", "top_shell_layers": r"[1-9]|1[0-2]",
    "bottom_shell_layers": r"[1-9]|1[0-2]", "enable_support": "0|1",
    "sparse_infill_density": r"[0-9]{1,2}%|100%",
    "sparse_infill_pattern": "gyroid|rectilinear|grid|cubic",
}
PROCESS = {
    "brim_type": "outer_only|no_brim|auto_brim", "brim_width": r"[0-9]|1[0-5]",
    "brim_object_gap": r"0(\.[0-9]{1,3})?|1",
}


def settings(values, rules):
    out = {}
    for key, pattern in rules.items():
        if key in values:
            if not re.fullmatch(pattern, str(values[key])):
                raise ValueError("Unsupported setting: " + key)
            out[key] = str(values[key])
    return out


def plate(source, machine):
    """Core 3MF, one build, direct meshes. Only numeric print settings and known enums cross into the engine."""
    with zipfile.ZipFile(source) as z:
        def read(name, limit):
            if z.getinfo(name).file_size > limit or z.namelist().count(name) != 1:
                raise ValueError("Oversized or duplicate 3MF entry")
            return z.read(name)

        def xml(name):
            raw = read(name, MAX_BYTES).decode("utf-8-sig")
            if "<!DOCTYPE" in raw or "<!ENTITY" in raw or "\0" in raw:
                raise ValueError("Unsupported XML declarations")
            return ET.fromstring(raw)

        root = xml("3D/3dmodel.model")
        if root.get("unit", "millimeter") != "millimeter" or len(root.findall("{*}build")) != 1:
            raise ValueError("Expected one millimetre build")
        if any(n.lower().endswith(".gcode") for n in z.namelist()):
            raise ValueError("Expected an unsliced model")
        configs, process = {}, {}
        if "Metadata/model_settings.config" in z.namelist():
            cfg = xml("Metadata/model_settings.config")
            if len(cfg.findall("plate")) > 1:
                raise ValueError("Only one plate is supported")
            for obj in cfg.findall("object"):
                configs[obj.get("id")] = settings({el.get("key"): el.get("value") for el in obj.findall("metadata")}, OBJECT)
        if "Metadata/project_settings.config" in z.namelist():
            process = settings(json.loads(read("Metadata/project_settings.config", 1 << 20)), PROCESS)
    area = [tuple(map(float, p.split("x"))) for p in machine["printable_area"]]
    bounds = [(min(a), max(a)) for a in zip(*area)] + [(0, float(machine["printable_height"]))]
    meshes = {o.attrib["id"]: o for o in root.findall("{*}resources/{*}object")}
    objects, boxes = [], []
    budget = 100000
    for item in root.findall("{*}build/{*}item"):
        if item.get("printable", "1") not in ("1", "true") or len(objects) >= 32:
            raise ValueError("Expected 1 to 32 printable items")
        oid = item.attrib["objectid"]
        obj = meshes[oid]
        mesh = obj.find("{*}mesh")
        if mesh is None or obj.get("type", "model") != "model":
            raise ValueError("Only direct 3MF model meshes are supported")
        t = list(map(float, item.get("transform", "1 0 0 0 1 0 0 0 1 0 0 0").split()))
        if len(t) != 12 or not all(map(math.isfinite, t)):
            raise ValueError("Invalid transform")
        vertices = []
        for v in mesh.findall("{*}vertices/{*}vertex"):
            x, y, z = (float(v.attrib[k]) for k in "xyz")
            vertices.append([x*t[i] + y*t[i+3] + z*t[i+6] + t[i+9] for i in range(3)])
        positions = []
        for tri in mesh.findall("{*}triangles/{*}triangle"):
            budget -= 1
            if budget < 0:
                raise ValueError("Plate exceeds 100000 triangles")
            for key in ("v1", "v2", "v3"):
                index = int(tri.attrib[key])
                if not 0 <= index < len(vertices):
                    raise ValueError("Invalid vertex index")
                positions.extend(vertices[index])
        if not positions or not all(map(math.isfinite, positions)):
            raise ValueError("Empty or invalid mesh")
        box = [(min(positions[i::3]), max(positions[i::3])) for i in range(3)]
        if abs(box[2][0]) > 0.001 or any(lo < a - .001 or hi > b + .001 for (lo, hi), (a, b) in zip(box, bounds)):
            raise ValueError("Place every object flat on the printer bed")
        if any(all(box[i][0] < other[i][1] and box[i][1] > other[i][0] for i in (0, 1)) for other in boxes):
            raise ValueError("Separate the object bounding boxes")
        boxes.append(box)
        objects.append({"name": "Part %d" % len(boxes), "mesh": {"positions": positions}, "config": configs.get(oid, {})})
    if not objects:
        raise ValueError("Empty build")
    return objects, process


def run_engine(root, folder, request):
    subprocess.run(["node", "--max-old-space-size=512", str(Path(__file__).with_suffix(".mjs").resolve()), os.path.abspath(root)],
                   cwd=folder, input=json.dumps(request).encode(), timeout=300, check=True, env={"PATH": os.defpath + ":/usr/local/bin"})
    result = json.loads((folder / "stats.json").read_bytes())
    return (folder / "plate.gcode").read_bytes(), result["stats"], result["warnings"]


def render(s, folder, source, model, material, quality, bed):
    cfg = s.printer_cfg(model)
    if not cfg or quality not in cfg["quality"] or bed not in s.BEDS:
        raise ValueError("Unsupported printer, quality or plate")
    presets = s.presets_of(model)
    filament = s.choose_filament(presets["filaments"], {"idx": "", "type": material, "name": "", "brand": ""})
    if not filament:
        raise ValueError("No matching generic filament preset")
    machine = dict(presets["machine"], curr_bed_type=bed)
    objects, overrides = plate(source, machine)
    process = dict(presets["process"][quality], curr_bed_type=bed, **overrides)
    configs = {"machine": machine, "process": process, "filaments": [filament["config"]]}
    gcode, stats, warnings = run_engine(s.ENGINE, folder, {"configs": configs, "objects": objects, "output": {"toolpaths": False}})
    seconds, grams, mm = (float(stats[k]) for k in ("printTimeSeconds", "filamentG", "filamentMm"))
    if not gcode or not all(math.isfinite(v) and v > 0 for v in (seconds, grams, mm)):
        raise ValueError("No printable toolpath")
    dest = folder / (source.stem + ".gcode.3mf")
    s.pack.pack(dest, gcode, configs, filament, bed, cfg["model_id"], "#C8C8C8", int(seconds), grams, mm / 1000, source.name)
    return dest, {"seconds": int(seconds), "grams": grams, "warnings": warnings, "filament": filament["name"],
                  "process": process["name"], "bed": bed, "objects": [o["config"] for o in objects], "overrides": overrides}


class Slices:
    """One bounded worker and the last 32 results in memory. The queue owns completed plates."""
    def __init__(self):
        self.lock = threading.Lock()
        self.results = collections.OrderedDict()

    def status(self, user, slice_id):
        with self.lock:
            owner, result = self.results.get(slice_id, (None, None))
            if not result or user != owner:
                raise ValueError("Unknown slice")
            return result

    def start(self, app, caller, printer, file, material, quality="better", bed="Textured PEI Plate", model_base64=None):
        info = app.registry.get(printer)
        if not info or not app.s.printer_cfg(info["model"]):
            raise ValueError("Select a local printer with a 0.4 mm preset")
        if not re.fullmatch(r"[\w -][\w .-]{0,88}\.3mf", file, re.I) or file.lower().endswith(".gcode.3mf") or ".." in file:
            raise ValueError("Expected an unsliced .3mf file name")
        if model_base64 is None:
            path = Path(app.resolve_source(file))
            if path.is_symlink() or path.stat().st_size > MAX_BYTES:
                raise ValueError("Expected a regular model up to 16 MiB")
        token = secrets.token_hex(8)
        owner = caller.user_id
        initial = {"slice_id": token, "state": "slicing"}

        def work():
            try:
                with tempfile.TemporaryDirectory() as tmp:
                    folder = Path(tmp)
                    source = folder / file
                    if model_base64 is None:
                        with path.open("rb") as stream:
                            data = stream.read(MAX_BYTES + 1)
                    else:
                        data = base64.b64decode(model_base64, validate=True)
                    if not 0 < len(data) <= MAX_BYTES:
                        raise ValueError("Invalid source size")
                    source.write_bytes(data)
                    dest, details = render(app.s, folder, source, info["model"], material, quality, bed)
                    slug = app.hostname_fn().replace("-", "_")
                    api = app.access.bind(app.queue, caller)
                    job = app.queue_review(api, {"target": printer, "model": info["model"], "file": str(dest),
                                                 "name": source.stem[:80]}, trusted=True, source=str(source))
                    result = dict(details, state="review", job_id=job["id"], review_path=f"/app/{slug}/queue/{job['id']}")
            except subprocess.TimeoutExpired:
                result = {"state": "failed", "error": "Slice exceeded five minutes"}
            except ValueError as exc:
                result = {"state": "failed", "error": str(exc)[:300]}
            except Exception as exc:
                result = {"state": "failed", "error": "Slice failed: " + type(exc).__name__}
            with self.lock:
                self.results[token] = owner, dict(result, slice_id=token)

        with self.lock:
            if any(r["state"] == "slicing" for _, r in self.results.values()):
                raise ValueError("A plate is already slicing")
            self.results[token] = owner, initial
            if len(self.results) > 32:
                self.results.popitem(last=False)
            try:
                threading.Thread(target=work, daemon=True).start()
            except Exception:
                del self.results[token]
                raise
        return initial
