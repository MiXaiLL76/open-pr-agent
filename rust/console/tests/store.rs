//! The queries run against a real database: a SQLite file by default, or the
//! PostgreSQL server `CONSOLE_TEST_DATABASE_URL` names.

use console::db::{Db, FindingFilter, NewConnection, OpenFinding, Person, PullUpdate, RunResult};

/// A fresh database, and the directory that keeps a SQLite file alive.
async fn database() -> (Db, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let url = std::env::var("CONSOLE_TEST_DATABASE_URL").unwrap_or_else(|_| {
        format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("console.db").display()
        )
    });
    (Db::connect(&url).await.expect("database"), dir)
}

/// A unique email, so runs against one PostgreSQL server do not collide.
fn email(name: &str) -> String {
    format!(
        "{name}-{}@example.com",
        console::crypto::random_token(6).to_lowercase()
    )
}

#[tokio::test]
async fn teams_scope_what_a_person_sees() {
    let (db, _dir) = database().await;
    let ann = db
        .upsert_user(&email("ann"), "Ann", "sub-a", false, 10)
        .await
        .unwrap();
    let bob = db
        .upsert_user(&email("bob"), "Bob", "sub-b", false, 10)
        .await
        .unwrap();
    let invited = email("cid");

    let team = db.create_team("Payments", &ann, 20).await.unwrap();
    assert_eq!(db.team_ids_for(&ann).await.unwrap(), [team]);
    assert!(db.team_ids_for(&bob).await.unwrap().is_empty());
    assert_eq!(
        db.member_role(team, &ann.email).await.unwrap().as_deref(),
        Some("owner")
    );

    // A member is added by email before the person ever signs in.
    db.add_member(team, &invited, "member", &ann.email, 30)
        .await
        .unwrap();
    db.add_member(team, &invited, "member", &ann.email, 31)
        .await
        .unwrap();
    assert_eq!(db.members(team).await.unwrap().len(), 2);
    let cid = db
        .upsert_user(&invited, "Cid", "sub-c", false, 40)
        .await
        .unwrap();
    assert_eq!(db.team_ids_for(&cid).await.unwrap(), [team]);

    let listed = db.teams(&[team]).await.unwrap();
    assert_eq!((listed[0].members, listed[0].connections), (2, 0));

    db.remove_member(team, &invited).await.unwrap();
    assert!(db.team_ids_for(&cid).await.unwrap().is_empty());

    // Signing in again keeps the same user and updates the admin flag.
    let again = db
        .upsert_user(&ann.email, "Ann B", "sub-a", true, 50)
        .await
        .unwrap();
    assert_eq!(again.id, ann.id);
    assert!(db.team_ids_for(&again).await.unwrap().contains(&team));
}

fn person<'a>(people: &'a [Person], email: &str) -> &'a Person {
    people
        .iter()
        .find(|person| person.email == email)
        .expect("the person is listed")
}

/// The teams of a person as (name, role).
fn teams_of(person: &Person) -> Vec<(&str, &str)> {
    person
        .teams
        .iter()
        .map(|membership| (membership.team.as_str(), membership.role.as_str()))
        .collect()
}

#[tokio::test]
async fn the_people_list_shows_sign_ins_and_memberships() {
    let (db, _dir) = database().await;
    let ann = db
        .upsert_user(&email("ann"), "Ann", "sub-a", false, 10)
        .await
        .unwrap();
    let bob = db
        .upsert_user(&email("bob"), "Bob", "sub-b", false, 20)
        .await
        .unwrap();
    // Ann signs in again later and keeps a session.
    db.upsert_user(&ann.email, "Ann", "sub-a", false, 70)
        .await
        .unwrap();
    let token = console::crypto::random_token(16);
    db.create_session(&token, ann.id, 100, 70).await.unwrap();
    let team = db.create_team("Payments", &ann, 30).await.unwrap();
    let invited = email("cid");
    db.add_member(team, &invited, "member", &ann.email, 40)
        .await
        .unwrap();

    let people = db.people(90).await.unwrap();
    let listed = person(&people, &ann.email);
    assert_eq!(
        (
            listed.first_login_at,
            listed.last_login_at,
            listed.signed_in
        ),
        (10, 70, true)
    );
    assert_eq!(teams_of(listed), [("Payments", "owner")]);
    assert_eq!(listed.teams[0].team_id, team);
    let quiet = person(&people, &bob.email);
    assert_eq!((quiet.last_login_at, quiet.signed_in), (20, false));
    assert!(quiet.teams.is_empty());
    // An email a team added is listed before the person ever signs in.
    let pending = person(&people, &invited);
    assert_eq!((pending.first_login_at, pending.name.as_str()), (0, ""));
    assert_eq!(teams_of(pending), [("Payments", "member")]);
    // The latest sign-in comes first, people who never signed in last.
    let position = |email: &str| people.iter().position(|person| person.email == email);
    assert!(position(&ann.email) < position(&bob.email));
    assert!(position(&bob.email) < position(&invited));

    // An expired session no longer counts.
    let later = db.people(100).await.unwrap();
    assert!(!person(&later, &ann.email).signed_in);

    // The owner role is handed to another member.
    db.set_member_role(team, &invited, "owner").await.unwrap();
    assert_eq!(
        db.member_role(team, &invited).await.unwrap().as_deref(),
        Some("owner")
    );
}

