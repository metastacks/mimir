//! Deterministic local mock-HTTP-server tests for the structured-JSON Gemini /
//! Ollama LLM providers, `LlmRouter::with_fallback` graceful degradation,
//! rolling cold-horizon episode compaction, and normalized ADHD Context Reel
//! deduplication (`SPEC-04`, `REQ-BRN-06`, `REQ-BRN-07`).

use super::*;
use mimir_actions::{PolicyGate, RecordingActionExecutor};
use mimir_core::config::ActionsConfig;
use mimir_skills::SkillRegistry;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn make_brain_with(
    router: Arc<LlmRouter>,
    store: Option<MimirStore>,
) -> (SlidingWindowBrain, Arc<SpeechGuard>) {
    let bus = EventBus::default();
    let guard = Arc::new(SpeechGuard::default());
    let gate_store = store
        .clone()
        .unwrap_or_else(|| MimirStore::open_in_memory().unwrap());
    let reg = Arc::new(SkillRegistry::new());
    let gate = Arc::new(PolicyGate::new(
        ActionsConfig::default(),
        Arc::new(RecordingActionExecutor::default()),
        gate_store,
        bus.clone(),
    ));
    let runner = Arc::new(SkillRunner::new(
        reg,
        gate,
        Vec::new(),
        guard.clone(),
        bus.clone(),
    ));
    let mut brain = SlidingWindowBrain::new(
        BrainConfig::default(),
        router,
        runner,
        Vec::new(),
        guard.clone(),
        bus,
    );
    if let Some(store) = store {
        brain = brain.with_store(store);
    }
    (brain, guard)
}

fn heuristic_router() -> Arc<LlmRouter> {
    Arc::new(LlmRouter::new(
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    ))
}

/// A single HTTP request captured by the deterministic mock server.
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Deterministic local `tokio::net::TcpListener` mock HTTP server (zero network
/// egress) used to exercise the Gemini / Ollama provider wire contracts.
async fn spawn_mock_http(
    status_line: &'static str,
    response_body: String,
) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock listener addr");
    let recorded: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_for_task = recorded.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(s) => s,
                Err(_) => break,
            };
            let recorded = recorded_for_task.clone();
            let body = response_body.clone();
            let status = status_line;
            tokio::spawn(async move {
                let req = read_mock_request(&mut socket).await;
                recorded.lock().expect("mock recorder lock").push(req);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write mock response");
            });
        }
    });
    (format!("http://{addr}"), recorded)
}

/// Reads one full HTTP/1.1 request (request line, headers, Content-Length body).
async fn read_mock_request(socket: &mut TcpStream) -> RecordedRequest {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut chunk).await.expect("read request bytes");
        assert!(n > 0, "mock server: client closed connection early");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_block = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_block.lines();
    let request_line = lines.next().expect("request line").to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method").to_string();
    let path = parts.next().expect("path").to_string();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let content_length: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        let n = socket.read(&mut chunk).await.expect("read body bytes");
        assert!(n > 0, "mock server: client closed mid-body");
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    let body = serde_json::from_slice(&body_bytes).expect("valid JSON request body");
    RecordedRequest {
        method,
        path,
        headers,
        body,
    }
}

/// Deterministic scripted ambient-pass provider for brain-level tests.
struct ScriptedJsonProvider {
    scripts: Mutex<VecDeque<ScriptedAmbientPass>>,
    seen_prompts: Mutex<Vec<String>>,
}

struct ScriptedAmbientPass {
    topic: String,
    entities: Vec<String>,
}

