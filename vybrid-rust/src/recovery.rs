//! Bounded recovery for provider finish_reason=length, shared across tool rounds.

use crate::client::{groq_models, jev, openrouter};
use crate::{ui, Config, Conversation, LlmProvider};
use anyhow::{bail, Result};
use console::style;
use dialoguer::{Input, Select};
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
pub(crate) enum Recovery {
    #[default]
    Fresh,
    Rerouted(String),
    LastAttempt,
}

impl Recovery {
    /// A switch lasts for this turn. Without a terminal or alternate route,
    /// allow just one request for a smaller response on the existing model.
    pub async fn after_limit(
        &mut self,
        config: &Config,
        conversation: &Conversation,
        failed: &str,
        interactive: bool,
        pinned: bool,
    ) -> Result<Option<String>> {
        let can_ask =
            !pinned && interactive && ui::interactive_terminal() && std::io::stderr().is_terminal();
        let first = match std::mem::replace(self, Self::LastAttempt) {
            Self::Fresh => None,
            Self::Rerouted(model) if can_ask => Some(model),
            _ => bail!("{failed} reached the completion-token limit again. Choose another model, lower reasoning effort or increase VYBRID_MAX_COMPLETION_TOKENS."),
        };
        println!(
            "{}",
            style(format!(
                "{failed} reached its completion-token limit ({}). No tools ran from this response.",
                config.max_completion_tokens
            ))
            .yellow()
        );

        let tiers = if !pinned && first.is_none() {
            config.active_jev_tiers()
        } else {
            None
        };
        let models = if let Some(tiers) = tiers {
            let label = if tiers.shared_model().is_some() {
                "models"
            } else {
                "jev"
            };
            let mut spinner = ui::SpinnerGuard::status(label);
            let (models, decision) =
                Catalog::reroute(config, conversation, &tiers, failed, can_ask).await;
            spinner.finish().await;
            match decision {
                Ok(Some(next)) => {
                    crate::print_route(&tiers, &next, false);
                    *self = Self::Rerouted(failed.to_owned());
                    return Ok(Some(next.model));
                }
                Ok(None) => println!("No other configured model is available for this task."),
                Err(error) => println!(
                    "Jev could not reroute this task ({})",
                    jev::brief_error(&error)
                ),
            }
            models
        } else if can_ask {
            let mut spinner = ui::SpinnerGuard::status("models");
            let models = Catalog::load(config).await;
            spinner.finish().await;
            models
        } else {
            Catalog::Manual
        };

        if !can_ask {
            println!("Requesting one smaller response.");
            return Ok(None);
        }
        let allowed = |id: &str| id != failed && Some(id) != first.as_deref();
        let Some(next) = models.prompt(config.llm_provider, allowed)? else {
            bail!("Turn stopped. Use /menu to change models or /thinking low to reduce reasoning effort, then ask to continue.");
        };
        println!("Continuing this turn with {next}.");
        Ok(Some(next))
    }
}

enum Catalog {
    Groq(Arc<[groq_models::GroqModel]>),
    OpenRouter(Vec<openrouter::OpenRouterModel>),
    Manual,
}

impl Catalog {
    async fn reroute(
        config: &Config,
        conversation: &Conversation,
        tiers: &jev::TierModels,
        failed: &str,
        can_ask: bool,
    ) -> (Self, Result<Option<jev::RouteChoice>>) {
        let pinned = config.active_model_id();
        if tiers.shared_model().is_some() {
            let next = tiers.direct_replacement(&pinned, failed);
            if next.is_none() && !can_ask {
                return (Self::Manual, Ok(None));
            }
            let models = Self::load(config).await;
            let next = next.filter(|route| models.usable(&route.model));
            return (models, Ok(next));
        }

        let latest = conversation.latest_task_text().unwrap_or_default();
        let previous = conversation.previous_task_text();
        let (models, decision) = tokio::join!(
            Self::load(config),
            jev::reassess_after_limit(
                config.openrouter_api_key.as_deref().unwrap_or_default(),
                &latest,
                previous.as_deref(),
                failed,
            )
        );
        let next = decision.map(|judgment| models.replacement(tiers, &judgment, &pinned, failed));
        (models, next)
    }

    async fn load(config: &Config) -> Self {
        let fetch = async {
            match config.llm_provider {
                LlmProvider::Groq => groq_models::fetch_models(
                    config.groq_api_key.as_deref().unwrap_or_default(),
                    false,
                )
                .await
                .map(Self::Groq),
                LlmProvider::OpenRouter => openrouter::fetch_models(
                    config.openrouter_api_key.as_deref().unwrap_or_default(),
                    &openrouter::ModelQuery::FullCatalog,
                    false,
                )
                .await
                .map(Self::OpenRouter),
                LlmProvider::LmStudio => Ok(Self::Manual),
            }
        };
        match tokio::time::timeout(Duration::from_secs(8), fetch).await {
            Ok(Ok(catalog)) => catalog,
            _ => Self::Manual,
        }
    }

    fn usable(&self, id: &str) -> bool {
        match self {
            Self::Groq(models) => groq_models::is_available(models, id),
            Self::OpenRouter(models) => jev::catalog_fit(models, id) == jev::CatalogFit::Usable,
            Self::Manual => false,
        }
    }

    fn replacement(
        &self,
        tiers: &jev::TierModels,
        judgment: &jev::Judgment,
        pinned: &str,
        failed: &str,
    ) -> Option<jev::RouteChoice> {
        jev::replacement(judgment, tiers, pinned, failed, |id| self.usable(id))
    }

