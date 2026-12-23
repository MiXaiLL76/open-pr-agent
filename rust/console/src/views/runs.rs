//! Review runs and their logs.

use axum::extract::{Path, Query, State};
use axum::response::{Html, IntoResponse, Response};
use maud::{Markup, html};

use super::{Notice, layout, require_team, run_status};
use crate::db::{Run, User};
use crate::{AppError, AppState, time};

fn is_active(run: &Run) -> bool {
    matches!(run.status.as_str(), "queued" | "running")
}

fn duration(run: &Run) -> String {
    if run.started_at == 0 {
        return "—".into();
    }
    let end = if run.finished_at > 0 {
        run.finished_at
    } else {
        time::now()
    };
    let seconds = (end - run.started_at).max(0);
    format!("{}m {:02}s", seconds / 60, seconds % 60)
}

pub fn table(runs: &[Run]) -> Markup {
    html! {
        @if runs.is_empty() {
            p.empty { "No review has run yet." }
        } @else {
            table {
                thead {
                    tr {
                        th { "Run" } th { "Repository" } th { "Pull request" } th { "Status" }
                        th { "Started by" } th { "Queued" } th { "Duration" } th.number { "Tokens" }
                    }
                }
                tbody {
                    @for run in runs {
                        tr {
                            td { a href={ "/runs/" (run.id) } { "#" (run.id) } }
                            td { (run.repo_name) }
                            td { a href=(super::link(&run.pr_url)) rel="noreferrer" { "#" (run.pr_number) } }
                            td { (run_status(&run.status)) }
                            td {
                                @if run.requested_by.is_empty() { (run.origin) } @else { (run.requested_by) }
                            }
                            td title=(time::format(run.created_at)) { (time::ago(run.created_at)) }
                            td { (duration(run)) }
                            td.number { (run.tokens_in + run.tokens_out) }
                        }
                    }
                }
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
    let runs = state.db.runs(&scope, false, 100).await?;
    Ok(layout(&user, "/runs", "Review runs", &notice, table(&runs)))
}

/// The log block. While the run is going it asks for itself again.
fn log_block(run: &Run) -> Markup {
    let poll = is_active(run).then(|| format!("/runs/{}/log", run.id));
    html! {
        pre.log hx-get=[poll] hx-trigger=[is_active(run).then_some("every 3s")] hx-swap="outerHTML" {
            @if run.log.is_empty() { "No output yet." } @else { (run.log) }
        }
    }
}

async fn visible_run(state: &AppState, user: &User, id: i64) -> Result<Run, AppError> {
    let run = state.db.run(id).await?.ok_or(AppError::NotFound)?;
    require_team(state, user, run.team_id).await?;
    Ok(run)
}

pub async fn detail(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Html<String>, AppError> {
    let run = visible_run(&state, &user, id).await?;
    let body = html! {
        div.stats {
            div.stat { div.value { (run_status(&run.status)) } div.muted { "Exit code " (run.exit_code) } }
            div.stat { div.value { (duration(&run)) } div.muted { "Queued " (time::format(run.created_at)) } }
            div.stat { div.value { (run.tokens_in) " / " (run.tokens_out) } div.muted { "Tokens in / out" } }
        }
        p {
            (run.repo_name) " · "
            a href=(super::link(&run.pr_url)) rel="noreferrer" { "pull request #" (run.pr_number) }
            " · started by "
            @if run.requested_by.is_empty() { (run.origin) } @else { (run.requested_by) }
        }
        h2 { "Log" }
        (log_block(&run))
    };
    Ok(layout(
        &user,
        "/runs",
        &format!("Review run #{id}"),
        &Notice::default(),
        body,
    ))
}

pub async fn log(
    State(state): State<AppState>,
    user: User,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let run = visible_run(&state, &user, id).await?;
    if !is_active(&run) {
        // The run ended: reload the page for its final status and figures.
        return Ok(([("HX-Refresh", "true")], "").into_response());
    }
    Ok(Html(log_block(&run).into_string()).into_response())
}
