//! Agent settings: the model endpoint the engine uses and the operator's
//! extra review instructions. There is one set for the whole console, used
//! by every review whoever starts it, so only administrators see, change or
//! check it.

use axum::Form;
use axum::extract::{Query, State};
use axum::response::{Html, Response};
use maud::html;
use serde::Deserialize;

use super::{Notice, badge, done, failed, layout, require_admin};
use crate::db::User;
use crate::runner::{self, AgentSettings};
use crate::{AppError, AppState};

#[derive(Deserialize)]
pub struct SettingsForm {
    base_url: String,
    model: String,
    api_key: String,
    extra_instructions: String,
    /// Present when the "remove the stored key" box is ticked.
    remove_key: Option<String>,
}

/// The settings page, with the result of an engine check when one ran.
async fn render(
    state: &AppState,
    user: &User,
    notice: &Notice,
    check: Option<(bool, String)>,
) -> Result<Html<String>, AppError> {
    let agent = AgentSettings::load(state).await?;
    let key_hint = if agent.api_key.is_empty() {
        "No key is stored"
    } else {
        "A key is stored; leave empty to keep it"
    };
    let body = html! {
        p.muted {
            "These settings are global: the console has one set, and every review it starts uses it, \
             whoever asked for the review and whichever team owns the repository. Only administrators \
             see and change them."
        }
        p.muted {
            "A value left empty falls back to the environment of the console: "
            code { "PR_AGENT_LLM_BASE_URL" } ", " code { "PR_AGENT_LLM_API_KEY" } " and " code { "PR_AGENT_MODEL" }
            ". An " code { "OPENCODE_CONFIG" } " in the environment replaces all of them."
        }
        form.stack method="post" action="/settings" {
            label {
                "API base URL (OpenAI-compatible)"
                input type="url" name="base_url" value=(agent.base_url) placeholder="https://llm.example.com/v1";
            }
            label { "Model" input type="text" name="model" value=(agent.model) placeholder="gpt-oss"; }
            label {
                "API key"
                input type="password" name="api_key" autocomplete="off" placeholder=(key_hint);
            }
            @if !agent.api_key.is_empty() {
                label.check { input type="checkbox" name="remove_key" value="1"; "Remove the stored key" }
            }
            label {
                "Extra review instructions"
                textarea name="extra_instructions" placeholder="For example: treat missing tests for new endpoints as a finding." {
                    (agent.extra_instructions)
                }
            }
            button.primary type="submit" { "Save" }
        }
        h2 { "Engine check" }
        p.muted {
            "Runs " code { "pr_agent doctor" }
            " with the saved settings: the opencode binary and one model completion."
        }
        form method="post" action="/settings/check" {
            button type="submit" { "Check the engine" }
        }
        @if let Some((passed, output)) = &check {
            div.actions { @if *passed { (badge("ok", "Passed")) } @else { (badge("bad", "Failed")) } }
            pre.log { (output) }
        }
    };
    Ok(layout(user, "/settings", "Agent settings", notice, body))
}

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    require_admin(&user)?;
    render(&state, &user, &notice, None).await
}

pub async fn save(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<SettingsForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    let base_url = form.base_url.trim().trim_end_matches('/');
    if !base_url.is_empty() && !base_url.starts_with("https://") && !base_url.starts_with("http://")
    {
        return Ok(failed(
            "/settings",
            "The API base URL must start with https:// or http://.",
        ));
    }
    // One change: a review that starts now gets the old settings or the new
    // ones, never the new address with the old key.
    let mut values = vec![
        ("llm_base_url", base_url),
        ("llm_model", form.model.trim()),
        ("extra_instructions", form.extra_instructions.trim()),
    ];
    let key = form.api_key.trim();
    let sealed = (!key.is_empty()).then(|| state.vault.seal(key));
    if form.remove_key.is_some() {
        values.push(("llm_api_key", ""));
    } else if let Some(sealed) = &sealed {
        values.push(("llm_api_key", sealed));
    }
    state.db.set_settings(&values).await?;
    Ok(done(
        "/settings",
        "Saved. Every review started from now on uses these settings.",
    ))
}

pub async fn check(State(state): State<AppState>, user: User) -> Result<Html<String>, AppError> {
    require_admin(&user)?;
    let result = runner::doctor(&state).await?;
    render(&state, &user, &Notice::default(), Some(result)).await
}
