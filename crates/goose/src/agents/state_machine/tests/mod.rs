use anyhow::Result;

use self::calculator_extension::{value, ADD};
use self::pipeline::MessageKind::{Agent, Error, ToolCall};
use self::pipeline::{test_pipeline, MAX_TURNS};
use crate::agents::state_machine::ops_retry::NUDGED;
use crate::agents::state_machine::Emitter;
use crate::session::extension_data::{EnabledExtensionsState, ExtensionData, ExtensionState};
use oi_kit_agent::max_turns::MAX_TURNS_MESSAGE;

mod agent_reply;
mod calculator_extension;
mod cancellation;
mod compaction_lifecycle;
mod context_relevance;
mod dummy_api;
mod forwarded_steer;
pub(super) mod hooks_lifecycle;
mod pipeline;
mod prompt_skill_lifecycle;
mod provider_lifecycle;
mod recipe_scheduling_lifecycle;
mod reconstruction_isolation_lifecycle;
mod steering_lifecycle;
mod tool_lifecycle;

async fn capture_state_machine_trace_fields(
    capture_setting: Option<&'static str>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    use goose_test_support::otel::clear_otel_env;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use tracing_futures::Instrument;

    use crate::agents::gen_ai_telemetry::{
        test_support::SpanFieldCapture, CAPTURE_MESSAGE_CONTENT_ENV,
    };
    use crate::conversation::message::Message;

    let _env = match capture_setting {
        Some(value) => clear_otel_env(&[(CAPTURE_MESSAGE_CONTENT_ENV, value)]),
        None => clear_otel_env(&[]),
    };
    let capture = SpanFieldCapture::new("state_machine_security_trace");
    let _subscriber = capture.clone().set_default();
    let (pipeline, api) = test_pipeline().await?;
    api.on("input-super-secret-token")
        .reply("output-super-secret-token");
    pipeline
        .session_manager
        .add_message(
            &pipeline.session_id,
            &Message::user().with_text("input-super-secret-token"),
        )
        .await?;

    let cancel = CancellationToken::new();
    let machine = pipeline.machine(cancel.clone()).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let emit = Emitter::new(tx, cancel);
    let span = tracing::info_span!(
        "state_machine_security_trace",
        trace_input = tracing::field::Empty,
        trace_output = tracing::field::Empty,
        gen_ai.agent.name = tracing::field::Empty,
        gen_ai.output.messages = tracing::field::Empty,
    );
    super::session::run(
        &machine,
        pipeline.session_manager.as_ref(),
        &crate::hooks::HookManager::default(),
        &Default::default(),
        &pipeline.session_id,
        &emit,
    )
    .instrument(span)
    .await?;

    Ok(capture.fields())
}

#[tokio::test]
async fn state_machine_trace_omits_content_without_capture() -> Result<()> {
    for capture_setting in [None, Some("false")] {
        let fields = capture_state_machine_trace_fields(capture_setting).await?;
        let recorded = serde_json::to_string(&fields)?;
        assert!(!recorded.contains("super-secret-token"));
        assert!(!fields.contains_key("trace_input"));
        assert!(!fields.contains_key("trace_output"));
        assert!(!fields.contains_key("gen_ai.output.messages"));
        assert_eq!(fields["gen_ai.agent.name"], "goose");
    }
    Ok(())
}

#[tokio::test]
async fn state_machine_trace_retains_content_with_capture() -> Result<()> {
    let fields = capture_state_machine_trace_fields(Some("true")).await?;
    assert_eq!(fields["trace_input"], "input-super-secret-token");
    assert_eq!(fields["trace_output"], "output-super-secret-token");
    assert!(fields["gen_ai.output.messages"]
        .as_str()
        .unwrap()
        .contains("output-super-secret-token"));
    Ok(())
}

async fn capture_tool_span_fields(
    capture_setting: Option<&'static str>,
) -> Result<(serde_json::Map<String, serde_json::Value>, String)> {
    use crate::agents::gen_ai_telemetry::{
        test_support::SpanFieldCapture, CAPTURE_MESSAGE_CONTENT_ENV,
    };
    use goose_test_support::otel::clear_otel_env;

    let _env = match capture_setting {
        Some(value) => clear_otel_env(&[(CAPTURE_MESSAGE_CONTENT_ENV, value)]),
        None => clear_otel_env(&[]),
    };
    let capture = SpanFieldCapture::new("execute_tool");
    let _subscriber = capture.clone().set_default();
    let (pipeline, api) = test_pipeline().await?;
    api.on("add the secret").calls([(
        "call-secret",
        ADD,
        serde_json::json!({ "value": 1, "note": "tool-input-super-secret-token" }),
    )]);
    api.on("result: 1").reply("done");

    pipeline.run(["add the secret"]).await?;
    Ok((capture.fields(), pipeline.session_id.clone()))
}

