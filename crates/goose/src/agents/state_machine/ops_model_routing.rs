use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use oi_kit_agent::machine::MachineSession;
use oi_kit_providers::conversation::{Conversation, EffectiveRole};
use oi_kit_providers::decision::{
    DecisionAnswer, DecisionProvider, DecisionQuestion, DecisionRequest,
};
use oi_kit_providers::model::ModelConfig;
use serde::{Deserialize, Serialize};

use super::ops_auto_effort::classification_request;
use super::{
    applied, last_effective_role, messages_since_kickoff, not_applicable, ConversationEffect,
    Emitter, GooseEffect, Operation, OperationResult, CLIENT_LOG,
};
use crate::session::Session;

pub const MODEL_ROUTING_ENABLED_KEY: &str = "GOOSE_MODEL_ROUTING_ENABLED";
pub const MODEL_ROUTING_MODELS_KEY: &str = "GOOSE_MODEL_ROUTING_MODELS";

const DECISION: &str = "decision";
const OPERATION: &str = "model_routing";
/// A routed model must hold the conversation with this much room to spare,
/// so the turn's own output and tool results still fit.
const CONTEXT_HEADROOM: f64 = 0.8;

/// One entry of `GOOSE_MODEL_ROUTING_MODELS`, listed from least to most capable.
#[derive(Debug, Clone, Deserialize)]
pub struct RouteConfig {
    pub model: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct RouteCandidate {
    pub config: ModelConfig,
    pub description: String,
}

/// Recorded on the turn's kickoff message, so the turn's inferences reuse it and
/// the choice can later be compared with how the turn went.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct RoutingDecision {
    model: Option<String>,
    eligible: Vec<String>,
    decision_model: Option<String>,
    confidence: Option<f64>,
    probabilities: HashMap<String, f64>,
}

pub struct ModelRoutingOperation {
    provider: Arc<dyn DecisionProvider>,
    decision_model: String,
    candidates: Vec<RouteCandidate>,
}

impl ModelRoutingOperation {
    pub(crate) fn new(
        provider: Arc<dyn DecisionProvider>,
        decision_model: String,
        candidates: Vec<RouteCandidate>,
    ) -> Self {
        Self {
            provider,
            decision_model,
            candidates,
        }
    }

    pub(crate) fn model_configs(&self) -> impl Iterator<Item = ModelConfig> + '_ {
        self.candidates
            .iter()
            .map(|candidate| candidate.config.clone())
    }

    fn eligible(&self, context_tokens: Option<i64>) -> Vec<&RouteCandidate> {
        self.candidates
            .iter()
            .filter(|candidate| {
                context_tokens.is_none_or(|tokens| {
                    tokens as f64 <= candidate.config.context_limit() as f64 * CONTEXT_HEADROOM
                })
            })
            .collect()
    }

    async fn classify(
        &self,
        request: &str,
        eligible: &[&RouteCandidate],
    ) -> Result<RoutingDecision> {
        let names: Vec<String> = eligible
            .iter()
            .map(|candidate| candidate.config.model_name.clone())
            .collect();
        let criteria = eligible
            .iter()
            .map(|candidate| {
                (
                    candidate.config.model_name.clone(),
                    candidate.description.clone(),
                )
            })
            .collect();
        let mut response = self
            .provider
            .create_decision(&DecisionRequest {
                model: self.decision_model.clone(),
                state: request.into(),
                questions: HashMap::from([(
                    "model".to_string(),
                    DecisionQuestion::Choice {
                        instructions: format!(
                            "Choose the least capable model that can reliably handle this request. \
                             From least to most capable: {}.",
                            names.join(", ")
                        ),
                        criteria,
                    },
                )]),
            })
            .await?;
        let answer = response
            .answers
            .remove("model")
            .ok_or_else(|| anyhow!("decision provider returned no model answer"))?;
        let DecisionAnswer::Choice {
            choice,
            confidence,
            probabilities,
        } = answer
        else {
            return Err(anyhow!(
                "decision provider returned a non-choice model answer"
            ));
        };
        if !names.contains(&choice) {
            return Err(anyhow!(
                "decision provider returned unavailable model '{choice}'"
            ));
        }

        Ok(RoutingDecision {
            model: Some(choice),
            eligible: names,
            decision_model: Some(response.model),
            confidence: Some(confidence),
            probabilities,
        })
    }
}

pub(super) fn current_turn_model(conversation: &Conversation) -> Option<String> {
    let decision = messages_since_kickoff(conversation)
        .ok()?
        .first()?
        .metadata
        .operation_note(OPERATION, DECISION)?;
    serde_json::from_value::<RoutingDecision>(decision.clone())
        .ok()?
        .model
}

#[async_trait]
impl Operation<Session, GooseEffect> for ModelRoutingOperation {
    fn name(&self) -> &'static str {
        OPERATION
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        let kickoff = &messages[0];
        if self.message_meta(kickoff, DECISION).is_some()
            || !matches!(
                last_effective_role(messages)?,
                EffectiveRole::User | EffectiveRole::Tool
            )
        {
            return not_applicable();
        }

        let request = classification_request(messages);
        if request.trim().is_empty() {
            return not_applicable();
        }

        let eligible = self.eligible(session.reported_context_tokens());
        let decision = match eligible.as_slice() {
            [] => return not_applicable(),
            [only] => RoutingDecision {
                model: Some(only.config.model_name.clone()),
                eligible: vec![only.config.model_name.clone()],
                decision_model: None,
                confidence: None,
                probabilities: HashMap::new(),
            },
            _ => tokio::select! {
                _ = emit.cancelled() => return not_applicable(),
                result = self.classify(&request, &eligible) => match result {
                    Ok(decision) => decision,
                    Err(error) => {
                        tracing::warn!(%error, "Model routing failed; using the session model");
                        RoutingDecision {
                            model: None,
                            eligible: eligible
                                .iter()
                                .map(|candidate| candidate.config.model_name.clone())
                                .collect(),
                            decision_model: None,
                            confidence: None,
                            probabilities: HashMap::new(),
                        }
                    }
                }
            },
        };
        let Some(message_id) = kickoff.id.clone() else {
            return not_applicable();
        };

        let client_log = decision
            .model
            .as_ref()
            .map(|model| format!("model {model}"));
        let mut effects = vec![ConversationEffect::SetMessageOperationNote {
            message_id: message_id.clone(),
            operation: self.name().to_string(),
            key: DECISION.to_string(),
            value: serde_json::to_value(decision)?,
        }
        .into()];
        if let Some(client_log) = client_log {
            effects.push(
                ConversationEffect::SetMessageOperationNote {
                    message_id,
                    operation: self.name().to_string(),
                    key: CLIENT_LOG.to_string(),
                    value: client_log.into(),
                }
                .into(),
            );
        }

        applied(effects)
    }
}
