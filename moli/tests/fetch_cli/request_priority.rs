use super::clean_output;
use anyhow::Result;
use axum::{
    Router,
    extract::{ConnectInfo, State},
    http::header::CONTENT_TYPE,
    response::{Html, IntoResponse},
    routing::get,
};
use parking_lot::Mutex;
use std::{net::SocketAddr, process::Command, sync::Arc};
use tokio::{net::TcpListener, sync::Barrier};

// Reduced from the Anubis challenge template: a render-blocking stylesheet next
// to an async module. Over HTTP/1.1 whichever subresource is requested first
// takes the document's idle connection and the other one waits for a handshake.
const PAGE: &str = r#"<!doctype html>
<html>
  <head><link rel="stylesheet" href="/app.css"></head>
  <body><script async type="module" src="/main.mjs"></script></body>
</html>"#;

#[derive(Clone)]
struct FixtureState {
    requests: Arc<Mutex<Vec<(&'static str, SocketAddr)>>>,
    // Neither subresource answers before both have arrived, so the document's
    // connection cannot be reused twice.
    both_subresources_arrived: Arc<Barrier>,
}

impl FixtureState {
    fn record(&self, path: &'static str, peer: SocketAddr) {
        self.requests.lock().push((path, peer));
    }

    fn peer_of(&self, path: &str) -> Option<SocketAddr> {
        let requests = self.requests.lock();
        requests
            .iter()
            .find(|(requested, _)| *requested == path)
            .map(|(_, peer)| *peer)
    }
}

async fn page(
    State(state): State<FixtureState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Html<&'static str> {
    state.record("/page", peer);
    Html(PAGE)
}

async fn stylesheet(
    State(state): State<FixtureState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    state.record("/app.css", peer);
    state.both_subresources_arrived.wait().await;
    ([(CONTENT_TYPE, "text/css")], "body { color: black; }")
}

async fn module(
    State(state): State<FixtureState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> impl IntoResponse {
    state.record("/main.mjs", peer);
    state.both_subresources_arrived.wait().await;
    ([(CONTENT_TYPE, "text/javascript")], "export {};")
}

#[test]
fn cli_render_blocking_stylesheet_is_requested_before_async_module() -> Result<()> {
    let runtime = super::fixture_runtime()?;
    let state = FixtureState {
        requests: Arc::default(),
        both_subresources_arrived: Arc::new(Barrier::new(2)),
    };
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/page", listener.local_addr()?);
    let app = Router::new()
        .route("/page", get(page))
        .route("/app.css", get(stylesheet))
        .route("/main.mjs", get(module))
        .with_state(state.clone())
        .into_make_service_with_connect_info::<SocketAddr>();
    let server = runtime.spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("request-priority fixture should serve");
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_moli"));
    command.args([
        "fetch",
        "--http-no-proxy",
        "*",
        "--wait-until",
        "done",
        "--timeout",
        "15000",
        "--dump",
        "html",
        &url,
    ]);
    let output = super::subprocess::run_command_with_process_timeout(
        command,
        std::time::Duration::from_secs(60),
    );
    server.abort();
    let output = output?;
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "fetch failed: {stderr}");

    let document = state.peer_of("/page").expect("document request");
    let stylesheet = state.peer_of("/app.css").expect("stylesheet request");
    let module = state.peer_of("/main.mjs").expect("module request");
    assert_eq!(
        stylesheet, document,
        "the stylesheet should take the document's idle connection (module used {module})"
    );
    Ok(())
}