#[tokio::test]
async fn tool_span_records_gen_ai_attributes_and_gates_arguments() -> Result<()> {
    for capture_setting in [None, Some("false")] {
        let (fields, session_id) = capture_tool_span_fields(capture_setting).await?;
        assert!(!serde_json::to_string(&fields)?.contains("tool-input-super-secret-token"));
        assert_eq!(fields["gen_ai.operation.name"], "execute_tool");
        assert_eq!(fields["gen_ai.tool.name"], ADD);
        assert_eq!(fields["gen_ai.tool.call.id"], "call-secret");
        assert_eq!(fields["gen_ai.conversation.id"], session_id.as_str());
    }

    let (fields, _) = capture_tool_span_fields(Some("true")).await?;
    let arguments: serde_json::Value =
        serde_json::from_str(fields["gen_ai.tool.call.arguments"].as_str().unwrap())?;
    assert_eq!(arguments["note"], "tool-input-super-secret-token");
    Ok(())
}

#[tokio::test]
async fn bang_shell_requests_the_shell_tool() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;

    let result = pipeline.run(["!echo hello"]).await?;
    result.assert_message(1, ToolCall, r#"shell({"command":"echo hello"})"#);
    assert_eq!(api.call_count(), 0);

    Ok(())
}

#[tokio::test]
async fn doctor_refuses_without_developer_before_inference() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    let mut extension_data = ExtensionData::default();
    EnabledExtensionsState::new(Vec::new()).to_extension_data(&mut extension_data)?;
    pipeline
        .session_manager
        .update(&pipeline.session_id)
        .extension_data(extension_data)
        .apply()
        .await?;

    let result = pipeline.run(["/doctor"]).await?;

    result.assert_message(
        -1,
        Agent,
        crate::doctor::DEVELOPER_EXTENSION_REQUIRED_MESSAGE,
    );
    assert_eq!(api.call_count(), 0);

    Ok(())
}

#[tokio::test]
async fn max_turns_counts_inference_calls_and_injects_budget() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("keep going").call(ADD, value(1));

    let result = pipeline.run(["keep going"]).await?;
    let calls = api.calls();
    assert_eq!(calls.len(), MAX_TURNS as usize);
    assert_eq!(pipeline.calculator_total(), MAX_TURNS as i64);

    let first_budgeted_call = MAX_TURNS.div_ceil(2) as usize;
    assert!(!calls[first_budgeted_call - 1].input_contains("<turn-budget>"));
    assert!(calls[first_budgeted_call].input_contains("<turn-budget>"));
    result.assert_message(-1, Error, MAX_TURNS_MESSAGE);
    result.assert_emitted_message_matches_persisted(MAX_TURNS_MESSAGE);
    assert_eq!(
        result.conversation().last().unwrap().error_kind(),
        Some(crate::conversation::message::MessageErrorKind::ResourceExhausted)
    );

    Ok(())
}

#[tokio::test]
async fn suggest_only_effort_records_the_pick_but_keeps_the_chat_effort() -> Result<()> {
    use std::sync::Arc;

    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::thinking::ThinkingEffort;
    use oi_kit_providers::typesafe::TypeSafeProvider;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agents::state_machine::AutoEffortOperation;

    let jev = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "jev-latest",
            "answers": {
                "effort": {
                    "type": "choice",
                    "choice": "off",
                    "confidence": 0.9,
                    "probabilities": {"off": 0.9}
                }
            },
            "usage": {"input_tokens": 12, "output_tokens": 3}
        })))
        .expect(1)
        .mount(&jev)
        .await;
    let decision_provider = TypeSafeProvider::new(ApiClient::new_with_tls(
        jev.uri(),
        AuthMethod::BearerToken("test-key".to_string()),
        None,
    )?);

    let (pipeline, api) = test_pipeline().await?;
    let pipeline = pipeline
        .with_model_config(
            ModelConfig::new("session-model").with_thinking_effort(ThinkingEffort::High),
        )
        .await
        .record_model_configs()
        .with_auto_effort(Arc::new(
            AutoEffortOperation::new(
                Arc::new(decision_provider),
                "test-effort-model".to_string(),
                vec![ThinkingEffort::Off, ThinkingEffort::High],
            )
            .with_suggest_only(true),
        ));
    api.on("hello").reply("hi there!");

    let result = pipeline.run(["hello"]).await?;

    assert_eq!(
        pipeline.recorded_efforts(),
        vec![Some(ThinkingEffort::High)],
        "a suggestion never changes the effort"
    );
    let decision = result
        .conversation()
        .messages()
        .iter()
        .find_map(|message| message.metadata.operation_note("auto_effort", "decision"))
        .cloned()
        .expect("the suggestion should be recorded");
    assert_eq!(decision["effort"], "off");
    assert_eq!(decision["suggested_only"], true);
    Ok(())
}

