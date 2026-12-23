//! Git host connections: add one with a token, list its repositories,
//! remove it.

use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{Html, Response};
use maud::{Markup, html};
use serde::Deserialize;

use super::{Notice, done, failed, layout, require_team};
use crate::crypto::random_token;
use crate::db::{Connection, NewConnection, Team, User};
use crate::hosts::{self, Host};
use crate::{AppError, AppState, hooks, time};

#[derive(Deserialize)]
pub struct NewForm {
    team: i64,
    kind: String,
    name: String,
    #[serde(default)]
    url: String,
    token: String,
}

fn team_select(teams: &[Team]) -> Markup {
    html! {
        label {
            "Team"
            select name="team" required {
                @for team in teams { option value=(team.id) { (team.name) } }
            }
        }
    }
}

/// The form that adds a connection of one kind.
fn add_form(kind: &str, title: &str, teams: &[Team], help: &str) -> Markup {
    html! {
        div.card {
            strong { (title) }
            p.muted { (help) }
            form.stack method="post" action="/integrations" {
                input type="hidden" name="kind" value=(kind);
                (team_select(teams))
                label { "Name" input type="text" name="name" value=(title) required maxlength="80"; }
                @if kind == hosts::GITLAB {
                    label {
                        "GitLab address"
                        input type="url" name="url" value="https://gitlab.com" required;
                    }
                }
                label { "Access token" input type="password" name="token" required autocomplete="off"; }
                button.primary type="submit" { "Connect" }
            }
        }
    }
}

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    let scope = state.db.team_ids_for(&user).await?;
    let teams = state.db.teams(&scope).await?;
    let connections = state.db.connections(&scope).await?;
    let body = html! {
        h2 { "Connected" }
        @if connections.is_empty() {
            p.empty { "No git host is connected yet." }
        } @else {
            div.grid {
                @for connection in &connections {
                    div.card {
                        strong { (connection.name) }
                        div.muted { (connection.kind) " · " (connection.web_url) }
                        div.muted { "Team " (connection.team_name) " · acts as " (connection.account) }
                        div.muted { "Webhook address: " (hooks::url(&state, connection)) }
                        div.actions {
                            form.inline method="post" action={ "/integrations/" (connection.id) "/sync" } {
                                button type="submit" { "Refresh repositories" }
                            }
                            form.inline method="post" action={ "/integrations/" (connection.id) "/delete" }
                                onsubmit="return confirm('Remove this connection with its repositories, runs and findings?')" {
                                button.danger type="submit" { "Remove" }
                            }
                        }
                    }
                }
            }
        }
        h2 { "Add a connection" }
        @if teams.is_empty() {
            p.empty { "A connection belongs to a team. " a href="/teams" { "Create a team" } " first." }
        } @else {
            div.grid {
                (add_form(hosts::GITHUB, "GitHub", &teams,
                    "github.com. Use a token with the repo and admin:repo_hook scopes, or a fine-grained token with \
                     read and write access to Pull requests, Contents and Webhooks."))
                (add_form(hosts::GITLAB, "GitLab", &teams,
                    "gitlab.com or a self-managed instance. Use a group or project access token with the api scope \
                     and the Maintainer role."))
                div.card {
                    strong { "Azure DevOps" }
                    p.muted { "Not available yet: the review engine has no Azure DevOps adapter." }
                }
            }
        }
    };
    Ok(layout(
        &user,
        "/integrations",
        "Integrations",
        &notice,
        body,
    ))
}

fn host<'a>(state: &'a AppState, connection: &'a Connection, token: &'a str) -> Host<'a> {
    Host {
        http: &state.http,
        kind: &connection.kind,
        api_url: &connection.api_url,
        token,
    }
}

/// A connection the user may manage, and its decrypted token.
async fn owned(state: &AppState, user: &User, id: i64) -> Result<(Connection, String), AppError> {
    let connection = state.db.connection(id).await?.ok_or(AppError::NotFound)?;
    require_team(state, user, connection.team_id).await?;
    let token = state
        .vault
        .open(&connection.token_enc)
        .map_err(AppError::Internal)?;
    Ok((connection, token))
}

/// Record the repositories the token reaches; returns how many.
async fn sync_repos(
    state: &AppState,
    connection: &Connection,
    token: &str,
) -> Result<usize, AppError> {
    let repos = host(state, connection, token)
        .repositories()
        .await
        .map_err(AppError::Invalid)?;
    for repo in &repos {
        state
            .db
            .upsert_repo(
                connection.id,
                &repo.external_id,
                &repo.full_name,
                &repo.web_url,
                time::now(),
            )
            .await?;
    }
    Ok(repos.len())
}

pub async fn add(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<NewForm>,
) -> Result<Response, AppError> {
    require_team(&state, &user, form.team).await?;
    let (name, token) = (form.name.trim(), form.token.trim());
    if name.is_empty() || token.is_empty() {
        return Ok(failed(
            "/integrations",
            "Give the connection a name and a token.",
        ));
    }
    let (web_url, api_url) = match form.kind.as_str() {
        hosts::GITHUB => (
            "https://github.com".to_string(),
            "https://api.github.com".to_string(),
        ),
        hosts::GITLAB => {
            let web = form.url.trim().trim_end_matches('/').to_string();
            if !web.starts_with("https://") && !web.starts_with("http://") {
                return Ok(failed(
                    "/integrations",
                    "The GitLab address must start with https://.",
                ));
            }
            let api = format!("{web}/api/v4");
            (web, api)
        }
        _ => return Err(AppError::Invalid("Unknown kind of git host.".into())),
    };
    let probe = Host {
        http: &state.http,
        kind: &form.kind,
        api_url: &api_url,
        token,
    };
    let account = match probe.account().await {
        Ok(account) => account,
        Err(error) => return Ok(failed("/integrations", &error)),
    };
    let new = NewConnection {
        team_id: form.team,
        kind: &form.kind,
        name,
        web_url: &web_url,
        api_url: &api_url,
        token_enc: &state.vault.seal(token),
        // Each connection gets its own webhook secret.
        hook_secret_enc: &state.vault.seal(&random_token(32)),
        account: &account,
        created_by: &user.email,
    };
    let id = state.db.insert_connection(&new, time::now()).await?;
    let connection = state.db.connection(id).await?.ok_or(AppError::NotFound)?;
    Ok(match sync_repos(&state, &connection, token).await {
        Ok(count) => done(
            "/repositories",
            &format!(
                "Connected as {account}: {count} repositories found. Turn reviews on for the ones to cover."
            ),
        ),
        Err(error) => failed(
            "/integrations",
            &format!("Connected as {account}, but listing repositories failed: {error}"),
        ),
    })
}

pub async fn sync(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let (connection, token) = owned(&state, &user, id).await?;
    Ok(match sync_repos(&state, &connection, &token).await {
        Ok(count) => done(
            "/integrations",
            &format!("{}: {count} repositories found.", connection.name),
        ),
        Err(error) => failed("/integrations", &error.to_string()),
    })
}

pub async fn delete(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let (connection, token) = owned(&state, &user, id).await?;
    // Take the webhooks off the host, so it stops calling an address that
    // no longer answers. A hook that is already gone is fine.
    let host = host(&state, &connection, &token);
    for repo in state.db.repos(&[connection.team_id]).await? {
        if repo.connection_id == id && !repo.hook_id.is_empty() {
            let _ = host
                .delete_hook(hosts::reference(&repo), &repo.hook_id)
                .await;
        }
    }
    state.db.delete_connection(id).await?;
    Ok(done(
        "/integrations",
        &format!("{} was removed.", connection.name),
    ))
}
