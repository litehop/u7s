//! The API clients the HPA reconciles through: the scale subresource of any target kind, the
//! resource, custom and external metrics APIs, and a live pod LIST. Each takes an [`Http`] so
//! tests script the server.

pub mod discovery;
pub mod metrics;
pub mod pods;
pub mod scale;

use crate::client::ApiClient;
use hyper::{Method, StatusCode};
use serde::Deserialize;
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

/// A list that the apiserver may serve as an explicit `null`, which Go decodes as an empty
/// slice; serde's `default` alone rejects it.
pub(crate) fn null_as_empty<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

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

/// Go's zero `time.Time` (year 1) in epoch milliseconds: what upstream reads from a missing
/// metric or condition time, so it sorts before any real transition.
pub(crate) const ZERO_TIME_MS: i64 = -62_135_596_800_000;

/// A timestamp in epoch milliseconds. Null (or absent) is Go's zero time, so a pod whose metric
/// carries no time counts as unready as upstream does; an empty string is an error, as
/// `metav1.Time` rejects it.
pub(crate) fn timestamp_ms(s: Option<&str>) -> Result<i64, String> {
    match s {
        None => Ok(ZERO_TIME_MS),
        Some(s) => crate::time::parse_time(s)
            .map(|secs| secs * 1000)
            .ok_or_else(|| format!("invalid timestamp {s:?}")),
    }
}

/// A pod time in epoch milliseconds: null is `None`, an empty string an error.
pub(crate) fn optional_timestamp_ms(s: Option<&str>) -> Result<Option<i64>, String> {
    s.map(|s| timestamp_ms(Some(s))).transpose()
}

/// A metric window in milliseconds.
pub(crate) fn window_ms(s: &str) -> Result<i64, String> {
    Ok(go_duration(s)?.as_millis() as i64)
}

/// A `metav1.Duration` as Go formats it (`30s`, `1m0s`, `1h2m3.5s`). Like `time.ParseDuration`,
/// a value beyond an int64 of nanoseconds is an error.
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
    if total.is_nan() || total > i64::MAX as f64 / 1e9 {
        return Err(format!("invalid duration {s:?}: out of range"));
    }
    Ok(Duration::from_secs_f64(total))
}

#[cfg(test)]
mod tests;
