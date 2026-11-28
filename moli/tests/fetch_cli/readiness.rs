use super::{Output, clean_output, fixture_runtime, run_moli, timing::TIMEOUT_MS};
use anyhow::Result;
use axum::{Router, response::Html, routing::get};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;

fn fetch_html_with_wait(url: &str, wait_until: &str, timeout_ms: &str) -> Result<Output> {
    run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--wait",
        wait_until,
        "--timeout-ms",
        timeout_ms,
        "--dump",
        "html",
        url,
    ])
}

fn run_script_stdin(
    url: &str,
    script: &[u8],
    source_args: &[&str],
) -> Result<std::process::Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_moli"));
    command
        .args([
            "fetch",
            "--log-level",
            "error",
            "--http-no-proxy",
            "*",
            "--wait-until",
            "load",
        ])
        .args(source_args)
        .arg(url);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped stdin must be available")
        .write_all(script)?;
    Ok(child.wait_with_output()?)
}

#[test]
fn wait_script_file_dash_reads_predicate_from_stdin() -> Result<()> {
    let output = run_script_stdin(
        "data:text/html,<main>pending</main><script>setTimeout(()=>document.querySelector('main').textContent='ready',20)</script>",
        b"() => document.querySelector('main').textContent === 'ready'",
        &["--wait-script-file", "-", "--dump", "html"],
    )?;

    assert!(
        output.status.success(),
        "stderr={}",
        clean_output(&output.stderr)
    );
    assert!(
        clean_output(&output.stdout).contains("<main>ready</main>"),
        "stdout={}",
        clean_output(&output.stdout)
    );
    Ok(())
}

#[test]
fn stdin_cannot_supply_both_eval_and_wait_scripts() -> Result<()> {
    // Argument validation rejects this invocation without consuming stdin.
    let output = run_script_stdin(
        "https://stdin-script-conflict-must-not-fetch.invalid/",
        b"",
        &["--eval-file", "-", "--wait-script-file", "-"],
    )?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(!output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.is_empty(), "stdout={stdout}");
    assert!(
        stderr.contains("`--eval-file -` and `--wait-script-file -` cannot both read from stdin"),
        "stderr={stderr}"
    );
    assert!(
        !stderr.contains("failed to fetch"),
        "the ambiguous stdin sources must be rejected before fetching: stderr={stderr}"
    );
    Ok(())
}

#[test]
fn wait_script_file_dash_rejects_invalid_utf8_before_fetching() -> Result<()> {
    let output = run_script_stdin(
        "https://wait-script-file-stdin-must-not-fetch.invalid/",
        b"() => true\xff",
        &["--wait-script-file", "-", "--dump", "html"],
    )?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(!output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.is_empty(), "stdout={stdout}");
    assert!(
        stderr.contains("failed to read --wait-script-file `-` from stdin"),
        "stderr={stderr}"
    );
    assert!(
        !stderr.contains("failed to fetch"),
        "stdin must be read before starting a fetch: stderr={stderr}"
    );
    Ok(())
}

// Anubis computes its proof of work inside a dedicated Worker and touches
// neither the DOM nor the network until the Worker posts its result. While
// that Worker is alive, domstable must keep waiting; a quiet DOM window alone
// must not close the page mid-computation.
#[test]
fn domstable_waits_for_live_dedicated_worker_result() -> Result<()> {
    let page = r#"<main>pending</main><script>
        const worker = new Worker(URL.createObjectURL(new Blob([
          "const end = Date.now() + 900; while (Date.now() < end) {} postMessage('solved'); close();"
        ], { type: 'text/javascript' })));
        worker.onmessage = () => { document.querySelector('main').textContent = 'solved'; };
    </script>"#;
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--wait",
        "domstable",
        "--timeout-ms",
        TIMEOUT_MS,
        "--dump",
        "html",
        url.as_str(),
    ])?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>solved</main>"),
        "domstable closed the page while its dedicated worker was still running: stdout={stdout}\nstderr={stderr}"
    );
    Ok(())
}

// A `<meta http-equiv=refresh>` with a short delay is a navigation the page
// schedules for itself. Default readiness must follow it to the destination,
// as a browser's final document would be.
#[test]
fn default_readiness_follows_short_delayed_meta_refresh() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='1; url=data:text/html,<main>refreshed</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--timeout-ms",
        TIMEOUT_MS,
        "--dump",
        "html",
        url.as_str(),
    ])?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>refreshed</main>"),
        "readiness returned before the scheduled meta refresh: stdout={stdout}\nstderr={stderr}"
    );
    Ok(())
}

// A refresh that cannot fire inside the readiness budget must not hold the
// page open or turn into a timeout: the current document is still returned.
#[test]
fn default_readiness_does_not_wait_for_meta_refresh_beyond_its_budget() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='60; url=data:text/html,<main>late</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--timeout-ms",
        "3000",
        "--dump",
        "html",
        url.as_str(),
    ])?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("<main>first</main>"), "stdout={stdout}");
    // The refresh declaration itself is serialized as escaped text, so only a
    // followed navigation can produce this element.
    assert!(!stdout.contains("<main>late</main>"), "stdout={stdout}");
    Ok(())
}

