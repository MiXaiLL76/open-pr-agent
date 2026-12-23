//! Storage. One set of queries serves SQLite and PostgreSQL through the
//! sqlx `Any` driver, so the SQL stays in their common subset: `$n`
//! placeholders used once each, BIGINT numbers, TEXT strings, Unix-second
//! timestamps, and no NULLs (an absent value is `''` or `0`).

use std::collections::HashMap;

use sqlx::any::{AnyPoolOptions, AnyRow};
use sqlx::{AnyPool, Row};

pub type DbResult<T> = Result<T, sqlx::Error>;

/// Every statement is idempotent, so startup applies the whole list. A later
/// change to an existing table needs a versioned step here.
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS users (id {ID}, email TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '', \
     subject TEXT NOT NULL DEFAULT '', is_admin BIGINT NOT NULL DEFAULT 0, created_at BIGINT NOT NULL, \
     last_login_at BIGINT NOT NULL DEFAULT 0)",
    "CREATE TABLE IF NOT EXISTS sessions (token_hash TEXT PRIMARY KEY, user_id BIGINT NOT NULL, \
     expires_at BIGINT NOT NULL, created_at BIGINT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS login_states (state TEXT PRIMARY KEY, nonce TEXT NOT NULL, \
     verifier TEXT NOT NULL, created_at BIGINT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS teams (id {ID}, name TEXT NOT NULL, created_by BIGINT NOT NULL, \
     created_at BIGINT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS team_members (team_id BIGINT NOT NULL, email TEXT NOT NULL, \
     role TEXT NOT NULL, added_by TEXT NOT NULL DEFAULT '', created_at BIGINT NOT NULL, \
     PRIMARY KEY (team_id, email))",
    "CREATE TABLE IF NOT EXISTS connections (id {ID}, team_id BIGINT NOT NULL, kind TEXT NOT NULL, \
     name TEXT NOT NULL, web_url TEXT NOT NULL, api_url TEXT NOT NULL, token_enc TEXT NOT NULL, \
     hook_secret_enc TEXT NOT NULL, account TEXT NOT NULL DEFAULT '', created_by TEXT NOT NULL DEFAULT '', \
     created_at BIGINT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS repositories (id {ID}, connection_id BIGINT NOT NULL, \
     external_id TEXT NOT NULL, full_name TEXT NOT NULL, web_url TEXT NOT NULL DEFAULT '', \
     enabled BIGINT NOT NULL DEFAULT 0, hook_id TEXT NOT NULL DEFAULT '', health TEXT NOT NULL DEFAULT '', \
     health_detail TEXT NOT NULL DEFAULT '', synced_at BIGINT NOT NULL DEFAULT 0, \
     UNIQUE (connection_id, external_id))",
    "CREATE TABLE IF NOT EXISTS pull_requests (id {ID}, repository_id BIGINT NOT NULL, \
     number BIGINT NOT NULL, title TEXT NOT NULL DEFAULT '', author TEXT NOT NULL DEFAULT '', \
     url TEXT NOT NULL DEFAULT '', state TEXT NOT NULL DEFAULT 'open', head_sha TEXT NOT NULL DEFAULT '', \
     updated_at BIGINT NOT NULL DEFAULT 0, UNIQUE (repository_id, number))",
    "CREATE TABLE IF NOT EXISTS runs (id {ID}, repository_id BIGINT NOT NULL, pr_number BIGINT NOT NULL, \
     pr_url TEXT NOT NULL, origin TEXT NOT NULL, status TEXT NOT NULL, exit_code BIGINT NOT NULL DEFAULT 0, \
     log TEXT NOT NULL DEFAULT '', tokens_in BIGINT NOT NULL DEFAULT 0, tokens_out BIGINT NOT NULL DEFAULT 0, \
     requested_by TEXT NOT NULL DEFAULT '', created_at BIGINT NOT NULL, started_at BIGINT NOT NULL DEFAULT 0, \
     finished_at BIGINT NOT NULL DEFAULT 0)",
    "CREATE TABLE IF NOT EXISTS findings (id {ID}, repository_id BIGINT NOT NULL, pr_number BIGINT NOT NULL, \
     finding_key TEXT NOT NULL, title TEXT NOT NULL DEFAULT '', content TEXT NOT NULL DEFAULT '', \
     file TEXT NOT NULL DEFAULT '', start_line BIGINT NOT NULL DEFAULT 0, end_line BIGINT NOT NULL DEFAULT 0, \
     severity TEXT NOT NULL DEFAULT '', category TEXT NOT NULL DEFAULT '', state TEXT NOT NULL DEFAULT 'open', \
     resolution TEXT NOT NULL DEFAULT '', pr_author TEXT NOT NULL DEFAULT '', first_seen_at BIGINT NOT NULL, \
     last_seen_at BIGINT NOT NULL, resolved_at BIGINT NOT NULL DEFAULT 0, \
     UNIQUE (repository_id, pr_number, finding_key))",
    "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS admins (email TEXT PRIMARY KEY, granted_by TEXT NOT NULL DEFAULT '', \
     created_at BIGINT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS runs_by_status ON runs (status)",
    "CREATE INDEX IF NOT EXISTS findings_by_first_seen ON findings (first_seen_at)",
];