#[tokio::test]
async fn auto_effort_is_scoped_to_each_turn_and_reused_across_inferences() -> Result<()> {
    use std::sync::Arc;

    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::thinking::{ThinkingEffort, ThinkingEffortSupport};
    use oi_kit_providers::typesafe::TypeSafeProvider;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agents::services::available_auto_efforts;
    use crate::agents::state_machine::AutoEffortOperation;

    let (pipeline, api) = test_pipeline().await?;
    let skill_dir = pipeline
        .working_dir()
        .join(".agents/skills/auto-effort-review");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: auto-effort-review\ndescription: Review helper\n---\nReview the expanded request carefully.\n",
    )?;
    let skill = crate::skills::list_installed_skills(Some(pipeline.working_dir()))
        .into_iter()
        .find(|skill| skill.name == "auto-effort-review")
        .expect("project skill should be installed");
    let expanded_skill_prompt = oi_kit_agent::skills::loaded_skill_context(&skill, &skill.content);

    let jev = MockServer::start().await;
    for (request, effort) in [
        ("add one", "high"),
        (expanded_skill_prompt.as_str(), "high"),
        ("hello", "off"),
    ] {
        let probabilities = std::collections::HashMap::from([(effort, 0.9)]);
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "test-effort-model",
                "state": request
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": "jev-latest",
                "answers": {
                    "effort": {
                        "type": "choice",
                        "choice": effort,
                        "confidence": 0.9,
                        "probabilities": probabilities
                    }
                },
                "usage": {"input_tokens": 12, "output_tokens": 3}
            })))
            .expect(1)
            .mount(&jev)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_partial_json(json!({
            "model": "test-effort-model",
            "state": "fallback"
        })))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&jev)
        .await;

    let decision_provider = TypeSafeProvider::new(ApiClient::new_with_tls(
        jev.uri(),
        AuthMethod::BearerToken("test-key".to_string()),
        None,
    )?);
    let efforts = vec![ThinkingEffort::Off, ThinkingEffort::High];
    assert_eq!(
        available_auto_efforts(
            "openai",
            &ModelConfig::new("gpt-5-pro"),
            ThinkingEffortSupport::Unspecified,
            false,
        ),
        vec![ThinkingEffort::High]
    );
    assert_eq!(
        available_auto_efforts(
            "anthropic",
            &ModelConfig::new("claude-opus-5-5").with_canonical_limits("anthropic"),
            ThinkingEffortSupport::Unspecified,
            false,
        ),
        vec![
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Max,
        ]
    );
    let agent_efforts =
        ThinkingEffortSupport::Options(oi_kit_providers::thinking::ThinkingEffortCapability {
            option_id: "effort".to_string(),
            values: ["default", "low", "medium", "high", "xhigh"]
                .into_iter()
                .map(|value| oi_kit_providers::thinking::ThinkingEffortOption {
                    value: value.to_string(),
                    label: value.to_string(),
                })
                .collect(),
            current: Some("high".to_string()),
        });
    assert!(available_auto_efforts(
        "claude-acp",
        &ModelConfig::new("current"),
        agent_efforts.clone(),
        false,
    )
    .is_empty());
    // With the ACP switch on, offer what maps onto the agent's selector, never `off`.
    assert_eq!(
        available_auto_efforts(
            "claude-acp",
            &ModelConfig::new("current"),
            agent_efforts,
            true
        ),
        vec![
            ThinkingEffort::Low,
            ThinkingEffort::Medium,
            ThinkingEffort::High,
            ThinkingEffort::Max,
        ]
    );
    for (provider, model) in [
        ("snowflake", "openai-gpt-5"),
        ("snowflake", "claude-sonnet-4-5"),
        ("zhipu", "glm-5.3"),
        ("ollama", "qwen3"),
    ] {
        assert!(available_auto_efforts(
            provider,
            &ModelConfig::new(model),
            ThinkingEffortSupport::Unspecified,
            false,
        )
        .is_empty());
    }
    let pipeline = pipeline
        .with_model_config(
            ModelConfig::new(oi_kit_providers::openai::OPEN_AI_DEFAULT_MODEL)
                .with_canonical_limits("openai")
                .with_thinking_effort(ThinkingEffort::Low),
        )
        .await
        .record_model_configs()
        .with_auto_effort(Arc::new(AutoEffortOperation::new(
            Arc::new(decision_provider),
            "test-effort-model".to_string(),
            efforts,
        )));
    api.on("add one").call(ADD, value(1));
    api.on("result: 1").reply("The total is 1");
    api.on("Review the expanded request carefully")
        .reply("reviewed");
    api.on("hello").reply("hi there!");
    api.on("fallback").reply("using configured effort");

    let result = pipeline
        .run(["add one", "/auto-effort-review", "hello", "fallback"])
        .await?;

    let requests = jev
        .received_requests()
        .await
        .expect("requests should be recorded");
    assert_eq!(requests.len(), 4);
    for request in requests {
        let body: serde_json::Value = serde_json::from_slice(&request.body)?;
        let criteria = body["questions"]["effort"]["criteria"]
            .as_object()
            .expect("effort criteria should be an object");
        assert_eq!(criteria.len(), 2);
        assert!(criteria.contains_key("off"));
        assert!(criteria.contains_key("high"));
    }

    let conversation = result.conversation();
    let events: Vec<_> = conversation
        .messages()
        .iter()
        .filter(|message| message.is_turn_context())
        .collect();
    assert_eq!(
        events.len(),
        4,
        "one turn-context event per turn; the turn's second inference reuses it"
    );
    assert!(events.iter().all(|event| !event.is_user_visible()));
    assert!(api
        .calls()
        .iter()
        .all(|call| call.input_contains("<turn-context>")));
    assert_eq!(
        pipeline.recorded_efforts(),
        vec![
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::Off),
            Some(ThinkingEffort::Low),
        ]
    );

    let decisions: Vec<_> = conversation
        .messages()
        .iter()
        .filter_map(|message| message.metadata.operation_note("auto_effort", "decision"))
        .collect();
    assert_eq!(decisions.len(), 4);
    assert_eq!(decisions[0]["effort"], "high");
    assert_eq!(decisions[0]["probabilities"]["high"], 0.9);
    assert_eq!(decisions[1]["effort"], "high");
    assert_eq!(decisions[2]["effort"], "off");
    assert!(decisions[3]["effort"].is_null());

    let logged_messages: Vec<_> = conversation
        .messages()
        .iter()
        .filter(|message| !message.metadata.operation_logs.is_empty())
        .collect();
    assert_eq!(logged_messages.len(), 3);
    assert_eq!(
        logged_messages[0].metadata.operation_logs,
        ["ops_auto_effort: thinking high"]
    );
    assert_eq!(
        logged_messages[1].metadata.operation_logs,
        ["ops_auto_effort: thinking high"]
    );
    assert_eq!(
        logged_messages[2].metadata.operation_logs,
        ["ops_auto_effort: thinking off"]
    );
    assert!(logged_messages[0].is_tool_call());
    assert_eq!(logged_messages[1].as_concat_text(), "reviewed");
    assert_eq!(logged_messages[2].as_concat_text(), "hi there!");
    assert_eq!(
        result
            .session
            .model_config
            .as_ref()
            .and_then(|config| config.thinking_effort()),
        Some(ThinkingEffort::Low)
    );

    Ok(())
}