// Explicit DOM-stability and network-idle waits see a quiet page while a short
// scheduled refresh is still pending. They must follow that navigation like
// default readiness does, instead of returning the interstitial document.
#[test]
fn domstable_follows_short_delayed_meta_refresh() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='1; url=data:text/html,<main>refreshed</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--wait",
        "domstable",
        "--timeout-ms",
        TIMEOUT_MS,
        "--dump",
        "html",
        url.as_str(),
    ])?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>refreshed</main>"),
        "domstable returned before the scheduled meta refresh: stdout={stdout}\nstderr={stderr}"
    );
    Ok(())
}

#[test]
fn idle_follows_short_delayed_meta_refresh() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='1; url=data:text/html,<main>refreshed</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = run_moli([
        "moli",
        "fetch",
        "--http-no-proxy",
        "*",
        "--log-level",
        "error",
        "--wait",
        "idle",
        "--timeout-ms",
        TIMEOUT_MS,
        "--dump",
        "html",
        url.as_str(),
    ])?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>refreshed</main>"),
        "idle returned before the scheduled meta refresh: stdout={stdout}\nstderr={stderr}"
    );
    Ok(())
}

// Quiet-page waits must not hold the page open for a refresh that cannot fire
// inside the budget, nor turn the interstitial into a failure.
#[test]
fn quiet_page_waits_do_not_wait_for_meta_refresh_beyond_its_budget() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='60; url=data:text/html,<main>late</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    for wait_until in ["domstable", "idle"] {
        let output = run_moli([
            "moli",
            "fetch",
            "--http-no-proxy",
            "*",
            "--log-level",
            "error",
            "--wait",
            wait_until,
            "--timeout-ms",
            "3000",
            "--dump",
            "html",
            url.as_str(),
        ])?;

        let stdout = clean_output(&output.stdout);
        let stderr = clean_output(&output.stderr);
        assert!(
            output.status.success(),
            "wait={wait_until} stdout={stdout}\nstderr={stderr}"
        );
        assert!(
            stdout.contains("<main>first</main>"),
            "wait={wait_until} stdout={stdout}"
        );
        assert!(
            !stdout.contains("<main>late</main>"),
            "wait={wait_until} stdout={stdout}"
        );
    }
    Ok(())
}

// A Worker that is only waiting for messages cannot change the page by itself.
// It must not keep `domstable` open until the timeout.
#[test]
fn domstable_does_not_wait_for_idle_dedicated_worker() -> Result<()> {
    for worker in ["onmessage = () => {};", "setInterval(() => {}, 50);"] {
        let page = format!(
            r#"<main>quiet</main><script>
            const worker = new Worker(URL.createObjectURL(new Blob([
              "{worker}"
            ], {{ type: 'text/javascript' }})));
            setTimeout(() => {{ document.querySelector('main').textContent = 'late'; }}, 8000);
            </script>"#
        );
        let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
        let output = fetch_html_with_wait(&url, "domstable", "11000")?;

        let stdout = clean_output(&output.stdout);
        let stderr = clean_output(&output.stderr);
        assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
        assert!(
            stdout.contains("<main>quiet</main>"),
            "worker={worker}: domstable stayed open for an idle worker: stdout={stdout}"
        );
    }
    Ok(())
}

// A Worker that is waiting for its own request is not done, even though its
// thread is parked.
#[test]
fn domstable_waits_for_dedicated_worker_awaiting_a_fetch() -> Result<()> {
    let runtime = fixture_runtime()?;
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/",
            get(|| async {
                Html(
                    "<main>pending</main><script>const worker = new Worker('/worker.js');\
                     worker.onmessage = e => { document.querySelector('main').textContent = e.data; };\
                     worker.postMessage('go');</script>",
                )
            }),
        )
        .route(
            "/worker.js",
            get(|| async {
                (
                    [("content-type", "text/javascript")],
                    "onmessage = async () => postMessage(await (await fetch('/slow')).text());",
                )
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                "solved"
            }),
        );
    runtime.spawn(async move { axum::serve(listener, app).await });

    let output = fetch_html_with_wait(&url, "domstable", TIMEOUT_MS)?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>solved</main>"),
        "domstable closed the page while its worker awaited a response: stdout={stdout}"
    );
    Ok(())
}

// A refresh that reloads the same URL never reaches a different document, so
// following it only delays the result and repeats the request.
#[test]
fn readiness_waits_do_not_follow_a_self_reloading_meta_refresh() -> Result<()> {
    for page in [
        "<main>self</main><meta http-equiv='refresh' content='1'>",
        "<main>self</main><meta http-equiv='refresh' content='1; url=/'>",
    ] {
        for wait_until in ["done", "domstable", "networkidle", "idle"] {
            let runtime = fixture_runtime()?;
            let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
            let url = format!("http://{}/", listener.local_addr()?);
            let hits = Arc::new(AtomicUsize::new(0));
            let served = Arc::clone(&hits);
            let app = Router::new().route(
                "/",
                get(move || {
                    served.fetch_add(1, Ordering::SeqCst);
                    async move { Html(page) }
                }),
            );
            runtime.spawn(async move { axum::serve(listener, app).await });

            let output = fetch_html_with_wait(&url, wait_until, TIMEOUT_MS)?;

            let stdout = clean_output(&output.stdout);
            let stderr = clean_output(&output.stderr);
            assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "wait={wait_until} page={page}"
            );
        }
    }
    Ok(())
}