#[derive(Clone)]
pub struct Db {
    pool: AnyPool,
}

fn text(row: &AnyRow, column: &str) -> String {
    row.try_get::<String, _>(column).unwrap_or_default()
}

fn int(row: &AnyRow, column: &str) -> i64 {
    row.try_get::<i64, _>(column).unwrap_or_default()
}

/// A SQL `IN` list of team ids; an empty scope matches nothing.
pub fn in_list(ids: &[i64]) -> String {
    if ids.is_empty() {
        return "(-1)".into();
    }
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    format!("({})", ids.join(","))
}

impl Db {
    pub async fn connect(url: &str) -> Result<Self, String> {
        sqlx::any::install_default_drivers();
        let postgres = url.starts_with("postgres://") || url.starts_with("postgresql://");
        if !postgres && !url.starts_with("sqlite:") {
            return Err("DATABASE_URL must start with sqlite: or postgres://".into());
        }
        // One SQLite connection serializes writers, so no request sees a
        // locked database.
        let pool = AnyPoolOptions::new()
            .max_connections(if postgres { 10 } else { 1 })
            .connect(url)
            .await
            .map_err(|error| format!("cannot open the database named by DATABASE_URL: {error}"))?;
        let id = if postgres {
            "BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY"
        } else {
            "INTEGER PRIMARY KEY AUTOINCREMENT"
        };
        let schema = |error: sqlx::Error| format!("cannot create the database schema: {error}");
        let mut setup = pool.begin().await.map_err(schema)?;
        if postgres {
            // Two consoles starting on an empty database would otherwise
            // both create the same table and one of them would fail.
            sqlx::query("SELECT pg_advisory_xact_lock(7262011)")
                .execute(&mut *setup)
                .await
                .map_err(schema)?;
        }
        for statement in SCHEMA {
            let statement = statement.replace("{ID}", id);
            sqlx::query(&statement)
                .execute(&mut *setup)
                .await
                .map_err(schema)?;
        }
        setup.commit().await.map_err(schema)?;
        Ok(Self { pool })
    }

    /// The single number a `SELECT COUNT(*) AS n ...` returns.
    pub async fn count(&self, sql: &str) -> DbResult<i64> {
        Ok(int(&sqlx::query(sql).fetch_one(&self.pool).await?, "n"))
    }

    pub async fn setting(&self, key: &str) -> DbResult<String> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| text(&row, "value")).unwrap_or_default())
    }

    /// Every stored setting, read by one statement, so values that were
    /// saved together are seen together.
    pub async fn settings(&self) -> DbResult<HashMap<String, String>> {
        let rows = sqlx::query("SELECT key, value FROM settings")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|row| (text(row, "key"), text(row, "value")))
            .collect())
    }

    /// Store several settings as one change: all of them or none, and no
    /// reader sees half of it.
    pub async fn set_settings(&self, values: &[(&str, &str)]) -> DbResult<()> {
        let mut change = self.pool.begin().await?;
        for (key, value) in values {
            sqlx::query(
                "INSERT INTO settings (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            )
            .bind(*key)
            .bind(*value)
            .execute(&mut *change)
            .await?;
        }
        change.commit().await
    }
}

// ---- users and sessions -----------------------------------------------------

#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub is_admin: bool,
}

impl Db {
    /// Record a sign-in. The admin flag follows the configuration at every
    /// sign-in, so removing an email from the list takes effect.
    pub async fn upsert_user(
        &self,
        email: &str,
        name: &str,
        subject: &str,
        is_admin: bool,
        now: i64,
    ) -> DbResult<User> {
        let row = sqlx::query(
            "INSERT INTO users (email, name, subject, is_admin, created_at, last_login_at) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (email) DO UPDATE SET name = excluded.name, subject = excluded.subject, \
             is_admin = excluded.is_admin, last_login_at = excluded.last_login_at RETURNING id",
        )
        .bind(email)
        .bind(name)
        .bind(subject)
        .bind(i64::from(is_admin))
        .bind(now)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(User {
            id: int(&row, "id"),
            email: email.into(),
            name: name.into(),
            is_admin,
        })
    }

    pub async fn create_session(
        &self,
        token_hash: &str,
        user: i64,
        expires_at: i64,
        now: i64,
    ) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(token_hash)
        .bind(user)
        .bind(expires_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn user_by_session(&self, token_hash: &str, now: i64) -> DbResult<Option<User>> {
        let row = sqlx::query(
            "SELECT u.id AS id, u.email AS email, u.name AS name, u.is_admin AS is_admin \
             FROM sessions s JOIN users u ON u.id = s.user_id \
             WHERE s.token_hash = $1 AND s.expires_at > $2",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| User {
            id: int(&row, "id"),
            email: text(&row, "email"),
            name: text(&row, "name"),
            is_admin: int(&row, "is_admin") != 0,
        }))
    }

