# Druckwerk

Slicing, print queue and cloud control for 3D printers (H2S, P1S and similar) in Home Assistant. Druckwerk is an independent project and is not affiliated with any printer vendor. This repository holds the Druckwerk app (`hub/`) and its Home Assistant integration (`custom_components/druckwerk`). The app reads everything about your printers from your printer cloud account, so Druckwerk is all you need to install. The vendor's own Home Assistant integration (ha-bambulab) is optional: if you have it, Druckwerk's entities join its device for each printer and nothing of it changes (its domain is named in `custom_components/druckwerk/externals.py`). These printers have firmware that rejects unsigned commands.

Each printer gets these entities:

- Print file select, timelapse and bed leveling switches, and a start button (`druckwerk.print_file`)
- Cloud camera: a live stream and still images through the cloud tunnel (see [Camera](#camera))
- Chamber light (cloud): sends through the app and shows the state the printer reports
- Re-read slot 1–4: the AMS reads the spool's RFID tag again, and you do not have to remove the spool
- Cloud sender status sensor

## Camera

The camera entity plays a live stream. HA's go2rtc integration serves it, so the browser gets WebRTC.

- The app opens one cloud tunnel per printer and shares it between all viewers.
- H.264 printers are repackaged to MPEG-TS with ffmpeg and no re-encoding. This needs a feed without B-frames.
- A new viewer starts at the last keyframe. The tunnel stays open for 90 s after the last viewer leaves, so a reopen starts fast.
- Printers that send JPEG frames (P1P, P1S, A1, A1 mini) are passed through unchanged. Their stream source is `ffmpeg:<url>#video=h264`, so go2rtc encodes H.264 for WebRTC.
- The stream URL is `<app>/api/camera/<serial>/live`.
- Still images come from the last keyframe of the live stream while it runs, because the bridge allows one tunnel per printer. Otherwise each still opens a new tunnel and takes 10 to 60 s.
- While the app has no MQTT status for the printer (printer offline), the camera has no stream and shows a "Printer offline" image. The `online` attribute shows this state, and `frame_time` shows when the last frame was fetched.

## Uploading print files

Agents and scripts can put a sliced `.gcode.3mf` into the "Print file" list without an HA account:

```
curl -fsS -X PUT --data-binary @plate.gcode.3mf \
  -H "X-Druckwerk-Secret: $DRUCKWERK_UPLOAD_SECRET" \
  "$DRUCKWERK_UPLOAD_URL/plate.gcode.3mf"
```

- `DRUCKWERK_UPLOAD_URL` is `https://<your HA address>/api/druckwerk/upload`.
- Set the secret in Settings → Devices & services → Druckwerk → Configure (at least 24 characters). An empty secret turns uploads off.
- A wrong secret counts as a failed login, so HA's IP ban applies if `ip_ban_enabled` is on and `login_attempts_threshold` is set (it is off by default).
- The file must be a sliced 3MF (it has `Metadata/plate_N.gcode`). The limit is 64 MB. An existing name needs `?overwrite=1`.
- The answer has the stored name, the size and the SHA-256.

The integration needs the Druckwerk app. It reads the state and sends prints and uploads through the app (port 8099) and takes the camera stream from the bridge (port 8098). It also needs the hub secret.

## For agents and automations

Agents (an MCP server for Home Assistant, Claude through Assist) and automations print, observe and manage the queue through Home Assistant actions and an LLM API. Every call runs as the calling HA user: the integration sends the user's id to the app (`X-Druckwerk-Act-As`, see `hub/API.md`), so the app's access rules apply. HA admins and printer owners are admins of their printers; users add jobs on printers they have a grant for, cancel their own jobs and reorder within their own slots. `druckwerk.print_file` and the Start button send directly only for an admin of the printer. A call without a user (automation, voice satellite) is admin. It needs the hub secret (see above).

Actions (reads answer with `return_response` only, writes may):

- `druckwerk.get_printers`: status, progress, remaining time, layer, temperatures, AMS trays, HMS errors, current job, queue length. `druckwerk.get_queue`: waiting jobs per printer and `any`, pending approvals, history.
- `druckwerk.slice` and `druckwerk.get_slice` (HA admins). Call `druckwerk_slice` with `{"file":"plate.3mf","printer":"SERIAL","material":"PETG"}`, then poll `druckwerk_get_slice_results` with the returned `slice_id`. Open `review_path` on your HA host. The job waits for review. See [supported 3MF settings](hub/API.md#slicing).
- `druckwerk.add_to_queue` (a sliced `.gcode.3mf` in the share), `cancel_job`, `reorder_job`, `move_job`, `skip_job`, `approve_job`, `reject_job`, `get_review`, `retry_job`, `set_auto_start`.
- On the printer page, Detect selects “Plate is clear” for the next job if the camera sees an empty plate. Confirm the filament before you start the print.
- Auto-start: a waiting job with auto-start on starts by itself when its printer is free and the filament, nozzle and build plate match. Before a print the app asks a vision model (the first Home Assistant AI task entity) whether a fresh camera frame shows an object of print size on the plate (dust and small debris do not count) and which build plate is on the bed; when it is sure, the plate is stored for the printer, and the printer page has a Detect button for it. Every other print start asks the camera for the plate too; if it is not sure the stored plate stays, and with none stored the start is refused. A plate chosen by hand overrides the camera until "Camera" is chosen again. If it is not sure, sees something, or fails, the job stays queued, the printer's admins get one notification, and the app checks the plate again every 5 minutes. The job starts when a check finds the plate empty.
- Parts on the plate: Druckwerk measures each queued file and plans the queue per printer without reslicing. The next job starts beside the parts of earlier prints when it fits: its G-code is shifted on the plate (travels near old parts are lifted) and checked again before it is sent. When no further job fits, the queue shows a "Clear the plate" row. The queue and history 3D views draw the keep-out zone around each leftover part. Druckwerk knows a plate as empty when a person says so (Clear the plate), or a plate check or Detect finds it empty; a failed print or a print not started here makes it unknown. With parts left on purpose, the auto-start plate check lists them and answers empty when nothing else is there. The printer's own foreign object detection may still pause a print.
- `druckwerk.start_next` and `druckwerk.start_job` need `plate_clear: true` and `confirmed_by_person: true` and are refused otherwise. Agents must show the person the sliced plate review and a current `druckwerk.camera_snapshot` first and get an explicit yes.
- `druckwerk.camera_snapshot`: saves `/media/druckwerk/<serial>-<time>.jpg` and returns the path.

Plate review: a job can carry up to three sliced variants (for example Good, Better, Best). It waits for approval; the person looks at each variant in the 3D view, leaves comments on a layer and a spot, then approves one variant (the others are removed) or requests changes with a note. An agent adds the variants with `add_to_queue` (`variants`, `default`), reads the comments and the decision with `get_review`, and a plates inbox folder with `variants` in `job.json` does the same from a cloud agent.

Source model: a queue job can keep the `.stl` or `.3mf` its slice came from. A model sliced in New print is kept automatically; `POST api/queue`, the agent tool, and a model file in a plates inbox folder take it too. The job page and the history page offer it as a download, so a plate can be sliced again for another filament. See `hub/API.md`.

The LLM API "Druckwerk" (`llm.async_register_api`) offers the same operations as tools (`druckwerk_get_printers` and so on) with a prompt that explains the rules. HA's MCP server lists it among its APIs (admin users only); Assist can use it as an LLM API.

Example with `ha_call_service` (or any REST client: `POST /api/services/druckwerk/add_to_queue?return_response`):

```json
{"domain": "druckwerk", "service": "add_to_queue",
 "data": {"file": "benchy_better_h2s.gcode.3mf", "target": "any", "model": "H2S", "options": {"timelapse": true}}}
```

## Print options, name and drying

- `druckwerk.print_file` and the `options` of `druckwerk.add_to_queue` take the options of the vendor slicer's send dialog: `bed_leveling`, `flow_cali`, `nozzle_offset_cali` (`on`, `off` or `auto`), `vibration_cali`, `layer_inspect`, `ext_change_assist`, `timelapse`, `use_ams` (on or off) and `bed_type` (`auto`, `cool_plate`, `eng_plate`, `hot_plate`, `textured_plate`, `supertack_plate`, `3d_effect_plate`). `options` of `druckwerk.add_to_queue` also takes `quiet` (true or false): the print runs at the printer's silent speed level, half speed and about twice the print time. What you leave out keeps today's value. In the web UI they are under "Advanced print options" on the New print page (closed by default). Not every printer supports every option; the printer ignores what it cannot do.
- `druckwerk.add_to_queue` also takes `name` (up to 80 characters; default: the file name). The queue, the todo list and the live activity show it. `file` may be an absolute path under `/media` or `/share` to a sliced `.gcode.3mf`; the app copies it into its share (`/media` is mapped read-write).
- AMS drying (AMS 2 Pro, AMS HT): on the printer page an admin starts and stops drying per AMS unit (a confirm dialog comes first) or adds a drying job to the queue. A drying job is a queue job like a print: it waits for its turn, needs a person to start it, and the next print on that printer waits until the drying is over or stopped. The page shows the state and the time left. The control appears only for units that report a dryer and a printer that supports remote drying; an AMS that the status does not show cannot be controlled.
- The Filament page lists the spools of your printer cloud filament library (the list the vendor's slicer and phone app show), grouped by printer and AMS unit. You edit them here and there; the price per kg is kept by Druckwerk.

## Print guard

Before anything is sent, `druckwerk.print_file` and the Start button check the first plate's G-code (`gcode_guard.py`) and refuse the file, listing every problem, if:

- `; printer_model` is not the target printer's model,
- there is no AMS filament load (`M620 S<n>A`, `T<n>`, `M621 S<n>A`, n < 255) before the first extruding move (skipped with `use_ams: false`),
- the start G-code has no `M1002 gcode_claim_action` stage markers (every start G-code of these printers has them),
- the nozzle is not heated before the first extruding move.

`force` only overrides the "printer is busy" check, not this guard.

## Druckwerk integration (v0.15)

- The integration sets itself up: the app announces host, ports and secret through Supervisor discovery, and Home Assistant creates the entry without a question. Install it from the Marketplace (HACS) and restart Home Assistant. The app's setup page shows whether the integration is connected; the URL and secret are there only as a manual fallback.
- Printers need no setup step either: the app registers every printer of the linked cloud accounts. Remove one on the setup page and it stays removed.
- Dependencies: only the Druckwerk app. The vendor's integration (ha-bambulab) is optional; without it the integration makes its own device per printer (named after it, manufacturer and model as the printer reports them), with it the entities attach to its device.
- Options: hub secret (normally delivered by the app through Supervisor discovery, which also keeps URLs and secret current; paste it by hand otherwise), notification recipients as a map `person.<name>: notify.<service>`.
- Todo list `Queue` per printer: queued and pending jobs (the title is the print's name, the description has the file and the owner). Deleting an item cancels the job, moving it reorders; adding is not supported (a job needs a sliced file).
- The integration holds no logic. It shows what the app describes and forwards, so an app update changes entities, actions and tools without a Home Assistant restart. It polls the app's state every 5 s.
- Events: the app fires `druckwerk_job_done`, `_job_failed`, `_job_started`, `_approval_needed`, `_queue_changed` with its payload.
- Notifications come from the app. The integration passes it the recipients from its options. They go to the printer's admins, and only to people whose `person` is `home`. After `job_done` with a next job queued they get "Plate clear? Start next: <job>"; the action starts exactly that job (only within 30 minutes, while it is still first in the queue, and only for an admin of the printer). `approval_needed` notifies the admins.

## Tests

```
sudo apt-get install libturbojpeg ffmpeg   # JPEG encoding in the camera tests
pip install -r requirements-test.txt
(cd hub/server && cargo build && cargo test)   # bridge server (Rust 1.91 or later)
pytest tests                      # integration (Python 3.14)
pytest hub/slicer                 # slicer server (browser G-code upload, print, engine files)
(cd hub/bridge/tests && pytest)   # bridge server end to end, needs the cargo build
pytest -p no:homeassistant -p no:socket hub/queue/tests hub/tests
```

## Druckwerk app

`hub/` is the one app to install: it runs the cloud bridge, the browser slicer's server side (`hub/slicer/`: engine files, G-code storage, print)
and the bridge build (done in the image build, `hub/bridge/`). The bridge server itself is Rust (`hub/server/`). Prebuilt images for aarch64 and amd64 are on ghcr.io, so nothing is built on the Pi.

1. In Home Assistant: Settings, Apps, App store, menu, Repositories, add `https://github.com/marionebl/druckwerk`.
2. Install "Druckwerk" and start it. "Druckwerk" appears in the sidebar: log in to your printer cloud account(s) under setup, slice and print from the main page.
3. The integration reaches the app at `http://<app hostname>:8099` and the bridge at `http://<app hostname>:8098` (see below).

On amd64 the bridge and the vendor plugin run natively, on aarch64 under `qemu-x86_64`.

The History view shows every print on a timeline, read from the printer cloud (the source of truth) and matched to the Druckwerk job that started it. HA admins and printer owners see all prints and filter by user; other users see only their own. Prints started at the slicer or the printer have no user. Each print shows the camera's last frame from before or at its end; it is the thumbnail when the print has no plate image. The app keeps the 20 newest cloud files (up to 500 MB) and removes the files of cancelled, rejected and old jobs; a failed job keeps its file for a retry. See `hub/API.md`. The Home Assistant backup of the app leaves out the slicer jobs and the fetched cloud files (`backup_exclude` in `hub/config.yaml`).

The image does not contain the printer vendor's proprietary network plugin. At app start the bridge (`hub/server/src/bridge/plugin.rs`) downloads it from the vendor's CDN to your device (`/data/plugin/<version>/`), checks its SHA-256 against the value pinned in the repository and installs only the five libraries the bridge loads. Until that has succeeded, `GET /api/health` on the bridge reports `plugin.state` `downloading` or `failed` (with the error and the next retry; retries back off up to 10 minutes) and no login daemon is started. By using the app you download that plugin from the vendor under its terms. The bridge is built from [boo-cloud](https://github.com/estampo/boo-cloud) (MIT, notice in `/usr/share/licenses/boo-cloud/` in the image) plus a patch (`hub/bridge/bridge.patch`); the printer certificate comes from the vendor's AGPL slicer repository. All vendor-owned names, URLs and identifiers are collected in `hub/externals.py` (the Rust part keeps a tested copy in `hub/server/src/externals.rs`). `hub/tests/no_vendor_libs.sh` (run by `hub/tests/image_test.sh` and CI) fails if a vendor library is found in the image.
Ingress serves the slicer UI; the bridge page and API are proxied under `api/bridge/`. The bridge also answers on port 8098 inside the Home Assistant network, but only the live camera stream and the health check for other clients; everything else is for the app on loopback.
The web UI has the feedback button (purple, bottom right, or key F): click an element, write a message and send. It adds an item with the context and a screenshot to the to-do list `todo.feedback` (`POST api/feedback`; the item names the sender, 10 items per user and hour). In the Access view, "Create switch" makes an `input_boolean` helper for the chosen user and printer and puts it in the condition field (`POST api/ha/switches`, HA admins). Both routes are in `hub/API.md`.
Shared queue: another Druckwerk install (a peer) can send jobs to your printer and cancel or move its own jobs, with no Home Assistant access between the two installs. Both talk through your private plates repo on GitHub. In the Access view add the peer (its pairing code is shown once; give it to the peer's admin), then add a grant for the peer on the printer. The app writes the printer's queue to `printers/<serial>/state.json` in that repo. Protocol and routes: `hub/SHARED_QUEUE.md`, `hub/API.md`.
The other side is the peer: in the Access view ("Shared printers") an admin pastes the pairing code and a GitHub token with contents read and write on the host's repo (`POST api/remotes`). The app reads the host's `state.json` every 60 s and shows each shared printer on the Printers page (marked as shared, with its queue, your jobs, what you sent and the results) and in New print under "Shared printers". Sending a sliced plate, or a plate that a cloud agent pushes to your own plates repo with that printer's serial in `job.json`, writes it to the host's repo as a signed plate; Cancel and Up/Down on your own jobs write signed requests. Only Home Assistant admins of the install can use a shared printer. Tokens stay in `remotes.json` in the app's data folder.
The app hostname is `<repository hash>-druckwerk`. Supervisor derives the hash from the repository URL (`c9a833d4` for `https://github.com/marionebl/druckwerk`), and `ha apps info` or the Supervisor API (`/addons/<slug>/info`, field `hostname`) shows it.

New print slices in the browser. Integration requests run the same engine in a Node worker in the app. OrcaSlicer compiled to WebAssembly, the [Muon3D Slicer Engine](https://github.com/Muon-3D/muon3d-slicer-engine/tree/v0.6.0-m1.9) (AGPL-3.0, source at that link, licence at `engine/<release>/LICENSE` in the app), runs in a Web Worker and slices an STL. It uses several threads when the page is cross-origin isolated (`crossOriginIsolated`; the app sends COOP, COEP and Document-Isolation-Policy, so Chrome 137+ isolates even the Home Assistant sidebar frame), else one. The three variants run one after another; the G-code goes to `POST api/jobs/<id>/gcode` (identity, grant and owner rules) and is stored as a `.gcode.3mf`. `hub/tests/browser_test.sh` checks it in headless Chromium.

Tests: `hub/tests/image_test.sh` builds the image and checks it (no vendor libs, plugin download from a local fake CDN with a right and a wrong hash, bridge health, browser G-code stored and printed through the API, image size limit). CI runs it on both architectures (`.github/workflows/hub.yml`) after all test suites passed (`tests.yml`) and pushes `ghcr.io/marionebl/druckwerk-<arch>:<version>` from main; an existing tag is never overwritten. Raise `version` in `hub/config.yaml` with every change.
