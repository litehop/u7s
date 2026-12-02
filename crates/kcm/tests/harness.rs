mod common;

use common::Apiserver;

#[tokio::test]
#[should_panic(expected = "apiserver exited before ready")]
async fn dead_apiserver_fails_fast_instead_of_polling_to_the_deadline() {
    Apiserver::start_with_bin("harness-dead", "false".into()).await;
}
