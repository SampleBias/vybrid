#![allow(dead_code)]

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Default OpenAI-compatible base for [LM Studio](https://lmstudio.ai/docs/developer/openai-compat).
pub const DEFAULT_LM_STUDIO_BASE_URL: &str = "http://127.0.0.1:1234/v1";

/// Placeholder Bearer token when LM Studio has authentication disabled.
pub const DEFAULT_LM_STUDIO_API_KEY: &str = "lm-studio";
pub const DEFAULT_RUST_LSP_COMMAND: &str = "rust-analyzer";

const GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const DEFAULT_OPENROUTER_MODEL: &str = "openai/gpt-4o-mini";
pub const DEFAULT_JEV_MODEL_PREP: &str = "~anthropic/claude-opus-latest";
pub const DEFAULT_JEV_MODEL_CODE: &str = "moonshotai/kimi-k2.7-code";
pub const DEFAULT_JEV_MODEL_CODE_HARD: &str = "openai/gpt-5.3-codex";
pub const DEFAULT_JEV_MODEL_QUICK: &str = "~google/gemini-flash-latest";
pub const DEFAULT_GROQ_MODEL: &str = "openai/gpt-oss-120b";
pub const DEFAULT_GROQ_FAST_MODEL: &str = "openai/gpt-oss-20b";
pub const DEFAULT_GROQ_RATE_LIMIT_FALLBACK_MODEL: &str = DEFAULT_GROQ_FAST_MODEL;
pub const DEFAULT_GROQ_COMPOUND_MODEL: &str = "groq/compound";
pub const DEFAULT_GROQ_COMPOUND_MINI_MODEL: &str = "groq/compound-mini";
pub const DEFAULT_GROQ_CONTEXT_TOKEN_BUDGET: u32 = 36_000;
pub const DEFAULT_GROQ_RETRY_CONTEXT_TOKEN_BUDGET: u32 = 18_000;
pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = 8_192;
/// Low temperature improves tool-call JSON validity for a coding agent.
pub const DEFAULT_TEMPERATURE: f32 = 0.3;
/// Tool rounds per turn before Vybrid asks whether to keep going.
pub const DEFAULT_MAX_TOOL_ROUNDS: u32 = 48;
/// `auto` lets Groq pick the highest service tier available to the org.
pub const DEFAULT_GROQ_SERVICE_TIER: &str = "auto";

/// Which LLM backend Vybrid uses (`VYBRID_LLM_PROVIDER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmProvider {
    Groq,
    LmStudio,
    OpenRouter,
}

impl LlmProvider {
    /// Parse provider slug (case-insensitive). Returns `None` if unknown.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "groq" => Some(Self::Groq),
            "lmstudio" | "lm_studio" | "lm-studio" => Some(Self::LmStudio),
            "openrouter" | "open-router" | "open_router" => Some(Self::OpenRouter),
            _ => None,
        }
    }

    pub fn as_env_value(self) -> &'static str {
        match self {
            LlmProvider::Groq => "groq",
            LlmProvider::LmStudio => "lmstudio",
            LlmProvider::OpenRouter => "openrouter",
        }
    }
}

/// Path to the project `.env` file: `vybrid-rust/.env` (directory containing `Cargo.toml`).
/// Override with `VYBRID_ROOT` if the binary was moved and keys live elsewhere.
pub fn project_env_file_path() -> PathBuf {
    if let Ok(root) = std::env::var("VYBRID_ROOT") {
        PathBuf::from(root).join(".env")
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env")
    }
}

fn normalize_openai_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

