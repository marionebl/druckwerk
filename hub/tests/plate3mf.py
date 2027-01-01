"""A small positioned plate for the slicer tests: two copies of one part, with settings for the part and the plate."""
import io
import json
import zipfile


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