#[tokio::test]
async fn suggest_only_routing_records_the_pick_but_keeps_the_session_model() -> Result<()> {
    use std::sync::Arc;

    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::typesafe::TypeSafeProvider;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agents::state_machine::{ModelRoutingOperation, RouteCandidate};

    let snap = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "subq-snap-1.3",
            "answers": {
                "model": {
                    "type": "choice",
                    "choice": "small-model",
                    "confidence": 0.55,
                    "probabilities": {"small-model": 0.55, "big-model": 0.45}
                }
            },
            "usage": {"input_tokens": 12, "output_tokens": 0}
        })))
        .expect(2)
        .mount(&snap)
        .await;

    let decision_provider = TypeSafeProvider::new(ApiClient::new_with_tls(
        snap.uri(),
        AuthMethod::BearerToken("test-key".to_string()),
        None,
    )?);
    let candidates = vec![
        RouteCandidate {
            config: ModelConfig::new("small-model").with_context_limit(Some(200_000)),
            description: "Greetings and short answers.".to_string(),
        },
        RouteCandidate {
            config: ModelConfig::new("session-model").with_context_limit(Some(1_000_000)),
            description: "Everything else.".to_string(),
        },
    ];
    let (pipeline, api) = test_pipeline().await?;
    let pipeline = pipeline
        .with_model_config(ModelConfig::new("session-model").with_context_limit(Some(1_000_000)))
        .await
        .record_model_configs()
        .with_model_routing(Arc::new(
            ModelRoutingOperation::new(
                Arc::new(decision_provider),
                "subq-snap-latest".to_string(),
                candidates,
            )
            .with_suggest_only(true),
        ));
    api.on("hello").reply("hi there!");
    api.on("again").reply("hi again!");

    let result = pipeline.run(["hello", "again"]).await?;

    assert_eq!(
        pipeline.recorded_models(),
        vec!["session-model", "session-model"],
        "a suggestion never switches the model"
    );
    let decisions: Vec<_> = result
        .conversation()
        .messages()
        .iter()
        .filter_map(|message| message.metadata.operation_note("model_routing", "decision"))
        .cloned()
        .collect();
    assert_eq!(decisions.len(), 2);
    assert_eq!(
        decisions[1]["model"], "small-model",
        "an unconfident downgrade is still recorded as the decision model picked it"
    );
    assert_eq!(decisions[1]["suggested_only"], true);
    Ok(())
}