#[derive(Debug, Clone)]
pub struct Config {
    pub llm_provider: LlmProvider,
    pub groq_api_key: Option<String>,
    pub groq_model: String,
    pub groq_jev_routing: bool,
    pub groq_jev_models: crate::client::jev::TierModels,
    pub groq_rate_limit_fallback_model: String,
    pub groq_compound_model: String,
    pub groq_compound_mini_model: String,
    pub compound_enabled: bool,
    pub lm_studio_base_url: String,
    pub lm_studio_api_key: Option<String>,
    pub lm_studio_model: Option<String>,
    pub openrouter_api_key: Option<String>,
    pub openrouter_model: String,
    /// `VYBRID_JEV_ROUTING` enables OpenRouter tiers. Matching tiers resolve locally.
    pub jev_routing: bool,
    pub jev_model_prep: String,
    pub jev_model_code: String,
    pub jev_model_code_hard: String,
    pub jev_model_quick: String,
    /// `vybrid-rust/.env` (see [`project_env_file_path`]).
    pub env_file_path: PathBuf,
    /// `~/.vybrid/.env` — mirror so launches from any directory find keys without `VYBRID_ROOT`.
    pub global_env_file_path: PathBuf,
    pub vybrid_dir: PathBuf,
    pub messages_dir: PathBuf,
    pub progress_dir: PathBuf,
    pub serpapi_key: Option<String>,
    pub rust_lsp_enabled: bool,
    pub rust_lsp_command: String,
    pub rust_lsp_root: Option<PathBuf>,
    pub context_token_budget: u32,
    pub retry_context_token_budget: u32,
    pub max_completion_tokens: u32,
    pub temperature: f32,
    /// `VYBRID_REASONING_EFFORT` — supported values depend on the routed model.
    /// Unset means the provider default (medium for GPT-OSS).
    pub reasoning_effort: Option<String>,
    /// `VYBRID_GROQ_SERVICE_TIER` — `auto`, `on_demand`, `flex`, or `performance`.
    pub groq_service_tier: String,
    /// `VYBRID_MAX_TOOL_ROUNDS` — tool rounds per turn before asking to continue.
    pub max_tool_rounds: u32,
    /// Supply explicitly requested small source files in the first chat request.
    pub preload_reads: bool,
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = dirs::home_dir().context("Could not find home directory")?;
        Self::load_in(home.join(".vybrid"), true)
    }

    /// Mesh workers get a private output directory and a provider selection from Primary.
    pub fn load_in(vybrid_dir: PathBuf, load_credentials: bool) -> Result<Self> {
        // Create all required directories
        std::fs::create_dir_all(&vybrid_dir).context("Failed to create ~/.vybrid directory")?;

        let messages_dir = vybrid_dir.join("messages");
        let progress_dir = vybrid_dir.join("progress");

        std::fs::create_dir_all(&messages_dir).context("Failed to create messages directory")?;
        std::fs::create_dir_all(&progress_dir).context("Failed to create progress directory")?;

        let global_env_file_path = vybrid_dir.join(".env");
        let env_file_path = project_env_file_path();

        // dotenvy preserves existing values: shell > project > global.
        if load_credentials {
            dotenvy::from_path(&env_file_path).ok();
            dotenvy::from_path(&global_env_file_path).ok();
        }

        let llm_provider = std::env::var("VYBRID_LLM_PROVIDER")
            .ok()
            .and_then(|s| LlmProvider::parse(&s))
            .unwrap_or(LlmProvider::Groq);

        let credential = |name: &str| {
            if load_credentials {
                std::env::var(name).ok()
            } else {
                None
            }
        };
        let groq_api_key = credential("GROQ_API_KEY");

        let serpapi_key = credential("SERPAPI_KEY");

        let groq_model = env_string_or("GROQ_MODEL", DEFAULT_GROQ_MODEL);
        let groq_jev_routing = std::env::var("VYBRID_GROQ_JEV_ROUTING")
            .ok()
            .map(|s| parse_bool_env(&s))
            .unwrap_or(false);
        let groq_jev_models = crate::client::jev::TierModels {
            prep: env_string_or("VYBRID_GROQ_JEV_MODEL_PREP", DEFAULT_GROQ_MODEL),
            code: env_string_or("VYBRID_GROQ_JEV_MODEL_CODE", DEFAULT_GROQ_FAST_MODEL),
            code_hard: env_string_or("VYBRID_GROQ_JEV_MODEL_CODE_HARD", DEFAULT_GROQ_MODEL),
            quick: env_string_or("VYBRID_GROQ_JEV_MODEL_QUICK", DEFAULT_GROQ_FAST_MODEL),
        };
        let groq_rate_limit_fallback_model = std::env::var("GROQ_RATE_LIMIT_FALLBACK_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GROQ_RATE_LIMIT_FALLBACK_MODEL.to_string());
        let groq_compound_model = std::env::var("GROQ_COMPOUND_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GROQ_COMPOUND_MODEL.to_string());
        let groq_compound_mini_model = std::env::var("GROQ_COMPOUND_MINI_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GROQ_COMPOUND_MINI_MODEL.to_string());
        let compound_enabled = std::env::var("VYBRID_ENABLE_COMPOUND")
            .ok()
            .map(|s| parse_bool_env(&s))
            .unwrap_or(false);

        let lm_studio_base_url = std::env::var("LM_STUDIO_BASE_URL")
            .ok()
            .map(|s| normalize_openai_base_url(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| normalize_openai_base_url(DEFAULT_LM_STUDIO_BASE_URL));

        let lm_studio_api_key = credential("LM_STUDIO_API_KEY")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let lm_studio_model = std::env::var("LM_STUDIO_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let openrouter_api_key = credential("OPENROUTER_API_KEY");
        let openrouter_model = std::env::var("OPENROUTER_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_OPENROUTER_MODEL.to_string());
        let jev_routing = std::env::var("VYBRID_JEV_ROUTING")
            .ok()
            .map(|s| parse_bool_env(&s))
            .unwrap_or(false);
        let jev_model_prep = env_string_or("VYBRID_JEV_MODEL_PREP", DEFAULT_JEV_MODEL_PREP);
        let jev_model_code = env_string_or("VYBRID_JEV_MODEL_CODE", DEFAULT_JEV_MODEL_CODE);
        let jev_model_code_hard =
            env_string_or("VYBRID_JEV_MODEL_CODE_HARD", DEFAULT_JEV_MODEL_CODE_HARD);
        let jev_model_quick = env_string_or("VYBRID_JEV_MODEL_QUICK", DEFAULT_JEV_MODEL_QUICK);

        let rust_lsp_enabled = std::env::var("VYBRID_RUST_LSP_ENABLED")
            .ok()
            .map(|s| parse_bool_env(&s))
            .unwrap_or(false);
        let rust_lsp_command = std::env::var("VYBRID_RUST_LSP_COMMAND")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_RUST_LSP_COMMAND.to_string());
        let rust_lsp_root = std::env::var("VYBRID_RUST_LSP_ROOT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let context_token_budget = parse_u32_env(
            "VYBRID_GROQ_CONTEXT_TOKEN_BUDGET",
            DEFAULT_GROQ_CONTEXT_TOKEN_BUDGET,
        );
        let retry_context_token_budget = parse_u32_env(
            "VYBRID_GROQ_RETRY_CONTEXT_TOKEN_BUDGET",
            DEFAULT_GROQ_RETRY_CONTEXT_TOKEN_BUDGET,
        );
        let max_completion_tokens = parse_u32_env(
            "VYBRID_MAX_COMPLETION_TOKENS",
            DEFAULT_MAX_COMPLETION_TOKENS,
        );
        let temperature = std::env::var("VYBRID_TEMPERATURE")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|t| (0.0..=2.0).contains(t))
            .unwrap_or(DEFAULT_TEMPERATURE);
        let reasoning_effort = std::env::var("VYBRID_REASONING_EFFORT")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "low" | "medium" | "high" | "none" | "default"));
        let groq_service_tier = std::env::var("VYBRID_GROQ_SERVICE_TIER")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "auto" | "on_demand" | "flex" | "performance"))
            .unwrap_or_else(|| DEFAULT_GROQ_SERVICE_TIER.to_string());
        let max_tool_rounds = parse_u32_env("VYBRID_MAX_TOOL_ROUNDS", DEFAULT_MAX_TOOL_ROUNDS);

        Ok(Self {
            llm_provider,
            groq_api_key,
            groq_model,
            groq_jev_routing,
            groq_jev_models,
            groq_rate_limit_fallback_model,
            groq_compound_model,
            groq_compound_mini_model,
            compound_enabled,
            lm_studio_base_url,
            lm_studio_api_key,
            lm_studio_model,
            openrouter_api_key,
            openrouter_model,
            jev_routing,
            jev_model_prep,
            jev_model_code,
            jev_model_code_hard,
            jev_model_quick,
            env_file_path,
            global_env_file_path,
            vybrid_dir,
            messages_dir,
            progress_dir,
            serpapi_key,
            rust_lsp_enabled,
            rust_lsp_command,
            rust_lsp_root,
            context_token_budget,
            retry_context_token_budget,
            max_completion_tokens,
            temperature,
            reasoning_effort,
            groq_service_tier,
            max_tool_rounds,
            preload_reads: std::env::var("VYBRID_PRELOAD_READS")
                .map(|value| parse_bool_env(&value))
                .unwrap_or(true),
        })
    }

    /// Generation settings for the chat client.
    pub fn request_tuning(&self) -> crate::client::groq::RequestTuning {
        crate::client::groq::RequestTuning {
            max_completion_tokens: self.max_completion_tokens,
            temperature: self.temperature,
            reasoning_effort: self.reasoning_effort.clone(),
            service_tier: Some(self.groq_service_tier.clone()),
        }
    }

    /// Resolves `(api_key, base_url, model)` for the active [`LlmProvider`] for OpenAI-compatible chat.
    pub fn effective_chat_client_params(&self) -> Option<(String, String, String)> {
        match self.llm_provider {
            LlmProvider::Groq => {
                let key = self.groq_api_key.clone()?;
                if key.trim().is_empty() {
                    return None;
                }
                Some((key, GROQ_BASE_URL.to_string(), self.groq_model.clone()))
            }
            LlmProvider::LmStudio => {
                let model = self.lm_studio_model.as_ref()?.trim();
                if model.is_empty() {
                    return None;
                }
                let key = self
                    .lm_studio_api_key
                    .as_ref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| DEFAULT_LM_STUDIO_API_KEY.to_string());
                Some((key, self.lm_studio_base_url.clone(), model.to_string()))
            }
            LlmProvider::OpenRouter => {
                let key = self.openrouter_api_key.clone()?;
                if key.trim().is_empty() {
                    return None;
                }
                let model = self.openrouter_model.trim();
                if model.is_empty() {
                    return None;
                }
                Some((key, OPENROUTER_BASE_URL.to_string(), model.to_string()))
            }
        }
    }

    /// Build the OpenAI-compatible chat client for the active LLM provider.
    pub fn build_chat_client(&self) -> Option<crate::client::groq::GroqClient> {
        self.effective_chat_client_params()
            .map(|(api_key, base_url, model)| {
                crate::client::groq::GroqClient::new(
                    api_key,
                    base_url,
                    model,
                    self.request_tuning(),
                )
            })
    }

    /// Use `model` with the active provider for this process only. Nothing is persisted.
    pub fn override_active_model(&mut self, model: String) {
        match self.llm_provider {
            LlmProvider::Groq => self.groq_model = model,
            LlmProvider::LmStudio => self.lm_studio_model = Some(model),
            LlmProvider::OpenRouter => self.openrouter_model = model,
        }
    }

    /// Model id for the active LLM provider (for status display).
    pub fn active_model_id(&self) -> String {
        match self.llm_provider {
            LlmProvider::Groq => self.groq_model.clone(),
            LlmProvider::LmStudio => self
                .lm_studio_model
                .clone()
                .unwrap_or_else(|| "(not set)".to_string()),
            LlmProvider::OpenRouter => self.openrouter_model.clone(),
        }
    }

    /// Persist `VYBRID_REASONING_EFFORT` (`low`, `medium`, `high`, or clear with `default`).
    pub fn set_reasoning_effort(&mut self, effort: Option<&str>) -> Result<()> {
        let normalized = effort
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && *s != "default");
        match normalized.as_deref() {
            None => {
                self.persist_env_key("VYBRID_REASONING_EFFORT", "")?;
                std::env::remove_var("VYBRID_REASONING_EFFORT");
                self.reasoning_effort = None;
            }
            Some(v) if matches!(v, "low" | "medium" | "high") => {
                self.persist_env_key("VYBRID_REASONING_EFFORT", v)?;
                std::env::set_var("VYBRID_REASONING_EFFORT", v);
                self.reasoning_effort = Some(v.to_string());
            }
            Some(v) => {
                anyhow::bail!("Invalid thinking level '{v}'. Use low, medium, high, or default.");
            }
        }
        Ok(())
    }

    /// Writes the same key to `~/.vybrid/.env` and `vybrid-rust/.env` so use from any cwd works.
    fn persist_env_key(&self, key: &str, value: &str) -> Result<()> {
        merge_env_file(&self.global_env_file_path, key, value)?;
        merge_env_file(&self.env_file_path, key, value)?;
        Ok(())
    }

    /// Writes or updates `GROQ_API_KEY` in both env files and switches provider to Groq.
    pub fn set_groq_api_key(&mut self, key: String) -> Result<()> {
        self.persist_env_key("GROQ_API_KEY", &key)?;
        std::env::set_var("GROQ_API_KEY", &key);
        self.groq_api_key = Some(key);
        self.set_llm_provider(LlmProvider::Groq)?;
        Ok(())
    }

    pub fn set_groq_model(&mut self, model: String) -> Result<()> {
        self.groq_model = self.persist_model_slot("GROQ_MODEL", model)?;
        Ok(())
    }

    pub fn set_groq_jev_routing(&mut self, enabled: bool) -> Result<()> {
        let value = if enabled { "on" } else { "off" };
        self.persist_env_key("VYBRID_GROQ_JEV_ROUTING", value)?;
        std::env::set_var("VYBRID_GROQ_JEV_ROUTING", value);
        self.groq_jev_routing = enabled;
        Ok(())
    }

    pub fn set_groq_jev_models(&mut self, models: crate::client::jev::TierModels) -> Result<()> {
        if [&models.prep, &models.code, &models.code_hard, &models.quick]
            .iter()
            .any(|m| m.trim().is_empty())
        {
            anyhow::bail!("Groq Jev tier model IDs must not be empty.");
        }
        self.groq_jev_models.prep =
            self.persist_model_slot("VYBRID_GROQ_JEV_MODEL_PREP", models.prep)?;
        self.groq_jev_models.code =
            self.persist_model_slot("VYBRID_GROQ_JEV_MODEL_CODE", models.code)?;
        self.groq_jev_models.code_hard =
            self.persist_model_slot("VYBRID_GROQ_JEV_MODEL_CODE_HARD", models.code_hard)?;
        self.groq_jev_models.quick =
            self.persist_model_slot("VYBRID_GROQ_JEV_MODEL_QUICK", models.quick)?;
        Ok(())
    }

    pub fn jev_enabled(&self) -> bool {
        match self.llm_provider {
            LlmProvider::Groq => self.groq_jev_routing,
            LlmProvider::OpenRouter => self.jev_routing,
            LlmProvider::LmStudio => false,
        }
    }

    /// The provider menus can edit either set of tiers. Only the active
    /// provider's enabled set may affect chat and output-limit recovery.
    pub fn active_jev_tiers(&self) -> Option<crate::client::jev::TierModels> {
        self.jev_enabled().then(|| match self.llm_provider {
            LlmProvider::Groq => self.groq_jev_models.clone(),
            _ => self.jev_tier_models(),
        })
    }

    /// Writes or updates `VYBRID_LLM_PROVIDER` (`groq`, `lmstudio`, or `openrouter`).
    pub fn set_llm_provider(&mut self, provider: LlmProvider) -> Result<()> {
        let v = provider.as_env_value();
        self.persist_env_key("VYBRID_LLM_PROVIDER", v)?;
        std::env::set_var("VYBRID_LLM_PROVIDER", v);
        self.llm_provider = provider;
        Ok(())
    }

    pub fn set_lm_studio_base_url(&mut self, url: String) -> Result<()> {
        let normalized = normalize_openai_base_url(&url);
        if normalized.is_empty() {
            anyhow::bail!("LM Studio base URL was empty.");
        }
        self.persist_env_key("LM_STUDIO_BASE_URL", &normalized)?;
        std::env::set_var("LM_STUDIO_BASE_URL", &normalized);
        self.lm_studio_base_url = normalized;
        Ok(())
    }

    /// Persists the API key (Bearer token). Use [`DEFAULT_LM_STUDIO_API_KEY`] when the server has auth disabled.
    pub fn set_lm_studio_api_key(&mut self, key: String) -> Result<()> {
        self.persist_env_key("LM_STUDIO_API_KEY", &key)?;
        std::env::set_var("LM_STUDIO_API_KEY", &key);
        self.lm_studio_api_key = Some(key);
        Ok(())
    }

    pub fn set_lm_studio_model(&mut self, model: String) -> Result<()> {
        let trimmed = model.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("LM Studio model id was empty.");
        }
        self.persist_env_key("LM_STUDIO_MODEL", &trimmed)?;
        std::env::set_var("LM_STUDIO_MODEL", &trimmed);
        self.lm_studio_model = Some(trimmed);
        Ok(())
    }

    /// Writes LM Studio settings and selects the LM Studio provider.
    pub fn apply_lm_studio_profile(
        &mut self,
        base_url: String,
        api_key: String,
        model: String,
    ) -> Result<()> {
        let base = normalize_openai_base_url(&base_url);
        if base.is_empty() {
            anyhow::bail!("LM Studio base URL was empty.");
        }
        let model_trim = model.trim().to_string();
        if model_trim.is_empty() {
            anyhow::bail!("LM Studio model id was empty.");
        }
        let key = if api_key.trim().is_empty() {
            DEFAULT_LM_STUDIO_API_KEY.to_string()
        } else {
            api_key.trim().to_string()
        };

        self.persist_env_key("LM_STUDIO_BASE_URL", &base)?;
        self.persist_env_key("LM_STUDIO_API_KEY", &key)?;
        self.persist_env_key("LM_STUDIO_MODEL", &model_trim)?;
        std::env::set_var("LM_STUDIO_BASE_URL", &base);
        std::env::set_var("LM_STUDIO_API_KEY", &key);
        std::env::set_var("LM_STUDIO_MODEL", &model_trim);

        self.lm_studio_base_url = base;
        self.lm_studio_api_key = Some(key);
        self.lm_studio_model = Some(model_trim);

        self.set_llm_provider(LlmProvider::LmStudio)?;
        Ok(())
    }

    /// Writes or updates `OPENROUTER_API_KEY` in both env files.
    pub fn set_openrouter_api_key(&mut self, key: String) -> Result<()> {
        let trimmed = key.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("OpenRouter API key was empty.");
        }
        self.persist_env_key("OPENROUTER_API_KEY", &trimmed)?;
        std::env::set_var("OPENROUTER_API_KEY", &trimmed);
        self.openrouter_api_key = Some(trimmed);
        Ok(())
    }

    pub fn set_openrouter_model(&mut self, model: String) -> Result<()> {
        let trimmed = model.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("OpenRouter model id was empty.");
        }
        self.persist_env_key("OPENROUTER_MODEL", &trimmed)?;
        std::env::set_var("OPENROUTER_MODEL", &trimmed);
        self.openrouter_model = trimmed;
        Ok(())
    }

    /// Writes OpenRouter key + model and selects the OpenRouter provider.
    pub fn apply_openrouter_profile(&mut self, api_key: String, model: String) -> Result<()> {
        self.set_openrouter_api_key(api_key)?;
        self.set_openrouter_model(model)?;
        self.set_llm_provider(LlmProvider::OpenRouter)?;
        Ok(())
    }

    /// Writes or updates `SERPAPI_KEY` in both env files.
    pub fn set_serpapi_key(&mut self, key: String) -> Result<()> {
        self.persist_env_key("SERPAPI_KEY", &key)?;
        std::env::set_var("SERPAPI_KEY", &key);
        self.serpapi_key = Some(key);
        Ok(())
    }

    pub fn set_rust_lsp_enabled(&mut self, enabled: bool) -> Result<()> {
        let value = if enabled { "true" } else { "false" };
        self.persist_env_key("VYBRID_RUST_LSP_ENABLED", value)?;
        std::env::set_var("VYBRID_RUST_LSP_ENABLED", value);
        self.rust_lsp_enabled = enabled;
        Ok(())
    }

    pub fn set_rust_lsp_command(&mut self, command: String) -> Result<()> {
        let command = command.trim().to_string();
        if command.is_empty() {
            anyhow::bail!("Rust LSP command was empty.");
        }
        self.persist_env_key("VYBRID_RUST_LSP_COMMAND", &command)?;
        std::env::set_var("VYBRID_RUST_LSP_COMMAND", &command);
        self.rust_lsp_command = command;
        Ok(())
    }

    pub fn set_rust_lsp_root(&mut self, root: Option<PathBuf>) -> Result<()> {
        let value = root
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.persist_env_key("VYBRID_RUST_LSP_ROOT", &value)?;
        if value.is_empty() {
            std::env::remove_var("VYBRID_RUST_LSP_ROOT");
        } else {
            std::env::set_var("VYBRID_RUST_LSP_ROOT", &value);
        }
        self.rust_lsp_root = root;
        Ok(())
    }

    /// Persist `VYBRID_JEV_ROUTING`. Off leaves each OpenRouter turn on the pinned model.
    pub fn set_jev_routing(&mut self, enabled: bool) -> Result<()> {
        let value = if enabled { "on" } else { "off" };
        self.persist_env_key("VYBRID_JEV_ROUTING", value)?;
        std::env::set_var("VYBRID_JEV_ROUTING", value);
        self.jev_routing = enabled;
        Ok(())
    }

    pub fn set_jev_model_prep(&mut self, model: String) -> Result<()> {
        self.jev_model_prep = self.persist_model_slot("VYBRID_JEV_MODEL_PREP", model)?;
        Ok(())
    }

    pub fn set_jev_model_code(&mut self, model: String) -> Result<()> {
        self.jev_model_code = self.persist_model_slot("VYBRID_JEV_MODEL_CODE", model)?;
        Ok(())
    }

    pub fn set_jev_model_code_hard(&mut self, model: String) -> Result<()> {
        self.jev_model_code_hard = self.persist_model_slot("VYBRID_JEV_MODEL_CODE_HARD", model)?;
        Ok(())
    }

    pub fn set_jev_model_quick(&mut self, model: String) -> Result<()> {
        self.jev_model_quick = self.persist_model_slot("VYBRID_JEV_MODEL_QUICK", model)?;
        Ok(())
    }

    pub fn jev_tier_models(&self) -> crate::client::jev::TierModels {
        crate::client::jev::TierModels {
            prep: self.jev_model_prep.clone(),
            code: self.jev_model_code.clone(),
            code_hard: self.jev_model_code_hard.clone(),
            quick: self.jev_model_quick.clone(),
        }
    }

    fn persist_model_slot(&mut self, key: &str, model: String) -> Result<String> {
        let trimmed = model.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("{key} was empty.");
        }
        self.persist_env_key(key, &trimmed)?;
        std::env::set_var(key, &trimmed);
        Ok(trimmed)
    }
}

