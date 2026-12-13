use super::*;
use echidna::provider_composition::ProviderComposition;

fn configure(base_url: &str, mapping: &str) -> ProviderComposition {
    let directory = support::TemporaryDirectory::new("chat-wire");
    let path = directory.path().join("provider.toml");
    let config = include_str!("../../examples/provider.toml")
        .replace("https://responses.example.invalid/v1", base_url)
        .replace(
            "wire_api = \"responses\"",
            "wire_api = \"chat_completions\"",
        )
        .replace("usage_reporting = true", mapping);
    fs::write(&path, config).unwrap();
    ProviderComposition::load(path, FakeCredentialSource::value(Some(FIXTURE_SECRET))).unwrap()
}

#[tokio::test]
async fn only_complete_samples_reach_the_model_port() {
    for (partial, expected) in [
        (
            r#"{"choices":[{"index":0,"delta":{"content":"cut"},"finish_reason":"length"}]}"#,
            "length",
        ),
        (
            r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#,
            "finish_reason",
        ),
        (
            r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
            "Usage",
        ),
        (
            r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"completion_tokens_details":{"reasoning_tokens":3}}}"#,
            "exceeds",
        ),
        (r#"{"object":"response.created","choices":[]}"#, "chunk"),
        (
            r#"{"error":{"code":429,"message":"fixture limit"}}"#,
            "fixture limit",
        ),
        (
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"notes","arguments":"{"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#,
            "not valid JSON",
        ),
    ] {
        let (base, _, server) =
            spawn_sse_server(200, &format!("data: {partial}\n\ndata: [DONE]\n\n")).await;
        let composition = configure(&base, "usage_reporting = true");
        let result = ModelStreamingService::new(composition.primary_provider())
            .consume(
                full(fixture_input(ModelRequestRequirements {
                    usage_reporting: true,
                    ..Default::default()
                })),
                ModelStreamCancellation::new(),
            )
            .await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{expected}: {error}");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn declared_limits_and_json_output_do_not_require_a_usage_extension() {
    let events = r#"data: {"choices":[{"index":0,"delta":{"content":"{\"ok\":true}"},"finish_reason":"stop"}]}

data: [DONE]

"#;
    let (base, captured, server) = spawn_sse_server(200, events).await;
    let composition = configure(
        &base,
        "usage_reporting = false\nreasoning_effort = \"high\"\nmax_output_tokens = 1024",
    );
    let input = fixture_input(ModelRequestRequirements {
        structured_output: true,
        reasoning_effort: Some(ReasoningEffort::High),
        max_output_tokens: Some(512),
        ..Default::default()
    });
    let result = ModelStreamingService::new(composition.primary_provider())
        .consume(full(input), ModelStreamCancellation::new())
        .await
        .unwrap();
    assert!(matches!(result, ModelStreamOutcome::Completed { .. }));
    server.await.unwrap();
    let wire: Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
    assert_eq!(wire["response_format"], json!({"type":"json_object"}));
    assert_eq!(wire["max_tokens"], 512);
    assert_eq!(wire["reasoning_effort"], "high");
    assert!(wire.get("stream_options").is_none());
}

