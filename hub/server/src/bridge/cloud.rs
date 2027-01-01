//! Calls to the printer cloud, as the vendor's own slicer makes them.
use super::config::cfg;
use crate::client::{Upstream, call};
use crate::externals::{CLOUD_HEADERS, CLOUD_NAME};
use serde_json::Value;

/// The raw answer. Some calls answer without a JSON body.
pub fn send(method: &str, path: &str, body: Option<&Value>, token: Option<&str>) -> Result<Vec<u8>, Upstream> {
    let bearer = token.map(|t| format!("Bearer {t}"));
    let mut headers = CLOUD_HEADERS.to_vec();
    if let Some(b) = &bearer {
        headers.push(("Authorization", b));
    }
    let data = body.map(|b| b.to_string().into_bytes());
    let answer = call(method, &format!("{}{path}", cfg().api_base), &headers, data.as_deref(), 15.0)?;
    if answer.status >= 400 {
        return Err(Upstream::new(format!("{CLOUD_NAME} cloud answered HTTP {} for {path}", answer.status)));
    }
    Ok(answer.body)
}

pub fn ask(method: &str, path: &str, body: Option<&Value>, token: Option<&str>) -> Result<Value, Upstream> {
    serde_json::from_slice(&send(method, path, body, token)?)
        .map_err(|_| Upstream::new(format!("{CLOUD_NAME} cloud sent invalid JSON for {path}")))
}

/// The printers bound to an account.
pub fn devices(token: &str) -> Result<Vec<Value>, Upstream> {
    let answer = ask("GET", "/v1/iot-service/api/user/bind", None, Some(token))?;
    Ok(answer["devices"].as_array().cloned().unwrap_or_default())
}
