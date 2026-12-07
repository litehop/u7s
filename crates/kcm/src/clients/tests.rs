use super::*;
use std::sync::Mutex;

fn minted(token: &str, secs: u64) -> Minted {
    Minted {
        token: token.into(),
        lifetime: Duration::from_secs(secs),
    }
}

/// Hands out `script` in order; the last entry repeats.
fn scripted(
    script: Vec<Result<Minted, String>>,
) -> impl Fn() -> std::future::Ready<Result<Minted, String>> {
    let script = Mutex::new(
        script
            .into_iter()
            .collect::<std::collections::VecDeque<_>>(),
    );
    move || {
        let mut s = script.lock().unwrap();
        let next = if s.len() > 1 {
            s.pop_front().unwrap()
        } else {
            match &s[0] {
                Ok(m) => Ok(minted(&m.token, m.lifetime.as_secs())),
                Err(e) => Err(e.clone()),
            }
        };
        std::future::ready(next)
    }
}

async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

type Seen = Arc<Mutex<Vec<String>>>;

fn published() -> (Seen, impl Fn(&str) -> Result<(), String>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    (seen, move |t: &str| {
        sink.lock().unwrap().push(t.to_owned());
        Ok(())
    })
}

#[test]
fn every_ported_controller_has_an_upstream_service_account() {
    for name in crate::controllers::NAMES {
        assert!(
            service_account(name).is_some(),
            "{name} would run without a service account and stall on the root identity's missing writes"
        );
    }
}

#[test]
fn token_response_lifetime_is_measured_from_the_apiserver_expiry() {
    let body = r#"{"status":{"token":"t","expirationTimestamp":"1970-01-01T01:00:00Z"}}"#;
    let m = parse_token(body, 600).unwrap();
    assert_eq!(m.token, "t");
    assert_eq!(m.lifetime, Duration::from_secs(3000));
    assert!(parse_token(r#"{"status":{"token":"t"}}"#, 0).is_err());
    assert!(parse_token(
        r#"{"status":{"expirationTimestamp":"1970-01-01T01:00:00Z"}}"#,
        0
    )
    .is_err());
}

#[tokio::test(start_paused = true)]
async fn token_is_replaced_at_eighty_percent_of_its_life_not_at_expiry() {
    let (seen, publish) = published();
    let mint = scripted(vec![Ok(minted("second", 3600))]);
    tokio::spawn(keep_fresh(minted("first", 3600), mint, publish));
    tokio::time::sleep(Duration::from_secs(2879)).await;
    settle().await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "refreshing earlier than the leeway wastes TokenRequests"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    settle().await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["second"],
        "the client must hold a new token well before the old one stops working"
    );
}

#[tokio::test(start_paused = true)]
async fn short_lifetime_is_treated_as_skew_and_pinned_to_ten_minutes() {
    let (seen, publish) = published();
    let mint = scripted(vec![Ok(minted("second", 60))]);
    tokio::spawn(keep_fresh(minted("first", 60), mint, publish));
    tokio::time::sleep(Duration::from_secs(470)).await;
    settle().await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "a skewed expiry must not make the controller hammer TokenRequest"
    );
    tokio::time::sleep(Duration::from_secs(20)).await;
    settle().await;
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn failed_refresh_is_retried_while_the_old_token_still_works() {
    let (seen, publish) = published();
    let down = || Err("apiserver down".to_string());
    let mint = scripted(vec![
        down(),
        down(),
        down(),
        down(),
        Ok(minted("recovered", 3600)),
    ]);
    tokio::spawn(keep_fresh(minted("first", 3600), mint, publish));
    tokio::time::sleep(Duration::from_secs(2880 + 60)).await;
    settle().await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["recovered"],
        "one bad minute at refresh time must not cost the controller its identity"
    );
}

#[tokio::test(start_paused = true)]
async fn refresh_that_never_succeeds_is_surfaced_once_the_token_has_expired() {
    let (_seen, publish) = published();
    let mint = scripted(vec![Err("forbidden".into())]);
    let mut task = tokio::spawn(keep_fresh(minted("first", 3600), mint, publish));
    tokio::time::sleep(Duration::from_secs(3500)).await;
    settle().await;
    assert!(
        !task.is_finished(),
        "the old token still authenticates; exiting early drops working controllers"
    );
    tokio::time::sleep(Duration::from_secs(200)).await;
    settle().await;
    let why = (&mut task).await.expect("keep_fresh returns the failure");
    assert!(why.contains("forbidden"), "{why}");
}

#[test]
fn token_file_is_private_and_replaced_whole() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("u7s-clients-unit-{}", std::process::id()));
    private_dir(&dir).unwrap();
    let path = dir.join("sa");
    write_token(&path, "one").unwrap();
    write_token(&path, "two").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode(&path),
        0o600,
        "bearer tokens must not be world-readable"
    );
    assert_eq!(mode(&dir), 0o700);
    std::fs::remove_dir_all(dir).unwrap();
}
