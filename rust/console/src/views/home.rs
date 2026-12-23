//! The overview: the week in numbers, reviews in progress, what is connected.

use axum::extract::{Query, State};
use axum::response::Html;
use maud::{Markup, html};

use super::{Notice, layout, runs, stat};
use crate::db::{FINDINGS_FROM, FindingFilter, Run, User, findings_where, in_list};
use crate::{AppError, AppState, time};

const WEEK: i64 = 7 * 86_400;

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    let db = &state.db;
    let scope = db.team_ids_for(&user).await?;
    let since = time::now() - WEEK;
    let findings = |filter: FindingFilter| {
        format!(
            "SELECT COUNT(*) AS n {FINDINGS_FROM} WHERE {}",
            findings_where(&scope, &filter)
        )
    };
    let raised = db
        .count(&findings(FindingFilter {
            since,
            ..Default::default()
        }))
        .await?;
    let resolved = db
        .count(&findings(FindingFilter {
            since,
            state: Some("resolved"),
            ..Default::default()
        }))
        .await?;
    let open = db
        .count(&findings(FindingFilter {
            state: Some("open"),
            ..Default::default()
        }))
        .await?;
    let reviews = db
        .count(&format!(
            "SELECT COUNT(*) AS n FROM runs x JOIN repositories r ON r.id = x.repository_id \
             JOIN connections c ON c.id = r.connection_id \
             WHERE c.team_id IN {} AND x.created_at >= {since}",
            in_list(&scope)
        ))
        .await?;
    let connections = db.connections(&scope).await?;
    let repos = db.repos(&scope).await?;
    let enabled = repos.iter().filter(|repo| repo.enabled).count();
    let open_pulls: i64 = repos
        .iter()
        .filter(|repo| repo.enabled)
        .map(|repo| repo.open_pulls)
        .sum();
    let active = db.runs(&scope, true, 50).await?;
    let recent = db.runs(&scope, false, 8).await?;
    let model = db.setting("llm_model").await?;

    // The next step of the setup, while there is one.
    let next_step = if scope.is_empty() {
        Some((
            "/teams",
            "Create a team",
            "Connections, repositories and findings belong to a team.",
        ))
    } else if connections.is_empty() {
        Some((
            "/integrations",
            "Connect GitHub or GitLab",
            "Add a token and choose the repositories to review.",
        ))
    } else if enabled == 0 {
        Some((
            "/repositories",
            "Enable reviews",
            "Turn reviews on for the repositories you want covered.",
        ))
    } else {
        None
    };
    let share = if raised > 0 {
        format!(" ({}%)", resolved * 100 / raised)
    } else {
        String::new()
    };

    let body = html! {
        @if let Some((href, action, why)) = next_step {
            p.notice { a href=(href) { (action) } " — " (why) }
        }
        @if user.is_admin && model.is_empty() {
            p.notice {
                "No model is set in the console, so reviews use the engine settings from the environment. "
                a href="/settings" { "Set the model" }
            }
        }
        div.stats {
            (stat(&raised.to_string(), "Findings raised, last 7 days"))
            (stat(&format!("{resolved}{share}"), "Of them resolved"))
            (stat(&open.to_string(), "Findings still open"))
            (stat(&reviews.to_string(), "Reviews run, last 7 days"))
            (stat(&open_pulls.to_string(), "Open pull requests"))
            (stat(&format!("{enabled} of {}", repos.len()), "Repositories under review"))
        }
        h2 { "Reviews in progress" }
        div hx-get="/partials/activity" hx-trigger="every 5s" hx-swap="innerHTML" {
            (activity_list(&active))
        }
        h2 { "Connections" }
        @if connections.is_empty() {
            p.empty { "No git host is connected. " a href="/integrations" { "Add a connection" } }
        } @else {
            div.grid {
                @for connection in &connections {
                    @let owned = repos.iter().filter(|repo| repo.connection_id == connection.id);
                    @let reviewed = owned.clone().filter(|repo| repo.enabled).count();
                    div.card {
                        strong { (connection.name) }
                        div.muted { (connection.kind) " · " (connection.web_url) }
                        div.muted { "Team " (connection.team_name) " · acts as " (connection.account) }
                        div { (reviewed) " of " (owned.count()) " repositories reviewed" }
                    }
                }
            }
        }
        h2 { "Recent reviews" }
        (runs::table(&recent))
    };
    Ok(layout(&user, "/", "Home", &notice, body))
}

fn activity_list(active: &[Run]) -> Markup {
    html! {
        @if active.is_empty() {
            p.empty { "No review is running." }
        } @else {
            (runs::table(active))
        }
    }
}

/// The running reviews alone; the overview polls this.
pub async fn activity(State(state): State<AppState>, user: User) -> Result<Html<String>, AppError> {
    let scope = state.db.team_ids_for(&user).await?;
    let active = state.db.runs(&scope, true, 50).await?;
    Ok(Html(activity_list(&active).into_string()))
}