// A page that moves on only after many seconds is content in its own right.
// Waits must return it instead of sitting through the delay.
#[test]
fn readiness_waits_do_not_follow_a_slow_meta_refresh() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='12; url=data:text/html,<main>late</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    for wait_until in ["done", "domstable"] {
        let output = fetch_html_with_wait(&url, wait_until, TIMEOUT_MS)?;

        let stdout = clean_output(&output.stdout);
        let stderr = clean_output(&output.stderr);
        assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
        assert!(
            stdout.contains("<main>first</main>"),
            "wait={wait_until} stdout={stdout}"
        );
        assert!(
            !stdout.contains("<main>late</main>"),
            "wait={wait_until} stdout={stdout}"
        );
    }
    Ok(())
}

#[test]
fn networkidle_follows_short_delayed_meta_refresh() -> Result<()> {
    let page = "<main>first</main><meta http-equiv='refresh' content='1; url=data:text/html,<main>refreshed</main>'>";
    let url = format!("data:text/html;base64,{}", STANDARD.encode(page));
    let output = fetch_html_with_wait(&url, "networkidle", TIMEOUT_MS)?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("<main>refreshed</main>"),
        "networkidle returned before the scheduled meta refresh: stdout={stdout}\nstderr={stderr}"
    );
    Ok(())
}

// The successor of a declarative navigation can declare one of its own, as an
// interstitial does after its verification step.
#[test]
fn readiness_waits_follow_a_chain_of_declarative_navigations() -> Result<()> {
    let runtime = fixture_runtime()?;
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/",
            get(|| async { ([("refresh", "0; url=/second")], Html("<main>first</main>")) }),
        )
        .route(
            "/second",
            get(|| async {
                Html("<meta http-equiv='refresh' content='0; url=/third'><main>second</main>")
            }),
        )
        .route(
            "/third",
            get(|| async { ([("refresh", "0; url=/last")], Html("<main>third</main>")) }),
        )
        .route("/last", get(|| async { Html("<main>last</main>") }));
    runtime.spawn(async move { axum::serve(listener, app).await });

    for wait_until in ["done", "load", "domstable"] {
        let output = fetch_html_with_wait(&url, wait_until, TIMEOUT_MS)?;

        let stdout = clean_output(&output.stdout);
        let stderr = clean_output(&output.stderr);
        assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
        assert!(
            stdout.contains("<main>last</main>"),
            "{wait_until} stopped inside the chain: stdout={stdout}\nstderr={stderr}"
        );
    }
    Ok(())
}

// Two pages that refresh to each other never settle. `done` must still return
// one of them early instead of following until it has used up its budget.
#[test]
fn lifecycle_waits_stop_following_a_meta_refresh_loop() -> Result<()> {
    let runtime = fixture_runtime()?;
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/a", listener.local_addr()?);
    let requests = Arc::new(AtomicUsize::new(0));
    let page = |next: &'static str| {
        let requests = requests.clone();
        get(move || async move {
            requests.fetch_add(1, Ordering::SeqCst);
            Html(format!(
                "<meta http-equiv='refresh' content='0; url={next}'><main>loop</main>"
            ))
        })
    };
    let app = Router::new()
        .route("/a", page("/b"))
        .route("/b", page("/a"));
    runtime.spawn(async move { axum::serve(listener, app).await });

    let output = fetch_html_with_wait(&url, "done", "5000")?;

    let stdout = clean_output(&output.stdout);
    let stderr = clean_output(&output.stderr);
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("<main>loop</main>"), "stdout={stdout}");
    let requests = requests.load(Ordering::SeqCst);
    assert!(
        (3..=8).contains(&requests),
        "the chain must be followed, but only a bounded number of times: {requests}"
    );
    Ok(())
}

#[test]
fn readiness_waits_follow_a_refresh_response_header() -> Result<()> {
    let runtime = fixture_runtime()?;
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/", listener.local_addr()?);
    let app = Router::new()
        .route(
            "/",
            get(|| async { ([("refresh", "1; url=/next")], Html("<main>first</main>")) }),
        )
        .route("/next", get(|| async { Html("<main>refreshed</main>") }));
    runtime.spawn(async move { axum::serve(listener, app).await });

    for wait_until in ["done", "domstable", "networkidle", "idle"] {
        let output = fetch_html_with_wait(&url, wait_until, TIMEOUT_MS)?;

        let stdout = clean_output(&output.stdout);
        let stderr = clean_output(&output.stderr);
        assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
        assert!(
            stdout.contains("<main>refreshed</main>"),
            "{wait_until} ignored the Refresh header: stdout={stdout}\nstderr={stderr}"
        );
    }
    Ok(())
}
