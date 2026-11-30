//! One-shot completions with the user's configured summary model.
//!
//! Classification and project profiles reuse whichever provider the user set
//! up for summaries (Claude Code CLI, Ollama, an API key provider, …), so the
//! Notion export needs no model settings of its own.

use sqlx::SqlitePool;

use crate::database::repositories::setting::SettingsRepository;
use crate::summary::llm_client::{claude_max_tokens, generate_summary, LLMProvider};

pub async fn complete(pool: &SqlitePool, system_prompt: &str, user_prompt: &str) -> Result<String, String> {
    let setting = SettingsRepository::get_model_config(pool)
        .await
        .map_err(|e| format!("Could not read the summary model settings: {e}"))?
        .ok_or_else(|| "No summary model is configured. Choose one in Settings → Summary.".to_string())?;
    let provider = LLMProvider::from_str(&setting.provider)?;
    let model = setting.model.clone();

    let api_key = match provider {
        LLMProvider::Ollama | LLMProvider::BuiltInAI | LLMProvider::ClaudeCli | LLMProvider::CustomOpenAI => String::new(),
        _ => SettingsRepository::get_api_key(pool, &setting.provider)
            .await
            .map_err(|e| format!("Could not read the API key for {}: {e}", setting.provider))?
            .filter(|key| !key.is_empty())
            .ok_or_else(|| format!("API key not found for {}", setting.provider))?,
    };

    let ollama_endpoint = if provider == LLMProvider::Ollama { setting.ollama_endpoint.clone() } else { None };
    let claude_cli_path = if provider == LLMProvider::ClaudeCli {
        SettingsRepository::get_claude_cli_path(pool).await.ok().flatten()
    } else {
        None
    };

    let (custom_endpoint, custom_key, custom_max_tokens, temperature, top_p) = if provider == LLMProvider::CustomOpenAI {
        let config = SettingsRepository::get_custom_openai_config(pool)
            .await
            .map_err(|e| format!("Could not read the custom OpenAI settings: {e}"))?
            .ok_or_else(|| "Custom OpenAI provider selected but not configured".to_string())?;
        (
            Some(config.endpoint),
            config.api_key,
            config.max_tokens.map(|t| t as u32),
            config.temperature,
            config.top_p,
        )
    } else {
        (None, None, None, None, None)
    };
    let api_key = if provider == LLMProvider::CustomOpenAI { custom_key.unwrap_or_default() } else { api_key };

    let max_tokens = match provider {
        LLMProvider::Claude => Some(claude_max_tokens(&model, None)?),
        LLMProvider::CustomOpenAI => custom_max_tokens,
        _ => None,
    };
    let app_data_dir = Some(crate::paths::install_data_root());
    let client = reqwest::Client::new();

    generate_summary(
        &client,
        &provider,
        &model,
        &api_key,
        system_prompt,
        user_prompt,
        ollama_endpoint.as_deref(),
        custom_endpoint.as_deref(),
        max_tokens,
        temperature,
        top_p,
        app_data_dir.as_ref(),
        claude_cli_path.as_deref(),
        None,
    )
    .await
}
