//! The wasm side: the real Extism host doors and the JSON exports.
//!
//! Nothing here contains logic worth testing; it only adapts the host's JSON
//! doors to the `Host` trait and maps every result to the contract's JSON.

use crate::api::Client;
use crate::host::{Host, HttpRequest, HttpResponse};
use extism_pdk::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

#[host_fn]
extern "ExtismHost" {
    fn http_request(input: String) -> String;
    fn storage_get(input: String) -> String;
    fn storage_put(input: String) -> String;
    fn storage_remove(input: String) -> String;
    fn random_bytes(input: String) -> String;
    fn oauth_loopback(input: String) -> String;
    fn web_login(input: String) -> String;
    fn log(input: String);
}

struct WasmHost;

fn call(pointer: Result<String, Error>, door: &str) -> Result<String, String> {
    pointer.map_err(|error| format!("{door}: {error}"))
}

/// Parse a door's reply and turn `{"error": ...}` refusals into `Err`.
fn value_of(door: &str, reply: String) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(&reply).map_err(|error| format!("{door} reply: {error}"))?;
    if let Some(error) = value.get("error") {
        let text = error
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        return Err(format!("{door}: {text}"));
    }
    Ok(value)
}

fn headers_of(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(map)) => map
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect(),
        Some(Value::Array(pairs)) => pairs
            .iter()
            .filter_map(|pair| {
                let pair = pair.as_array()?;
                Some((
                    pair.first()?.as_str()?.to_string(),
                    pair.get(1)?.as_str()?.to_string(),
                ))
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl Host for WasmHost {
    fn http(&mut self, request: HttpRequest) -> Result<HttpResponse, String> {
        let headers: Map<String, Value> = request
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect();
        let mut payload = json!({
            "method": request.method.as_str(),
            "url": request.url,
            "headers": headers,
        });
        if let Some(body) = request.body {
            payload["body"] = json!(body);
        }
        let reply = value_of(
            "http_request",
            call(unsafe { http_request(payload.to_string()) }, "http_request")?,
        )?;
        let status = reply
            .get("status")
            .and_then(Value::as_u64)
            .ok_or("http_request reply had no status")? as u16;
        let body = reply
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(HttpResponse {
            status,
            headers: headers_of(reply.get("headers")),
            body,
        })
    }

    fn storage_get(&mut self, key: &str) -> Result<Option<String>, String> {
        let reply = value_of(
            "storage_get",
            call(
                unsafe { storage_get(json!({ "key": key }).to_string()) },
                "storage_get",
            )?,
        )?;
        Ok(reply
            .get("value")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    fn storage_put(&mut self, key: &str, value: &str) -> Result<(), String> {
        value_of(
            "storage_put",
            call(
                unsafe { storage_put(json!({ "key": key, "value": value }).to_string()) },
                "storage_put",
            )?,
        )?;
        Ok(())
    }

    fn storage_remove(&mut self, key: &str) -> Result<(), String> {
        value_of(
            "storage_remove",
            call(
                unsafe { storage_remove(json!({ "key": key }).to_string()) },
                "storage_remove",
            )?,
        )?;
        Ok(())
    }

    fn random_hex(&mut self, len: usize) -> Result<String, String> {
        let reply = value_of(
            "random_bytes",
            call(
                unsafe { random_bytes(json!({ "len": len }).to_string()) },
                "random_bytes",
            )?,
        )?;
        let hex = reply
            .get("hex")
            .and_then(Value::as_str)
            .ok_or("random_bytes reply had no hex")?;
        if hex.len() != len * 2 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("random_bytes reply had the wrong shape".into());
        }
        Ok(hex.to_string())
    }

    fn oauth_loopback(&mut self, url: &str) -> Result<BTreeMap<String, String>, String> {
        let reply = value_of(
            "oauth_loopback",
            call(
                unsafe { oauth_loopback(json!({ "url": url }).to_string()) },
                "oauth_loopback",
            )?,
        )?;
        let query = reply
            .get("query")
            .and_then(Value::as_object)
            .ok_or("oauth_loopback reply had no query")?;
        Ok(query
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_string())))
            .collect())
    }

    fn web_login(&mut self) -> Result<BTreeMap<String, String>, String> {
        let reply = value_of(
            "web_login",
            call(
                unsafe { web_login(json!({}).to_string()) },
                "web_login",
            )?,
        )?;
        let cookies = reply
            .get("cookies")
            .and_then(Value::as_object)
            .ok_or("web_login reply had no cookies")?;
        Ok(cookies
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
            })
            .collect())
    }

    fn log(&mut self, message: &str) {
        let _ = unsafe { log(message.to_string()) };
    }
}

fn input_json(input: &str) -> Value {
    serde_json::from_str(input).unwrap_or_else(|_| json!({}))
}

/// Every export answers with JSON; failures are `{"error": "..."}` values, not
/// traps, so the host can show them.
fn run(build: impl FnOnce(&mut Client<WasmHost>) -> Result<Value, String>) -> FnResult<String> {
    let mut client = Client::new(WasmHost);
    let reply = match build(&mut client) {
        Ok(value) => value,
        Err(error) => json!({ "error": error }),
    };
    Ok(reply.to_string())
}

#[plugin_fn]
pub fn library_setup(_input: String) -> FnResult<String> {
    run(Client::setup)
}

#[plugin_fn]
pub fn library_configure(input: String) -> FnResult<String> {
    let values = input_json(&input);
    run(|client| client.configure(&values))
}

#[plugin_fn]
pub fn library_logged_in(_input: String) -> FnResult<String> {
    run(Client::logged_in)
}

#[plugin_fn]
pub fn library_login(_input: String) -> FnResult<String> {
    run(Client::login)
}

#[plugin_fn]
pub fn library_logout(_input: String) -> FnResult<String> {
    run(Client::logout)
}

#[plugin_fn]
pub fn library_lists(_input: String) -> FnResult<String> {
    run(Client::lists)
}

#[plugin_fn]
pub fn library_tracks(input: String) -> FnResult<String> {
    let request = input_json(&input);
    let list_id = request
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let cursor = request
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    run(|client| client.tracks(&list_id, cursor.as_deref()))
}

#[plugin_fn]
pub fn set_client_id(input: String) -> FnResult<String> {
    let request = input_json(&input);
    let client_id = request
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    run(|client| client.set_client_id(&client_id))
}