    pub async fn delete_session(&self, token_hash: &str) -> DbResult<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn save_login_state(
        &self,
        state: &str,
        nonce: &str,
        verifier: &str,
        now: i64,
    ) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO login_states (state, nonce, verifier, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(state)
        .bind(nonce)
        .bind(verifier)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Consume a login state: it is valid once, and only while fresh.
    pub async fn take_login_state(
        &self,
        state: &str,
        not_before: i64,
    ) -> DbResult<Option<(String, String)>> {
        let row = sqlx::query(
            "DELETE FROM login_states WHERE state = $1 AND created_at >= $2 RETURNING nonce, verifier",
        )
        .bind(state)
        .bind(not_before)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| (text(&row, "nonce"), text(&row, "verifier"))))
    }

    /// Drop expired sessions and abandoned sign-in attempts.
    pub async fn purge_expired(&self, now: i64) -> DbResult<()> {
        sqlx::query("DELETE FROM sessions WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM login_states WHERE created_at < $1")
            .bind(now - 3600)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// One team a person belongs to.
#[derive(Debug, PartialEq)]
pub struct Membership {
    pub team_id: i64,
    pub team: String,
    pub role: String,
}

/// A person as the administrators' list shows them: someone who signed in,
/// or an email a team added that has not signed in yet.
pub struct Person {
    pub email: String,
    pub name: String,
    /// Zero for a person who has not signed in yet.
    pub first_login_at: i64,
    pub last_login_at: i64,
    /// Whether a session of theirs is still valid.
    pub signed_in: bool,
    pub teams: Vec<Membership>,
}

impl Db {
    /// Everyone the console knows: the latest sign-in first, then the
    /// people a team added who have not signed in.
    pub async fn people(&self, now: i64) -> DbResult<Vec<Person>> {
        let users = sqlx::query(
            "SELECT u.email AS email, u.name AS name, u.created_at AS created_at, \
             u.last_login_at AS last_login_at, \
             (SELECT COUNT(*) FROM sessions s WHERE s.user_id = u.id AND s.expires_at > $1) AS sessions \
             FROM users u",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let mut people: Vec<Person> = users
            .iter()
            .map(|row| Person {
                email: text(row, "email"),
                name: text(row, "name"),
                first_login_at: int(row, "created_at"),
                last_login_at: int(row, "last_login_at"),
                signed_in: int(row, "sessions") > 0,
                teams: Vec::new(),
            })
            .collect();
        let memberships = sqlx::query(
            "SELECT m.email AS email, m.role AS role, t.id AS team_id, t.name AS team \
             FROM team_members m JOIN teams t ON t.id = m.team_id ORDER BY t.name",
        )
        .fetch_all(&self.pool)
        .await?;
        for row in &memberships {
            let email = text(row, "email");
            let membership = Membership {
                team_id: int(row, "team_id"),
                team: text(row, "team"),
                role: text(row, "role"),
            };
            match people.iter_mut().find(|person| person.email == email) {
                Some(person) => person.teams.push(membership),
                None => people.push(Person {
                    email,
                    name: String::new(),
                    first_login_at: 0,
                    last_login_at: 0,
                    signed_in: false,
                    teams: vec![membership],
                }),
            }
        }
        people.sort_by(|a, b| {
            b.last_login_at
                .cmp(&a.last_login_at)
                .then_with(|| a.email.cmp(&b.email))
        });
        Ok(people)
    }

    /// The people an administrator made administrators in the console, each
    /// with who did it. The configuration names the other administrators.
    pub async fn granted_admins(&self) -> DbResult<Vec<(String, String)>> {
        let rows = sqlx::query("SELECT email, granted_by FROM admins ORDER BY email")
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|row| (text(row, "email"), text(row, "granted_by")))
            .collect())
    }

    pub async fn is_granted_admin(&self, email: &str) -> DbResult<bool> {
        let row = sqlx::query("SELECT email FROM admins WHERE email = $1")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    /// Give a person the administrator rights. The person needs no account
    /// yet: the rights apply from their first sign-in with that email.
    pub async fn grant_admin(&self, email: &str, granted_by: &str, now: i64) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO admins (email, granted_by, created_at) VALUES ($1, $2, $3) \
             ON CONFLICT (email) DO NOTHING",
        )
        .bind(email)
        .bind(granted_by)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn revoke_admin(&self, email: &str) -> DbResult<()> {
        sqlx::query("DELETE FROM admins WHERE email = $1")
            .bind(email)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

// ---- teams ------------------------------------------------------------------

pub struct Team {
    pub id: i64,
    pub name: String,
    pub created_by: i64,
    pub members: i64,
    pub connections: i64,
}

pub struct Member {
    pub email: String,
    pub role: String,
    pub added_by: String,
}

impl Db {
    /// The teams whose data a user may see: their own, or all for an admin.
    pub async fn team_ids_for(&self, user: &User) -> DbResult<Vec<i64>> {
        let rows = if user.is_admin {
            sqlx::query("SELECT id FROM teams")
                .fetch_all(&self.pool)
                .await?
        } else {
            sqlx::query("SELECT team_id AS id FROM team_members WHERE email = $1")
                .bind(&user.email)
                .fetch_all(&self.pool)
                .await?
        };
        Ok(rows.iter().map(|row| int(row, "id")).collect())
    }

    pub async fn teams(&self, scope: &[i64]) -> DbResult<Vec<Team>> {
        let sql = format!(
            "SELECT t.id AS id, t.name AS name, t.created_by AS created_by, \
             (SELECT COUNT(*) FROM team_members m WHERE m.team_id = t.id) AS members, \
             (SELECT COUNT(*) FROM connections c WHERE c.team_id = t.id) AS connections \
             FROM teams t WHERE t.id IN {} ORDER BY t.name",
            in_list(scope)
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .map(|row| Team {
                id: int(row, "id"),
                name: text(row, "name"),
                created_by: int(row, "created_by"),
                members: int(row, "members"),
                connections: int(row, "connections"),
            })
            .collect())
    }

    /// Create a team with its creator as the owner.
    pub async fn create_team(&self, name: &str, creator: &User, now: i64) -> DbResult<i64> {
        let row = sqlx::query(
            "INSERT INTO teams (name, created_by, created_at) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(name)
        .bind(creator.id)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        let team = int(&row, "id");
        self.add_member(team, &creator.email, "owner", &creator.email, now)
            .await?;
        Ok(team)
    }

    pub async fn members(&self, team: i64) -> DbResult<Vec<Member>> {
        let rows = sqlx::query(
            "SELECT email, role, added_by FROM team_members WHERE team_id = $1 ORDER BY role DESC, email",
        )
        .bind(team)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| Member {
                email: text(row, "email"),
                role: text(row, "role"),
                added_by: text(row, "added_by"),
            })
            .collect())
    }

    pub async fn member_role(&self, team: i64, email: &str) -> DbResult<Option<String>> {
        let row = sqlx::query("SELECT role FROM team_members WHERE team_id = $1 AND email = $2")
            .bind(team)
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| text(&row, "role")))
    }

    /// Add a member by email. The person needs no account yet: the
    /// membership applies from their first sign-in with that email.
    pub async fn add_member(
        &self,
        team: i64,
        email: &str,
        role: &str,
        added_by: &str,
        now: i64,
    ) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO team_members (team_id, email, role, added_by, created_at) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (team_id, email) DO NOTHING",
        )
        .bind(team)
        .bind(email)
        .bind(role)
        .bind(added_by)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_member_role(&self, team: i64, email: &str, role: &str) -> DbResult<()> {
        sqlx::query("UPDATE team_members SET role = $1 WHERE team_id = $2 AND email = $3")
            .bind(role)
            .bind(team)
            .bind(email)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn remove_member(&self, team: i64, email: &str) -> DbResult<()> {
        sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND email = $2")
            .bind(team)
            .bind(email)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_team(&self, team: i64) -> DbResult<()> {
        sqlx::query("DELETE FROM team_members WHERE team_id = $1")
            .bind(team)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM teams WHERE id = $1")
            .bind(team)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

// ---- connections and repositories -------------------------------------------

#[derive(Clone)]
pub struct Connection {
    pub id: i64,
    pub team_id: i64,
    pub team_name: String,
    /// `github` or `gitlab`.
    pub kind: String,
    pub name: String,
    pub web_url: String,
    pub api_url: String,
    pub token_enc: String,
    pub hook_secret_enc: String,
    pub account: String,
}

pub struct NewConnection<'a> {
    pub team_id: i64,
    pub kind: &'a str,
    pub name: &'a str,
    pub web_url: &'a str,
    pub api_url: &'a str,
    pub token_enc: &'a str,
    pub hook_secret_enc: &'a str,
    pub account: &'a str,
    pub created_by: &'a str,
}

#[derive(Clone)]
pub struct Repo {
    pub id: i64,
    pub connection_id: i64,
    pub team_id: i64,
    pub kind: String,
    pub connection_name: String,
    pub external_id: String,
    pub full_name: String,
    pub web_url: String,
    pub enabled: bool,
    pub hook_id: String,
    pub health: String,
    pub health_detail: String,
    pub open_pulls: i64,
    pub open_findings: i64,
}

const CONNECTION_SELECT: &str = "SELECT c.id AS id, c.team_id AS team_id, t.name AS team_name, \
    c.kind AS kind, c.name AS name, c.web_url AS web_url, c.api_url AS api_url, \
    c.token_enc AS token_enc, c.hook_secret_enc AS hook_secret_enc, c.account AS account \
    FROM connections c JOIN teams t ON t.id = c.team_id";

const REPO_SELECT: &str = "SELECT r.id AS id, r.connection_id AS connection_id, c.team_id AS team_id, \
    c.kind AS kind, c.name AS connection_name, r.external_id AS external_id, r.full_name AS full_name, \
    r.web_url AS web_url, r.enabled AS enabled, r.hook_id AS hook_id, r.health AS health, \
    r.health_detail AS health_detail, \
    (SELECT COUNT(*) FROM pull_requests p WHERE p.repository_id = r.id AND p.state = 'open') AS open_pulls, \
    (SELECT COUNT(*) FROM findings f WHERE f.repository_id = r.id AND f.state = 'open') AS open_findings \
    FROM repositories r JOIN connections c ON c.id = r.connection_id";

fn connection_from(row: &AnyRow) -> Connection {
    Connection {
        id: int(row, "id"),
        team_id: int(row, "team_id"),
        team_name: text(row, "team_name"),
        kind: text(row, "kind"),
        name: text(row, "name"),
        web_url: text(row, "web_url"),
        api_url: text(row, "api_url"),
        token_enc: text(row, "token_enc"),
        hook_secret_enc: text(row, "hook_secret_enc"),
        account: text(row, "account"),
    }
}

fn repo_from(row: &AnyRow) -> Repo {
    Repo {
        id: int(row, "id"),
        connection_id: int(row, "connection_id"),
        team_id: int(row, "team_id"),
        kind: text(row, "kind"),
        connection_name: text(row, "connection_name"),
        external_id: text(row, "external_id"),
        full_name: text(row, "full_name"),
        web_url: text(row, "web_url"),
        enabled: int(row, "enabled") != 0,
        hook_id: text(row, "hook_id"),
        health: text(row, "health"),
        health_detail: text(row, "health_detail"),
        open_pulls: int(row, "open_pulls"),
        open_findings: int(row, "open_findings"),
    }
}

impl Db {
    pub async fn insert_connection(&self, new: &NewConnection<'_>, now: i64) -> DbResult<i64> {
        let row = sqlx::query(
            "INSERT INTO connections (team_id, kind, name, web_url, api_url, token_enc, \
             hook_secret_enc, account, created_by, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
        )
        .bind(new.team_id)
        .bind(new.kind)
        .bind(new.name)
        .bind(new.web_url)
        .bind(new.api_url)
        .bind(new.token_enc)
        .bind(new.hook_secret_enc)
        .bind(new.account)
        .bind(new.created_by)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(int(&row, "id"))
    }

    pub async fn connections(&self, scope: &[i64]) -> DbResult<Vec<Connection>> {
        let sql = format!(
            "{CONNECTION_SELECT} WHERE c.team_id IN {} ORDER BY c.name",
            in_list(scope)
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(connection_from).collect())
    }

    pub async fn connection(&self, id: i64) -> DbResult<Option<Connection>> {
        let sql = format!("{CONNECTION_SELECT} WHERE c.id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(connection_from))
    }

    /// Remove a connection with everything recorded under it.
    pub async fn delete_connection(&self, id: i64) -> DbResult<()> {
        for table in ["findings", "runs", "pull_requests"] {
            let sql = format!(
                "DELETE FROM {table} WHERE repository_id IN \
                 (SELECT id FROM repositories WHERE connection_id = $1)"
            );
            sqlx::query(&sql).bind(id).execute(&self.pool).await?;
        }
        sqlx::query("DELETE FROM repositories WHERE connection_id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM connections WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Record a repository the host listed; a known one keeps its settings.
    pub async fn upsert_repo(
        &self,
        connection: i64,
        external_id: &str,
        full_name: &str,
        web_url: &str,
        now: i64,
    ) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO repositories (connection_id, external_id, full_name, web_url, synced_at) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (connection_id, external_id) DO UPDATE SET \
             full_name = excluded.full_name, web_url = excluded.web_url, synced_at = excluded.synced_at",
        )
        .bind(connection)
        .bind(external_id)
        .bind(full_name)
        .bind(web_url)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn repos(&self, scope: &[i64]) -> DbResult<Vec<Repo>> {
        let sql = format!(
            "{REPO_SELECT} WHERE c.team_id IN {} ORDER BY r.enabled DESC, r.full_name",
            in_list(scope)
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(repo_from).collect())
    }

    pub async fn repo(&self, id: i64) -> DbResult<Option<Repo>> {
        let sql = format!("{REPO_SELECT} WHERE r.id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(repo_from))
    }
}

impl Db {
    /// The repository a webhook names: GitLab sends the project id, GitHub
    /// the full name.
    pub async fn repo_for_hook(
        &self,
        connection: i64,
        column: &'static str,
        value: &str,
    ) -> DbResult<Option<Repo>> {
        let column = if column == "external_id" {
            "external_id"
        } else {
            "full_name"
        };
        let sql = format!("{REPO_SELECT} WHERE r.connection_id = $1 AND r.{column} = $2");
        let row = sqlx::query(&sql)
            .bind(connection)
            .bind(value)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(repo_from))
    }

    pub async fn set_repo_state(
        &self,
        id: i64,
        enabled: bool,
        hook_id: &str,
        health: &str,
        detail: &str,
    ) -> DbResult<()> {
        sqlx::query(
            "UPDATE repositories SET enabled = $1, hook_id = $2, health = $3, health_detail = $4 WHERE id = $5",
        )
        .bind(i64::from(enabled))
        .bind(hook_id)
        .bind(health)
        .bind(detail)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

// ---- pull requests ----------------------------------------------------------

pub struct Pull {
    pub id: i64,
    pub repository_id: i64,
    pub team_id: i64,
    pub repo_name: String,
    pub number: i64,
    pub title: String,
    pub author: String,
    pub url: String,
    pub state: String,
    pub updated_at: i64,
    pub open_findings: i64,
    /// The status of the latest review run, empty when there was none.
    pub last_run: String,
}

pub struct PullUpdate<'a> {
    pub repository: i64,
    pub number: i64,
    pub title: &'a str,
    pub author: &'a str,
    pub url: &'a str,
    pub state: &'a str,
    pub head_sha: &'a str,
}

const PULL_SELECT: &str = "SELECT p.id AS id, p.repository_id AS repository_id, c.team_id AS team_id, \
    r.full_name AS repo_name, p.number AS number, p.title AS title, p.author AS author, p.url AS url, \
    p.state AS state, p.updated_at AS updated_at, \
    (SELECT COUNT(*) FROM findings f WHERE f.repository_id = p.repository_id \
       AND f.pr_number = p.number AND f.state = 'open') AS open_findings, \
    COALESCE((SELECT x.status FROM runs x WHERE x.repository_id = p.repository_id \
       AND x.pr_number = p.number ORDER BY x.id DESC LIMIT 1), '') AS last_run \
    FROM pull_requests p JOIN repositories r ON r.id = p.repository_id \
    JOIN connections c ON c.id = r.connection_id";

fn pull_from(row: &AnyRow) -> Pull {
    Pull {
        id: int(row, "id"),
        repository_id: int(row, "repository_id"),
        team_id: int(row, "team_id"),
        repo_name: text(row, "repo_name"),
        number: int(row, "number"),
        title: text(row, "title"),
        author: text(row, "author"),
        url: text(row, "url"),
        state: text(row, "state"),
        updated_at: int(row, "updated_at"),
        open_findings: int(row, "open_findings"),
        last_run: text(row, "last_run"),
    }
}

impl Db {
    pub async fn upsert_pull(&self, pull: &PullUpdate<'_>, now: i64) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO pull_requests (repository_id, number, title, author, url, state, head_sha, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (repository_id, number) DO UPDATE SET \
             title = excluded.title, url = excluded.url, state = excluded.state, \
             author = CASE WHEN excluded.author = '' THEN pull_requests.author ELSE excluded.author END, \
             head_sha = excluded.head_sha, updated_at = excluded.updated_at",
        )
        .bind(pull.repository)
        .bind(pull.number)
        .bind(pull.title)
        .bind(pull.author)
        .bind(pull.url)
        .bind(pull.state)
        .bind(pull.head_sha)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a pull request a review reported, unless the console knows it
    /// already. The host's word on a pull request's state and head is newer
    /// than the view of a review that ran for minutes, so a known one is
    /// left as the host described it.
    pub async fn insert_pull_if_missing(&self, pull: &PullUpdate<'_>, now: i64) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO pull_requests (repository_id, number, title, author, url, state, head_sha, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (repository_id, number) DO NOTHING",
        )
        .bind(pull.repository)
        .bind(pull.number)
        .bind(pull.title)
        .bind(pull.author)
        .bind(pull.url)
        .bind(pull.state)
        .bind(pull.head_sha)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Open pull requests of the repositories with reviews enabled.
    pub async fn open_pulls(&self, scope: &[i64]) -> DbResult<Vec<Pull>> {
        let sql = format!(
            "{PULL_SELECT} WHERE c.team_id IN {} AND p.state = 'open' AND r.enabled = 1 \
             ORDER BY p.updated_at DESC LIMIT 500",
            in_list(scope)
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(pull_from).collect())
    }

    pub async fn pull(&self, id: i64) -> DbResult<Option<Pull>> {
        let sql = format!("{PULL_SELECT} WHERE p.id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(pull_from))
    }

    /// Mark every pull request of a repository closed, before a sync writes
    /// back the ones the host still lists as open.
    pub async fn close_pulls(&self, repository: i64) -> DbResult<()> {
        sqlx::query(
            "UPDATE pull_requests SET state = 'closed' WHERE repository_id = $1 AND state = 'open'",
        )
        .bind(repository)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

// ---- review runs ------------------------------------------------------------

pub struct Run {
    pub id: i64,
    pub repository_id: i64,
    pub team_id: i64,
    pub repo_name: String,
    pub pr_number: i64,
    pub pr_url: String,
    /// `webhook` or `manual`.
    pub origin: String,
    /// `queued`, `running`, `succeeded`, `skipped`, `failed` or `timed_out`.
    /// `skipped` is a run that found nothing to review.
    pub status: String,
    pub exit_code: i64,
    pub log: String,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub requested_by: String,
    pub created_at: i64,
    pub started_at: i64,
    pub finished_at: i64,
}

fn run_select(log: &str) -> String {
    format!(
        "SELECT x.id AS id, x.repository_id AS repository_id, c.team_id AS team_id, \
         r.full_name AS repo_name, x.pr_number AS pr_number, x.pr_url AS pr_url, x.origin AS origin, \
         x.status AS status, x.exit_code AS exit_code, {log} AS log, x.tokens_in AS tokens_in, \
         x.tokens_out AS tokens_out, x.requested_by AS requested_by, x.created_at AS created_at, \
         x.started_at AS started_at, x.finished_at AS finished_at \
         FROM runs x JOIN repositories r ON r.id = x.repository_id \
         JOIN connections c ON c.id = r.connection_id"
    )
}

fn run_from(row: &AnyRow) -> Run {
    Run {
        id: int(row, "id"),
        repository_id: int(row, "repository_id"),
        team_id: int(row, "team_id"),
        repo_name: text(row, "repo_name"),
        pr_number: int(row, "pr_number"),
        pr_url: text(row, "pr_url"),
        origin: text(row, "origin"),
        status: text(row, "status"),
        exit_code: int(row, "exit_code"),
        log: text(row, "log"),
        tokens_in: int(row, "tokens_in"),
        tokens_out: int(row, "tokens_out"),
        requested_by: text(row, "requested_by"),
        created_at: int(row, "created_at"),
        started_at: int(row, "started_at"),
        finished_at: int(row, "finished_at"),
    }
}

pub struct RunResult<'a> {
    pub status: &'a str,
    pub exit_code: i64,
    pub log: &'a str,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

impl Db {
    pub async fn insert_run(
        &self,
        repository: i64,
        pr_number: i64,
        pr_url: &str,
        origin: &str,
        requested_by: &str,
        now: i64,
    ) -> DbResult<i64> {
        let row = sqlx::query(
            "INSERT INTO runs (repository_id, pr_number, pr_url, origin, status, requested_by, created_at) \
             VALUES ($1, $2, $3, $4, 'queued', $5, $6) RETURNING id",
        )
        .bind(repository)
        .bind(pr_number)
        .bind(pr_url)
        .bind(origin)
        .bind(requested_by)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(int(&row, "id"))
    }

    /// A run for this pull request that has not started yet. A new event
    /// joins it instead of queueing a second review of the same head.
    pub async fn queued_run(&self, repository: i64, pr_number: i64) -> DbResult<Option<i64>> {
        let row = sqlx::query(
            "SELECT id FROM runs WHERE repository_id = $1 AND pr_number = $2 AND status = 'queued' \
             ORDER BY id LIMIT 1",
        )
        .bind(repository)
        .bind(pr_number)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| int(&row, "id")))
    }

    /// Upgrade a queued review before the worker claims it.
    pub async fn promote_queued_run(
        &self,
        repository: i64,
        pr_number: i64,
        requested_by: &str,
    ) -> DbResult<Option<i64>> {
        let row = sqlx::query(
            "UPDATE runs SET origin = 'manual', requested_by = $1 \
             WHERE id = (SELECT id FROM runs WHERE repository_id = $2 AND pr_number = $3 \
             AND status = 'queued' ORDER BY id LIMIT 1) AND status = 'queued' RETURNING id",
        )
        .bind(requested_by)
        .bind(repository)
        .bind(pr_number)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| int(&row, "id")))
    }

    pub async fn start_run(&self, id: i64, now: i64) -> DbResult<String> {
        let row = sqlx::query(
            "UPDATE runs SET status = 'running', started_at = $1 WHERE id = $2 RETURNING origin",
        )
        .bind(now)
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(text(&row, "origin"))
    }

    pub async fn save_run_log(&self, id: i64, log: &str) -> DbResult<()> {
        sqlx::query("UPDATE runs SET log = $1 WHERE id = $2")
            .bind(log)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn finish_run(&self, id: i64, result: &RunResult<'_>, now: i64) -> DbResult<()> {
        sqlx::query(
            "UPDATE runs SET status = $1, exit_code = $2, log = $3, tokens_in = $4, tokens_out = $5, \
             finished_at = $6 WHERE id = $7",
        )
        .bind(result.status)
        .bind(result.exit_code)
        .bind(result.log)
        .bind(result.tokens_in)
        .bind(result.tokens_out)
        .bind(now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Runs a previous process left unfinished can never complete: their
    /// child processes died with it.
    pub async fn fail_interrupted_runs(&self, now: i64) -> DbResult<()> {
        sqlx::query(
            "UPDATE runs SET status = 'failed', finished_at = $1, \
             log = 'The console restarted before this run finished. Start the review again.' \
             WHERE status IN ('queued', 'running')",
        )
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Recent runs without their logs; `active` keeps queued and running ones.
    pub async fn runs(&self, scope: &[i64], active: bool, limit: i64) -> DbResult<Vec<Run>> {
        let filter = if active {
            "AND x.status IN ('queued', 'running')"
        } else {
            ""
        };
        let sql = format!(
            "{} WHERE c.team_id IN {} {filter} ORDER BY x.id DESC LIMIT {limit}",
            run_select("''"),
            in_list(scope)
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(run_from).collect())
    }

    pub async fn run(&self, id: i64) -> DbResult<Option<Run>> {
        let sql = format!("{} WHERE x.id = $1", run_select("x.log"));
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.as_ref().map(run_from))
    }
}

// ---- findings ---------------------------------------------------------------

pub struct Finding {
    pub id: i64,
    pub repo_name: String,
    pub pr_number: i64,
    pub pr_url: String,
    pub title: String,
    pub content: String,
    pub file: String,
    pub start_line: i64,
    pub severity: String,
    pub category: String,
    /// `open` or `resolved`.
    pub state: String,
    pub resolution: String,
    pub pr_author: String,
    pub first_seen_at: i64,
}

/// One open finding as a review reported it.
pub struct OpenFinding<'a> {
    pub repository: i64,
    pub pr_number: i64,
    pub key: &'a str,
    pub title: &'a str,
    pub content: &'a str,
    pub file: &'a str,
    pub start_line: i64,
    pub end_line: i64,
    pub severity: &'a str,
    pub category: &'a str,
    pub pr_author: &'a str,
}

/// What the findings list shows. Every field is a number or one of a fixed
/// set of words, so the filter is safe to write into the SQL text.
#[derive(Clone, Copy, Default)]
pub struct FindingFilter {
    /// Findings first seen at or after this time; 0 means all.
    pub since: i64,
    pub repository: Option<i64>,
    pub state: Option<&'static str>,
    pub severity: Option<&'static str>,
}

pub const FINDINGS_FROM: &str = "FROM findings f JOIN repositories r ON r.id = f.repository_id \
    JOIN connections c ON c.id = r.connection_id";

pub const FINDINGS_PER_PAGE: i64 = 25;

/// The `WHERE` condition for a scope and a filter.
pub fn findings_where(scope: &[i64], filter: &FindingFilter) -> String {
    let mut condition = format!(
        "c.team_id IN {} AND f.first_seen_at >= {}",
        in_list(scope),
        filter.since
    );
    if let Some(repository) = filter.repository {
        condition.push_str(&format!(" AND f.repository_id = {repository}"));
    }
    if let Some(state) = filter.state {
        condition.push_str(&format!(" AND f.state = '{state}'"));
    }
    if let Some(severity) = filter.severity {
        condition.push_str(&format!(" AND f.severity = '{severity}'"));
    }
    condition
}

impl Db {
    /// Record a finding a review reports as open. A known finding keeps its
    /// first-seen time, and reopens if it had been resolved.
    pub async fn upsert_open_finding(&self, finding: &OpenFinding<'_>, now: i64) -> DbResult<()> {
        sqlx::query(
            "INSERT INTO findings (repository_id, pr_number, finding_key, title, content, file, start_line, \
             end_line, severity, category, pr_author, state, first_seen_at, last_seen_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'open', $12, $13) \
             ON CONFLICT (repository_id, pr_number, finding_key) DO UPDATE SET title = excluded.title, \
             content = excluded.content, file = excluded.file, start_line = excluded.start_line, \
             end_line = excluded.end_line, \
             severity = CASE WHEN excluded.severity = '' THEN findings.severity ELSE excluded.severity END, \
             category = CASE WHEN excluded.category = '' THEN findings.category ELSE excluded.category END, \
             state = 'open', resolution = '', resolved_at = 0, last_seen_at = excluded.last_seen_at",
        )
        .bind(finding.repository)
        .bind(finding.pr_number)
        .bind(finding.key)
        .bind(finding.title)
        .bind(finding.content)
        .bind(finding.file)
        .bind(finding.start_line)
        .bind(finding.end_line)
        .bind(finding.severity)
        .bind(finding.category)
        .bind(finding.pr_author)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn resolve_finding(
        &self,
        repository: i64,
        pr_number: i64,
        key: &str,
        reason: &str,
        now: i64,
    ) -> DbResult<()> {
        sqlx::query(
            "UPDATE findings SET state = 'resolved', resolution = $1, resolved_at = $2 \
             WHERE repository_id = $3 AND pr_number = $4 AND finding_key = $5 AND state = 'open'",
        )
        .bind(reason)
        .bind(now)
        .bind(repository)
        .bind(pr_number)
        .bind(key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// One page of findings, newest first, and the number that match.
    pub async fn findings(
        &self,
        scope: &[i64],
        filter: &FindingFilter,
        page: i64,
    ) -> DbResult<(Vec<Finding>, i64)> {
        let condition = findings_where(scope, filter);
        let total = self
            .count(&format!(
                "SELECT COUNT(*) AS n {FINDINGS_FROM} WHERE {condition}"
            ))
            .await?;
        let sql = format!(
            "SELECT f.id AS id, r.full_name AS repo_name, f.pr_number AS pr_number, \
             COALESCE((SELECT p.url FROM pull_requests p WHERE p.repository_id = f.repository_id \
               AND p.number = f.pr_number), '') AS pr_url, \
             f.title AS title, f.content AS content, f.file AS file, f.start_line AS start_line, \
             f.severity AS severity, f.category AS category, f.state AS state, \
             f.resolution AS resolution, f.pr_author AS pr_author, f.first_seen_at AS first_seen_at \
             {FINDINGS_FROM} WHERE {condition} ORDER BY f.first_seen_at DESC, f.id DESC \
             LIMIT {FINDINGS_PER_PAGE} OFFSET {}",
            page.max(0) * FINDINGS_PER_PAGE
        );
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        let findings = rows
            .iter()
            .map(|row| Finding {
                id: int(row, "id"),
                repo_name: text(row, "repo_name"),
                pr_number: int(row, "pr_number"),
                pr_url: text(row, "pr_url"),
                title: text(row, "title"),
                content: text(row, "content"),
                file: text(row, "file"),
                start_line: int(row, "start_line"),
                severity: text(row, "severity"),
                category: text(row, "category"),
                state: text(row, "state"),
                resolution: text(row, "resolution"),
                pr_author: text(row, "pr_author"),
                first_seen_at: int(row, "first_seen_at"),
            })
            .collect();
        Ok((findings, total))
    }
}
