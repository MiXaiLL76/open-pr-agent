//! Teams. Anyone creates a team and adds colleagues by email; what a team
//! connects is visible to its members only. Owners and administrators manage
//! a team: they remove members and hand the owner role to others.

use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{Html, Response};
use maud::html;
use serde::Deserialize;

use super::{Notice, badge, done, failed, layout, require_team};
use crate::db::User;
use crate::{AppError, AppState, time};

pub const OWNER: &str = "owner";
pub const MEMBER: &str = "member";
/// Why the last owner stays: a team without one could not be managed.
pub const NEEDS_OWNER: &str = "A team needs an owner. Make someone else an owner first.";

#[derive(Deserialize)]
pub struct NameForm {
    name: String,
}

#[derive(Deserialize)]
pub struct EmailForm {
    email: String,
}

#[derive(Deserialize)]
pub struct RoleForm {
    email: String,
    role: String,
}

/// A full email address in the form memberships are stored in.
pub fn normalized_email(input: &str) -> Option<String> {
    let email = input.trim().to_ascii_lowercase();
    let valid = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(name, domain)| !name.is_empty() && domain.contains('.'));
    valid.then_some(email)
}

/// Whether this person is the only owner the team has, so removing them or
/// taking the role away would leave the team without one.
pub async fn is_last_owner(state: &AppState, team: i64, email: &str) -> Result<bool, AppError> {
    let members = state.db.members(team).await?;
    let mut owners = members.iter().filter(|member| member.role == OWNER);
    Ok(matches!((owners.next(), owners.next()), (Some(only), None) if only.email == email))
}

/// Owners and administrators manage a team.
async fn manages(state: &AppState, user: &User, team: i64) -> Result<bool, AppError> {
    let own_role = state.db.member_role(team, &user.email).await?;
    Ok(user.is_admin || own_role.as_deref() == Some(OWNER))
}

