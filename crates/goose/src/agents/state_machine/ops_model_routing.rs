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
pub const MODEL_ROUTING_ACP_KEY: &str = "GOOSE_MODEL_ROUTING_ACP";
/// Records and shows the decision model's pick without switching models, to
/// judge its picks before trusting them.
pub const MODEL_ROUTING_SUGGEST_ONLY_KEY: &str = "GOOSE_MODEL_ROUTING_SUGGEST_ONLY";
pub const MODEL_ROUTING_DOWNGRADE_CONFIDENCE_KEY: &str = "GOOSE_MODEL_ROUTING_DOWNGRADE_CONFIDENCE";
/// Moving a chat to another model rereads its whole history without prompt-cache
/// hits, so a cheaper pick only replaces the previous turn's model when the
/// decision model is this sure. Moving up is never held back.
pub const DEFAULT_DOWNGRADE_CONFIDENCE: f64 = 0.8;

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
    #[serde(default)]
    pub context_limit: Option<usize>,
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
    /// The decision model's own pick, when it differs from `model` because a
    /// downgrade was not confident enough to leave the previous turn's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    choice: Option<String>,
    eligible: Vec<String>,
    decision_model: Option<String>,
    confidence: Option<f64>,
    probabilities: HashMap<String, f64>,
    /// Recorded for comparison only: the turn ran on the chat's own model, and
    /// `model` is the decision model's raw pick, with no downgrade hold.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suggested_only: bool,
}

pub struct ModelRoutingOperation {
    provider: Arc<dyn DecisionProvider>,
    decision_model: String,
    candidates: Vec<RouteCandidate>,
    downgrade_confidence: f64,
    suggest_only: bool,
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
            downgrade_confidence: DEFAULT_DOWNGRADE_CONFIDENCE,
            suggest_only: false,
        }
    }

    pub(crate) fn with_downgrade_confidence(mut self, confidence: f64) -> Self {
        self.downgrade_confidence = confidence;
        self
    }

    pub(crate) fn with_suggest_only(mut self, suggest_only: bool) -> Self {
        self.suggest_only = suggest_only;
        self
    }

    pub(crate) fn suggests_only(&self) -> bool {
        self.suggest_only
    }

    /// Keeps only the routes the provider accepts; `None` when fewer than two remain.
    pub(crate) fn restricted_to(&self, supported: &[String]) -> Option<Self> {
        let (candidates, unsupported): (Vec<_>, Vec<_>) = self
            .candidates
            .iter()
            .cloned()
            .partition(|candidate| supported.contains(&candidate.config.model_name));
        if !unsupported.is_empty() {
            tracing::warn!(
                models = ?unsupported
                    .iter()
                    .map(|candidate| candidate.config.model_name.as_str())
                    .collect::<Vec<_>>(),
                "Model routing skips models the provider does not offer"
            );
        }
        (candidates.len() >= 2).then(|| Self {
            provider: Arc::clone(&self.provider),
            decision_model: self.decision_model.clone(),
            candidates,
            downgrade_confidence: self.downgrade_confidence,
            suggest_only: self.suggest_only,
        })
    }

    fn rank(&self, model: &str) -> Option<usize> {
        self.candidates
            .iter()
            .position(|candidate| candidate.config.model_name == model)
    }

    /// Holds a chat on the previous turn's model when the decision model would
    /// move it to a cheaper one without enough confidence.
    fn settle(&self, mut decision: RoutingDecision, previous: Option<&str>) -> RoutingDecision {
        let (Some(chosen), Some(previous)) = (decision.model.as_deref(), previous) else {
            return decision;
        };
        let is_downgrade = self
            .rank(chosen)
            .zip(self.rank(previous))
            .is_some_and(|(chosen, previous)| chosen < previous);
        let confident = decision
            .confidence
            .is_some_and(|confidence| confidence >= self.downgrade_confidence);
        if is_downgrade && !confident && decision.eligible.iter().any(|model| model == previous) {
            decision.choice = decision.model.replace(previous.to_string());
        }
        decision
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
            choice: None,
            eligible: names,
            decision_model: Some(response.model),
            confidence: Some(confidence),
            probabilities,
            suggested_only: false,
        })
    }
}

fn previous_turn_model(conversation: &Conversation) -> Option<&str> {
    conversation
        .messages()
        .iter()
        .rev()
        .find_map(|message| message.metadata.inference.as_ref())
        .map(|inference| inference.requested_model.as_str())
}

/// The route a turn is most likely to keep: the previous turn's model, while it
/// is still a route (a downgrade waits for confidence, so it usually stays).
pub(crate) fn expected_turn_model(
    conversation: &Conversation,
    routes: &[String],
) -> Option<String> {
    previous_turn_model(conversation)
        .filter(|model| routes.iter().any(|route| route == model))
        .map(str::to_string)
}

