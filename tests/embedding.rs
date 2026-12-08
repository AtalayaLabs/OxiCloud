//! Real PostgreSQL regression for the public embedding API; opt-in and test database only.
use axum::{body::Body, http::Request};
use oxicloud::{
    application_host::Application,
    common::config::{AppConfig, AuthMethod},
};
use tower::ServiceExt;

#[tokio::test]
#[ignore = "requires isolated OXICLOUD_EMBEDDING_TEST_DATABASE_URL"]
async fn embedded_router_keeps_base_path_and_does_not_bind_a_listener() {
    let url = std::env::var("OXICLOUD_EMBEDDING_TEST_DATABASE_URL").unwrap();
    assert!(
        url.starts_with("postgres://oxicloud_test:")
            && url.contains("@127.0.0.1:")
            && url.ends_with("/oxicloud_upstream_test")
    );
    let directory = tempfile::tempdir().unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let mut config = AppConfig::from_env();
    config.database.connection_string = url;
    config.server_host = "127.0.0.1".into();
    config.server_port = port;
    config.base_path = "/embedded".into();
    config.storage_path = directory.path().join("storage");
    config.temp_dir = directory.path().join("tmp");
    config.static_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("frontend/static");
    config.auth.allowed_auth_methods = vec![AuthMethod::Password];
    let application = Application::build(config).await.unwrap();
    // Construction must not reserve a socket owned by the embedding process.
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let response = application
        .router()
        .oneshot(
            Request::builder()
                .uri("/embedded/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let outside = application
        .router()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(outside.status(), 404);
    application.flush().await.unwrap();
    application.state().db_pool.as_ref().unwrap().close().await;
    application
        .state()
        .maintenance_pool
        .as_ref()
        .unwrap()
        .close()
        .await;
    drop(listener);
}