pub async fn page(
    State(state): State<AppState>,
    user: User,
    Query(notice): Query<Notice>,
) -> Result<Html<String>, AppError> {
    let scope = state.db.team_ids_for(&user).await?;
    let teams = state.db.teams(&scope).await?;
    let mut cards = Vec::new();
    for team in &teams {
        let members = state.db.members(team.id).await?;
        let owners = members.iter().filter(|member| member.role == OWNER).count();
        let manages = user.is_admin
            || members
                .iter()
                .any(|member| member.email == user.email && member.role == OWNER);
        let role_action = format!("/teams/{}/members/role", team.id);
        cards.push(html! {
            div.card {
                strong { (team.name) }
                div.muted { (team.members) " members · " (team.connections) " connections" }
                table {
                    tbody {
                        @for member in &members {
                            @let owner = member.role == OWNER;
                            @let own = member.email == user.email;
                            // The last owner keeps the role and the place.
                            @let fixed = owner && owners == 1;
                            tr {
                                td { (member.email) }
                                td {
                                    @if owner { (badge("info", "Owner")) }
                                    @else { span.muted { "added by " (member.added_by) } }
                                }
                                td {
                                    @if manages && !fixed {
                                        form.inline method="post" action=(role_action) {
                                            input type="hidden" name="email" value=(member.email);
                                            @if owner {
                                                input type="hidden" name="role" value=(MEMBER);
                                                button.link type="submit" { "Make member" }
                                            } @else {
                                                input type="hidden" name="role" value=(OWNER);
                                                button.link type="submit" { "Make owner" }
                                            }
                                        }
                                    }
                                }
                                td {
                                    @if (manages || own) && !fixed {
                                        form.inline method="post" action={ "/teams/" (team.id) "/members/remove" } {
                                            input type="hidden" name="email" value=(member.email);
                                            button.link type="submit" {
                                                @if own { "Leave" } @else { "Remove" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                form.row method="post" action={ "/teams/" (team.id) "/members" } {
                    label { "Add a member by email" input type="email" name="email" required; }
                    button type="submit" { "Add" }
                }
                @if manages && team.connections == 0 {
                    div.actions {
                        form.inline method="post" action={ "/teams/" (team.id) "/delete" }
                            onsubmit="return confirm('Delete this team?')" {
                            button.danger type="submit" { "Delete team" }
                        }
                    }
                }
            }
        });
    }
    let body = html! {
        form.row method="post" action="/teams" {
            label { "New team" input type="text" name="name" required maxlength="80" placeholder="Payments"; }
            button.primary type="submit" { "Create team" }
        }
        @if cards.is_empty() {
            p.empty {
                "You are in no team yet. Create one, or ask a colleague to add your email to theirs."
            }
        } @else {
            div.grid { @for card in &cards { (card) } }
        }
    };
    Ok(layout(&user, "/teams", "Teams", &notice, body))
}

pub async fn create(
    State(state): State<AppState>,
    user: User,
    Form(form): Form<NameForm>,
) -> Result<Response, AppError> {
    let name: String = form.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Ok(failed("/teams", "Give the team a name."));
    }
    state.db.create_team(&name, &user, time::now()).await?;
    Ok(done(
        "/teams",
        &format!("Team {name} created. Add members by email, then connect a git host."),
    ))
}

pub async fn add_member(
    State(state): State<AppState>,
    user: User,
    Path(team): Path<i64>,
    Form(form): Form<EmailForm>,
) -> Result<Response, AppError> {
    require_team(&state, &user, team).await?;
    let Some(email) = normalized_email(&form.email) else {
        return Ok(failed("/teams", "Enter a full email address."));
    };
    state
        .db
        .add_member(team, &email, MEMBER, &user.email, time::now())
        .await?;
    Ok(done(
        "/teams",
        &format!("{email} sees this team from their next sign-in."),
    ))
}

/// An owner or an administrator hands the owner role to a member, or takes
/// it back.
pub async fn set_role(
    State(state): State<AppState>,
    user: User,
    Path(team): Path<i64>,
    Form(form): Form<RoleForm>,
) -> Result<Response, AppError> {
    if !manages(&state, &user, team).await? {
        return Err(AppError::Forbidden);
    }
    let role = match form.role.as_str() {
        OWNER => OWNER,
        MEMBER => MEMBER,
        _ => return Err(AppError::Invalid("The role is owner or member.".into())),
    };
    if state.db.member_role(team, &form.email).await?.is_none() {
        return Ok(failed(
            "/teams",
            &format!("{} is not in this team.", form.email),
        ));
    }
    if role == MEMBER && is_last_owner(&state, team, &form.email).await? {
        return Ok(failed("/teams", NEEDS_OWNER));
    }
    state.db.set_member_role(team, &form.email, role).await?;
    Ok(done(
        "/teams",
        &format!("{} is now {role} of the team.", form.email),
    ))
}

pub async fn remove_member(
    State(state): State<AppState>,
    user: User,
    Path(team): Path<i64>,
    Form(form): Form<EmailForm>,
) -> Result<Response, AppError> {
    require_team(&state, &user, team).await?;
    if !manages(&state, &user, team).await? && form.email != user.email {
        return Err(AppError::Forbidden);
    }
    if is_last_owner(&state, team, &form.email).await? {
        return Ok(failed("/teams", NEEDS_OWNER));
    }
    state.db.remove_member(team, &form.email).await?;
    Ok(done(
        "/teams",
        &format!("{} was removed from the team.", form.email),
    ))
}

pub async fn delete(
    State(state): State<AppState>,
    user: User,
    Path(team): Path<i64>,
) -> Result<Response, AppError> {
    if !manages(&state, &user, team).await? {
        return Err(AppError::Forbidden);
    }
    let has_connections = state
        .db
        .teams(&[team])
        .await?
        .first()
        .is_some_and(|team| team.connections > 0);
    if has_connections {
        return Ok(failed("/teams", "Remove the team's connections first."));
    }
    state.db.delete_team(team).await?;
    Ok(done("/teams", "The team was deleted."))
}
