# Web console

`pr_agent_console` is a self-hosted web console for teams that want reviews
without writing CI files: sign in, connect GitHub or GitLab with a token,
switch reviews on per repository, and follow the findings.

It is the third binary in the image, next to `pr_agent` (CLI) and
`pr_agent_server` (stateless webhook). The console starts `pr_agent` for every
review, so a review from the console behaves like `pr_agent --pr_url ... review`.

## Pages

| Page | What it shows |
|---|---|
| Home | Findings raised, resolved and still open, reviews run in the last 7 days, reviews in progress, connections |
| Repositories | Every repository a connection reaches, with a switch that turns reviews on (registers the webhook) or off (removes it) |
| Pull requests | Open pull requests of the repositories under review, with **Review now** |
| Findings | Findings across repositories, filtered by period, repository, state and severity |
| Review runs | Each review with its status, duration, token usage and log (live while it runs). **Skipped** is a run that found nothing to review, such as a webhook delivered twice for the same head |
| Integrations | Add, refresh or remove GitHub and GitLab connections |
| Teams | Create a team and add members by email |
| Users | Everyone who signed in or was added to a team: role, teams, first and last sign-in, open session. An administrator makes others administrators and puts people into teams here. Administrators only |
| Agent settings | API base URL, model, API key and extra review instructions. Administrators only; other people do not see the page |

## Quick start

