//! The git host calls the console makes itself: who a token belongs to,
//! which repositories it reaches, their open pull requests, and the webhook
//! that reports new ones. Reviews go through the `pr_agent` binary instead.

use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};

pub const GITHUB: &str = "github";
pub const GITLAB: &str = "gitlab";

/// Pages of 100 read from one listing; enough for 2000 repositories.
const MAX_PAGES: usize = 20;

pub struct Host<'a> {
    pub http: &'a reqwest::Client,
    pub kind: &'a str,
    pub api_url: &'a str,
    pub token: &'a str,
}

pub struct RemoteRepo {
    pub external_id: String,
    pub full_name: String,
    pub web_url: String,
}

pub struct RemotePull {
    pub number: i64,
    pub title: String,
    pub author: String,
    pub url: String,
    pub head_sha: String,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

impl Host<'_> {
    fn is_gitlab(&self) -> bool {
        self.kind == GITLAB
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let request = self.http.request(method, format!("{}{path}", self.api_url));
        if self.is_gitlab() {
            request.header("PRIVATE-TOKEN", self.token)
        } else {
            request
                .bearer_auth(self.token)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
        }
    }

    /// Send a request and read its JSON; a refusal names the status, the
    /// host's reason and the token permission that usually fixes it.
    async fn send(&self, request: RequestBuilder) -> Result<Value, String> {
        let host = if self.is_gitlab() { "GitLab" } else { "GitHub" };
        let response = request
            .send()
            .await
            .map_err(|error| format!("Cannot reach {host} at {}: {error}", self.api_url))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if status.is_success() {
            return Ok(serde_json::from_str(&body).unwrap_or(Value::Null));
        }
        // Hosts explain a refusal in a JSON `message` or `error`; anything
        // else is shown as is.
        let reason = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|json| {
                ["message", "error"]
                    .iter()
                    .find_map(|key| json[*key].as_str().map(str::to_string))
            })
            .unwrap_or(body);
        let reason: String = reason.chars().take(300).collect();
        let hint = match (status.as_u16(), self.is_gitlab()) {
            (401, _) => "The token is invalid or expired; create a new one.",
            (403 | 404, true) => {
                "The token needs the `api` scope and the Maintainer role on the project."
            }
            (403 | 404, false) => {
                "The token needs the `repo` and `admin:repo_hook` scopes, or Administration, Pull requests, Contents and Webhooks access for a fine-grained token."
            }
            _ => "",
        };
        Err(format!("{host} answered {status}: {reason} {hint}")
            .trim()
            .to_string())
    }

    /// Read every page of a listing. `path` already carries a query string.
    async fn pages(&self, path: &str) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        for page in 1..=MAX_PAGES {
            let request = self.request(Method::GET, &format!("{path}&per_page=100&page={page}"));
            let Value::Array(batch) = self.send(request).await? else {
                break;
            };
            let last = batch.len() < 100;
            items.extend(batch);
            if last {
                break;
            }
        }
        Ok(items)
    }

    /// The login the token acts as.
    pub async fn account(&self) -> Result<String, String> {
        let user = self.send(self.request(Method::GET, "/user")).await?;
        Ok(text(if self.is_gitlab() {
            &user["username"]
        } else {
            &user["login"]
        }))
    }
}

/// How the API addresses a repository: GitLab by project id, GitHub by name.
pub fn reference(repo: &crate::db::Repo) -> &str {
    if repo.kind == GITLAB {
        &repo.external_id
    } else {
        &repo.full_name
    }
}

