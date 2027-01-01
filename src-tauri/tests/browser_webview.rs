//! Real-WKWebView smoke test for the browser host driver.
//!
//! Unlike the harness's browser tests (which use the recording mock
//! driver), this drives the actual hidden `WebviewWindow` the Tauri
//! shell installs, over the **real** network and the **real** approval
//! desk:
//!
//!   • the fail-closed policy gates before any window exists;
//!   • a real `browser_navigate` to an allowed host through the wry
//!     navigation waiter (hidden window created lazily on first use);
//!   • a real `browser_snapshot` — the exact Swift-port JavaScript
//!     extracting visible text and clickable selectors from the live DOM;
//!   • real `browser_click`/`browser_type` mutations, each raising a
//!     real `approval.requested` row that the test answers through the
//!     interaction desk — once denied (fail-closed), once approved;
//!   • the navigation allow-list gate cancelling the approved anchor's
//!     off-list navigation and reporting it as a refused
//!     `browser.visit` line.
//!
//! It navigates to `https://example.com/` — IANA's stable placeholder
//! page — rather than `about:blank` (whose initial load never commits
//! under wry, so it can host no DOM) or a local file/server (refused by
//! the product's own fail-closed local-address rule, exactly like the
//! Swift). The test therefore needs network access; it fails loudly
//! when the page cannot be loaded.
//!
//! This binary uses `harness = false` (a custom `main`): macOS requires
//! the tao event loop on the process's *main* thread, which a `#[test]`
//! worker thread cannot provide. `cargo test` runs this like any other
//! integration test target — the main thread runs the app while a worker
//! thread drives the driver and reports the verdict through the process
//! exit code.
//!
//! Skipped (exit 0, loudly) when there is no window server — an SSH
//! login cannot host a WKWebView.