#[tokio::test]
async fn administrator_rights_are_given_and_taken_back() {
    let (db, _dir) = database().await;
    let (ann, root) = (email("ann"), email("root"));
    assert!(!db.is_granted_admin(&ann).await.unwrap());
    db.grant_admin(&ann, &root, 10).await.unwrap();
    // Giving the rights twice keeps the first record.
    db.grant_admin(&ann, "someone-else", 20).await.unwrap();
    assert!(db.is_granted_admin(&ann).await.unwrap());
    let granted = db.granted_admins().await.unwrap();
    assert!(granted.contains(&(ann.clone(), root.clone())));
    db.revoke_admin(&ann).await.unwrap();
    assert!(!db.is_granted_admin(&ann).await.unwrap());
}

#[tokio::test]
async fn sessions_and_login_states_expire() {
    let (db, _dir) = database().await;
    let user = db
        .upsert_user(&email("eve"), "Eve", "sub", true, 10)
        .await
        .unwrap();
    let token = console::crypto::random_token(16);
    db.create_session(&token, user.id, 100, 10).await.unwrap();
    assert!(
        db.user_by_session(&token, 99)
            .await
            .unwrap()
            .unwrap()
            .is_admin
    );
    assert!(db.user_by_session(&token, 100).await.unwrap().is_none());
    db.delete_session(&token).await.unwrap();
    assert!(db.user_by_session(&token, 50).await.unwrap().is_none());

    let state = console::crypto::random_token(16);
    db.save_login_state(&state, "nonce", "verifier", 1000)
        .await
        .unwrap();
    assert!(db.take_login_state(&state, 1001).await.unwrap().is_none());
    let taken = db.take_login_state(&state, 900).await.unwrap();
    assert_eq!(taken, Some(("nonce".into(), "verifier".into())));
    // A state is good for one sign-in.
    assert!(db.take_login_state(&state, 900).await.unwrap().is_none());

    let key = format!("test_{}", console::crypto::random_token(6));
    let other = format!("{key}_other");
    db.set_settings(&[(key.as_str(), "a"), (other.as_str(), "x")])
        .await
        .unwrap();
    db.set_settings(&[(key.as_str(), "b")]).await.unwrap();
    assert_eq!(db.setting(&key).await.unwrap(), "b");
    let all = db.settings().await.unwrap();
    assert_eq!((all[&key].as_str(), all[&other].as_str()), ("b", "x"));
    assert_eq!(db.setting("missing").await.unwrap(), "");
}

