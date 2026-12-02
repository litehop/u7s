mod common;

use common::Apiserver;

#[tokio::test]
#[should_panic(expected = "apiserver exited before ready")]
async fn dead_apiserver_fails_fast_instead_of_polling_to_the_deadline() {
    Apiserver::start_with_bin("harness-dead", "false".into()).await;
}

#[tokio::test]
async fn boot_recovers_when_the_picked_port_is_taken_before_the_apiserver_binds() {
    let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = squatter.local_addr().unwrap().port();
    let s = Apiserver::start_on("harness-port-race", common::apiserver_bin(), taken).await;
    assert_ne!(
        s.port, taken,
        "a lost port race must re-pick a port instead of failing the whole test binary"
    );
    drop(squatter);
}

#[tokio::test]
#[should_panic(expected = "apiserver exited before ready")]
async fn restart_keeps_its_port_so_proxies_dialing_it_do_not_go_stale() {
    let mut s = Apiserver::start("harness-restart-port").await;
    let port = s.port;
    s.stop();
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    s.restart().await;
}