pub(super) fn current_turn_model(conversation: &Conversation) -> Option<String> {
    let decision = messages_since_kickoff(conversation)
        .ok()?
        .first()?
        .metadata
        .operation_note(OPERATION, DECISION)?;
    serde_json::from_value::<RoutingDecision>(decision.clone())
        .ok()
        .filter(|decision| !decision.suggested_only)?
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
        let mut decision = match eligible.as_slice() {
            [] => return not_applicable(),
            [only] => RoutingDecision {
                model: Some(only.config.model_name.clone()),
                choice: None,
                eligible: vec![only.config.model_name.clone()],
                decision_model: None,
                confidence: None,
                probabilities: HashMap::new(),
                suggested_only: false,
            },
            _ => tokio::select! {
                _ = emit.cancelled() => return not_applicable(),
                result = self.classify(&request, &eligible) => match result {
                    Ok(decision) if self.suggest_only => decision,
                    Ok(decision) => self.settle(decision, previous_turn_model(conversation)),
                    Err(error) => {
                        tracing::warn!(%error, "Model routing failed; using the session model");
                        RoutingDecision {
                            model: None,
                            choice: None,
                            eligible: eligible
                                .iter()
                                .map(|candidate| candidate.config.model_name.clone())
                                .collect(),
                            decision_model: None,
                            confidence: None,
                            probabilities: HashMap::new(),
                            suggested_only: false,
                        }
                    }
                }
            },
        };
        decision.suggested_only = self.suggest_only;
        let Some(message_id) = kickoff.id.clone() else {
            return not_applicable();
        };

        let verb = if self.suggest_only {
            "suggests model"
        } else {
            "model"
        };
        let client_log = decision
            .model
            .as_ref()
            .map(|model| format!("{verb} {model}"));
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

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_providers::api_client::{ApiClient, AuthMethod};
    use oi_kit_providers::typesafe::TypeSafeProvider;

    fn routing(models: &[&str]) -> ModelRoutingOperation {
        let unused = TypeSafeProvider::new(
            ApiClient::new_with_tls(
                "http://127.0.0.1:9".to_string(),
                AuthMethod::BearerToken("unused".to_string()),
                None,
            )
            .unwrap(),
        );
        ModelRoutingOperation::new(
            Arc::new(unused),
            "decision".to_string(),
            models
                .iter()
                .map(|model| RouteCandidate {
                    config: ModelConfig::new(*model),
                    description: String::new(),
                })
                .collect(),
        )
    }

    fn picked(model: &str, confidence: f64, eligible: &[&str]) -> RoutingDecision {
        RoutingDecision {
            model: Some(model.to_string()),
            choice: None,
            eligible: eligible.iter().map(|model| model.to_string()).collect(),
            decision_model: Some("decision".to_string()),
            confidence: Some(confidence),
            probabilities: HashMap::new(),
            suggested_only: false,
        }
    }

    #[test]
    fn restricted_routing_drops_models_the_provider_does_not_offer() {
        let routing = routing(&["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"]);

        let restricted = routing
            .restricted_to(&[
                "claude-sonnet-5-5".to_string(),
                "claude-opus-5-5".to_string(),
            ])
            .expect("two offered models still route");
        assert_eq!(
            restricted
                .model_configs()
                .map(|config| config.model_name)
                .collect::<Vec<_>>(),
            ["claude-sonnet-5-5", "claude-opus-5-5"]
        );
        assert!(routing
            .restricted_to(&["claude-opus-5-5".to_string()])
            .is_none());
    }

    #[test]
    fn an_unconfident_downgrade_keeps_the_previous_model_but_an_upgrade_never_waits() {
        let routing = routing(&["small", "big"]);
        let both = ["small", "big"];

        let held = routing.settle(picked("small", 0.6, &both), Some("big"));
        assert_eq!(held.model.as_deref(), Some("big"));
        assert_eq!(held.choice.as_deref(), Some("small"));

        let moved = routing.settle(picked("small", 0.9, &both), Some("big"));
        assert_eq!(moved.model.as_deref(), Some("small"));
        assert_eq!(moved.choice, None);

        let upgraded = routing.settle(picked("big", 0.5, &both), Some("small"));
        assert_eq!(upgraded.model.as_deref(), Some("big"));

        let previous_too_small = routing.settle(picked("small", 0.6, &["small"]), Some("big"));
        assert_eq!(previous_too_small.model.as_deref(), Some("small"));

        let first_turn = routing.settle(picked("small", 0.6, &both), None);
        assert_eq!(first_turn.model.as_deref(), Some("small"));
    }

    #[test]
    fn a_turn_is_expected_to_keep_the_previous_route_but_not_a_model_off_the_list() {
        use oi_kit_providers::conversation::message::{InferenceMetadata, Message};
        let replied_on = |model: &str| {
            Conversation::new_unvalidated(vec![
                Message::user().with_text("hi"),
                Message::assistant()
                    .with_text("hello")
                    .with_inference(InferenceMetadata {
                        provider: "claude-acp".to_string(),
                        requested_model: model.to_string(),
                        resolved_model: None,
                        provider_session_id: None,
                    }),
            ])
        };
        let routes = vec!["small".to_string(), "big".to_string()];

        assert_eq!(
            expected_turn_model(&replied_on("small"), &routes).as_deref(),
            Some("small")
        );
        assert_eq!(expected_turn_model(&replied_on("other"), &routes), None);
        assert_eq!(
            expected_turn_model(
                &Conversation::new_unvalidated(vec![Message::user().with_text("hi")]),
                &routes
            ),
            None
        );
    }
}
