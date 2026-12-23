//! Repositories and their open pull requests.

use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use maud::{Markup, html};

use super::{Notice, badge, failed, layout, link, require_team, run_status};
use crate::db::{PullUpdate, Repo, User};
use crate::hosts::{self, Host};
use crate::runner::{self, ReviewRequest};
use crate::{AppError, AppState, hooks, time};

/// One repository row; the switch replaces the row with its new state.
fn row(repo: &Repo) -> Markup {
    let target = format!("#repo-{}", repo.id);
    html! {
        tr id={ "repo-" (repo.id) } {
            td { a href=(link(&repo.web_url)) rel="noreferrer" { (repo.full_name) } }
            td { (repo.connection_name) " " span.muted { (repo.kind) } }
            td {
                button.switch.on[repo.enabled] hx-post={ "/repositories/" (repo.id) "/toggle" }
                    hx-target=(target) hx-swap="outerHTML" hx-disabled-elt="this"
                    title="Turn reviews of new pull requests on or off" {
                    @if repo.enabled { "On" } @else { "Off" }
                }
            }
            td {
                @if repo.health == "error" {
                    (badge("bad", "Webhook failed"))
                    div.muted { (repo.health_detail) }
                } @else if repo.enabled {
                    (badge("ok", "Healthy"))
                } @else {
                    span.muted { "—" }
                }
            }
            td.number { (repo.open_pulls) }
            td.number {
                a href={ "/findings?state=open&days=0&repo=" (repo.id) } { (repo.open_findings) }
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
    let repos = state.db.repos(&scope).await?;
    let body = html! {
        @if repos.is_empty() {
            p.empty {
                "No repositories yet. " a href="/integrations" { "Connect a git host" }
                " and its repositories appear here."
            }
        } @else {
            table {
                thead {
                    tr {
                        th { "Repository" } th { "Connection" } th { "Code review" }
                        th { "Webhook" } th.number { "Open pull requests" } th.number { "Open findings" }
                    }
                }
                tbody { @for repo in &repos { (row(repo)) } }
            }
        }
    };
    Ok(layout(
        &user,
        "/repositories",
        "Repositories",
        &notice,
        body,
    ))
}

/// Replace the recorded open pull requests of a repository with the ones
/// the host lists now.
pub async fn sync_pulls(state: &AppState, host: &Host<'_>, repo: &Repo) -> Result<(), AppError> {
    let open = host
        .open_pulls(hosts::reference(repo))
        .await
        .map_err(AppError::Invalid)?;
    state.db.close_pulls(repo.id).await?;
    for pull in &open {
        let update = PullUpdate {
            repository: repo.id,
            number: pull.number,
            title: &pull.title,
            author: &pull.author,
            url: &pull.url,
            state: "open",
            head_sha: &pull.head_sha,
        };
        state.db.upsert_pull(&update, time::now()).await?;
    }
    Ok(())
}

/// Turn reviews on (register the webhook) or off (remove it).
pub async fn toggle(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Html<String>, AppError> {
    let db = &state.db;
    let repo = db.repo(id).await?.ok_or(AppError::NotFound)?;
    require_team(&state, &user, repo.team_id).await?;
    let connection = db
        .connection(repo.connection_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let open = |sealed: &str| state.vault.open(sealed).map_err(AppError::Internal);
    let token = open(&connection.token_enc)?;
    let host = Host {
        http: &state.http,
        kind: &connection.kind,
        api_url: &connection.api_url,
        token: &token,
    };
    let reference = hosts::reference(&repo);
    if repo.enabled {
        // A hook someone already removed on the host is no reason to keep
        // reviews on here.
        if !repo.hook_id.is_empty() {
            let _ = host.delete_hook(reference, &repo.hook_id).await;
        }
        db.set_repo_state(id, false, "", "", "").await?;
    } else {
        let secret = open(&connection.hook_secret_enc)?;
        match host
            .create_hook(reference, &hooks::url(&state, &connection), &secret)
            .await
        {
            Ok(hook) => {
                db.set_repo_state(id, true, &hook, "healthy", "").await?;
                // The pull requests opened before the webhook existed.
                if let Err(error) = sync_pulls(&state, &host, &repo).await {
                    eprintln!(
                        "repos:toggle cannot list pull requests of {}: {error}",
                        repo.full_name
                    );
                }
            }
            Err(error) => {
                // The row shows the reason; the log keeps it for the operator.
                eprintln!(
                    "repos:toggle cannot register the webhook of {}: {error}",
                    repo.full_name
                );
                db.set_repo_state(id, false, "", "error", &error).await?;
            }
        }
    }
    let repo = db.repo(id).await?.ok_or(AppError::NotFound)?;
    Ok(Html(row(&repo).into_string()))
}

pub async fn pulls(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    let scope = state.db.team_ids_for(&user).await?;
    let pulls = state.db.open_pulls(&scope).await?;
    let body = html! {
        @if pulls.is_empty() {
            p.empty { "No open pull requests in the repositories under review." }
        } @else {
            table {
                thead {
                    tr {
                        th { "Pull request" } th { "Repository" } th { "Author" } th { "Updated" }
                        th.number { "Open findings" } th { "Last review" } th {}
                    }
                }
                tbody {
                    @for pull in &pulls {
                        tr {
                            td {
                                a href=(link(&pull.url)) rel="noreferrer" { "#" (pull.number) " " (pull.title) }
                            }
                            td { (pull.repo_name) }
                            td { (pull.author) }
                            td title=(time::format(pull.updated_at)) { (time::ago(pull.updated_at)) }
                            td.number { (pull.open_findings) }
                            td { (run_status(&pull.last_run)) }
                            td {
                                form.inline method="post" action={ "/pulls/" (pull.id) "/review" } {
                                    button type="submit" { "Review now" }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(layout(&user, "/pulls", "Pull requests", &notice, body))
}

/// A person asks for a review of one pull request.
pub async fn review(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let pull = state.db.pull(id).await?.ok_or(AppError::NotFound)?;
    require_team(&state, &user, pull.team_id).await?;
    let repo = state
        .db
        .repo(pull.repository_id)
        .await?
        .ok_or(AppError::NotFound)?;
    if !repo.enabled {
        return Ok(failed(
            "/pulls",
            "Turn reviews on for the repository first.",
        ));
    }
    let request = ReviewRequest {
        repo,
        pr_number: pull.number,
        pr_url: pull.url,
        origin: "manual",
        requested_by: user.email,
    };
    let run = runner::enqueue(&state, request).await?;
    Ok(Redirect::to(&format!("/runs/{run}")).into_response())
}