#[tokio::test]
async fn model_routing_picks_a_model_per_turn_and_reuses_it_across_inferences() -> Result<()> {
    use std::sync::Arc;

    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::model::ModelConfig;
    use oi_kit_providers::typesafe::TypeSafeProvider;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::agents::state_machine::{ModelRoutingOperation, RouteCandidate};

    let snap = MockServer::start().await;
    for (request, model) in [("add one", "big-model"), ("hello", "small-model")] {
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .and(header("authorization", "Bearer test-key"))
            .and(body_partial_json(json!({
                "model": "subq-snap-latest",
                "state": request
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": "subq-snap-1.3",
                "answers": {
                    "model": {
                        "type": "choice",
                        "choice": model,
                        "confidence": 0.8,
                        "probabilities": {model: 0.8}
                    }
                },
                "usage": {"input_tokens": 12, "output_tokens": 0}
            })))
            .expect(1)
            .mount(&snap)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(body_partial_json(json!({"state": "fallback"})))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&snap)
        .await;

    let decision_provider = TypeSafeProvider::new(ApiClient::new_with_tls(
        snap.uri(),
        AuthMethod::BearerToken("test-key".to_string()),
        None,
    )?);
    let candidates = vec![
        RouteCandidate {
            config: ModelConfig::new("small-model").with_context_limit(Some(200_000)),
            description: "Greetings and short answers.".to_string(),
        },
        RouteCandidate {
            config: ModelConfig::new("big-model").with_context_limit(Some(1_000_000)),
            description: "Tool use and multi-step work.".to_string(),
        },
    ];
    let (pipeline, api) = test_pipeline().await?;
    let pipeline = pipeline
        .with_model_config(ModelConfig::new("session-model").with_context_limit(Some(1_000_000)))
        .await
        .record_model_configs()
        .with_model_routing(Arc::new(ModelRoutingOperation::new(
            Arc::new(decision_provider),
            "subq-snap-latest".to_string(),
            candidates,
        )));
    api.on("add one").call(ADD, value(1));
    api.on("result: 1").reply("The total is 1");
    api.on("hello").reply("hi there!");
    api.on("fallback").reply("using the session model");
    api.on("long history").reply("only the big model fits");

    let result = pipeline.run(["add one", "hello", "fallback"]).await?;
    pipeline.set_total_tokens(190_000).await;
    let result_after_growth = pipeline.run(["long history"]).await?;

    assert_eq!(
        pipeline.recorded_models(),
        vec![
            "big-model",
            "big-model",
            "small-model",
            "session-model",
            "big-model"
        ],
        "a turn's second inference reuses its routed model, a failed decision \
         falls back to the session model, and a model too small for the \
         conversation is never offered"
    );
    let requests = snap
        .received_requests()
        .await
        .expect("requests should be recorded");
    assert_eq!(
        requests.len(),
        3,
        "a single eligible model needs no decision"
    );
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body)?;
    assert!(body["questions"]["model"]["instructions"]
        .as_str()
        .is_some_and(|text| text.contains("small-model, big-model")));

    let decisions: Vec<_> = result_after_growth
        .conversation()
        .messages()
        .iter()
        .filter_map(|message| message.metadata.operation_note("model_routing", "decision"))
        .cloned()
        .collect();
    assert_eq!(decisions.len(), 4);
    assert_eq!(decisions[0]["model"], "big-model");
    assert_eq!(decisions[0]["decision_model"], "subq-snap-1.3");
    assert_eq!(decisions[1]["model"], "small-model");
    assert!(decisions[2]["model"].is_null());
    assert_eq!(decisions[3]["model"], "big-model");
    assert_eq!(decisions[3]["eligible"], json!(["big-model"]));
    assert_eq!(
        result
            .session
            .model_config
            .as_ref()
            .map(|config| config.model_name.as_str()),
        Some("session-model"),
        "routing never changes the session's configured model"
    );

    Ok(())
}