Use [console-compose.yml](https://github.com/MiXaiLL76/open-pr-agent/blob/main/examples/console-compose.yml):

```sh
export CONSOLE_SECRET_KEY="$(openssl rand -base64 32)"
docker compose -f examples/console-compose.yml up -d
```

Then:

1. Open the console and sign in.
2. **Teams**: create a team and add colleagues by email.
3. **Agent settings** (an administrator): set the API base URL, model and key, then **Check the engine**.
4. **Integrations**: connect GitHub or GitLab with a token.
5. **Repositories**: turn reviews on. New and updated pull requests are reviewed from then on.

The git host must reach `CONSOLE_PUBLIC_URL` to deliver webhooks, and it
checks the address when reviews are turned on. `Invalid url given` from
GitLab (or a 422 from GitHub) means the host refuses that address: it is
`localhost`, a private network address, or a name the host cannot resolve.
Set `CONSOLE_PUBLIC_URL` to an address the host reaches and restart the
console. A self-managed GitLab calls private addresses only after its
administrator enables **Allow requests to the local network from webhooks and
integrations** (Admin area → Settings → Network → Outbound requests).

## Configuration

| Variable | Required | Meaning |
|---|---|---|
| `CONSOLE_PUBLIC_URL` | yes | The address people open, e.g. `https://pr-console.example.com`. Webhook addresses and the OIDC redirect are built from it. Serve the console at the root of that address |
| `CONSOLE_SECRET_KEY` | yes | 32 bytes in base64 (`openssl rand -base64 32`). Encrypts stored tokens and the model key. Losing it means reconnecting every host |
| `OIDC_ISSUER_URL` | yes | The issuer of your identity provider; `/.well-known/openid-configuration` is read from it |
| `OIDC_CLIENT_ID`, `OIDC_CLIENT_SECRET` | yes | The client registered for the console |
| `CONSOLE_ADMIN_EMAILS` | yes | Comma-separated emails of the administrators the console cannot demote. They make other people administrators on the **Users** page |
| `OIDC_SCOPES` | no | Default `openid email profile` |
| `DATABASE_URL` | no | Default `sqlite://console.db?mode=rwc`. PostgreSQL: `postgres://user:password@host/database` |
| `PORT` | no | Default `3000` |
| `CONSOLE_PR_AGENT_BINARY` | no | Default `pr_agent` |
| `CONSOLE_MAX_CONCURRENT_REVIEWS` | no | Default `2` |
| `CONSOLE_RUN_TIMEOUT_SECONDS` | no | Default `1800`. A review still running after that is stopped |

For a developer machine only, `CONSOLE_DEV_NO_AUTH=true` replaces sign-in:
every visitor is an administrator.

## Sign-in

Register a confidential OIDC client with the redirect URI
`<CONSOLE_PUBLIC_URL>/auth/callback` and the authorization code flow. The
console sends the client secret in the token request body
(`client_secret_post`) and uses PKCE.

The email claim identifies a person. Configure the provider to include
`email` and the boolean claim `email_verified: true` in the ID token.

- **Administrators** see, change and check agent settings, see and manage every team, and
  open the **Users** page. There are two kinds:
    - the emails in `CONSOLE_ADMIN_EMAILS`. The console cannot take the rights from them, so
      nobody is locked out by a mistake. The variable is read when the console starts;
    - people an administrator made administrators on the **Users** page. Any administrator
      takes these rights back there.

  Both are checked on every request: a person who loses the rights loses them at once,
  even with a session still open.
- **Everyone else** sees the teams they belong to.

## Teams

Anyone can create a team and becomes its owner. Any member adds colleagues by
email; a person who has not signed in yet gets access at their first sign-in.
Connections, repositories, pull requests, review runs and findings belong to
the team and are visible to its members only.

| Who | What they do in a team |
|---|---|
| Member | Sees the team's work, adds members by email, leaves the team |
| Owner | Also removes members, makes another member an owner or takes the role back, deletes the team once it has no connections |
| Administrator | Everything an owner does, in every team |

A team can have several owners and always keeps at least one: the last owner
cannot be removed or lose the role.

## Users

Administrators get a list of everyone the console knows: people who signed
in, emails a team added that have not signed in yet, and every administrator.
Each row shows the role, the teams with the person's role in them, the first
and the last sign-in, and whether a session is still open.

From this page an administrator:

- makes a person an administrator, or takes back rights given this way (the
  row shows who gave them);
- puts a person into any team as a member or an owner, changes that role, or
  removes the person from a team.

Both work by email, so the person does not have to sign in first.

## Connecting a git host

| Host | Token |
|---|---|
| GitHub (github.com) | Classic token with `repo` and `admin:repo_hook`, or a fine-grained token with read and write access to Pull requests, Contents and Webhooks |
| GitLab (gitlab.com or self-managed) | Group or project access token with the `api` scope and the Maintainer role |

The console lists the repositories the token can administer. Turning reviews
on registers a webhook with a secret generated for that connection; turning
them off removes it. Reviews are published under the account the token
belongs to.

## Agent settings

The settings page stores the OpenAI-compatible endpoint the engine uses and
the extra review instructions.

- The settings are **global**. The console keeps one set, and every review it
  starts uses it, whoever asked for the review (a person with **Review now**
  or a webhook) and whichever team owns the repository. There are no
  per-team or per-person settings.
- Only **administrators** open the page, save it or run **Check the engine**.
  For everyone else the menu has no such item and the server answers `403`
  to each of these requests.

A value left empty falls back to the environment of the console
(`PR_AGENT_LLM_BASE_URL`, `PR_AGENT_LLM_API_KEY`, `PR_AGENT_MODEL`), and an
`OPENCODE_CONFIG` in the environment replaces all of them, as described in
[Engine](engine.md). Other review options are set the usual way, as
`SECTION__KEY` variables on the console container; see
[Configuration](configuration.md).

## Findings

After each review the console records the findings that are open and the ones
the review closed, with the reviewer's severity and category. A finding keeps
its identity across reviews of one pull request, so the list shows when it
was first seen and whether it was resolved.

A webhook for a head that already has a published review starts no new
review: the run ends as **Skipped** without a model call. **Review now**
reviews the head again. A run that ends without its result file is shown as
**Failed**, because the findings here would otherwise fall behind the pull
request.

Whether a pull request is open, and its head, come from the host's webhooks
and repository refreshes. A review that finishes after the pull request was
merged or closed adds its findings and leaves that state alone.

Only reviews started by the console are recorded. Reviews from CI jobs or
`pr_agent_server` do not appear.

## Security

- Tokens, webhook secrets and the model key are encrypted at rest with AES-256-GCM.
- Each review process gets only the token of its own connection. The console's
  secret key, OIDC secret and database address are removed from its environment.
- Review logs are stored with the host token and model key replaced by `***`.
- A webhook without the connection's secret is refused before any work.
- A request that changes something must come from a console page (Origin check).
- The ID token is accepted over TLS from the token endpoint without checking
  its signature, as OpenID Connect Core 3.1.3.7 allows for this flow, so
  `OIDC_ISSUER_URL` must use `https://`.

A team member can enter any GitLab address, and the console then calls it.
Give access to people you would trust with that.

## Limits

- Run one replica: the review queue lives in the console process. A restart
  marks unfinished reviews as failed; start them again with **Review now**.
- GitHub Enterprise Server and Azure DevOps are not supported yet.
- The console starts `review` only. `describe` and `ask` stay with the CLI and CI.
