//! POSTs a TokenReview or SubjectAccessReview with the retry policy of the delegated webhook
//! clients (`DefaultAuthWebhookRetryBackoff`: 5 attempts from 500 ms, factor 1.5, 20% jitter).

use crate::client::ApiClient;
use hyper::Method;
use serde_json::Value;
use tokio::time::Duration;

const STEPS: u32 = 5;
const INITIAL: Duration = Duration::from_millis(500);
const FACTOR: f64 = 1.5;
const JITTER: f64 = 0.2;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

fn retriable(status: u16) -> bool {
    status == 429 || status >= 500
}

fn backoff(attempt: u32, unit: f64) -> Duration {
    INITIAL.mul_f64(FACTOR.powi(attempt as i32) * (1.0 + JITTER * unit))
}

pub async fn post(client: &ApiClient, path: &str, body: &Value) -> Result<Value, String> {
    let body = body.to_string();
    let mut last = String::new();
    for attempt in 0..STEPS {
        if attempt > 0 {
            tokio::time::sleep(backoff(attempt - 1, jitter_unit())).await;
        }
        let call = client.request(Method::POST, path, Some(body.clone()));
        match tokio::time::timeout(REQUEST_TIMEOUT, call).await {
            Err(_) => last = format!("POST {path} timed out after {REQUEST_TIMEOUT:?}"),
            Ok(Err(e)) => last = format!("POST {path}: {e:#}"),
            Ok(Ok((st, text))) if st.is_success() => {
                return serde_json::from_str(&text).map_err(|e| format!("POST {path}: {e}"))
            }
            Ok(Ok((st, text))) => {
                last = format!(
                    "POST {path}: {st}: {}",
                    text.chars().take(200).collect::<String>()
                );
                if !retriable(st.as_u16()) {
                    return Err(last);
                }
            }
        }
    }
    Err(last)
}

/// A value in `[0, 1)` from the clock; retry spreading does not need a PRNG.
fn jitter_unit() -> f64 {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    f64::from(n % 1000) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_overload_and_server_errors_are_retried() {
        assert!(retriable(429) && retriable(500) && retriable(503));
        assert!(
            !retriable(403) && !retriable(404),
            "a forbidden delegated client will not recover by asking again"
        );
    }

    #[test]
    fn the_wait_grows_by_the_factor_per_attempt() {
        assert_eq!(backoff(0, 0.0), Duration::from_millis(500));
        assert_eq!(backoff(1, 0.0), Duration::from_millis(750));
    }
}
