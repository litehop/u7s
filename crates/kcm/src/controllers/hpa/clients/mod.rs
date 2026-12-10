//! The API clients the HPA reconciles through: the scale subresource of any target kind, the
//! resource, custom and external metrics APIs, and a live pod LIST. Each takes an [`Http`] so
//! tests script the server.

pub mod discovery;
pub mod metrics;
pub mod pods;
pub mod scale;

use crate::client::ApiClient;
use hyper::{Method, StatusCode};
use std::future::Future;
use std::time::Duration;

pub trait Http: Send + Sync {
    fn get(
        &self,
        path: &str,
        accept: &str,
    ) -> impl Future<Output = Result<(StatusCode, String), String>> + Send;

    fn put(
        &self,
        path: &str,
        body: String,
    ) -> impl Future<Output = Result<(StatusCode, String), String>> + Send;
}

impl Http for ApiClient {
    async fn get(&self, path: &str, accept: &str) -> Result<(StatusCode, String), String> {
        self.request_accept(Method::GET, path, accept)
            .await
            .map_err(|e| format!("GET {path}: {e:#}"))
    }

    async fn put(&self, path: &str, body: String) -> Result<(StatusCode, String), String> {
        self.request(Method::PUT, path, Some(body))
            .await
            .map_err(|e| format!("PUT {path}: {e:#}"))
    }
}

pub(crate) const JSON: &str = "application/json";

/// The apiserver's explanation of a failed response: the Status message when the body has one.
pub(crate) fn failure(method: &str, path: &str, status: StatusCode, body: &str) -> String {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned));
    match message {
        Some(m) => format!("{method} {path}: HTTP {status}: {m}"),
        None => format!("{method} {path}: HTTP {status}"),
    }
}

/// `Quantity.MilliValue()`: the value in thousandths, rounded up. metrics-server reports CPU in
/// nanocores (`12345678n`), a suffix the shared quantity parser does not know.
pub(crate) fn milli_value(s: &str) -> Option<i64> {
    let sub_milli = |rest: &str, per_milli: f64| {
        let v: f64 = rest.parse().ok()?;
        let milli = (v / per_milli).ceil();
        (milli.is_finite() && milli.abs() < i64::MAX as f64).then_some(milli as i64)
    };
    match s.as_bytes().last()? {
        b'n' => sub_milli(&s[..s.len() - 1], 1e6),
        b'u' => sub_milli(&s[..s.len() - 1], 1e3),
        _ => u7s_quota::quantity::parse_quantity_milli(s),
    }
}

/// Seconds since the epoch of the RFC 3339 `Z` timestamps the apiserver writes.
pub(crate) fn timestamp(s: &str) -> Result<i64, String> {
    crate::time::parse_time(s).ok_or_else(|| format!("invalid timestamp {s:?}"))
}

/// A `metav1.Duration` as Go formats it (`30s`, `1m0s`, `1h2m3.5s`).
pub(crate) fn go_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("invalid duration {s:?}");
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    let mut rest = s;
    let mut total = 0f64;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(bad)?;
        let value: f64 = rest[..num_end].parse().map_err(|_| bad())?;
        rest = &rest[num_end..];
        let unit_end = rest
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len());
        let secs = match &rest[..unit_end] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return Err(bad()),
        };
        total += value * secs;
        rest = &rest[unit_end..];
    }
    Ok(Duration::from_secs_f64(total))
}

#[cfg(test)]
mod tests;
