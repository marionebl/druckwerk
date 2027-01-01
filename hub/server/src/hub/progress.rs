//! The steps between Start and the first layer, as one list the UI draws: upload to the printer cloud (from the bridge),
//! the printer's download of the plate, its preparation (stage names), then printing.
use serde_json::{Value, json};

/// Stages the printer reports before the first layer.
const PREPARE_STAGES: [&str; 16] = [
    "auto_bed_leveling",
    "heatbed_preheating",
    "sweeping_xy_mech_mode",
    "changing_filament",
    "heating_hotend",
    "calibrating_extrusion",
    "scanning_bed_surface",
    "identifying_build_plate_type",
    "calibrating_micro_lidar",
    "homing_toolhead",
    "cleaning_nozzle_tip",
    "checking_extruder_temperature",
    "calibrating_extrusion_flow",
    "filament_unloading",
    "filament_loading",
    "calibrating_motor_noise",
];
const STEPS: [&str; 4] = ["upload", "download", "prepare", "print"];

fn upload_text(stage: &Value) -> Option<&'static str> {
    Some(match stage.as_str()? {
        "create" => "Preparing the upload",
        "upload" => "Uploading",
        "waiting" => "Waiting for the cloud",
        "sending" | "record" => "Sending the job",
        "waitprinter" => "Waiting for the printer",
        _ => return None,
    })
}

/// `sending`: the hub is posting a file to the bridge. `upload`: the bridge's {stage, percent} for it. `v`: the printer view.
/// None when no start is under way, else [{id, state, percent, detail}] with state done, active or pending.
pub fn steps(sending: bool, upload: &Value, v: &Value) -> Option<Value> {
    let preparing = v["stage"].as_str().filter(|s| PREPARE_STAGES.contains(s));
    let started = v["status"] == "prepare" || (v["status"] == "running" && preparing.is_some());
    if !sending && !started {
        return None;
    }
    let percent = &v["prepare_percent"];
    let active = match () {
        _ if sending => 0,
        _ if preparing.is_none() && percent.as_i64().is_none_or(|p| p < 100) => 1,
        _ => 2,
    };
    let step = |(i, id): (usize, &&str)| {
        let state = match i.cmp(&active) {
            std::cmp::Ordering::Less => "done",
            std::cmp::Ordering::Equal => "active",
            std::cmp::Ordering::Greater => "pending",
        };
        let (percent, detail) = match i {
            _ if i != active => (&Value::Null, None),
            0 => (if upload["stage"] == "upload" { &upload["percent"] } else { &Value::Null }, upload_text(&upload["stage"])),
            1 => (percent, None),
            _ => (&Value::Null, preparing),
        };
        json!({"id": id, "state": state, "percent": percent, "detail": detail})
    };
    Some(STEPS.iter().enumerate().map(step).collect())
}
