# Configuration

Settings load in this order (later wins):

1. packaged defaults: `rust/app/settings/configuration.toml`
2. environment overrides: `SECTION__KEY=value`, where the value is parsed as
   TOML (`CONFIG__CUSTOM_MODEL_MAX_TOKENS=131072` is an int,
   `CONFIG__FALLBACK_MODELS=[]` an empty list, `True`/`False` bools)

Only keys the Rust pipeline reads are listed here. The packaged
`configuration.toml` has more sections from the original project; unread keys
have no effect.

## `[github]`

| Key | Default | Meaning |
|---|---|---|
| `user_token` | — | GitHub API token; also `GITHUB__USER_TOKEN` |
| `base_url` | `https://api.github.com` | API endpoint; use GHES or a proxy |
| `agent_login` | Current token user or `github-actions[bot]` in Actions | Account that owns published reviews |
| `ignore_bot_pr` | `true` | Skip bot authors during automatic review. Also recognizes Renovate and Dependabot logins on GitLab. |
| `thread_resolve_token` | — | Optional user credential for the GitHub GraphQL resolution mutation. Set `GITHUB__THREAD_RESOLVE_TOKEN` or the Docker action's `thread_resolve_token` input. |

## `[gitlab]`

| Key | Default | Meaning |
|---|---|---|
| `user_token` | — | GitLab token; `GITLAB__USER_TOKEN` or `GITLAB_PERSONAL_ACCESS_TOKEN` |
| `url` | `https://gitlab.com` | GitLab instance URL for the API. Merge request URLs on this host are accepted alongside `gitlab.com`. |

## `[pr_reviewer]` (review, improve)

| Key | Default | Meaning |
|---|---|---|
| `inline_key_issues` | `false` | Keep findings in the summary. Set `PR_REVIEWER__INLINE_KEY_ISSUES=true` to post eligible High and Medium findings on GitHub and GitLab. Low findings and findings without a severity stay in the summary. |
| `min_finding_confidence` | `0` | Integer threshold from 0 to 10. A positive threshold excludes new findings whose confidence is missing or lower than the threshold. |
| `full_repository_checkout` | `true` | Fetch the whole repository at the head for the agent's worktree. Needs HTTPS access to the git host with the API token; on failure, or when `false`, the worktree holds only the changed files. |
| `recheck_published_head` | `false` | Review a head that already has a published review again. Set `PR_REVIEWER__RECHECK_PUBLISHED_HEAD=true` for reviews a person asks for; automatic runs on an unchanged head stay a no-op. |
| `retry_missing_reads` | `true` | Continue the same review once for changed files without a recorded read using the remaining OpenCode time budget. If the follow-up fails or yields no additional recorded reads, the first review is kept. Set `PR_REVIEWER__RETRY_MISSING_READS=false` to disable the follow-up. |
| `num_max_findings` | `6` | Most new findings one review reports. Findings carried over from the previous review do not count. |
| `extra_instructions` | `""` | Operator text appended to the review task |
| `require_score_review`, `require_todo_scan`, `require_can_be_split_review` | `false` | Ask the reviewer for `score`, `todo_sections`, `can_be_split` |
| `enable_review_labels_effort` | `true` | Post the `Review effort N/5` label |
| `enable_review_labels_security` | `true` | Post the security-concern label |
| `require_security_review` | `true` | Only post the security label when a verdict exists |
| `enable_intro_text` | `true` | Add an intro line to the review markdown |

For example, enable eligible inline findings and require confidence of at
least 7 out of 10:

```sh
export PR_REVIEWER__INLINE_KEY_ISSUES=true
export PR_REVIEWER__MIN_FINDING_CONFIDENCE=7
```

In a `docker run` workflow, pass each setting with `-e VARIABLE_NAME`.

## `[config]`

| Key | Default | Meaning |
|---|---|---|
| `ignore_pr_title` | `["^\\[Auto\\]"]` | Rust regular expressions matched against the title. |
| `ignore_pr_source_branches`, `ignore_pr_target_branches` | `[]` | Rust regular expressions matched against branch names. |
| `ignore_pr_authors` | `[]` | Case-insensitive exact author matches. |
| `ignore_pr_labels` | `[]` | Skip requests with any listed label. |
| `include_pr_labels` | `[]` | If populated, require at least one listed label. |

The webhook server marks reviews as automatic. The CLI recognizes GitHub pull
request events and GitLab merge request pipelines. Pass `--automatic` before
`review` for other CI launchers. Automatic reviews skip draft requests and
apply the configured filters. GitHub Docker workflows should pass
`GITHUB_EVENT_NAME` into the container.

