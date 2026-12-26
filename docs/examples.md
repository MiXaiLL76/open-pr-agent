# Examples

Ready-to-use CI definitions for a self-hosted Linux runner with Docker.
They use the [published GHCR image](https://github.com/MiXaiLL76/open-pr-agent/pkgs/container/open-pr-agent)
by default. Set a specific tag or digest for a fixed version.

| File | Host / trigger | What it does |
|---|---|---|
| [github-workflow-review.yml](https://github.com/MiXaiLL76/open-pr-agent/blob/main/examples/github-workflow-review.yml) | GitHub, `pull_request` | Auto-review ready PRs from the same repository targeting `dev` or `main` |
| [github-workflow-commands.yml](https://github.com/MiXaiLL76/open-pr-agent/blob/main/examples/github-workflow-commands.yml) | GitHub, `issue_comment` | `/review`, `/describe`, `/ask <question>` in PR comments |
| [gitlab-ci-review.yml](https://github.com/MiXaiLL76/open-pr-agent/blob/main/examples/gitlab-ci-review.yml) | GitLab CI, `merge_request_event` | Auto-review every MR push |
| [gitlab-webhook-compose.yml](https://github.com/MiXaiLL76/open-pr-agent/blob/main/examples/gitlab-webhook-compose.yml) | GitLab webhook | Long-running `pr_agent_server` reacting to MR events |

## Use the GitHub Action

This workflow reviews pull requests from branches in the same repository.
The Action builds its Docker image on a Linux x64 runner. Pin `uses` to a
release or commit SHA for reproducible runs.

```yaml
name: Review pull requests
on:
  pull_request:
    types: [opened, reopened, synchronize, ready_for_review]
permissions:
  contents: read
  issues: write
  pull-requests: write
jobs:
  review:
    if: github.event.pull_request.head.repo.full_name == github.repository && !github.event.pull_request.draft
    runs-on: ubuntu-latest
    timeout-minutes: 30
    steps:
      - uses: MiXaiLL76/open-pr-agent@main
        env:
          PR_AGENT_LLM_BASE_URL: ${{ secrets.PR_AGENT_LLM_BASE_URL }}
          PR_AGENT_LLM_API_KEY: ${{ secrets.PR_AGENT_LLM_API_KEY }}
          PR_AGENT_MODEL: ${{ secrets.PR_AGENT_MODEL }}
```

By default the Action runs `review` with the workflow token. Set `command`
to `describe`, `improve`, or `ask` to run a different command. For `ask`, pass
the entire question in `extra_args`. The Action resolves the PR URL from the
event, including `issue_comment` events on pull requests. For events such
as `workflow_dispatch`, pass `pr_url` explicitly. The optional
`github_token` and `opencode_model` inputs override the default token and
select an opencode model, respectively.

## How the engine gets its model

Set `PR_AGENT_LLM_BASE_URL`, `PR_AGENT_LLM_API_KEY` and `PR_AGENT_MODEL`
in CI. An operator can also provide an explicit `OPENCODE_CONFIG`.
For project MCP configuration and its opt-in flag, see the
[engine guide](https://mixaill76.github.io/open-pr-agent/engine/#model-selection-and-engine-config).

## GitHub secrets

| Secret | Meaning |
|---|---|
| `PR_AGENT_LLM_BASE_URL` | OpenAI-compatible endpoint |
| `PR_AGENT_LLM_API_KEY` | Its API key |
| `PR_AGENT_MODEL` | Model name, e.g. `gpt-oss` |

`GITHUB__USER_TOKEN` comes from `${{ github.token }}` — enough for comments,
reviews and labels on the same repository.

For the GitHub Docker Action, use the `thread_resolve_token` input to supply
a separate GitHub user token for resolving review threads.

## GitLab CI variables

| Variable | Meaning |
|---|---|
| `PR_AGENT_GITLAB_TOKEN` | Project access token with `api` scope (masked) |
| `GITLAB__URL` | GitLab instance URL for self-managed installations |
| `PR_AGENT_LLM_BASE_URL` / `PR_AGENT_LLM_API_KEY` / `PR_AGENT_MODEL` | Engine model |
| `PR_AGENT_IMAGE` | Optional image override, defaults to `ghcr.io/mixaill76/open-pr-agent:latest` |

GitLab jobs run inside the image itself (no `docker run` indirection). The MR
URL is `$CI_MERGE_REQUEST_PROJECT_URL/-/merge_requests/$CI_MERGE_REQUEST_IID`.

## The webhook service

From the repository root, set `PR_AGENT_GITLAB_TOKEN`,
`GITLAB_WEBHOOK_SECRET` and the three model variables, then run
`docker compose -f examples/gitlab-webhook-compose.yml up -d`.
Set `GITLAB__URL` to your instance URL for self-managed GitLab.

`gitlab-webhook-compose.yml` runs `pr_agent_server` (the image's second binary)
as a compose service. GitLab posts MR events to `POST /gitlab/webhook` with the
`GITLAB_WEBHOOK_SECRET` shared secret — fail-closed, invalid tokens are rejected
before any work starts. The GitHub side of the same server is
`POST /github/webhook` with `X-Hub-Signature-256` HMAC validation
(`GITHUB_APP_WEBHOOK_SECRET`). See [Configuration](https://mixaill76.github.io/open-pr-agent/configuration/) for the
full variable list.