impl Host<'_> {
    /// The repositories the token can add a webhook to.
    pub async fn repositories(&self) -> Result<Vec<RemoteRepo>, String> {
        if self.is_gitlab() {
            let query = "/projects?membership=true&min_access_level=40&simple=true&archived=false";
            let projects = self.pages(query).await?;
            return Ok(projects
                .iter()
                .map(|project| RemoteRepo {
                    external_id: project["id"].to_string(),
                    full_name: text(&project["path_with_namespace"]),
                    web_url: text(&project["web_url"]),
                })
                .collect());
        }
        let repos = self.pages("/user/repos?sort=full_name").await?;
        Ok(repos
            .iter()
            .filter(|repo| repo["archived"] != true && repo["permissions"]["admin"] == true)
            .map(|repo| RemoteRepo {
                external_id: repo["id"].to_string(),
                full_name: text(&repo["full_name"]),
                web_url: text(&repo["html_url"]),
            })
            .collect())
    }

    pub async fn open_pulls(&self, reference: &str) -> Result<Vec<RemotePull>, String> {
        if self.is_gitlab() {
            let path = format!("/projects/{reference}/merge_requests?state=opened");
            return Ok(self
                .pages(&path)
                .await?
                .iter()
                .map(|request| RemotePull {
                    number: request["iid"].as_i64().unwrap_or_default(),
                    title: text(&request["title"]),
                    author: text(&request["author"]["username"]),
                    url: text(&request["web_url"]),
                    head_sha: text(&request["sha"]),
                })
                .collect());
        }
        let path = format!("/repos/{reference}/pulls?state=open");
        Ok(self
            .pages(&path)
            .await?
            .iter()
            .map(|pull| RemotePull {
                number: pull["number"].as_i64().unwrap_or_default(),
                title: text(&pull["title"]),
                author: text(&pull["user"]["login"]),
                url: text(&pull["html_url"]),
                head_sha: text(&pull["head"]["sha"]),
            })
            .collect())
    }

    fn hooks_path(&self, reference: &str) -> String {
        if self.is_gitlab() {
            format!("/projects/{reference}/hooks")
        } else {
            format!("/repos/{reference}/hooks")
        }
    }

    /// Register the console's webhook on a repository and return its id.
    pub async fn create_hook(
        &self,
        reference: &str,
        url: &str,
        secret: &str,
    ) -> Result<String, String> {
        // A hook an earlier setup left behind would deliver every event twice.
        let existing = self
            .pages(&format!("{}?", self.hooks_path(reference)))
            .await?;
        for hook in &existing {
            let target = if self.is_gitlab() {
                &hook["url"]
            } else {
                &hook["config"]["url"]
            };
            if target == url {
                self.delete_hook(reference, &hook["id"].to_string()).await?;
            }
        }
        let body = if self.is_gitlab() {
            json!({
                "url": url,
                "token": secret,
                "merge_requests_events": true,
                "push_events": false,
                "enable_ssl_verification": true,
            })
        } else {
            json!({
                "name": "web",
                "active": true,
                "events": ["pull_request"],
                "config": {"url": url, "content_type": "json", "secret": secret},
            })
        };
        let request = self
            .request(Method::POST, &self.hooks_path(reference))
            .json(&body);
        let created = self
            .send(request)
            .await
            .map_err(|error| hook_refusal(error, url, self.is_gitlab()))?;
        Ok(created["id"].to_string())
    }

    pub async fn delete_hook(&self, reference: &str, hook: &str) -> Result<(), String> {
        let path = format!("{}/{hook}", self.hooks_path(reference));
        self.send(self.request(Method::DELETE, &path))
            .await
            .map(|_| ())
    }
}

/// Why a host did not take a webhook. A 422 is about the address: the host
/// checks that it may call it before storing the hook, and its own words
/// ("Invalid url given") do not say which address or what to change.
fn hook_refusal(error: String, url: &str, gitlab: bool) -> String {
    if !error.contains(" 422 ") {
        return error;
    }
    let error = error.trim_end_matches('.');
    let local = if gitlab {
        " A GitLab that has to call a private address needs \"Allow requests to the local network from \
         webhooks and integrations\" switched on by its administrator (Admin area, Settings, Network, \
         Outbound requests)."
    } else {
        ""
    };
    format!(
        "{error}. The console asked for the webhook address {url}, built from CONSOLE_PUBLIC_URL. \
         The git host refuses an address it cannot or may not call: localhost, a private network \
         address, or a name it cannot resolve. Set CONSOLE_PUBLIC_URL to an address the git host \
         reaches, restart the console and turn reviews on again.{local}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_webhook_address_says_what_to_change() {
        let url = "http://localhost:3000/hooks/gitlab/1";
        let refused = "GitLab answered 422 Unprocessable Entity: Invalid url given".to_string();
        let explained = hook_refusal(refused, url, true);
        assert!(
            explained.starts_with("GitLab answered 422 Unprocessable Entity: Invalid url given. ")
        );
        assert!(explained.contains(url));
        assert!(explained.contains("CONSOLE_PUBLIC_URL"));
        assert!(explained.contains("Allow requests to the local network"));
        let github = hook_refusal(
            "GitHub answered 422 Unprocessable Entity: no".into(),
            url,
            false,
        );
        assert!(github.contains("CONSOLE_PUBLIC_URL") && !github.contains("GitLab that"));
        // Any other refusal is about the token and is left as it is.
        let other = "GitLab answered 403 Forbidden: no".to_string();
        assert_eq!(hook_refusal(other.clone(), url, true), other);
    }
}