fn parse_bool_env(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_string_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse_u32_env(key: &str, default: u32) -> u32 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// Whether the active model accepts `low` / `medium` / `high` reasoning effort.
pub fn model_supports_thinking_levels(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    // Current Groq reasoning options: https://console.groq.com/docs/reasoning
    if m.contains("gpt-oss") || m == "qwen/qwen3.8-27b" || m == "meta-models/muse-spark-open" {
        return true;
    }
    if m.contains("qwen3") || m.contains("compound") {
        return false;
    }
    const NEEDLES: &[&str] = &[
        "o1",
        "o3",
        "o4",
        "deepseek-r1",
        "deepseek-r",
        "qwq",
        "gemini-2.5",
        "claude-3-7",
        "claude-sonnet-4",
        "claude-opus-4",
        "grok-3",
        "reasoning",
        "thinking",
    ];
    NEEDLES.iter().any(|needle| m.contains(needle))
}

/// Resolve configured thinking level to the value sent on the wire, if any.
pub fn effective_reasoning_effort<'a>(model: &str, configured: Option<&'a str>) -> Option<&'a str> {
    let m = model.to_ascii_lowercase();
    // Tool-heavy agent loops benefit from reaching the next action before the
    // completion cap. Keep explicit user choices authoritative.
    if configured.is_none() && m.contains("gpt-oss") {
        return Some("low");
    }
    let effort = configured?.trim();
    if effort.is_empty() {
        return None;
    }
    if m.contains("qwen3") {
        return match effort {
            "none" | "default" => Some(effort),
            "low" | "medium" | "high" if m == "qwen/qwen3.8-27b" => Some(effort),
            _ => None,
        };
    }
    if matches!(effort, "low" | "medium" | "high") && model_supports_thinking_levels(model) {
        return Some(effort);
    }
    None
}