#[tokio::test]
async fn a_review_moves_findings_between_open_and_resolved() {
    let (db, _dir) = database().await;
    let owner = db
        .upsert_user(&email("own"), "Own", "sub", false, 1)
        .await
        .unwrap();
    let team = db.create_team("Core", &owner, 1).await.unwrap();
    let connection = db
        .insert_connection(
            &NewConnection {
                team_id: team,
                kind: "gitlab",
                name: "GitLab",
                web_url: "https://gitlab.example.com",
                api_url: "https://gitlab.example.com/api/v4",
                token_enc: "sealed",
                hook_secret_enc: "sealed",
                account: "bot",
                created_by: &owner.email,
            },
            2,
        )
        .await
        .unwrap();
    let web = "https://gitlab.example.com/group/app";
    db.upsert_repo(connection, "42", "group/app", web, 3)
        .await
        .unwrap();
    db.upsert_repo(connection, "42", "group/app-renamed", web, 4)
        .await
        .unwrap();
    let repo = db
        .repo_for_hook(connection, "external_id", "42")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repo.full_name, "group/app-renamed");
    assert!(!repo.enabled);
    db.set_repo_state(repo.id, true, "7", "healthy", "")
        .await
        .unwrap();

    let pull = PullUpdate {
        repository: repo.id,
        number: 5,
        title: "Add cache",
        author: "ann",
        url: "https://gitlab.example.com/group/app/-/merge_requests/5",
        state: "open",
        head_sha: "abc",
    };
    db.upsert_pull(&pull, 5).await.unwrap();

    let run = db
        .insert_run(repo.id, 5, pull.url, "webhook", "", 6)
        .await
        .unwrap();
    assert_eq!(db.queued_run(repo.id, 5).await.unwrap(), Some(run));
    db.start_run(run, 7).await.unwrap();
    assert_eq!(db.queued_run(repo.id, 5).await.unwrap(), None);
    assert_eq!(db.runs(&[team], true, 10).await.unwrap().len(), 1);

    let finding = |key: &'static str, severity: &'static str| OpenFinding {
        repository: repo.id,
        pr_number: 5,
        key,
        title: "Cache is never invalidated",
        content: "Stale entries are served forever.",
        file: "src/cache.rs",
        start_line: 10,
        end_line: 12,
        severity,
        category: "correctness",
        pr_author: "ann",
    };
    db.upsert_open_finding(&finding("F1", "high"), 8)
        .await
        .unwrap();
    db.upsert_open_finding(&finding("F2", "low"), 8)
        .await
        .unwrap();
    // A later review restates F1 without a severity: the stored one stays.
    db.upsert_open_finding(&finding("F1", ""), 9).await.unwrap();
    db.resolve_finding(repo.id, 5, "F2", "Fixed in abc.", 9)
        .await
        .unwrap();
    let result = RunResult {
        status: "succeeded",
        exit_code: 0,
        log: "done",
        tokens_in: 10,
        tokens_out: 20,
    };
    db.finish_run(run, &result, 10).await.unwrap();

    let (all, total) = db
        .findings(&[team], &FindingFilter::default(), 0)
        .await
        .unwrap();
    assert_eq!((all.len(), total), (2, 2));
    let high = FindingFilter {
        severity: Some("high"),
        state: Some("open"),
        ..Default::default()
    };
    let (open_high, _) = db.findings(&[team], &high, 0).await.unwrap();
    assert_eq!(open_high.len(), 1);
    assert_eq!(open_high[0].pr_url, pull.url);
    let resolved = FindingFilter {
        state: Some("resolved"),
        ..Default::default()
    };
    let (closed, _) = db.findings(&[team], &resolved, 0).await.unwrap();
    assert_eq!(closed[0].resolution, "Fixed in abc.");
    // Another team sees none of it.
    let other = db
        .findings(&[team + 1000], &FindingFilter::default(), 0)
        .await
        .unwrap();
    assert_eq!(other.1, 0);

    let pulls = db.open_pulls(&[team]).await.unwrap();
    assert_eq!(
        (pulls[0].open_findings, pulls[0].last_run.as_str()),
        (1, "succeeded")
    );
    assert_eq!(db.run(run).await.unwrap().unwrap().log, "done");
    assert_eq!(db.repos(&[team]).await.unwrap()[0].open_findings, 1);

    // The host reported a merge and a newer head while a review ran. The
    // review's result adds its findings and leaves the pull request as the
    // host described it.
    let merged = PullUpdate {
        repository: repo.id,
        number: 5,
        title: "Add cache",
        author: "ann",
        url: pull.url,
        state: "merged",
        head_sha: "def",
    };
    db.upsert_pull(&merged, 11).await.unwrap();
    let artifact = serde_json::json!({
        "pull_request": {"number": 5, "title": "Stale title", "author": "ann", "html_url": pull.url, "head_sha": "abc"},
        "finding_state": {
            "open": [{"id": "F9", "issue_header": "Late finding", "relevant_file": "src/cache.rs", "severity": "low"}],
            "resolved": [],
        },
        "usage": {"prompt_tokens": 1, "completion_tokens": 2},
    });
    let usage = console::runner::apply_artifact(&db, repo.id, 5, pull.url, &artifact, 12)
        .await
        .unwrap();
    assert_eq!(usage, (1, 2));
    assert!(db.open_pulls(&[team]).await.unwrap().is_empty());
    let kept = db.pull(pulls[0].id).await.unwrap().unwrap();
    assert_eq!(
        (kept.state.as_str(), kept.title.as_str()),
        ("merged", "Add cache")
    );
    let (_, total) = db
        .findings(&[team], &FindingFilter::default(), 0)
        .await
        .unwrap();
    assert_eq!(total, 3);
    // A pull request the console never heard of is recorded from the result.
    console::runner::apply_artifact(
        &db,
        repo.id,
        6,
        "https://gitlab.example.com/x/6",
        &artifact,
        13,
    )
    .await
    .unwrap();
    assert_eq!(db.open_pulls(&[team]).await.unwrap().len(), 1);

    db.delete_connection(connection).await.unwrap();
    assert!(db.repo(repo.id).await.unwrap().is_none());
    assert!(db.connections(&[team]).await.unwrap().is_empty());
}
