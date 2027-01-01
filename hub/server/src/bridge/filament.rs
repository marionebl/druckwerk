//! The account's filament library in the printer cloud (the vendor's "Filament Manager" spool list).
use super::accounts::{Account, find};
use super::{Fail, bad, cloud};
use crate::client::Upstream;
use crate::externals::CLOUD_NAME;
use crate::http::Reply;
use crate::py::{first, number, text, truthy};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const PATH: &str = "/v1/design-user-service/my/filament/v2";
const PAGE: usize = 50;
const PAGES: usize = 20;
/// Our field to the cloud's field.
const FIELDS: [(&str, &str); 5] = [
    ("brand", "filamentVendor"),
    ("type", "filamentType"),
    ("name", "filamentName"),
    ("grams_left", "netWeight"),
    ("grams_total", "totalNetWeight"),
];

/// The spool array of a list answer; the vendor slicer accepts all of these shapes.
fn spool_list(data: &Value) -> Option<&Vec<Value>> {
    match ["hits", "data", "filaments"].iter().find_map(|k| data.get(k)) {
        Some(inner) => spool_list(inner),
        None => data.as_array(),
    }
}

fn normalize(r: &Value, account: &str) -> Value {
    let colour = if truthy(r.get("color")) { &r["color"] } else { &r["colors"][0] };
    let colour: String = text(colour).chars().filter(char::is_ascii_hexdigit).take(6).collect();
    // devId can outlive the spool's time in the printer, so only a spool that is in a printer counts as loaded.
    let loaded = truthy(r.get("devId")) && r["inPrinter"] != false;
    let slot = text(&r["slotId"]).parse::<u32>().ok().filter(|_| loaded);
    json!({
        "id": text(&r["id"]), "brand": first(r, &["filamentVendor"], json!("")), "type": first(r, &["filamentType"], json!("")),
        "name": first(r, &["filamentName"], json!("")), "colour": if r["color"].is_null() && r["colors"][0].is_null() { String::new() } else { colour.to_uppercase() },
        "grams_left": number(r.get("netWeight")), "grams_total": number(r.get("totalNetWeight")),
        "printer": if loaded { r["devId"].clone() } else { Value::Null },
        "unit": if loaded { number(r.get("amsId")) } else { Value::Null },
        "slot": slot, "in_printer": truthy(r.get("inPrinter")), "rfid": first(r, &["RFID"], Value::Null), "account": account})
}

/// The cloud's request fields from our spool fields.
fn cloud_fields(body: &Value, create: bool) -> Result<Map<String, Value>, Fail> {
    let Some(given) = body.as_object() else { return bad("Body must be a JSON object.") };
    let mut unknown: Vec<&str> =
        given.keys().map(String::as_str).filter(|k| *k != "colour" && FIELDS.iter().all(|(name, _)| name != k)).collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return bad(format!("unknown spool fields: {}", unknown.join(", ")));
    }
    let mut out = Map::new();
    for (name, key) in FIELDS {
        let Some(v) = given.get(name) else { continue };
        let value = match (name.starts_with("grams"), v) {
            (true, Value::Number(n)) if n.as_f64().is_some_and(|g| g >= 0.0) => json!(n.as_f64().unwrap_or(0.0).round_ties_even() as i64),
            (true, _) => return bad(format!("{name} must be a number >= 0")),
            (false, Value::String(_)) => v.clone(),
            (false, _) => return bad(format!("{name} must be text")),
        };
        out.insert(key.into(), value);
    }
    if let Some(v) = given.get("colour") {
        let colour = text(v).trim_start_matches('#').to_uppercase();
        if colour.len() != 6 || !colour.bytes().all(|b| b.is_ascii_hexdigit()) {
            return bad("colour must be 6 hex digits");
        }
        let colour = colour + "FF";
        out.extend(Map::from_iter([("color".into(), json!(colour)), ("colors".into(), json!([colour])), ("colorType".into(), json!(2))]));
    }
    if create {
        if let Some(missing) = ["name", "colour"].iter().find(|k| !truthy(given.get(**k))) {
            return bad(format!("{missing} is required"));
        }
        out.extend(Map::from_iter([
            ("rolls".into(), json!(1)),
            ("createType".into(), json!("manual")),
            ("isSupport".into(), json!(false)),
        ]));
    }
    Ok(out)
}

/// Runs `ask` with the account and its token; 404 for an unknown account.
fn with_account(id: &str, ask: impl FnOnce(&Arc<Account>, &str) -> Result<Value, Fail>) -> Result<Reply, Fail> {
    let Some(acc) = find(id) else { return Ok(Reply::error(404, "unknown account")) };
    let token = acc.token().ok_or_else(|| Upstream::new("No cloud login for this account"))?;
    Ok(Reply::json(200, ask(&acc, &token)?))
}

pub fn list(account: &str) -> Result<Reply, Fail> {
    with_account(account, |acc, token| {
        let mut out = vec![];
        for page in 0..PAGES {
            let data = cloud::ask("GET", &format!("{PATH}?offset={}&limit={PAGE}", page * PAGE), None, Some(token))?;
            let hits = spool_list(&data).ok_or_else(|| Upstream::new(format!("{CLOUD_NAME} cloud sent no filament list")))?;
            out.extend(hits.iter().filter(|r| r.is_object()).map(|r| normalize(r, &acc.id)));
            if hits.len() < PAGE {
                break;
            }
        }
        Ok(out.into())
    })
}

/// The record of a create or change answer; its shape is not documented, so it may be missing.
fn record(answer: &Value) -> Option<&Map<String, Value>> {
    answer.get("data").unwrap_or(answer).as_object().filter(|r| r.get("id").is_some_and(|id| !id.is_null()))
}

pub fn add(account: &str, body: &Value) -> Result<Reply, Fail> {
    let mut fields = cloud_fields(body, true)?;
    with_account(account, |acc, token| {
        let answer = cloud::ask("POST", PATH, Some(&fields.clone().into()), Some(token))?;
        Ok(match record(&answer) {
            Some(rec) => {
                fields.extend(rec.clone());
                normalize(&fields.into(), &acc.id)
            }
            None => json!({"id": null}),
        })
    })
}

pub fn change(account: &str, id: u64, body: &Value) -> Result<Reply, Fail> {
    let mut fields = cloud_fields(body, false)?;
    fields.insert("id".into(), id.into()); // the vendor API takes the id in the body, not the path
    with_account(account, |acc, token| {
        let answer = cloud::ask("PUT", PATH, Some(&fields.into()), Some(token))?;
        Ok(match record(&answer) {
            Some(rec) => normalize(&rec.clone().into(), &acc.id),
            None => json!({"id": id.to_string()}),
        })
    })
}

pub fn remove(account: &str, id: u64) -> Result<Reply, Fail> {
    with_account(account, |_, token| {
        cloud::send("DELETE", &format!("{PATH}/batch"), Some(&json!({"ids": [id]})), Some(token))?;
        Ok(json!({"removed": id.to_string()}))
    })
}