impl ScriptedJsonProvider {
    fn new(scripts: Vec<ScriptedAmbientPass>) -> Arc<Self> {
        Arc::new(Self {
            scripts: Mutex::new(scripts.into_iter().collect()),
            seen_prompts: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl LlmProvider for ScriptedJsonProvider {
    fn id(&self) -> &str {
        "scripted-json"
    }

    fn is_available(&self) -> bool {
        true
    }

    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        self.seen_prompts
            .lock()
            .expect("script lock")
            .push(req.user_prompt.as_str().to_string());
        let script = self.scripts.lock().expect("script lock").pop_front().unwrap_or(
            ScriptedAmbientPass {
                topic: "Idle".to_string(),
                entities: Vec::new(),
            },
        );
        let json = serde_json::json!({
            "unchanged": false,
            "topic": script.topic,
            "entities": script.entities,
            "open_loops": Vec::<String>::new(),
        });
        Ok(LlmResponse {
            content: json.to_string(),
            model_id: "scripted-json".to_string(),
            input_tokens: 1,
            output_tokens: 1,
        })
    }
}

/// Provider that reports itself offline and records whether it was invoked.
struct OfflineProvider {
    called: AtomicBool,
}

#[async_trait]
impl LlmProvider for OfflineProvider {
    fn id(&self) -> &str {
        "offline"
    }

    fn is_available(&self) -> bool {
        false
    }

    async fn complete(&self, _req: &LlmRequest) -> Result<LlmResponse> {
        self.called.store(true, Ordering::Relaxed);
        anyhow::bail!("offline provider must never be invoked")
    }
}

#[tokio::test]
async fn gemini_provider_sends_structured_json_mode_and_parses_response() {
    let response_body = serde_json::json!({
        "candidates": [{
            "content": {
                "parts": [{
                    "text": "{\"unchanged\":false,\"topic\":\"Gemini mock topic\",\"entities\":[\"Panther Lake\"],\"open_loops\":[]}"
                }]
            }
        }],
        "usageMetadata": { "promptTokenCount": 42, "candidatesTokenCount": 7 }
    })
    .to_string();
    let (endpoint, recorded) = spawn_mock_http("200 OK", response_body).await;
    let provider = GeminiLlmProvider::with_endpoint(
        "gemini-mock",
        endpoint,
        Some("test-key-123".to_string()),
    );
    assert!(provider.is_available());

    let guard = SpeechGuard::default();
    let req = LlmRequest {
        tier: LlmTier::FastAmbient,
        system_prompt: "Return JSON".to_string(),
        user_prompt: guard.sanitize_outbound("Reviewing Panther Lake milestones"),
        expect_json: true,
        max_output_tokens: 200,
    };
    let resp = provider.complete(&req).await.unwrap();
    assert_eq!(resp.model_id, "gemini-mock");
    assert_eq!(resp.input_tokens, 42);
    assert_eq!(resp.output_tokens, 7);
    let parsed: serde_json::Value = serde_json::from_str(&resp.content).unwrap();
    assert_eq!(parsed["topic"].as_str(), Some("Gemini mock topic"));

    {
        let requests = recorded.lock().expect("recorder lock");
        assert_eq!(requests.len(), 1);
        let first = &requests[0];
        assert_eq!(first.method, "POST");
        assert_eq!(first.path, "/v1beta/models/gemini-mock:generateContent");
        assert_eq!(first.header("x-goog-api-key"), Some("test-key-123"));
        // Structured-JSON mode: responseMimeType is set only when expect_json (`REQ-BRN-07`).
        assert_eq!(
            first.body["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(first.body["generationConfig"]["maxOutputTokens"], 200);
        assert_eq!(
            first.body["systemInstruction"]["parts"][0]["text"],
            "Return JSON"
        );
        assert_eq!(
            first.body["contents"][0]["parts"][0]["text"],
            "Reviewing Panther Lake milestones"
        );
    }

    let plain_req = LlmRequest {
        tier: LlmTier::DeepAction,
        system_prompt: "Answer crisply".to_string(),
        user_prompt: guard.sanitize_outbound("Summarize the meeting"),
        expect_json: false,
        max_output_tokens: 350,
    };
    provider.complete(&plain_req).await.unwrap();
    let requests = recorded.lock().expect("recorder lock");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body["generationConfig"]
        .get("responseMimeType")
        .is_none());
    assert_eq!(requests[1].body["generationConfig"]["maxOutputTokens"], 350);
}

#[tokio::test]
async fn ollama_provider_sends_chat_json_format_and_stream_false() {
    let response_body = serde_json::json!({
        "message": {
            "role": "assistant",
            "content": "{\"unchanged\":false,\"topic\":\"Ollama mock topic\",\"entities\":[],\"open_loops\":[]}"
        },
        "prompt_eval_count": 33,
        "eval_count": 9
    })
    .to_string();
    let (endpoint, recorded) = spawn_mock_http("200 OK", response_body).await;
    let provider = OllamaLlmProvider::new(endpoint, "qwen2.5:3b");
    assert!(provider.is_available());

    let guard = SpeechGuard::default();
    let req = LlmRequest {
        tier: LlmTier::FastAmbient,
        system_prompt: "Return JSON".to_string(),
        user_prompt: guard.sanitize_outbound("Reviewing Ollama local inference"),
        expect_json: true,
        max_output_tokens: 200,
    };
    let resp = provider.complete(&req).await.unwrap();
    assert_eq!(resp.model_id, "qwen2.5:3b");
    assert_eq!(resp.input_tokens, 33);
    assert_eq!(resp.output_tokens, 9);
    let parsed: serde_json::Value = serde_json::from_str(&resp.content).unwrap();
    assert_eq!(parsed["topic"].as_str(), Some("Ollama mock topic"));

    {
        let requests = recorded.lock().expect("recorder lock");
        assert_eq!(requests.len(), 1);
        let first = &requests[0];
        assert_eq!(first.method, "POST");
        assert_eq!(first.path, "/api/chat");
        assert_eq!(first.body["model"], "qwen2.5:3b");
        // Non-streaming chat with native JSON output mode (`REQ-BRN-07`).
        assert!(!first.body["stream"].as_bool().expect("stream flag"));
        assert_eq!(first.body["format"], "json");
        assert_eq!(first.body["messages"][0]["role"], "system");
        assert_eq!(first.body["messages"][0]["content"], "Return JSON");
        assert_eq!(first.body["messages"][1]["role"], "user");
        assert_eq!(
            first.body["messages"][1]["content"],
            "Reviewing Ollama local inference"
        );
        assert_eq!(first.body["options"]["num_predict"], 200);
    }

    let plain_req = LlmRequest {
        tier: LlmTier::DeepAction,
        system_prompt: "Answer crisply".to_string(),
        user_prompt: guard.sanitize_outbound("Summarize the meeting"),
        expect_json: false,
        max_output_tokens: 350,
    };
    provider.complete(&plain_req).await.unwrap();
    let requests = recorded.lock().expect("recorder lock");
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body.get("format").is_none());
    assert!(!requests[1].body["stream"].as_bool().expect("stream flag"));
}

#[tokio::test]
async fn llm_router_with_fallback_degrades_failed_and_offline_providers() {
    let guard = SpeechGuard::default();
    let json_req = LlmRequest {
        tier: LlmTier::FastAmbient,
        system_prompt: "Return JSON".to_string(),
        user_prompt: guard.sanitize_outbound("Router fallback check"),
        expect_json: true,
        max_output_tokens: 64,
    };
    let mut deep_req = json_req.clone();
    deep_req.tier = LlmTier::DeepAction;

    // 1. Failed cloud call (HTTP 500 from the deterministic mock) degrades to the
    //    configured fallback instead of erroring — for BOTH routed tiers.
    let (endpoint, _recorded) =
        spawn_mock_http("500 Internal Server Error", "{\"error\":\"boom\"}".to_string()).await;
    let failing_cloud = Arc::new(GeminiLlmProvider::with_endpoint(
        "gemini-mock",
        endpoint,
        Some("test-key".to_string()),
    ));
    let router = LlmRouter::with_fallback(
        failing_cloud.clone(),
        failing_cloud,
        Arc::new(LocalHeuristicLlmProvider),
    );
    let resp = router.complete(&json_req).await.unwrap();
    assert_eq!(resp.model_id, "local-heuristic");
    let resp = router.complete(&deep_req).await.unwrap();
    assert_eq!(resp.model_id, "local-heuristic");
    assert_eq!(router.fallback_calls.load(Ordering::Relaxed), 2);

    // 2. Unavailable (offline) primary is skipped without any network attempt.
    let offline = Arc::new(OfflineProvider {
        called: AtomicBool::new(false),
    });
    let router = LlmRouter::with_fallback(
        offline.clone(),
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    );
    let resp = router.complete(&json_req).await.unwrap();
    assert_eq!(resp.model_id, "local-heuristic");
    assert!(!offline.called.load(Ordering::Relaxed));
    assert_eq!(router.fallback_calls.load(Ordering::Relaxed), 1);

    // 3. A healthy primary is used directly with zero fallback invocations.
    let ok_body = serde_json::json!({
        "message": { "role": "assistant", "content": "ok" },
        "prompt_eval_count": 5,
        "eval_count": 2
    })
    .to_string();
    let (endpoint, recorded) = spawn_mock_http("200 OK", ok_body).await;
    let router = LlmRouter::with_fallback(
        Arc::new(OllamaLlmProvider::new(endpoint, "qwen-mock")),
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    );
    let resp = router.complete(&json_req).await.unwrap();
    assert_eq!(resp.model_id, "qwen-mock");
    assert_eq!(router.fallback_calls.load(Ordering::Relaxed), 0);
    assert_eq!(recorded.lock().expect("recorder lock").len(), 1);
}

#[tokio::test]
async fn rolling_cold_horizon_compaction_persists_episodes_and_feeds_prompt_window() {
    let store = MimirStore::open_in_memory().unwrap();
    let scripted = ScriptedJsonProvider::new(
        ["Panther Lake compaction milestone"]
            .iter()
            .cycle()
            .take(8)
            .map(|topic| ScriptedAmbientPass {
                topic: topic.to_string(),
                entities: Vec::new(),
            })
            .collect::<Vec<_>>(),
    );
    // First scripted pass carries the entity that later episodes must inherit.
    {
        let mut scripts = scripted.scripts.lock().expect("script lock");
        scripts[0].entities = vec!["Panther Lake".to_string()];
    }
    let router = Arc::new(LlmRouter::with_fallback(
        scripted.clone(),
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    ));
    let (brain, guard) = make_brain_with(router, Some(store.clone()));
    let ctx = SituationalContext::default();

    // 30 utterances against max_hot_window_utterances = 25 -> 5 evictions.
    for i in 0..30 {
        let txt = guard.sanitize_outbound(&format!("Reviewing compaction milestone {i}"));
        brain
            .ingest_utterance(
                UtteranceId::new(),
                txt,
                false,
                AddressingClass::MeetingSpeech,
                20,
                &ctx,
                &[],
                1_000 + i * 1_000,
            )
            .await
            .unwrap();
    }

    // Every evicted batch was persisted as an episode, newest first.
    let episodes = store.recent_episodes(10).unwrap();
    assert!(
        episodes.len() >= 5,
        "expected >= 5 compacted episodes, got {}",
        episodes.len()
    );
    for ep in &episodes {
        assert!(!ep.summary.is_empty());
        assert!(ep.summary.contains("compaction"));
        assert!((1_000..=5_000).contains(&ep.started_at_ms));
        assert!(ep.ended_at_ms >= ep.started_at_ms);
        assert!(ep.entities.iter().any(|en| en == "Panther Lake"));
    }
    assert!(
        episodes[0].ended_at_ms >= episodes[episodes.len() - 1].ended_at_ms,
        "recent_episodes must be newest first"
    );

    // The in-memory rolling summary deque stays bounded...
    let summaries = brain.recent_episode_summaries();
    assert_eq!(summaries.len(), MAX_RECENT_EPISODE_SUMMARIES);
    assert!(summaries.iter().all(|s| s.as_str().contains("compaction")));

    // ...and recent episode summaries are injected into the ambient prompt window.
    brain.flush_ambient_batch(&ctx, &[], 40_000, true).await.unwrap();
    let seen = scripted.seen_prompts.lock().expect("script lock");
    let last_prompt = seen.last().expect("at least one scripted prompt");
    assert!(last_prompt.contains("[EPISODES]"));
    assert!(last_prompt.contains("compaction"));
}

#[test]
fn compact_evicted_digest_fallback_bounded_deque_and_prompt_injection() {
    let (brain, guard) = make_brain_with(heuristic_router(), None);
    let ctx = SituationalContext::default();
    let mut st = brain.state.lock().expect("brain lock");

    let evicted = vec![
        WindowUtterance {
            utterance_id: UtteranceId::new(),
            speaker_tag: "You[Meeting]".to_string(),
            text: guard.sanitize_outbound("Panther Lake launch deadlines"),
            timestamp_ms: 4_000,
            approx_tokens: 10,
        },
        WindowUtterance {
            utterance_id: UtteranceId::new(),
            speaker_tag: "You[Meeting]".to_string(),
            text: guard.sanitize_outbound("and budget checkpoints"),
            timestamp_ms: 9_000,
            approx_tokens: 10,
        },
    ];
    let episode = brain.compact_evicted(&mut st, evicted).expect("episode");
    assert_eq!(episode.started_at_ms, 4_000);
    assert_eq!(episode.ended_at_ms, 9_000);
    // No warm topic yet -> deterministic verbatim digest of the evicted span.
    assert!(episode.summary.as_str().to_lowercase().contains("panther lake"));
    assert!(episode.entities.iter().any(|e| e == "Panther"));

    // The summary deque is strictly bounded to MAX_RECENT_EPISODE_SUMMARIES.
    for i in 0..8 {
        let ev = vec![WindowUtterance {
            utterance_id: UtteranceId::new(),
            speaker_tag: "You".to_string(),
            text: guard.sanitize_outbound(&format!("Overflow digest {i}")),
            timestamp_ms: 10_000 + i * 1_000,
            approx_tokens: 6,
        }];
        brain.compact_evicted(&mut st, ev).expect("episode");
    }
    assert_eq!(
        st.recent_episode_summaries.len(),
        MAX_RECENT_EPISODE_SUMMARIES
    );
    let newest = st.recent_episode_summaries.back().expect("newest").as_str();
    assert!(newest.contains("Overflow digest 7"));

    // The prompt window carries recent episode summaries under [EPISODES]...
    let prompt = build_bounded_ambient_prompt(&st, &ctx, &[], 2_500);
    assert!(prompt.contains("[EPISODES]"));
    assert!(prompt.contains("Overflow digest 7"));
    // ...and the oldest evicted summary has rolled out of the bounded deque.
    assert!(!prompt.contains("budget checkpoints"));
}

#[tokio::test]
async fn normalized_reel_dedup_blocks_case_and_whitespace_topic_spam() {
    let (brain, guard) = make_brain_with(heuristic_router(), None);
    let ctx = SituationalContext::default();

    let t1 = guard.sanitize_outbound("Planning the Panther Lake launch");
    brain
        .ingest_utterance(
            UtteranceId::new(),
            t1,
            false,
            AddressingClass::MeetingSpeech,
            20,
            &ctx,
            &[],
            1_000,
        )
        .await
        .unwrap();
    brain.flush_ambient_batch(&ctx, &[], 2_000, true).await.unwrap();
    let reel1 = brain.current_adhd_reel();
    assert_eq!(reel1.revision, 1);
    assert!(reel1.right_now.contains("Panther Lake"));

    // The same topic differing only in case/whitespace must NOT bump the reel.
    let t2 = guard.sanitize_outbound("planning   the PANTHER lake launch");
    brain
        .ingest_utterance(
            UtteranceId::new(),
            t2,
            false,
            AddressingClass::MeetingSpeech,
            20,
            &ctx,
            &[],
            20_000,
        )
        .await
        .unwrap();
    brain.flush_ambient_batch(&ctx, &[], 21_000, true).await.unwrap();
    assert_eq!(brain.current_adhd_reel().revision, 1);

    // A materially different topic still transitions cleanly.
    let t3 = guard.sanitize_outbound("Switching to Q3 OpenShift cluster sizing");
    brain
        .ingest_utterance(
            UtteranceId::new(),
            t3,
            false,
            AddressingClass::MeetingSpeech,
            20,
            &ctx,
            &[],
            40_000,
        )
        .await
        .unwrap();
    brain.flush_ambient_batch(&ctx, &[], 41_000, true).await.unwrap();
    let reel3 = brain.current_adhd_reel();
    assert_eq!(reel3.revision, 2);
    assert!(reel3.right_now.contains("OpenShift"));
    assert_eq!(reel3.where_we_came_from, reel1.right_now);
}

#[tokio::test]
async fn normalized_entity_dedup_keeps_warm_window_clean() {
    let scripted = ScriptedJsonProvider::new(vec![
        ScriptedAmbientPass {
            topic: "Panther Lake sizing".to_string(),
            entities: vec!["Panther Lake".to_string()],
        },
        ScriptedAmbientPass {
            topic: "Panther Lake sizing".to_string(),
            entities: vec!["panther lake".to_string(), "Q3 Budget".to_string()],
        },
    ]);
    let router = Arc::new(LlmRouter::with_fallback(
        scripted,
        Arc::new(LocalHeuristicLlmProvider),
        Arc::new(LocalHeuristicLlmProvider),
    ));
    let (brain, guard) = make_brain_with(router, None);
    let ctx = SituationalContext::default();

    let t1 = guard.sanitize_outbound("Panther Lake sizing discussion");
    brain
        .ingest_utterance(
            UtteranceId::new(),
            t1,
            false,
            AddressingClass::MeetingSpeech,
            20,
            &ctx,
            &[],
            1_000,
        )
        .await
        .unwrap();
    brain.flush_ambient_batch(&ctx, &[], 2_000, true).await.unwrap();

    let t2 = guard.sanitize_outbound("More sizing talk");
    brain
        .ingest_utterance(
            UtteranceId::new(),
            t2,
            false,
            AddressingClass::MeetingSpeech,
            20,
            &ctx,
            &[],
            20_000,
        )
        .await
        .unwrap();
    brain.flush_ambient_batch(&ctx, &[], 21_000, true).await.unwrap();

    let warm = brain.warm_window_snapshot();
    assert!(warm.active_entities.iter().any(|e| e == "Panther Lake"));
    assert!(warm.active_entities.iter().any(|e| e == "Q3 Budget"));
    assert_eq!(
        warm.active_entities
            .iter()
            .filter(|e| e.eq_ignore_ascii_case("panther lake"))
            .count(),
        1
    );
}
