use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::process::{Child, Command};

struct Server {
    _dir: TempDir,
    child: Child,
    url: String,
    scenario: PathBuf,
}
impl Drop for Server {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Never turn a test failure into a second panic during unwinding.
            let remaining: Vec<_> = fs::read_dir(self.scenario.parent().unwrap_or(&self.scenario))
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|e| e == "log"))
                .filter_map(|entry| fs::read_to_string(entry.path()).ok())
                .filter_map(|text| serde_json::from_str::<Value>(text.lines().next()?).ok())
                .filter_map(|record| record["pid"].as_i64())
                .filter(|pid| unsafe { libc::kill(*pid as i32, 0) == 0 })
                .collect();
            eprintln!("test unwinding; skipping cleanup wait/assert; surviving fake CLI PIDs: {remaining:?}");
            let _ = self.child.start_kill();
            return;
        }
        // HTTP completion precedes runner cleanup. Keep the external server alive
        // until it has reaped every fake CLI, including timeout/hang scenarios.
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let remaining = loop {
            let remaining: Vec<_> = self
                .logs()
                .iter()
                .filter_map(|log| log.first()?["pid"].as_i64())
                .filter(|pid| {
                    // SAFETY: signal zero checks existence without sending a signal.
                    unsafe { libc::kill(*pid as i32, 0) == 0 }
                })
                .collect();
            if remaining.is_empty() || std::time::Instant::now() >= deadline {
                break remaining;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = self.child.start_kill();
        assert!(
            remaining.is_empty(),
            "server left fake CLI processes: {remaining:?}"
        );
    }
}
fn fixture(name: &str) -> String {
    format!(
        "{}/../clod-core/tests/fixtures/{name}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    )
}
#[tokio::test]
async fn tool_name_alignment_environment_opt_in_reaches_fake_cli() {
    for enabled in [false, true] {
        let server = Server::start_aligned(text(), None, false, false, enabled).await;
        assert!(server
            .post(&request(false))
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        let logs = server.logs();
        let encoded = serde_json::to_string(&logs).unwrap();
        assert_eq!(encoded.contains("clod-tool-names"), enabled);
        if enabled {
            assert!(encoded.contains("mcp__oc__lookup"));
            assert!(encoded.contains("not the original execution names"));
        }
    }
}
#[tokio::test]
async fn weekly_breaker_blocks_queued_and_subsequent_requests_without_spawn() {
    for (enabled, percent) in [
        (false, None),
        (false, Some(2.0)),
        (true, None),
        (true, Some(2.0)),
        (true, Some(0.5)),
        (true, Some(100.0)),
    ] {
        let blocked = enabled && percent.unwrap_or(1.0) < 3.0;
        let mut script = text();
        script["quota"] = json!([0.2, 0.23]);
        script["breaker"] = json!(enabled);
        script["breaker_percent"] = json!(percent);
        script["delay_ms"] = json!(100);
        let server = Server::start(script.clone(), Some(script), false, false).await;
        // Identical session keys serialize, so the second request must recheck
        // admission after the first runner has observed the account-wide rise.
        let (first, queued) = tokio::join!(
            server.post(&request(false)).send(),
            server.post(&request(false)).send()
        );
        let statuses = [
            first.unwrap().status().as_u16(),
            queued.unwrap().status().as_u16(),
        ];
        let measurements =
            fs::read_to_string(server.scenario.parent().unwrap().join("measure.ndjson")).unwrap();
        let quota: Vec<Value> = measurements
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["kind"] == "quota")
            .collect();
        assert!(quota.iter().any(|v| v["window"] == "seven_day"
            && v["utilization"] == 0.23
            && v["percent"] == 23.0));
        assert!(quota.iter().any(|v| v["window"] == "five_hour"));
        for record in quota {
            assert_eq!(record.as_object().unwrap().len(), 8);
            assert!(record["observed_ms"].is_u64());
            assert!(record["observed_epoch"].is_u64());
            assert_eq!(record["source"], "cli_rate_limit_event");
        }
        let limits: Vec<Value> = measurements
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["kind"] == "rate_limit")
            .collect();
        assert_eq!(limits.len(), usize::from(blocked));
        if blocked {
            let event = &limits[0];
            assert_eq!(event["source"], "local_weekly_breaker");
            assert_eq!(event["semantic_status"], 429);
            assert_eq!(event["http_status"], 429);
            assert!(event["request"].is_u64());
            assert_eq!(event["breaker"]["state"], "open");
            assert_eq!(event["breaker"]["current_utilization"], 0.23);
            assert_eq!(event["breaker"]["baseline_utilization"], 0.2);
            assert!(event["breaker"]["predicted_reopen_ms"].is_u64());
            assert!(event["breaker"]["weekly_resets_at"].is_u64());
            assert!(statuses.contains(&200));
            assert!(statuses.contains(&429));
            let rejected = server.post(&request(true)).send().await.unwrap();
            assert_eq!(rejected.status(), 429);
            let body = rejected.json::<Value>().await.unwrap();
            assert_eq!(body["error"]["type"], "rate_limit_error");
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&format!(
                    "more than {} percentage points",
                    percent.unwrap_or(1.0)
                )));
            assert_eq!(server.logs().len(), 1);
        } else {
            assert_eq!(statuses, [200, 200]);
            assert_eq!(server.logs().len(), 2);
        }
    }
}
#[tokio::test]
async fn upstream_rate_limit_logs_json_and_committed_sse() {
    for streaming in [false, true] {
        for enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("limit.ndjson");
            let mut records = Vec::new();
            if streaming {
                records.push(json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"msg","content":[]}}}));
                records.push(json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"partial"}}}));
            }
            records.push(json!({"type":"assistant","error":"rate_limit","apiError":"usage_limit_reached","message":{"content":[{"type":"text","text":"private diagnostic"}]}}));
            fs::write(
                &path,
                records
                    .into_iter()
                    .map(|line| json!({"dir":"out","line":line}).to_string() + "\n")
                    .collect::<String>(),
            )
            .unwrap();
            let script = json!({"fixture":path,"eof":true,"breaker":enabled});
            let server = Server::start(script, None, false, false).await;
            let reply = server.post(&request(streaming)).send().await.unwrap();
            assert_eq!(reply.status().as_u16(), if streaming { 200 } else { 429 });
            let _ = reply.text().await.unwrap();
            let measurements =
                fs::read_to_string(server.scenario.parent().unwrap().join("measure.ndjson"))
                    .unwrap();
            let limits: Vec<Value> = measurements
                .lines()
                .filter_map(|s| serde_json::from_str::<Value>(s).ok())
                .filter(|v| v["kind"] == "rate_limit")
                .collect();
            assert_eq!(limits.len(), 1);
            let event = &limits[0];
            assert_eq!(event["source"], "cli_rate_limit");
            assert_eq!(event["http_status"], if streaming { 200 } else { 429 });
            assert_eq!(event["semantic_status"], 429);
            assert_eq!(
                event["breaker"]["state"],
                if enabled { "unknown" } else { "disabled" }
            );
            assert!(event["breaker"]["weekly_resets_at"].is_null());
            assert!(event["breaker"]["five_hour_resets_at"].is_null());
            assert!(!event.to_string().contains("private diagnostic"));
        }
    }
}
fn text() -> Value {
    json!({"fixture":fixture("a-text"),"eof":true})
}
fn request(stream: bool) -> Value {
    json!({"model":"haiku","system":"test","max_tokens":2048,"stream":stream,"messages":[{"role":"user","content":"Remember the word cobalt. Reply only OK."}],"tools":[{"name":"lookup","description":"lookup","input_schema":{"type":"object","properties":{"key":{"type":"string"}}}}]})
}
impl Server {
    async fn start(fresh: Value, resume: Option<Value>, auth: bool, bad_bin: bool) -> Self {
        Self::start_aligned(fresh, resume, auth, bad_bin, false).await
    }
    async fn start_aligned(
        fresh: Value,
        resume: Option<Value>,
        auth: bool,
        bad_bin: bool,
        aligned: bool,
    ) -> Self {
        static BUILD: std::sync::Once = std::sync::Once::new();
        BUILD.call_once(|| {
            assert!(std::process::Command::new(env!("CARGO"))
                .args([
                    "build",
                    "-p",
                    "clod",
                    "--features",
                    "test-support",
                    "--bin",
                    "fake-claude"
                ])
                .status()
                .unwrap()
                .success());
        });
        let dir = tempfile::tempdir().unwrap();
        let scenario = dir.path().join("scenario.json");
        fs::write(
            &scenario,
            json!({"fresh":fresh,"resume":resume}).to_string(),
        )
        .unwrap();
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_clod")).with_file_name("fake-claude");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clod"));
        cmd.env("CLOD_LISTEN", "127.0.0.1:0")
            .env("CLOD_WORKDIR", dir.path().join("workdir"))
            .env(
                "CLOD_CLAUDE_BIN",
                if bad_bin {
                    PathBuf::from("/nonexistent/clod-test")
                } else {
                    bin
                },
            )
            .env("FAKE_CLAUDE_SCENARIO", &scenario)
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .env("CLOD_TURN_TIMEOUT_MS", "3000")
            .env("CLOD_MAX_CONCURRENT", "2")
            .env("CLOD_MEASURE_LOG", dir.path().join("measure.ndjson"))
            .env("ANTHROPIC_API_KEY", "must-remove")
            .env("ANTHROPIC_CUSTOM_SETTING", "must-remove")
            .env("CLAUDE_CODE_USE_BEDROCK", "must-remove")
            .env("CLAUDE_CODE_USE_VERTEX", "must-remove")
            .env("CLOD_PRIVATE_TEST", "must-remove")
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env("CLAUDE_CONFIG_DIR", "must-remove")
            .env_remove("CLOD_API_KEY")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        cmd.env_remove("CLOD_WEEKLY_BREAKER");
        cmd.env_remove("CLOD_WEEKLY_BREAKER_PERCENT");
        if let Some(percent) = fresh["breaker_percent"].as_f64() {
            cmd.env("CLOD_WEEKLY_BREAKER_PERCENT", percent.to_string());
        }
        if fresh["breaker"].as_bool() == Some(true) {
            cmd.env("CLOD_WEEKLY_BREAKER", "1");
        }
        cmd.env_remove("CLOD_ALIGN_TOOL_NAMES");
        if aligned {
            cmd.env("CLOD_ALIGN_TOOL_NAMES", "1");
        }
        if auth {
            cmd.env("CLOD_API_KEY", "secret");
        }
        let mut child = cmd.spawn().unwrap();
        use tokio::io::AsyncBufReadExt;
        let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let address = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let line = output
                    .next_line()
                    .await
                    .unwrap()
                    .expect("server exited before listening");
                if let Some((_, address)) = line.split_once("address=") {
                    break address.trim().to_owned();
                }
            }
        })
        .await
        .unwrap();
        let server = Self {
            _dir: dir,
            child,
            url: format!("http://{address}"),
            scenario,
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if reqwest::Client::new()
                    .get(format!("{}/health", server.url))
                    .header("x-api-key", "secret")
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server
    }
    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("{}/v1/messages", self.url))
            .header("x-polytoken-conversation", "same")
            .json(body)
            .timeout(Duration::from_secs(15))
    }
    fn logs(&self) -> Vec<Vec<Value>> {
        let mut entries: Vec<_> = fs::read_dir(self.scenario.parent().unwrap())
            .unwrap()
            .map(Result::unwrap)
            .filter(|p| p.path().extension().is_some_and(|e| e == "log"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        entries
            .into_iter()
            .map(|p| {
                fs::read_to_string(p.path())
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            })
            .collect()
    }
    async fn wait_logs(&self, ready: impl Fn(&[Vec<Value>]) -> bool) -> Vec<Vec<Value>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let logs = self.logs();
                if ready(&logs) {
                    return logs;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected fake CLI observation before deadline")
    }
    async fn success(&self, body: &Value) -> Value {
        let response = self.post(body).send().await.unwrap();
        let status = response.status();
        let value: Value = response.json().await.unwrap();
        assert_eq!(status, 200, "{value}");
        value
    }
    async fn seed(&self) -> Value {
        let mut body = request(false);
        let answer = self.success(&body).await;
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":answer["content"]}),
            json!({"role":"user","content":"Again"}),
        ]);
        body
    }
}
#[tokio::test]
async fn waiting_same_key_does_not_take_global_permit() {
    let server = Server::start(
        json!({"fixture":fixture("a-text"),"eof":true,"exit_delay_ms":2000}),
        Some(text()),
        false,
        false,
    )
    .await;
    let seed = server.seed().await;
    let pending_request = server.post(&seed);
    let (entered, ready) = tokio::sync::oneshot::channel();
    let pending = tokio::spawn(async move {
        let mut future = Box::pin(pending_request.send());
        let _ = futures_util::poll!(&mut future);
        let _ = entered.send(());
        future.await
    });
    ready.await.unwrap();
    let response = tokio::time::timeout(
        Duration::from_millis(1200),
        reqwest::Client::new()
            .post(format!("{}/v1/messages", server.url))
            .json(&request(false))
            .header("x-polytoken-conversation", "other")
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(pending.await.unwrap().unwrap().status(), 200);
}

#[tokio::test]
async fn dropping_server_after_timeout_waits_for_child_reaping() {
    let server = Server::start(json!({"no_stdin":true}), None, false, false).await;
    let response = server.post(&request(false)).send().await.unwrap();
    assert_eq!(response.status(), 500);
    assert!(response.text().await.unwrap().contains("timed out"));
    let pid = server.logs()[0][0]["pid"].as_i64().unwrap() as i32;
    drop(server);
    // SAFETY: signal zero checks existence without sending a signal.
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        -1,
        "fake CLI {pid} survived teardown"
    );
}