#[tokio::test]
async fn goal_starts_nudges_and_clears_when_met() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("Start working toward this goal now")
        .reply("did some work");
    api.on("fully met").reply("goal is met");

    let (pipeline, result, _) = pipeline
        .run_reconstructing_each_step("/goal finish the migration")
        .await?;

    assert_eq!(api.call_count(), 2);
    assert!(pipeline.get_goal().await.is_none());
    result.assert_message(-1, Agent, "goal is met");

    let command = result
        .conversation()
        .messages()
        .iter()
        .find(|message| message.as_concat_text() == "/goal finish the migration")
        .expect("persisted goal command");
    assert!(command.is_user_visible());
    assert!(!command.is_agent_visible());

    result
        .conversation()
        .messages()
        .iter()
        .find(|message| {
            message.as_concat_text().contains("finish the migration")
                && !message.is_user_visible()
                && message.is_agent_visible()
        })
        .expect("hidden goal kickoff");
    result
        .conversation()
        .messages()
        .iter()
        .find(|message| {
            message.as_concat_text().contains("fully met")
                && !message.is_user_visible()
                && message.is_agent_visible()
        })
        .expect("hidden goal nudge");
    assert_eq!(
        result
            .conversation()
            .messages()
            .iter()
            .filter(|message| message.metadata.operation_note("retry", NUDGED).is_some())
            .count(),
        1
    );

    Ok(())
}

#[tokio::test]
async fn grind_is_bounded_by_max_turns() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;
    api.on("go").reply("grinding");
    api.on("never done").reply("grinding");
    pipeline.set_grind(Some("never done".to_string())).await;

    let result = pipeline.run(["go"]).await?;

    assert_eq!(api.call_count(), MAX_TURNS as usize);
    result.assert_message(-1, Error, MAX_TURNS_MESSAGE);

    Ok(())
}

#[tokio::test]
async fn slash_commands_yield_or_fall_through_to_inference() -> Result<()> {
    let (pipeline, api) = test_pipeline().await?;

    let status = pipeline.run(["/status"]).await?;
    assert_eq!(api.call_count(), 0);
    status.assert_message(-1, Agent, &format!("Session ID: `{}`", pipeline.session_id));
    status.assert_message(-1, Agent, "Provider:");
    assert!(status
        .conversation()
        .messages()
        .iter()
        .all(|message| message.is_user_visible() && !message.is_agent_visible()));

    api.on("/not-a-command").reply("saw it");
    let unknown = pipeline.run(["/not-a-command"]).await?;
    assert_eq!(api.call_count(), 1);
    unknown.assert_message(-1, Agent, "saw it");
    let command = unknown
        .conversation()
        .messages()
        .iter()
        .find(|message| message.as_concat_text() == "/not-a-command")
        .expect("persisted user message");
    assert!(command.is_user_visible());
    assert!(command.is_agent_visible());

    pipeline
        .set_goal(Some("finish the migration".to_string()))
        .await;
    let shown = pipeline.run(["/goal"]).await?;
    shown.assert_message(-1, Agent, "Current goal: finish the migration");
    assert_eq!(
        pipeline.get_goal().await.as_deref(),
        Some("finish the migration")
    );

    let cleared = pipeline.run(["/goal clear"]).await?;
    cleared.assert_message(-1, Agent, "Goal cleared");
    assert!(pipeline.get_goal().await.is_none());
    assert_eq!(api.call_count(), 1);

    Ok(())
}
