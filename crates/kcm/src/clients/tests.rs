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
    tokio::spawn(keep_fresh(
        minted("first", 3600),
        mint,
        publish,
        "sa".into(),
    ));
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
    tokio::spawn(keep_fresh(minted("first", 60), mint, publish, "sa".into()));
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
    tokio::spawn(keep_fresh(
        minted("first", 3600),
        mint,
        publish,
        "sa".into(),
    ));
    tokio::time::sleep(Duration::from_secs(2880 + 60)).await;
    settle().await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["recovered"],
        "one bad minute at refresh time must not cost the controller its identity"
    );
}

#[tokio::test(start_paused = true)]
async fn expired_token_keeps_retrying_without_affecting_other_controllers_and_recovers() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (healthy_seen, healthy_publish) = published();
    let (seen, publish) = published();
    let apiserver_up = Arc::new(AtomicBool::new(false));
    let flag = apiserver_up.clone();
    let flaky = move || {
        std::future::ready(if flag.load(Ordering::SeqCst) {
            Ok(minted("recovered", 3600))
        } else {
            Err("forbidden".to_string())
        })
    };
    let flaky_task = tokio::spawn(keep_fresh(
        minted("first", 3600),
        flaky,
        publish,
        "flaky".into(),
    ));
    tokio::spawn(keep_fresh(
        minted("first", 3600),
        scripted(vec![Ok(minted("healthy-2", 3600))]),
        healthy_publish,
        "healthy".into(),
    ));
    tokio::time::sleep(Duration::from_secs(3700)).await;
    settle().await;
    assert!(
        !flaky_task.is_finished(),
        "an expired token must not end the refresh loop; upstream keeps retrying and so must we"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing may be published while minting fails"
    );
    assert_eq!(
        healthy_seen.lock().unwrap().first().map(String::as_str),
        Some("healthy-2"),
        "one controller's expired identity must not stop the others being refreshed"
    );
    apiserver_up.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(30)).await;
    settle().await;
    assert_eq!(
        *seen.lock().unwrap(),
        ["recovered"],
        "the controller must regain a working identity once minting succeeds"
    );
}

#[tokio::test(start_paused = true)]
async fn refreshed_token_reaches_the_file_the_http_client_reads() {
    let dir = private_dir(&std::env::temp_dir()).unwrap();
    let path = dir.join("sa");
    write_token(&path, "first").unwrap();
    let file = TokenFile::with_refresh(&path, Duration::ZERO).unwrap();
    assert_eq!(file.token(), "first");
    let mint = scripted(vec![Ok(minted("second", 3600))]);
    let target = path.clone();
    tokio::spawn(keep_fresh(
        minted("first", 3600),
        mint,
        move |t| write_token(&target, t),
        "sa".into(),
    ));
    tokio::time::sleep(Duration::from_secs(2881)).await;
    settle().await;
    assert_eq!(
        file.token(),
        "second",
        "a client left on the first token starts getting 401s an hour after startup"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn token_dir_is_fresh_private_and_owned_by_us() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let parent = std::env::temp_dir();
    let dir = private_dir(&parent).unwrap();
    let meta = std::fs::metadata(&dir).unwrap();
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o700,
        "other host users must not list or read tokens"
    );
    assert_eq!(meta.uid(), unsafe { libc::geteuid() });
    let other = private_dir(&parent).unwrap();
    assert_ne!(
        dir, other,
        "a predictable name can be pre-planted by another user"
    );
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(other).unwrap();
}

#[test]
fn preexisting_directory_at_the_target_path_is_rejected() {
    let planted = private_dir(&std::env::temp_dir()).unwrap();
    assert!(
        create_private(&planted).is_err(),
        "adopting a directory someone else may have created exposes the tokens"
    );
    std::fs::remove_dir_all(planted).unwrap();
}

#[test]
fn token_file_is_private_and_replaced_whole() {
    use std::os::unix::fs::PermissionsExt;
    let dir = private_dir(&std::env::temp_dir()).unwrap();
    let path = dir.join("sa");
    write_token(&path, "one").unwrap();
    write_token(&path, "two").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "bearer tokens must not be world-readable");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn private_dir_refuses_a_missing_parent_instead_of_creating_one() {
    let parent = std::env::temp_dir().join("u7s-kcm-no-such-parent");
    assert!(
        private_dir(&parent).is_err(),
        "a recursive create would accept a pre-planted ancestor directory"
    );
    assert!(!parent.exists());
}

#[test]
fn token_dir_with_wrong_mode_is_rejected_and_removed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = private_dir(&std::env::temp_dir()).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        verify_private(&dir).is_err(),
        "a group/world-accessible token directory exposes bearer tokens"
    );
    assert!(
        !dir.exists(),
        "a rejected directory must not be left behind"
    );
}

#[test]
fn token_write_refuses_to_follow_a_planted_symlink() {
    let dir = private_dir(&std::env::temp_dir()).unwrap();
    let victim = dir.join("victim");
    std::fs::write(&victim, "keep").unwrap();
    let path = dir.join("sa");
    std::os::unix::fs::symlink(&victim, path.with_extension("new")).unwrap();
    assert!(
        write_token(&path, "secret").is_err(),
        "following a symlink would write the token to an attacker-chosen file"
    );
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    std::fs::remove_dir_all(dir).unwrap();
}