#[tokio::test]
async fn blocked_stdin_still_times_out() {
    let server = Server::start(json!({"no_stdin":true}), None, false, false).await;
    let mut body = request(false);
    body["messages"][0]["content"] = json!("x".repeat(3 * 1024 * 1024));
    let reply = tokio::time::timeout(Duration::from_secs(6), server.post(&body).send())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.status(), 500);
    assert!(reply.text().await.unwrap().contains("timed out"));
}

#[tokio::test]
async fn response_ends_before_delayed_child_exit() {
    let server = Server::start(
        json!({"fixture":fixture("a-text"),"eof":true,"exit_delay_ms":1500}),
        None,
        false,
        false,
    )
    .await;
    let start = std::time::Instant::now();
    server.success(&request(false)).await;
    assert!(start.elapsed() < Duration::from_millis(1200));
    let logs = server.logs();
    assert!(!logs[0].iter().any(|v| v["exiting"] == true));
}

#[tokio::test]
async fn shell_spawn_matches_spec() {
    let server = Server::start(text(), None, false, false).await;
    let body = request(false);
    server.success(&body).await;
    let logs = server.logs();
    let log = &logs[0][0];
    let request = clod_core::request::parse(&serde_json::to_vec(&body).unwrap(), &[]).unwrap();
    let config = clod_core::spawn::Config::new(
        server
            .scenario
            .parent()
            .unwrap()
            .join("workdir")
            .to_str()
            .unwrap(),
    );
    let spec = clod_core::spawn::spec(&request, &clod_core::session::Plan::Fresh, &config);
    assert_eq!(log["argv"], json!(spec.args));
    for fd in log["inherited_fds"].as_array().unwrap() {
        let fd = fd.as_i64().unwrap() as i32;
        // SAFETY: F_GETFD only reads flags for this process's descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(
            flags >= 0 && flags & libc::FD_CLOEXEC == 0,
            "CLI inherited unexpected fd {fd}; not inherited from test runner"
        );
        eprintln!("CLI inherited upstream non-CLOEXEC descriptor {fd}");
    }
    assert_eq!(
        PathBuf::from(log["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        PathBuf::from(spec.working_directory)
            .canonicalize()
            .unwrap()
    );
    for (key, value) in spec.env_set {
        assert_eq!(log["env"][key], value);
    }
    for key in spec.env_remove {
        assert!(log["env"].get(key).is_none());
    }
    for key in [
        "CLOD_PRIVATE_TEST",
        "CLOD_API_KEY",
        "CLOD_WORKDIR",
        "ANTHROPIC_CUSTOM_SETTING",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ] {
        assert!(log["env"].get(key).is_none(), "{key}");
    }
    assert_eq!(log["env"]["NO_PROXY"], "localhost,127.0.0.1");
    assert_eq!(
        logs[0]
            .iter()
            .filter(|r| r["stdin"]["request"]["subtype"] == "interrupt")
            .count(),
        0
    );
}
#[tokio::test]
async fn shell_immediate_exit_buffered_result() {
    let server = Server::start(json!({"fixture":fixture("a-text")}), None, false, false).await;
    assert_eq!(
        server.success(&request(false)).await["stop_reason"],
        "end_turn"
    );
}
#[tokio::test]
async fn shell_stdin_eof_reaps() {
    let server = Server::start(text(), None, false, false).await;
    server.success(&request(false)).await;
    // A same-key follow-up cannot run until the first Done releases the lock.
    server.success(&request(false)).await;
    assert!(server.logs()[0].iter().any(|r| r["eof"] == true));
    assert!(server.logs()[0].iter().any(|r| r["exiting"] == true));
    let pid = server.logs()[0][0]["pid"].as_i64().unwrap() as i32;
    // SAFETY: signal zero probes existence without signalling the process.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
}
#[tokio::test]
async fn shell_spawn_failure_releases_lock() {
    let server = Server::start(text(), None, false, true).await;
    for _ in 0..2 {
        let response = server.post(&request(false)).send().await.unwrap();
        assert_eq!(response.status(), 500);
        assert_eq!(response.json::<Value>().await.unwrap()["type"], "error");
    }
}
async fn retry(script: Value, concurrent: bool) {
    let server = Server::start(text(), Some(script), false, false).await;
    let body = server.seed().await;
    if concurrent {
        let first = server.post(&body).send();
        let second = server.post(&body).send();
        let (a, b) = tokio::join!(first, second);
        assert_eq!(a.unwrap().json::<Value>().await.unwrap()["type"], "message");
        assert_eq!(b.unwrap().json::<Value>().await.unwrap()["type"], "message");
    } else {
        server.success(&body).await;
    }
    let logs = server
        .wait_logs(|logs| {
            logs.len() == if concurrent { 4 } else { 3 }
                && logs.iter().all(|log| {
                    log.iter().any(|r| r["eof"] == true)
                        || log[0]["argv"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("--resume"))
                })
        })
        .await;
    assert_eq!(logs.len(), if concurrent { 4 } else { 3 });
    assert_eq!(
        logs.iter()
            .filter(|log| log[0]["argv"]
                .as_array()
                .unwrap()
                .contains(&json!("--resume")))
            .count(),
        1
    );
    assert!(logs.iter().all(|log| log.iter().any(|r| r["eof"] == true)
        || log[0]["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--resume"))));
}
#[tokio::test]
async fn shell_stale_retry_single_lock() {
    retry(
        json!({"fixture":fixture("f-missing-session"),"eof":true,"delay_ms":100}),
        true,
    )
    .await;
}
#[tokio::test]
async fn shell_stderr_refusal_retries_fresh() {
    retry(
        json!({"refusal":"No conversation found with session ID: missing"}),
        false,
    )
    .await;
}
#[tokio::test]
async fn shell_late_stderr_refusal_retries_fresh() {
    retry(
        json!({"refusal":"No message found with message.uuid of: missing","close_stdout":true}),
        false,
    )
    .await;
}
#[tokio::test]
async fn shell_error_child_exits_on_eof() {
    let server = Server::start(
        json!({"fixture":fixture("f-missing-session"),"eof":true}),
        None,
        false,
        false,
    )
    .await;
    let response = server.post(&request(false)).send().await.unwrap();
    assert_eq!(response.status(), 500);
    let _ = response.text().await.unwrap();
    server
        .wait_logs(|logs| {
            logs.first()
                .is_some_and(|log| log.iter().any(|r| r["eof"] == true))
        })
        .await;
}
#[tokio::test]
async fn shell_auth_required() {
    let server = Server::start(text(), None, true, false).await;
    assert_eq!(
        server.post(&request(false)).send().await.unwrap().status(),
        401
    );
    for (header, key) in [("x-api-key", "secret"), ("authorization", "bEaReR secret")] {
        assert_eq!(
            server
                .post(&request(false))
                .header(header, key)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
}
#[tokio::test]
async fn shell_same_key_serialized() {
    let mut script = text();
    script["delay_ms"] = json!(150);
    let server = Server::start(script, None, false, false).await;
    let start = std::time::Instant::now();
    let body = request(false);
    let (a, b) = tokio::join!(server.success(&body), server.success(&body));
    assert_eq!(a["type"], "message");
    assert_eq!(b["type"], "message");
    assert!(start.elapsed() >= Duration::from_millis(300));
}
fn sse(text: &str) -> Vec<Value> {
    text.split("\n\n")
        .filter(|s| !s.is_empty())
        .map(|event| {
            assert!(event.starts_with("event: "));
            serde_json::from_str(
                event
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap(),
            )
            .unwrap()
        })
        .collect()
}
#[tokio::test]
async fn shell_streaming_text_and_tool() {
    for (name, reason) in [("a-text", "end_turn"), ("b-tool", "tool_use")] {
        let server = Server::start(
            json!({"fixture":fixture(name),"eof":true}),
            None,
            false,
            false,
        )
        .await;
        let response = server.post(&request(true)).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let events = sse(&response.text().await.unwrap());
        assert_eq!(events.last().unwrap()["type"], "message_stop");
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "message_delta")
                .count(),
            1
        );
        assert!(events.iter().any(|e| e["delta"]["stop_reason"] == reason));
        if reason == "tool_use" {
            assert!(events
                .iter()
                .any(|e| e["content_block"]["name"] == "lookup"));
        }
    }
}
#[tokio::test]
async fn shell_nonstreaming() {
    let server = Server::start(text(), None, false, false).await;
    let value = server.success(&request(false)).await;
    assert_eq!(value["content"][0]["text"], "OK");
    assert_eq!(value["type"], "message");
}
#[tokio::test]
async fn shell_disconnect_kills() {
    // Emit content without a result and ignore stdin EOF, requiring group kill.
    let dir = tempfile::tempdir().unwrap();
    let partial = dir.path().join("partial.ndjson");
    let lines = fs::read_to_string(fixture("a-text"))
        .unwrap()
        .lines()
        .filter(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            value["line"]["type"] != "result"
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&partial, lines).unwrap();
    let server = Server::start(json!({"fixture":partial,"hang":true}), None, false, false).await;
    let response = server.post(&request(true)).send().await.unwrap();
    let mut stream = response.bytes_stream();
    assert!(stream.next().await.is_some());
    let pid = server.logs()[0][0]["pid"].as_i64().unwrap() as i32;
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            // SAFETY: signal zero only probes whether the process exists.
            if unsafe { libc::kill(pid, 0) } == -1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The timeout above bounds the process-exit observation. A second wall-clock
    // check here can fail solely because the task is rescheduled at the deadline.
}