/// Short status label for the prompt line (e.g. `think low`, `think default`, `think high (n/a)`).
pub fn format_thinking_indicator(model: &str, configured: Option<&str>) -> String {
    let cfg = configured
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default");
    match effective_reasoning_effort(model, cfg) {
        Some(active) => format!("think {active}"),
        None if cfg.is_some() => format!("think {} (n/a)", cfg.unwrap()),
        None => "think default".to_string(),
    }
}

fn format_env_value(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value
        .chars()
        .any(|c| c.is_whitespace() || c == '#' || c == '"' || c == '\'')
    {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn merge_env_file(path: &Path, key: &str, value: &str) -> Result<()> {
    let formatted_value = format_env_value(value);
    let new_line = format!("{}={}", key, formatted_value);

    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;

    if path.exists() {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        for line in content.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') || trimmed.is_empty() {
                lines.push(line.to_string());
                continue;
            }
            if let Some(eq_pos) = line.find('=') {
                let k = line[..eq_pos].trim();
                if k == key {
                    lines.push(new_line.clone());
                    replaced = true;
                    continue;
                }
            }
            lines.push(line.to_string());
        }
    }

    if !replaced {
        if !lines.is_empty()
            && !lines
                .last()
                .map(|l| l.as_str().trim().is_empty())
                .unwrap_or(true)
        {
            lines.push(String::new());
        }
        lines.push(new_line);
    }

    let out = lines.join("\n") + "\n";
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
    }
    fs::write(path, out).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_env_value_quotes_spaces_and_hashes() {
        assert_eq!(format_env_value("plain-token"), "plain-token");
        assert_eq!(format_env_value("has space"), "\"has space\"");
        assert_eq!(format_env_value("has#hash"), "\"has#hash\"");
    }

    #[test]
    fn llm_provider_parses_openrouter() {
        assert_eq!(
            LlmProvider::parse("openrouter"),
            Some(LlmProvider::OpenRouter)
        );
        assert_eq!(
            LlmProvider::parse("Open-Router"),
            Some(LlmProvider::OpenRouter)
        );
    }

    fn test_config() -> Config {
        Config {
            llm_provider: LlmProvider::OpenRouter,
            groq_api_key: None,
            groq_model: String::new(),
            groq_jev_routing: false,
            groq_jev_models: crate::client::jev::TierModels {
                prep: DEFAULT_GROQ_MODEL.into(),
                code: DEFAULT_GROQ_FAST_MODEL.into(),
                code_hard: DEFAULT_GROQ_MODEL.into(),
                quick: DEFAULT_GROQ_FAST_MODEL.into(),
            },
            groq_rate_limit_fallback_model: String::new(),
            groq_compound_model: String::new(),
            groq_compound_mini_model: String::new(),
            compound_enabled: true,
            lm_studio_base_url: String::new(),
            lm_studio_api_key: None,
            lm_studio_model: None,
            openrouter_api_key: Some("or-key".to_string()),
            openrouter_model: "anthropic/claude-sonnet-4".to_string(),
            jev_routing: false,
            jev_model_prep: DEFAULT_JEV_MODEL_PREP.to_string(),
            jev_model_code: DEFAULT_JEV_MODEL_CODE.to_string(),
            jev_model_code_hard: DEFAULT_JEV_MODEL_CODE_HARD.to_string(),
            jev_model_quick: DEFAULT_JEV_MODEL_QUICK.to_string(),
            env_file_path: PathBuf::from("/tmp/.env"),
            global_env_file_path: PathBuf::from("/tmp/global.env"),
            vybrid_dir: PathBuf::from("/tmp/.vybrid"),
            messages_dir: PathBuf::from("/tmp/messages"),
            progress_dir: PathBuf::from("/tmp/progress"),
            serpapi_key: None,
            rust_lsp_enabled: false,
            rust_lsp_command: DEFAULT_RUST_LSP_COMMAND.to_string(),
            rust_lsp_root: None,
            context_token_budget: DEFAULT_GROQ_CONTEXT_TOKEN_BUDGET,
            retry_context_token_budget: DEFAULT_GROQ_RETRY_CONTEXT_TOKEN_BUDGET,
            max_completion_tokens: DEFAULT_MAX_COMPLETION_TOKENS,
            temperature: DEFAULT_TEMPERATURE,
            reasoning_effort: None,
            groq_service_tier: DEFAULT_GROQ_SERVICE_TIER.to_string(),
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            preload_reads: true,
        }
    }

    #[test]
    fn effective_chat_client_params_openrouter() {
        let config = test_config();
        let params = config.effective_chat_client_params().unwrap();
        assert_eq!(params.0, "or-key");
        assert_eq!(params.1, OPENROUTER_BASE_URL);
        assert_eq!(params.2, "anthropic/claude-sonnet-4");
        assert!(config.build_chat_client().is_some());
    }

    #[test]
    fn only_enabled_tiers_for_the_active_provider_can_route_a_turn() {
        let mut config = test_config();
        config.jev_model_prep = "shared".into();
        config.jev_model_code = "shared".into();
        config.jev_model_code_hard = "shared".into();
        config.jev_model_quick = "shared".into();
        assert!(config.active_jev_tiers().is_none());
        config.jev_routing = true;
        assert_eq!(
            config.active_jev_tiers().unwrap().shared_model(),
            Some("shared")
        );
        assert_ne!(config.active_model_id(), "shared");
        config.llm_provider = LlmProvider::Groq;
        assert!(config.active_jev_tiers().is_none());
        config.groq_jev_routing = true;
        assert!(config.active_jev_tiers().unwrap().shared_model().is_none());
        config.llm_provider = LlmProvider::LmStudio;
        assert!(config.active_jev_tiers().is_none());
    }

    #[test]
    fn groq_routing_and_chat_credentials_are_independent_of_openrouter() {
        let mut config = test_config();
        config.llm_provider = LlmProvider::Groq;
        config.groq_api_key = Some("groq-key".into());
        config.groq_model = DEFAULT_GROQ_MODEL.into();
        config.jev_routing = true;
        assert!(!config.jev_enabled());
        config.groq_jev_routing = true;
        assert!(config.jev_enabled());
        assert_eq!(
            config.effective_chat_client_params().unwrap(),
            (
                "groq-key".into(),
                GROQ_BASE_URL.into(),
                DEFAULT_GROQ_MODEL.into()
            )
        );
        config.openrouter_api_key = None;
        assert!(config.build_chat_client().is_some());
        config.llm_provider = LlmProvider::LmStudio;
        assert!(!config.jev_enabled());
        config.llm_provider = LlmProvider::OpenRouter;
        config.jev_routing = false;
        assert!(!config.jev_enabled());
    }

    #[test]
    fn groq_model_and_tiers_persist_to_both_env_files_without_changing_openrouter() {
        let keys = [
            "GROQ_MODEL",
            "VYBRID_GROQ_JEV_ROUTING",
            "VYBRID_GROQ_JEV_MODEL_PREP",
            "VYBRID_GROQ_JEV_MODEL_CODE",
            "VYBRID_GROQ_JEV_MODEL_CODE_HARD",
            "VYBRID_GROQ_JEV_MODEL_QUICK",
        ];
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    if let Some(value) = value {
                        std::env::set_var(key, value);
                    } else {
                        std::env::remove_var(key);
                    }
                }
            }
        }
        let _restore = RestoreEnv(
            keys.iter()
                .map(|&key| (key, std::env::var_os(key)))
                .collect(),
        );
        let directory =
            std::env::temp_dir().join(format!("vybrid-groq-config-{}", uuid::Uuid::new_v4()));
        let mut config = test_config();
        config.env_file_path = directory.join("project.env");
        config.global_env_file_path = directory.join("global.env");
        for path in [&config.env_file_path, &config.global_env_file_path] {
            merge_env_file(path, "OPENROUTER_MODEL", "keep-openrouter-model").unwrap();
            merge_env_file(path, "OPENROUTER_API_KEY", "keep-openrouter-key").unwrap();
            merge_env_file(path, "VYBRID_JEV_ROUTING", "off").unwrap();
        }
        config
            .set_groq_model(" openai/gpt-oss-20b ".into())
            .unwrap();
        config.set_groq_jev_routing(true).unwrap();
        config
            .set_groq_jev_models(crate::client::jev::TierModels {
                prep: DEFAULT_GROQ_MODEL.into(),
                code: DEFAULT_GROQ_FAST_MODEL.into(),
                code_hard: "qwen/qwen3.8-27b".into(),
                quick: DEFAULT_GROQ_FAST_MODEL.into(),
            })
            .unwrap();
        assert_eq!(config.llm_provider, LlmProvider::OpenRouter);
        assert!(!config.jev_routing);
        assert_eq!(config.groq_model, DEFAULT_GROQ_FAST_MODEL);
        assert!(config.set_groq_model(" ".into()).is_err());
        for path in [&config.env_file_path, &config.global_env_file_path] {
            let env: std::collections::HashMap<_, _> = dotenvy::from_path_iter(path)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(env["GROQ_MODEL"], DEFAULT_GROQ_FAST_MODEL);
            assert_eq!(env["VYBRID_GROQ_JEV_ROUTING"], "on");
            assert_eq!(env["VYBRID_GROQ_JEV_MODEL_PREP"], DEFAULT_GROQ_MODEL);
            assert_eq!(env["VYBRID_GROQ_JEV_MODEL_CODE"], DEFAULT_GROQ_FAST_MODEL);
            assert_eq!(env["VYBRID_GROQ_JEV_MODEL_CODE_HARD"], "qwen/qwen3.8-27b");
            assert_eq!(env["VYBRID_GROQ_JEV_MODEL_QUICK"], DEFAULT_GROQ_FAST_MODEL);
            assert_eq!(env["OPENROUTER_MODEL"], "keep-openrouter-model");
            assert_eq!(env["OPENROUTER_API_KEY"], "keep-openrouter-key");
            assert_eq!(env["VYBRID_JEV_ROUTING"], "off");
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn effective_reasoning_effort_gpt_oss_and_openrouter_models() {
        assert_eq!(
            effective_reasoning_effort("openai/gpt-oss-120b", Some("medium")),
            Some("medium")
        );
        assert_eq!(
            effective_reasoning_effort("anthropic/claude-sonnet-4", Some("high")),
            Some("high")
        );
        assert_eq!(
            effective_reasoning_effort("qwen/qwen3-32b", Some("low")),
            None
        );
        assert_eq!(
            effective_reasoning_effort("openai/gpt-oss-120b", None),
            Some("low")
        );
        assert_eq!(
            effective_reasoning_effort("qwen/qwen3.8-27b", Some("high")),
            Some("high")
        );
        assert_eq!(
            effective_reasoning_effort("qwen/qwen3.8-27b", Some("none")),
            Some("none")
        );
        assert_eq!(
            effective_reasoning_effort("meta-models/muse-spark-open", Some("medium")),
            Some("medium")
        );
        assert_eq!(
            effective_reasoning_effort("minimaxai/minimax-m2.7", Some("high")),
            None
        );
    }

    #[test]
    fn format_thinking_indicator_shows_unsupported() {
        assert_eq!(
            format_thinking_indicator("qwen/qwen3-32b", Some("low")),
            "think low (n/a)"
        );
        assert_eq!(
            format_thinking_indicator("openai/gpt-oss-120b", Some("low")),
            "think low"
        );
        assert_eq!(
            format_thinking_indicator("openai/gpt-oss-120b", None),
            "think low"
        );
    }

    #[test]
    fn merge_env_file_replaces_existing_key() {
        let path = std::env::temp_dir().join(format!(
            "vybrid-env-{}-{}.env",
            std::process::id(),
            "replace"
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "A=1\nTARGET=old\n# comment\n").unwrap();

        merge_env_file(&path, "TARGET", "new value").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert!(content.contains("TARGET=\"new value\""));
        assert!(!content.contains("TARGET=old"));
        assert!(content.contains("# comment"));
    }
}