#[cfg(target_os = "macos")]
fn main() {
    if std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CLIENT").is_some() {
        println!(
            "SKIP: browser webview smoke test — no Aqua session (SSH); \
             WKWebView needs a window server"
        );
        return;
    }
    let context = tauri::generate_context!(
        "tests/tauri.conf.json",
        assets = tauri::test::noop_assets(),
        test = true
    );
    let app = tauri::Builder::default()
        .build(context)
        .expect("build the smoke-test app");
    let handle = app.handle().clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let worker = std::thread::Builder::new()
        .name("browser-smoke-driver".into())
        .spawn(move || {
            let verdict = smoke::run_smoke(handle.clone());
            let exit_code = match &verdict {
                Ok(()) => {
                    println!("browser webview smoke test: PASS");
                    0
                }
                Err(failure) => {
                    eprintln!("browser webview smoke test: FAIL\n{failure}");
                    1
                }
            };
            let _ = done_tx.send(verdict);
            // tao's run() terminates the process with this code on macOS,
            // so the exit code carries the verdict out of cargo test.
            handle.exit(exit_code);
        })
        .expect("spawn the smoke worker thread");
    // Pump the event loop on the main thread; tao exits the process with
    // the worker's code.
    app.run(|_app, _event| {});
    let _ = worker.join();
    // Only reached if the loop ever returns without the worker exiting
    // the process; the channel keeps the verdict from vanishing.
    let verdict = done_rx
        .recv_timeout(std::time::Duration::from_secs(120))
        .unwrap_or(Err("the smoke worker never reported".into()));
    match verdict {
        Ok(()) => println!("browser webview smoke test: PASS"),
        Err(failure) => {
            eprintln!("browser webview smoke test: FAIL\n{failure}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("SKIP: browser webview smoke test — macOS (WKWebView) only for now");
}

#[cfg(target_os = "macos")]
mod smoke {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::Value;
    use vibe_harness::browser::{BrowserDriver, BrowserError, BrowserPolicy};
    use vibe_harness::engine::EventSink;
    use vibe_harness::interaction::InteractionDesk;
    use vibe_protocol::{ApprovalDecision, EventMessage};
    use vibecode3_lib::browser::{WryBrowserDriver, SNAPSHOT_JS};

    struct CollectingSink {
        events: Mutex<Vec<EventMessage>>,
    }

    impl EventSink for CollectingSink {
        fn emit(&self, event: EventMessage) {
            self.events.lock().unwrap().push(event);
        }
    }

    async fn step<T>(
        name: &str,
        fut: impl std::future::Future<Output = Result<T, BrowserError>>,
    ) -> Result<T, String> {
        match tokio::time::timeout(Duration::from_secs(45), fut).await {
            Err(_) => Err(format!("step '{name}' timed out")),
            Ok(Err(error)) => Err(format!("step '{name}' failed: {}", error.message())),
            Ok(Ok(value)) => Ok(value),
        }
    }

    async fn expect_error<T>(
        name: &str,
        fut: impl std::future::Future<Output = Result<T, BrowserError>>,
        matches: impl FnOnce(&BrowserError) -> bool,
    ) -> Result<(), String> {
        match tokio::time::timeout(Duration::from_secs(45), fut).await {
            Err(_) => Err(format!("step '{name}' timed out")),
            Ok(Err(error)) if matches(&error) => Ok(()),
            Ok(Err(error)) => Err(format!("step '{name}' produced {error:?}")),
            Ok(Ok(_)) => Err(format!("step '{name}' unexpectedly succeeded")),
        }
    }

    fn browser_visits(sink: &CollectingSink) -> Vec<(String, String, bool, String)> {
        sink.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                EventMessage::BrowserVisit {
                    url,
                    host,
                    title: _,
                    ok,
                    detail,
                    ..
                } => Some((
                    url.clone(),
                    host.clone(),
                    *ok,
                    detail.clone().unwrap_or_default(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Drive a mutation while auto-answering the approval row it raises
    /// with `decision` (Swift: the desk answers a browser row once, for
    /// this action only).
    async fn mutation_with_decision<T>(
        name: &str,
        sink: &Arc<CollectingSink>,
        desk: &Arc<InteractionDesk>,
        decision: ApprovalDecision,
        call: impl std::future::Future<Output = Result<T, BrowserError>>,
    ) -> Result<Result<T, BrowserError>, String> {
        let known = sink.events.lock().unwrap().len();
        let resolver = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let pending: Vec<((String, String), bool)> = sink
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .skip(known)
                    .filter_map(|event| match event {
                        EventMessage::ApprovalRequested {
                            id,
                            tool_name,
                            permission_request_already_evaluated,
                            ..
                        } => Some((
                            (id.clone(), tool_name.clone()),
                            *permission_request_already_evaluated,
                        )),
                        _ => None,
                    })
                    .collect();
                if let Some(((id, tool), pre_evaluated)) = pending.first() {
                    if !*pre_evaluated {
                        return Err(format!(
                            "the {tool} approval row must be marked \
                             permissionRequestAlreadyEvaluated"
                        ));
                    }
                    desk.resolve_approval(id, decision);
                    return Ok(tool.clone());
                }
                if tokio::time::Instant::now() > deadline {
                    return Err(format!("no approval row was raised for {name}"));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        let (answered, outcome) = tokio::join!(resolver, call);
        let tool = answered?;
        // The desk emits the settled row after the wait resolves.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let settled = sink
                .events
                .lock()
                .unwrap()
                .iter()
                .skip(known)
                .any(|event| matches!(event, EventMessage::ApprovalSettled { .. }));
            if settled {
                break;
            }
            if tokio::time::Instant::now() > deadline {
                return Err("the approval row was never settled".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = tool;
        Ok(outcome)
    }

    pub fn run_smoke(handle: tauri::AppHandle) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("could not start the smoke runtime: {error}"))?;
        runtime.block_on(smoke_steps(handle))
    }

    async fn smoke_steps(handle: tauri::AppHandle) -> Result<(), String> {
        let sink = Arc::new(CollectingSink {
            events: Mutex::new(Vec::new()),
        });
        let desk = Arc::new(InteractionDesk::new());
        // `127.0.0.1` is on the allow-list on purpose: the fail-closed
        // local-address rule must refuse it even when listed.
        let policy = BrowserPolicy {
            enabled: true,
            allowed_hosts: vec!["example.com".into(), "127.0.0.1".into()],
        };
        let driver = WryBrowserDriver::new(
            handle,
            "smoke",
            Arc::clone(&desk),
            sink.clone(),
            std::path::PathBuf::from("/tmp/vibecode3-browser-smoke"),
            policy,
            None,
        );

        /* 1 — the fail-closed gates, before any window exists. */

        expect_error(
            "snapshot before load",
            driver.snapshot(),
            |error| matches!(error, BrowserError::NotLoaded),
        )
        .await?;
        expect_error(
            "click before load",
            driver.click("#docs"),
            |error| matches!(error, BrowserError::NotLoaded),
        )
        .await?;
        for bad in ["about:blank", "ftp://example.com"] {
            expect_error(
                bad,
                driver.navigate(bad),
                |error| matches!(error, BrowserError::InvalidURL(_)),
            )
            .await?;
        }
        for (bad, host) in [
            ("https://off-list.example/", "off-list.example"),
            ("https://127.0.0.1/", "127.0.0.1"),
        ] {
            expect_error(
                bad,
                driver.navigate(bad),
                |error| matches!(error, BrowserError::HostNotAllowed(ref h) if h == host),
            )
            .await?;
        }
        if !browser_visits(&sink).is_empty() {
            return Err(
                "a refused driver navigation must not raise a visit line \
                 (the tool layer owns those)"
                    .into(),
            );
        }

        /* 2 — a real navigation to an allowed host: the hidden window is
                created lazily and the page settles. */

        let page = step("navigate example.com", driver.navigate("https://example.com/")).await?;
        if page.url != "https://example.com/" {
            return Err(format!("unexpected settled URL: {}", page.url));
        }
        if page.title != "Example Domain" {
            return Err(format!("unexpected settled title: {:?}", page.title));
        }

        /* 3 — the real snapshot: the Swift's extraction JS over the
                live DOM, through the trait. */

        let snap = step("snapshot", driver.snapshot()).await?;
        // IANA's placeholder page: stable title, visible text about
        // documentation use, one anchor. Assert the essentials, not the
        // exact copy (the page's wording changed over the years).
        if !snap.text.contains("documentation") || snap.text.trim().is_empty() {
            return Err(format!("visible text did not carry the page: {snap:?}"));
        }
        if !snap.clickable.contains("a — ") {
            return Err(format!("clickable discovery missed the anchor: {snap:?}"));
        }
        if !browser_visits(&sink).is_empty() {
            return Err("reads must not raise visit lines".into());
        }

        /* 4 — the mutation flow, first denied then approved. */

        let denied = mutation_with_decision(
            "denied click",
            &sink,
            &desk,
            ApprovalDecision::Deny,
            driver.click("a"),
        )
        .await
        .map_err(|e| format!("denied click: {e}"))?
        .expect_err("the denied click must fail closed");
        match denied {
            BrowserError::Denied(action) if action == "click on a" => {}
            other => return Err(format!("expected Denied from the refusal, got {other:?}")),
        }

        // The page never changed: a denied mutation must have no effect.
        let still = step("snapshot after denial", driver.snapshot()).await?;
        if !still.text.contains("documentation") {
            return Err("a denied click changed the page".into());
        }

        mutation_with_decision(
            "approved click",
            &sink,
            &desk,
            ApprovalDecision::Once,
            driver.click("a"),
        )
        .await
        .map_err(|e| format!("approved click: {e}"))?
        .map_err(|e| format!("approved click failed: {}", e.message()))?;

        /* 5 — the approved anchor points off the allow-list: the gate
                cancels the navigation and reports it as a refused visit. */

        let mut blocked = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let visits = browser_visits(&sink);
            if let Some(found) = visits
                .iter()
                .find(|(url, _, _, _)| url.contains("iana.org"))
            {
                blocked = Some(found.clone());
                break;
            }
            if tokio::time::Instant::now() > deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (_url, host, ok, detail) =
            blocked.ok_or("the anchor's off-list navigation was never reported")?;
        if ok {
            return Err("the off-list navigation must be a refused visit".into());
        }
        if !host.contains("iana.org") {
            return Err(format!("unexpected blocked host: {host}"));
        }
        if !detail.contains("blocked by this project's browsing allow-list") {
            return Err(format!("wrong blocked-visit detail: {detail}"));
        }
        // The cancelled navigation leaves the loaded page in place.
        let after = step("snapshot after blocked navigation", driver.snapshot()).await?;
        if after.url != "https://example.com/" {
            return Err(format!(
                "the off-list navigation was not cancelled: {}",
                after.url
            ));
        }

        /* 6 — typing, through the trait, into a field the test injects
                with the driver's own evaluation primitive. */

        step(
            "inject input",
            driver.evaluate(
                "(() => { \
                     const input = document.createElement('input'); \
                     input.name = 'smoke'; input.placeholder = 'type here'; \
                     document.body.appendChild(input); return 'injected'; \
                 })()",
            ),
        )
        .await
        .map_err(|e| format!("could not inject the input field: {e}"))?;

        mutation_with_decision(
            "approved typing",
            &sink,
            &desk,
            ApprovalDecision::Once,
            driver.type_text("input[name=\"smoke\"]", "vibe smoke"),
        )
        .await
        .map_err(|e| format!("approved typing: {e}"))?
        .map_err(|e| format!("approved typing failed: {}", e.message()))?;

        let typed = step(
            "verify typing",
            driver.evaluate("document.querySelector('input[name=\"smoke\"]').value"),
        )
        .await
        .map_err(|e| format!("could not read back the typed text: {e}"))?;
        if typed != "vibe smoke" {
            return Err(format!("the input never received the text: {typed:?}"));
        }

        /* 7 — the raw snapshot JS still parses after the mutations. */

        let raw = step("raw snapshot js", driver.evaluate(SNAPSHOT_JS)).await?;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("the raw snapshot result was not JSON: {e}"))?;
        let clickable = value
            .get("clickable")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !clickable.contains("#smoke") && !clickable.contains("input[name=\"smoke\"]") {
            return Err(format!("the injected field was not discovered: {clickable:?}"));
        }

        /* 8 — shutdown closes the window and resets the box. */

        driver.shutdown();
        driver.shutdown(); // idempotent
        expect_error(
            "snapshot after shutdown",
            driver.snapshot(),
            |error| matches!(error, BrowserError::NotLoaded),
        )
        .await?;

        // Exactly one visit line: the blocked anchor navigation. Driver
        // refusals (step 1) and reads raise none — the tool layer owns
        // those.
        let visits = browser_visits(&sink);
        if visits.len() != 1 {
            return Err(format!("expected exactly one visit line, got {visits:?}"));
        }
        Ok(())
    }
}