/// A question call whose declared-array argument arrives as a JSON-encoded
/// string, streamed in two fragments like a real CLI transcript.
fn question_call_fixture(input: Value, session: &str) -> Vec<Value> {
    let text = input.to_string();
    let (head, tail) = text.split_at(text.len() / 2);
    vec![
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"m","content":[]}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_q1","name":"mcp__oc__ask_user_question","input":{}}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":head}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":tail}}}}),
        json!({"dir":"out","line":{"type":"assistant","uuid":"u-q1","session_id":session,"message":{"id":"msg","role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"toolu_q1","name":"mcp__oc__ask_user_question","input":input}]}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"content_block_stop","index":0}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"message_stop"}}}),
        json!({"dir":"out","line":{"type":"result","subtype":"success","is_error":false,"session_id":session,"usage":{}}}),
    ]
}
fn answer_fixture(session: &str) -> Vec<Value> {
    vec![
        json!({"dir":"out","line":{"type":"assistant","uuid":"u-a1","session_id":session,"message":{"id":"msg","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Red."}]}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{}}}}),
        json!({"dir":"out","line":{"type":"stream_event","event":{"type":"message_stop"}}}),
        json!({"dir":"out","line":{"type":"result","subtype":"success","is_error":false,"session_id":session,"usage":{}}}),
    ]
}
fn write_script(path: &std::path::Path, lines: &[Value]) {
    fs::write(
        path,
        lines
            .iter()
            .map(|line| line.to_string() + "\n")
            .collect::<String>(),
    )
    .unwrap();
}
fn question_request() -> Value {
    json!({"model":"m","max_tokens":64,"stream":false,
        "messages":[{"role":"user","content":"Favorite color?"}],
        "tools":[{"name":"ask_user_question","description":"ask","input_schema":{"type":"object","properties":{
            "questions":{"type":"array","items":{"type":"object"}}}}}]})
}
/// The client's follow-up: it echoes the tool call exactly as clod delivered
/// it, with a real answer for the same tool ID.
fn question_follow_up() -> Value {
    let mut body = question_request();
    body["messages"] = json!([
        {"role":"user","content":"Favorite color?"},
        {"role":"assistant","content":[{"type":"tool_use","id":"toolu_q1","name":"ask_user_question",
            "input":{"questions":[{"question":"Favorite color?","options":["Red","Blue"]}]}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_q1","content":"Red"}]},
    ]);
    body
}
#[tokio::test]
async fn shell_repaired_question_array_delivers_array_and_replays_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let question = dir.path().join("question.ndjson");
    let answer = dir.path().join("answer.ndjson");
    let encoded =
        json!({"questions": r#"[{"question":"Favorite color?","options":["Red","Blue"]}]"#});
    let decoded = json!({"questions": [{"question":"Favorite color?","options":["Red","Blue"]}]});
    write_script(&question, &question_call_fixture(encoded, "sess-q"));
    write_script(&answer, &answer_fixture("sess-q"));
    let server = Server::start(
        json!({"fixture": question, "eof": true}),
        None,
        false,
        false,
    )
    .await;
    let first = server.success(&question_request()).await;
    assert_eq!(first["stop_reason"], "tool_use");
    assert_eq!(first["content"][0]["name"], "ask_user_question");
    assert_eq!(
        first["content"][0]["input"], decoded,
        "the client receives the actual array"
    );
    // A repaired turn never checkpoints, so turn 2 replays fresh with the
    // corrected call and the real client result. Swap the fresh script the
    // next spawn will read.
    fs::write(
        &server.scenario,
        json!({"fresh": {"fixture": answer, "eof": true}, "resume": Value::Null}).to_string(),
    )
    .unwrap();
    let second = server.success(&question_follow_up()).await;
    assert_eq!(second["content"][0]["text"], "Red.");
    assert_eq!(second["stop_reason"], "end_turn");
    let logs = server.wait_logs(|logs| logs.len() == 2).await;
    assert!(
        !logs[1][0]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "--resume"),
        "a repaired turn replays fresh, not via native resume"
    );
    // Fresh replay renders the prior conversation as history text inside one
    // user stdin line, not as native tool_result blocks.
    let replay = logs[1]
        .iter()
        .filter_map(|record| {
            let line = &record["stdin"];
            (line["type"] == "user").then(|| {
                line["message"]["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>()
            })
        })
        .next()
        .unwrap();
    assert!(
        replay.contains(r#""input":{"questions":["#),
        "the fresh replay renders the repaired (decoded) call, got:\n{replay}"
    );
    assert_eq!(
        replay.matches(r#""tool_use_id":"toolu_q1""#).count(),
        1,
        "the real client result replays exactly once"
    );
    assert!(
        replay.contains("Red"),
        "the client result payload is replayed into the fresh session"
    );
}
#[tokio::test]
async fn shell_unchanged_question_array_resumes_normally() {
    let dir = tempfile::tempdir().unwrap();
    let question = dir.path().join("question.ndjson");
    let answer = dir.path().join("answer.ndjson");
    let typed = json!({"questions": [{"question":"Favorite color?","options":["Red","Blue"]}]});
    write_script(&question, &question_call_fixture(typed.clone(), "sess-q"));
    write_script(&answer, &answer_fixture("sess-q"));
    let server = Server::start(
        json!({"fixture": question, "eof": true}),
        Some(json!({"fixture": answer, "eof": true})),
        false,
        false,
    )
    .await;
    let first = server.success(&question_request()).await;
    assert_eq!(
        first["content"][0]["input"], typed,
        "an unchanged valid call is delivered unchanged"
    );
    let second = server.success(&question_follow_up()).await;
    assert_eq!(second["content"][0]["text"], "Red.");
    let logs = server.wait_logs(|logs| logs.len() == 2).await;
    assert!(
        logs[1][0]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "--resume"),
        "an unchanged valid call still resumes under existing conditions"
    );
}