#[tokio::test]
async fn missing_done_does_not_dispatch_a_partial_call() {
    let event = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call\",\"function\":{\"name\":\"notes\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";
    let (base, _, server) = spawn_sse_server(200, event).await;
    let composition = configure(&base, "usage_reporting = true");
    let result = ModelStreamingService::new(composition.primary_provider())
        .consume(
            full(fixture_input(Default::default())),
            ModelStreamCancellation::new(),
        )
        .await;
    assert!(matches!(
        result,
        Err(ModelStreamingError::Provider(
            ModelProviderError::ResponseInterrupted { .. }
        ))
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn chunked_calls_and_final_usage_round_trip_as_full_messages() {
    let body = r#"data: {"id":"chat1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"check notes"}}]}

data: {"id":"chat1","choices":[{"index":0,"delta":{"content":"Reading…","tool_calls":[{"index":0,"id":"alpha","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}

data: {"id":"chat1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"notes.txt\"}"}}]},"finish_reason":"tool_calls"}],"usage":null}

data: {"id":"chat1","choices":[],"usage":{"prompt_tokens":15,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":6},"completion_tokens_details":{"reasoning_tokens":2}}}

data: [DONE]

"#;
    let (base, captured, server) = spawn_sse_server(200, body).await;
    let composition = configure(&base, "usage_reporting = true");
    assert_eq!(
        composition.primary_request_adapter_version().as_str(),
        "chat-completions-http-sse-v1"
    );
    let read = ToolRegistry::for_project(env!("CARGO_MANIFEST_DIR"))
        .specs()
        .into_iter()
        .find(|spec| spec.name.as_str() == "read_file")
        .unwrap();
    let input = ModelInputIR::current(
        "Answer briefly.",
        vec![ContentItem::user_text("Read notes.")],
        ModelRequestRequirements {
            usage_reporting: true,
            ..Default::default()
        },
    )
    .with_tool_specs(vec![read.clone()]);
    let result = ModelStreamingService::new(composition.primary_provider())
        .consume(full(input.clone()), ModelStreamCancellation::new())
        .await
        .unwrap();
    server.await.unwrap();
    let request = captured.await.unwrap();
    assert_eq!(request.request_line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(request.headers["authorization"], "Bearer fixture-secret");
    let wire: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(
        wire["messages"],
        json!([{"role":"system","content":"Answer briefly."},{"role":"user","content":"Read notes."}])
    );
    assert_eq!(
        wire["tools"][0]["function"]["parameters"],
        read.input_schema
    );
    assert_eq!(wire["tools"][0]["function"]["name"], "read_file");
    assert_eq!(wire["stream_options"]["include_usage"], true);
    assert_eq!(wire["stream"], true);
    assert!(wire.get("input").is_none());
    let call = ToolCall::new(
        ToolCallId::new("alpha"),
        ToolName::new("read_file"),
        json!({"path":"notes.txt"}),
    );
    assert_eq!(
        result,
        ModelStreamOutcome::Completed {
            events: vec![
                ModelEvent::ReasoningDelta {
                    text: "check notes".into()
                },
                ModelEvent::TextDelta {
                    text: "Reading…".into()
                },
                ModelEvent::ReasoningItem {
                    text: "check notes".into()
                },
                ModelEvent::ToolCall { call: call.clone() },
                ModelEvent::Usage {
                    usage: ModelUsage {
                        input_tokens: 15,
                        output_tokens: 8,
                        cached_input_tokens: Some(6),
                        reasoning_output_tokens: Some(2)
                    }
                }
            ],
            completion: ModelResponseCompletion::without_response_id(),
        }
    );
    let body = r#"data: {"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":22,"completion_tokens":3}}

data: [DONE]

"#;
    let (base, captured, server) = spawn_sse_server(200, body).await;
    let composition = configure(&base, "usage_reporting = true");
    let mut input = input;
    let result = ToolResult {
        call_id: call.call_id.clone(),
        tool_name: call.name.clone(),
        status: ToolResultStatus::Succeeded,
        output: json!({"content":"ok"}),
    };
    input.content_items.extend([
        ContentItem::assistant_text("Reading…"),
        ContentItem::Reasoning {
            text: "check notes".into(),
        },
        ContentItem::ToolCall { call },
        ContentItem::ToolResult { result },
    ]);
    let sample = ModelStreamingService::new(composition.primary_provider())
        .consume(full(input), ModelStreamCancellation::new())
        .await
        .unwrap();
    assert!(
        matches!(sample,ModelStreamOutcome::Completed{events,..} if matches!(events.as_slice(), [ModelEvent::TextDelta{..},ModelEvent::Usage{usage}] if usage.output_tokens==3 && usage.cached_input_tokens.is_none()))
    );
    server.await.unwrap();
    let wire: Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
    assert_eq!(
        wire["messages"][2],
        json!({"role":"assistant","content":"Reading…","reasoning_content":"check notes","tool_calls":[{"id":"alpha","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"notes.txt\"}"}}]})
    );
    assert_eq!(wire["messages"][3]["role"], "tool");
    assert_eq!(wire["messages"][3]["tool_call_id"], "alpha");
    assert_eq!(
        serde_json::from_str::<Value>(wire["messages"][3]["content"].as_str().unwrap()).unwrap()["output"]
            ["content"],
        "ok"
    );
}