    fn prompt(
        &self,
        provider: LlmProvider,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Option<String>> {
        let choices: Vec<_> = match self {
            Self::Groq(models) => models
                .iter()
                .filter(|m| m.supports_agent() && allowed(&m.id))
                .map(|m| (&m.id, m.label()))
                .collect(),
            Self::OpenRouter(models) => models
                .iter()
                .filter(|m| m.supports_tools && allowed(&m.id))
                .map(|m| (&m.id, openrouter::format_model_label(m, false)))
                .collect(),
            Self::Manual => {
                let prompt = match provider {
                    LlmProvider::LmStudio => "Different loaded LM Studio model ID for this turn (Enter to stop)",
                    _ => "Catalog unavailable. Enter a different model ID for this turn (Enter to stop)",
                };
                let input: String = Input::new()
                    .with_prompt(prompt)
                    .allow_empty(true)
                    .interact_text()?;
                let id = input.trim();
                if id.is_empty() || !allowed(id) {
                    return Ok(None);
                }
                if provider == LlmProvider::Groq && !groq_models::supports_local_tools(id) {
                    bail!("This Groq model is not verified for local tools. Use /menu to choose a coding model.");
                }
                return Ok(Some(id.to_owned()));
            }
        };
        if choices.is_empty() {
            bail!("No other tool-capable model is available. Use /menu to change providers or increase VYBRID_MAX_COMPLETION_TOKENS.");
        }
        let labels: Vec<_> = std::iter::once("Stop and return to the prompt")
            .chain(choices.iter().map(|(_, label)| label.as_str()))
            .collect();
        let selection = Select::new()
            .with_prompt("Choose a different model for this turn")
            .items(&labels)
            .default(0)
            .max_length(12)
            .interact_opt()?;
        Ok(selection
            .and_then(|index| index.checked_sub(1))
            .map(|index| choices[index].0.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reassessment_uses_the_active_providers_validated_models() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_in(dir.path().into(), false).unwrap();
        let judgment = jev::Judgment {
            task_kind: "implement".into(),
            task_kind_confidence: 0.9,
            complexity: 1.0,
            deep_preparation: 0.0,
            consequence: 0.0,
            cost_usd: None,
        };
        config.llm_provider = LlmProvider::Groq;
        config.groq_jev_routing = true;
        config.groq_model = "openai/gpt-oss-20b".into();
        config.groq_jev_models.code = config.groq_model.clone();
        config.groq_jev_models.code_hard = "openai/gpt-oss-120b".into();
        for active in [true, false] {
            let models: Vec<groq_models::GroqModel> = serde_json::from_value(json!([
                {"id": "openai/gpt-oss-20b"}, {"id":"openai/gpt-oss-120b","active":active}
            ]))
            .unwrap();
            let next = Catalog::Groq(models.into()).replacement(
                &config.active_jev_tiers().unwrap(),
                &judgment,
                &config.active_model_id(),
                &config.groq_model,
            );
            assert_eq!(
                next.map(|r| r.model),
                active.then(|| config.groq_jev_models.code_hard.clone())
            );
        }

        config.llm_provider = LlmProvider::OpenRouter;
        config.jev_routing = true;
        config.openrouter_model = "provider/small".into();
        config.jev_model_code = config.openrouter_model.clone();
        config.jev_model_code_hard = "provider/large".into();
        for supports_tools in [true, false] {
            let models = Catalog::OpenRouter(vec![openrouter::OpenRouterModel {
                id: "provider/large".into(),
                name: "Large".into(),
                description: String::new(),
                context_length: None,
                supports_tools,
                prompt_price: None,
                completion_price: None,
            }]);
            let next = models.replacement(
                &config.active_jev_tiers().unwrap(),
                &judgment,
                &config.active_model_id(),
                &config.openrouter_model,
            );
            assert_eq!(
                next.map(|r| r.model),
                supports_tools.then(|| config.jev_model_code_hard.clone())
            );
        }
        assert!(Catalog::Manual
            .replacement(
                &config.active_jev_tiers().unwrap(),
                &judgment,
                &config.active_model_id(),
                "failed"
            )
            .is_none());
    }

    #[tokio::test]
    async fn matching_tiers_and_fallback_need_no_reassessment_or_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_in(dir.path().into(), false).unwrap();
        config.llm_provider = LlmProvider::OpenRouter;
        config.jev_routing = true;
        config.openrouter_model = "shared".into();
        config.jev_model_prep = "shared".into();
        config.jev_model_code = "shared".into();
        config.jev_model_code_hard = "shared".into();
        config.jev_model_quick = "shared".into();
        let (catalog, next) = Catalog::reroute(
            &config,
            &Conversation::new("system"),
            &config.active_jev_tiers().unwrap(),
            "shared",
            false,
        )
        .await;
        assert!(matches!(catalog, Catalog::Manual));
        assert!(next.unwrap().is_none());
    }

    #[tokio::test]
    async fn pinned_turns_never_prompt_or_query_jev_even_if_configured() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_in(dir.path().into(), false).unwrap();
        config.llm_provider = LlmProvider::Groq;
        config.groq_jev_routing = true;
        let mut recovery = Recovery::Fresh;
        let conversation = Conversation::new("system");
        assert!(recovery
            .after_limit(&config, &conversation, "fixed", true, true)
            .await
            .unwrap()
            .is_none());
        assert!(recovery
            .after_limit(&config, &conversation, "fixed", true, true)
            .await
            .is_err());
        let mut recovery = Recovery::Rerouted("original".into());
        assert!(recovery
            .after_limit(&config, &conversation, "other", false, false)
            .await
            .is_err());
    }
}