The packaged file retains settings from the previous implementation. This
page lists settings consumed by the Rust pipeline. In particular,
`publish_output`, `persistent_inline_comments`, `publish_as_check_run`,
`try_fix_invalid_inline_comments`, and the inherited chunking, polling,
and push-trigger settings have no runtime effect. `repo_context_files` is read
to report the limitation of patch-only mode. To supply operator rules, repeat
`--review-rules PATH` before `review` for team and repository files.
`PR_REVIEWER__EXTRA_INSTRUCTIONS` supplies inline operator text.

## Engine: `[opencode]`

See [Engine](https://mixaill76.github.io/open-pr-agent/engine/). Keys: `binary`, `agent`, `model`,
`timeout_seconds`, `ask_session_prefix`, `file_map_in_prompt`; override with
`OPENCODE__KEY=value`.

## LLM endpoint (env-injected engine config)

| Variable | Meaning |
|---|---|
| `PR_AGENT_LLM_BASE_URL` | OpenAI-compatible endpoint for the review model |
| `PR_AGENT_LLM_API_KEY` | its API key |
| `PR_AGENT_MODEL` | Model ID from the endpoint (e.g. `gpt-oss`) |
| `PR_AGENT_MODEL_PARAMS` | Optional JSON request-body fields for the injected model, such as `{"temperature":0.2}` |

OpenCode passes these fields to the configured endpoint on every request for
the injected model. Set only parameters supported by that endpoint, such as
`top_p`, `frequency_penalty`, or `reasoning_effort`. An unset or blank value
uses the provider's defaults. When using an explicit `OPENCODE_CONFIG`, set
these fields in the model's `body` instead.

Set all three to inject the provider into the generated OpenCode config.
The wrapper loads `.open-pr-agent/opencode.jsonc` from its working directory
only when `PR_AGENT_ALLOW_PROJECT_OPENCODE_CONFIG=true`. Set `OPENCODE_CONFIG`
to the path of a complete operator-owned config to take precedence over both
sources. See [Engine](engine.md#model-selection-and-engine-config).

## Webhook server secrets

| Variable | Meaning |
|---|---|
| `GITHUB_APP_WEBHOOK_SECRET` | required `X-Hub-Signature-256` HMAC key when set |
| `GITLAB_WEBHOOK_SECRET` | required `X-Gitlab-Token` value when set |

Both are fail-closed: when set, a request without a valid signature is
rejected before any work starts.

## Deployments

| Variable | Meaning |
|---|---|
| `PR_URL` | explicit pull/merge request URL (container entrypoint) |
| `COMMAND` | command to run (container entrypoint, default `review`) |
| `PORT` | webhook server listen port (default 3000) |

On `pull_request` events the container entrypoint also turns
`GITHUB_REPOSITORY` + `GITHUB_REF=refs/pull/<n>/merge` into a PR URL.


## Repeat pull request reviews

The first hosted review checks the full pull or merge request. The summary
stores the reviewed head and findings so the next review can focus on the
changes between that head and the current head. Findings in untouched files
carry over, and the summary lists newly reported and resolved findings. A
missing checkpoint, rewritten history, or unavailable comparison triggers a
full review. Plain-diff mode reviews the supplied patch.

## Review threads and coverage

GitHub and GitLab close findings via their review-thread APIs. The review
comment explains the closure and the API response confirms its state.
Unconfirmed closures are retried on the next review, including a run on the
same head. If GitHub returns `Resource not accessible by integration` for
`resolveReviewThread`, configure a user token for an account that can resolve
threads in the repository. The publishing token still owns the bot's comments.
The resolver credential stays outside the OpenCode environment.

The summary lists files with no successful OpenCode read event in the review
scope. Deleted files, binary patches and entries with neither a text patch nor
reported line changes are excluded. JSON includes the files opened, the files
without a recorded read, the
completion status and, on review failure, the error. A recorded read can cover
only part of a file. Incremental runs measure the files selected for that run.

The review MCP server exposes bounded Git history, blame and literal search
commands. Set `OPENCODE__HISTORY_DEPTH` to deepen a hosted checkout from the
default of 1, up to 200 commits. Patch-only checkouts contain synthetic history.

## Local review evaluation

Use `--no-publish --review-head SHA --json-output PATH` before `review`
to generate a full review artifact for a specific pull request head.
Add `--verify-findings` to run a second pass that checks findings against
the code.

`pr_agent evaluate-review CORPUS.json RUN.json` scores the resulting
artifacts against local annotations. The corpus contains a `cases` array
with `id`, `url`, `head`, and `accepted_findings` per case. The run manifest
contains a `version` and a `cases` object keyed by case ID. Each run case
specifies the relative `artifact` path and one annotation per finding, in
artifact order. Each annotation has an `extra` boolean and an optional
`accepted_reference` array of matched finding IDs. Use `null` for pending
annotation.
