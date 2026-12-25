# Configuration

wshm is configured via `.wshm/config.toml` in your repository root.

## Initialize

```bash
wshm config init
```

## Full Reference

```toml
[github]
# Token from env: GITHUB_TOKEN or WSHM_TOKEN (never in config)

[ai]
provider = "anthropic"            # see "AI providers and models"; `wshm models --providers`
# model = "claude-sonnet-*"       # a name, or a pattern: `*` is the newest version.
                                  # Default: the pattern of the provider
# base_url = "https://custom-proxy.com/v1"  # optional: custom API endpoint
# max_tokens = 20000              # output cap of one answer, the model's thinking included
                                  # (default: the one of the provider, 20000 for Claude)
model_refresh_hours = 24          # how long the model found for a pattern is kept
model_list_cache_mins = 60        # how long a list of models is kept in memory
model_list_timeout_secs = 10      # longest wait for a list of models
timeout_secs = 300                # longest wait for one answer of an API; a request that
                                  # times out is not sent again (it may be billed)
# parallel_calls = 4              # files of one review sent side by side (default: 4 on a
                                  # hosted API, 1 with a CLI login or a model on this machine)

[ai.rag]                          # "Related history" in triage / PR-analysis prompts
enabled = true                    # closed issues & merged PRs found by full-text search
top_k = 5                         # items kept in the prompt
max_terms = 8                     # search terms extracted from title + body
max_chars = 3000                  # size cap of the block
# Env overrides (beat the file): WSHM_RAG_ENABLED, WSHM_RAG_TOP_K,
# WSHM_RAG_MAX_TERMS, WSHM_RAG_MAX_CHARS
# Per-repo switch: Settings → Repos → "Related history in prompts"
# (features.related_history, default true); both switches must be on.
# Logs: one INFO line per triage/analysis listing the retrieved items,
# the full block at RUST_LOG=debug.

[ai.injection]                    # prompt-injection hardening (defaults shown)
detection = true                  # flag likely injection attempts (rules, no AI call)
threshold = 3                     # score at which an item is flagged (1..=20)
block_mutations = true            # flagged item: no label change, close, auto-fix PR
                                  # or diagram
maintainer_note = true            # add a short warning to the comment wshm posts
require_non_ai_condition = true   # an AI-chosen duplicate close or auto-fix start needs,
                                  # on the issue it acts on: an author who is a
                                  # collaborator or in trusted_authors, or a
                                  # collaborator's approval of its current content.
                                  # The auto-fix itself still applies [fix]
                                  # trusted_authors_only / allowed_users.
approval_label = "wshm:approved"  # approval: added by a collaborator, recorded from
                                  # the GitHub `issues.labeled` webhook event and
                                  # bound to the issue content at that moment (an
                                  # edit voids it); the event re-runs triage. Not
                                  # usable in polling mode, ignored on Azure DevOps
                                  # (any contributor can set tags). Must not be a
                                  # label wshm applies itself. The model can never
                                  # apply it.
trusted_authors = []              # trusted in addition to repository collaborators
# Per-repo override, stored in the DB and shared by every pod:
#   GET/PUT /api/v1/repos/{slug}/injection   (body: partial object, or null;
#   PUT: admin). GET also lists the flagged items; the matched excerpts are
#   only returned to operators and admins, as plain text (escape before
#   rendering).
#
# Slash command: `/wshm fix` refuses a flagged or suspicious issue; a
# maintainer can override with `/wshm fix --force` (CLI: `wshm fix --force`).
#
# Always on, not configurable:
# - issue/PR text, diffs, file paths, files, retrieved history and memory are
#   sent as delimited untrusted data (random boundary per block, invisible,
#   bidi and tag characters removed, lookalike characters folded for
#   detection, hidden comments and collapsed sections surfaced). Only the
#   item's own content decides; suspicious context lines (other titles,
#   history, memory) are left out of the prompt, and flagged items never
#   come back as related history or memory.
# - in test/fixture files of a diff, findings add at most 2 to the score.
# - model output is validated: labels from [[labels]] or, without it, the
#   standard set only; CI/merge trigger labels (ok-to-test, automerge, lgtm,
#   run-ci...) never on PRs; known duplicate target; linked issues referenced
#   in the PR; inline review lines present in the diff. Posted text loses
#   mentions, links and secrets; HTML is escaped (code is kept verbatim).
# - the `claude -p` backend runs without tools or MCP servers, with the
#   system prompt in its own flag, the prompt on stdin, no saved session and
#   an empty working directory.
# These are mitigations, not guarantees: keep automatic actions behind human
# review for untrusted contributors.

[triage]
enabled = true
auto_fix = false                  # attempt auto-fix for simple bugs
auto_fix_confidence = 0.85        # minimum confidence for auto-fix
triage_confidence = 0.5           # minimum confidence to apply triage
labels_bug = "bug"
labels_feature = "feature"
labels_duplicate = "duplicate"
labels_wontfix = "wontfix"
labels_needs_info = "needs-info"
batch_size = 20                   # issues triaged by one run, one AI call each
retriage_interval_hours = 0       # re-evaluate every N hours (0 = disabled)

[pr]
enabled = true
# model = "..."                   # model of the PR analysis (default: [ai] model)
# review_model = "..."            # model of the inline review (default: [ai] model)
max_diff_bytes = 10000            # part of the diff sent to the PR analysis
auto_label = true
risk_labels = true                # add risk:low / risk:medium / risk:high
minified_line_bytes = 300         # the review of a PR of several files leaves out a file whose
                                  # diff is over 15,000 bytes with more bytes per line than
                                  # this (a bundle), and says so; 0 = review it anyway
reuse_review_answers = true       # on a push, files whose prompt did not change (model, PR text,
                                  # skills, context, diff of the file) are not sent again: their
                                  # last answer stands. Kept until the PR is closed. A
                                  # `/wshm review` or `wshm review` starts over.
reanalysis_interval_minutes = 5   # pushes to a PR start at most one analysis per interval: the ones in
                                  # between are grouped and run at its end (0 = one per push)

# Architecture diagram in the PR analysis comment (Mermaid, inserted before
# the review checklist). One extra AI call per new diff, cached per PR.
# Every key can be overridden per repo in Settings → Diagrams (stored in
# the DB, so all pods share it): DB > this file > defaults.
[pr.review_diagrams]
enabled = true
kinds = ["architecture"]          # only "architecture" is implemented
text = "short"                    # short | normal | full
language = "en"                   # language of the diagram texts
comment = "mermaid"               # mermaid | none (link to the page only)
diff_viewer = true                # embed the diff in the interactive page
active_days = 14                  # skip PRs idle for longer (0 = no limit); a push re-enables
max_mermaid_chars = 5000          # Mermaid size cap (Forgejo/Gitea default limit)
timeout_secs = 120                # budget of the diagram step (runs after the comment is posted)
max_summary_calls = 3             # per-file summary calls for diffs > 40 KB

# Interactive page (React Flow viewer), deleted when the PR is closed.
# Destinations (dir, pages_repo, bucket, region, endpoint, account,
# container, public_url) and allow_private are TOML-only: the per-repo
# override from the dashboard can only choose `target` and the caps.
[pr.review_diagrams.publish]
target = "off"                    # off | local | github-pages | wshm (Enterprise) | s3 | gcs | azure
# s3/gcs/azure: bucket / region / endpoint (S3, GCS) or account / container
# (Azure), objects uploaded as text/html; needs a build with the matching
# storage-s3 / storage-gcs / storage-azure feature. Credentials come from the
# provider's standard chain (env, workload identity), never from this file.
# prefix = "wshm-diagrams"
# public_url = "https://diagrams.example.com"  # link = public_url/<key>; for wshm: the daemon URL
# dir = "/var/www/diagrams"       # local (TOML only, not in the per-repo override)
# pages_repo = "owner/diagrams"   # github-pages: commits to its gh-pages branch (TOML only).
#                                 # If this repo is public, its tree and git history list
#                                 # every page: the random token in the file name does not
#                                 # prevent enumeration there.
# retention_days = 30             # delete pages idle for longer (0 = until the PR closes)
# max_pages = 200                 # per repo, least recently updated pages evicted first
# max_diff_kb = 1024              # bigger diffs: the viewer links to "Files changed"
# allow_private = false           # public targets are refused for private repos (TOML only)

[queue]
enabled = true
merge_threshold = 15              # minimum score to auto-merge
strategy = "rebase"               # merge, rebase, squash
auto_merge = false                # really merge on `queue --apply` / `run --apply` (GitHub, GitLab, Azure DevOps)
required_approvals = 1            # approvals from members with write access, author and bots excluded
# required_checks = ["Linux", "macOS", "Windows"]   # CI checks that must have run and be green (GitHub)
# While PR analysis is on, only a commit wshm has processed is merged: after a push, the queue waits for its analysis.

[autonomy]                        # daily limits, see "Pause and daily limits" below
max_fixes_per_day = 0             # auto-fixes per repo and UTC day, 0 = no limit (default); 20 is a good start
max_merges_per_day = 0            # merges per repo and UTC day, 0 = no limit (default); 20 is a good start

[conflicts]
enabled = true                    # conflict detection (read-only)
# auto_resolve / auto_resolve_confidence: not implemented, ignored

[fix]
# tool = "claude-code"            # or "codex"
# model = "claude-opus-*"         # model of the agent; same patterns as [ai] model
# docker_image = "wshm-sandbox:latest"  # used with `wshm fix --docker`
# container_network = "none"     # network for `--docker` (default none: no egress, so the model API is unreachable;
#                                 # set a network with a controlled egress). WSHM_FIX_CONTAINER_NETWORK is a fallback when empty.
# trusted_authors_only = true     # default; WARNING: false lets any issue author steer the agent
# test_command = "cargo test"     # runs in the worktree of the fix, which only has the files tracked by git
# secret_env = []                 # variables given to the agent of `--docker`; an AI key named here also stays visible to test_command
# test_retries = 2
# check_request = true           # an AI refuses destructive requests before the agent starts
# check_models = ["claude", "codex"]  # [ai.models] that check the request and the change of the agent, see "Checks by other models"
# max_rounds = 0                  # times a PR of `wshm fix` goes back to the agent (CI, review, conflicts), 0 = off
# max_parallel = 1                # fixes running at the same time in the process, all repos included; the others wait

[sync]
interval_minutes = 5              # minimum time between auto-syncs
full_sync_interval_hours = 24     # the daemon lists everything again, not only what changed (0 = never)
max_items = 50000                 # most issues (or PRs) read from a list; a longer one is cut, with
                                  # a warning in the logs
request_timeout_secs = 30         # time given to the forge to answer a request, before it is retried
stagger = true                    # the repos of a daemon take their first sync at different moments of
                                  # the first interval, not all at its end

[license]
# key = "vault(secret/wshm/license-key)"  # vault placeholder (recommended)
# path = "~/.wshm/license.jwt"            # or explicit JWT path
# Or use env: WSHM_LICENSE_KEY

[vault]
# provider = "hashicorp"          # hashicorp, aws, azure, gcp
# address = "https://vault.company.com"
# mount = "secret"

[web]
# enabled = true
# username = "admin"
# password = "changeme"

[database]
# provider = "sqlite"             # sqlite (default) or postgresql
# uri = "postgres://user:pass@localhost/wshm"

[notify]
# on_run = true                  # `wshm run` sends the summary (the daemon does not)
#
# [[notify.discord]]
# url = "https://discord.com/api/webhooks/ID/TOKEN"
#
# [[notify.slack]]
# url = "https://hooks.slack.com/services/YOUR/WEBHOOK/URL"
#
# [[notify.teams]]
# url = "https://outlook.office.com/webhook/YOUR/URL"

[export]
# [export.storage]                # one JSON object per event: <prefix>/YYYY/MM/DD/<Kind>-<ms>.json
# provider = "s3"                 # s3, gcs, azure, local (Enterprise)
# bucket = "wshm-events"          # s3 / gcs
# prefix = "wshm/events"
# region = "eu-west-1"             # s3
# endpoint = "https://s3.gra.io.cloud.ovh.net"  # S3-compatible (MinIO, OVH, Scaleway...)
# account = "mystorageacct"        # azure (or AZURE_STORAGE_ACCOUNT_NAME)
# container = "wshm-events"        # azure
# dir = "/var/lib/wshm/events"     # local
# Credentials are never set here: AWS_* / instance role, GOOGLE_APPLICATION_CREDENTIALS /
# workload identity, AZURE_STORAGE_* / managed identity.
# public_url = "https://cdn.example.com"  # required for links with a custom endpoint
#   (config or env AWS_ENDPOINT*, GOOGLE_BASE_URL, AZURE_STORAGE_ENDPOINT / _USE_EMULATOR)
# S3 credentials: env, web identity, ECS or instance role only (no AWS_PROFILE / ~/.aws/config / SSO).
# A misconfigured sink (missing bucket, invalid prefix...) is logged as an error and skipped;
# wshm still starts.
#
# [export.database]
# provider = "elastic"            # elastic, opensearch, mongodb, mysql (Enterprise)
# uri = "http://localhost:9200"
#
# [[export.webhooks]]
# url = "https://your-server.com/wshm"
# events = ["*"]
# secret = "hmac-secret"

[branding]
# name = "wshm"
# email = "wshm-bot@users.noreply.github.com"  # author of the bot's commits; auto-fix prefers the git identity of the machine
# command_prefix = "/wshm"

[labels_blacklist]
# Labels wshm must never apply

[issues_blacklist]
# Issue numbers to never touch

[prs_blacklist]
# PR numbers to never touch
```

## Merge queue

`wshm queue` ranks the open PRs. With `[queue] auto_merge = true`,
`wshm queue --apply` (and `wshm run --apply`) merges the top one above
`merge_threshold`, on GitHub, GitLab and Azure DevOps, only when all of these
hold:

- the head is still the commit that was scored (the merge is pinned to it);
- there are no conflicts, and no reviewer asked for changes;
- CI is green on that commit;
- it has `required_approvals` approvals from members with write access. On
  GitHub only approvals of the current head count. With `0`, a PR still needs
  one when it changes CI files, build scripts, hooks or package manifests, or
  when the review of wshm found an error in it;
- wshm has processed this very commit (analysis or review, with their
  prompt-injection check), while `[pr] enabled` is on, or in the daemon the
  `analyze_prs` or `review_prs` toggle of the repo. After a push, the queue
  waits for it; `wshm pr --pr N --apply` or the comment `/wshm analyze` does it
  at once;
- it is not flagged by the prompt-injection guard.

By default every CI check that ran must be green. That says nothing about a
job that never started, so on a project tested on several systems, name the
checks to wait for (GitHub):

```toml
[queue]
auto_merge = true
required_checks = ["Linux (CPU)", "macOS (CPU)", "Windows (CPU)"]
```

Use the names shown on the PR. A required check that is missing, skipped,
running, cancelled or red blocks the merge, and `wshm queue --apply` says which
one. Other checks are then ignored, except the statuses set by wshm
(`wshm/...`), which always count. On the other forges, setting
`required_checks` blocks every merge.

`strategy` is `rebase`, `squash` or `merge`; the repository must allow it.

The daemon runs the queue after each sync when three things are on: `[queue]
auto_merge`, the `auto_merge` toggle of the repo (Settings → Repos) and apply
mode. It goes down the queue and merges the first PR that passes everything
above and the filters of the repo: `skip_authors`, `target_branches`,
`auto_merge_only_authors`, `auto_merge_only_labels`, `auto_merge_min_approvals`
(the higher of the two settings counts) and `auto_merge_max_loc`. It merges one
PR per sync at most, and logs why the others are skipped.

After a merge, the CI of the other PRs is still the one that ran on the old
base. To have them tested again on the new base, turn on "Require branches to be
up to date before merging" in the branch protection. GitHub then refuses a PR
that is behind, and wshm moves on to the next one at the following sync.

A draft PR cannot be merged: set `[fix] draft_pr = false` for the PRs of
`wshm fix`.

## Auto-fix and code execution

The claude agent used by auto-fix may only read and edit files, plus run Bash for the configured `[fix] test_command`. That command still executes repository code (build scripts, test code, package hooks), and the agent can edit that code before running it. This is why `trusted_authors_only = true` (the default) and `wshm fix --docker` (with `container_network = "none"` by default) matter: keep both unless every issue author is trusted.

Each fix runs in its own git worktree under `.wshm/fix-work/`, created from the fetched `base_branch` and removed at the end. The checkout wshm runs in is never changed. The worktree has no `node_modules`, build cache or `.env`: `test_command` must work on a fresh clone. With `max_parallel` above 1, it must also work twice at the same time (ports, databases).

### Checks by other models

Before the agent starts, an AI reads the issue and refuses it when it asks to:

- delete a large part of the code, the tests or the data;
- destroy something that cannot be brought back (tables, branches, history);
- remove or weaken a protection (login, permissions, tests, CI);
- change "anything", without a concrete bug or change.

This is on by default (`check_request`), for `wshm fix`, `/wshm fix` and the
auto-fix of the triage. By default the `[ai]` model answers. The refusal gives
the reason, and `--force` runs the fix anyway. An accepted issue is asked again
only when its title or text changes.

To have several AIs check each other, name them in `check_models`:

```toml
[ai.models.codex]
provider = "codex-cli"

[ai.models.antigravity]
provider = "antigravity-cli"

[fix]
tool = "claude-code"                       # writes the fix
check_models = ["codex", "antigravity"]    # check it
```

- They answer about the issue, then about the change, before it is pushed: does
  it serve the issue, does it break or remove something else, does it weaken a
  test or a protection. The rounds of `max_rounds` are checked too.
- More than half must say yes: with two models, both. A model that does not
  answer is not a yes. So without a working model, nothing is fixed.
- When they refuse the change, nothing is pushed, and their reasons are posted
  on the issue.
- They read the first 30,000 bytes of the change. A longer one is refused.
- `--force` skips the check of the issue, never the check of the change.
- Each model costs one AI call for the issue and one for the change.

For the PRs of everybody, see [Checks by several models](#checks-by-several-models).

### What the code of the agent gets

`test_command` and the hooks of the fix commit run without the secrets of wshm:
no `WSHM_*` variable, no `DATABASE_URL`, no forge token (`GITHUB_TOKEN`,
`GITLAB_TOKEN`...) and no key of an AI provider (`ANTHROPIC_API_KEY`,
`OPENAI_API_KEY`...). The other variables are kept. To give your tests a database, name it in the command:

```toml
[fix]
test_command = "env DATABASE_URL=postgres://localhost/test cargo test"
```

An AI key that the tests need goes in `[fix] secret_env`. The first three groups
are never given, even there.

This is about variables only: the tests run as the user of wshm and can read its
files. To protect these, run wshm as a user of its own.

A fix is refused, and nothing is pushed, when the agent:

- changes a file in the folder of `core.hooksPath`;
- makes a git repository inside the worktree. The submodules of the repository
  can be set up by `test_command`.

With a relative `core.hooksPath` (husky), files that git ignores in this folder
are also refused when there is no `test_command`. With one, an install may have
written them: the commit is then made without these hooks.

### Git login of the auto-fix

wshm fetches and pushes as you do: with your credential helper, your ssh key or
the login in the URL of `origin`. When git has no login that works (a daemon, a
container), it uses the token wshm already has for the forge.

- `origin` must then be a web address on the forge of the repository. The token
  goes to no other host. It is not written in `.git/config`, saved in your
  credential helper or given to the agent.
- The token must be allowed to write code: `Contents` on GitHub,
  `write_repository` on GitLab, `repository` on Gitea and Forgejo,
  `Code (Read & write)` on Azure DevOps. A GitHub App has no token for git: give
  wshm a personal access token too.
- When the forge refuses a login that works (protected branch, no right to
  push), wshm does not try another one. With a token, git never waits for a
  password.
- The `pre-push` hook of the repository runs in the main checkout, not in the
  worktree of the fix. If it fails, nothing is pushed. Before a push with the
  token of wshm, this needs git 2.40.

When git has no identity configured on the machine, the commits are by
`[branding] name` and `email`.

### Follow-up of the fix PRs

With `[fix] max_rounds` above 0, the daemon looks after the PRs that `wshm fix`
opened. After each sync, in apply mode:

- a CI job failed: the agent gets its name and the end of its log, so it knows
  which system broke. It waits until every job has finished;
- `status_check` is red: the agent gets the open review findings;
- the PR conflicts with its base: the base is merged into the branch, and the
  agent resolves the conflicts left by git.

```toml
[fix]
max_rounds = 3
```

The agent's change goes through the same checks as the first fix (protected
paths, diff scan, `test_command`), then wshm pushes a new commit, never forced,
and CI runs again on every system. When the rounds are used up, wshm says so on
the PR and leaves it to a human.

- Only PRs that wshm opened with this version or a later one, and only while
  nobody else has pushed on the branch.
- A round counts as a fix for `max_fixes_per_day` and stops with `wshm pause`.
- A job that was cancelled or never got a machine has no log: it is not sent to
  the agent. Run it again.
- CI logs are read on GitHub only. Conflicts work on every forge.

## Pause and daily limits

Use these when wshm fixes issues or merges PRs without a human.

`[autonomy]` limits the number of fixes and merges per day. Both limits are off
by default. To start, we suggest:

```toml
[autonomy]
max_fixes_per_day = 20
max_merges_per_day = 20
```

- The counts are per repo, start again at 00:00 UTC, and are stored in the
  database: they survive a restart and all pods share them.
- A fix counts when the coding agent starts, even if it then fails. A dry run
  or a refused fix does not count.
- A merge counts when the forge accepts it. A merge that the forge refuses does
  not count.

`wshm pause` stops everything at once for a repo, `wshm resume` starts it again:

- While paused, no new fix starts and nothing is merged. This includes
  `wshm fix`, `wshm queue --apply` and the `/wshm fix` command, also with
  `--force`.
- Triage, PR analysis and reviews go on.
- A fix that is already running finishes and opens its PR.
- If wshm cannot read the pause state, it acts as paused.
- A fix refused by a pause or a limit is not queued. Start it later with
  `/wshm fix` on the issue.

The switch is stored in the database of the repo. `wshm pause` changes the
database of the current checkout, and the one the daemon uses when the repo is
in `~/.wshm/global.toml`. With PostgreSQL (wshm Pro), run it with the same
`DATABASE_URL` as the daemon. If the daemon uses another config file, use the
API:

- `GET /api/v1/repos/{slug}/autonomy` returns the state, today's counts and the
  limits (any logged-in user).
- `PUT /api/v1/repos/{slug}/autonomy` with `{"paused": true}` or
  `{"paused": false}` changes it (admin).

In the URL, write the `/` of the slug as `%2F`. A change needs the `X-Wshm-Csrf`
header:

```bash
curl -c cookies.txt https://wshm.example.com/api/v1/auth/login \
  -H 'Content-Type: application/json' -d '{"username": "admin", "password": "..."}'
curl -b cookies.txt -X PUT https://wshm.example.com/api/v1/repos/owner%2Frepo/autonomy \
  -H 'X-Wshm-Csrf: 1' -H 'Content-Type: application/json' -d '{"paused": true}'
```

## Pipelines

Each issue or PR event (webhook or poller) is processed by a **pipeline**: an
ordered list of steps. Without any pipeline config, the built-in `standard`
pipeline runs, and it does exactly what the repo toggles say:

| Item  | Steps of `standard`                                                    |
|-------|------------------------------------------------------------------------|
| issue | `sync` (collect_issues) → `triage` (triage_issues + filters) → `memory` |
| PR    | `sync` (collect_prs) → `review` (review_prs, a failure does not stop the run) → `analyze` (analyze_prs + filters) → `memory` |

So the existing toggles keep working unchanged: `standard` reads
`collect_issues`, `collect_prs`, `triage_issues`, `review_prs`, `analyze_prs`
and the repo filters as step conditions; `review_post_comments` and the apply
mode still decide what the steps post. `auto_pr` and `auto_merge` are not part
of the event pipeline (they were not before either).

The events of an issue or PR run one at a time. What arrives during a run
waits for its end: several pushes make one run, on the last state, and every
comment is read. A push held by `[pr] reanalysis_interval_minutes`, or still
waiting when the daemon stops, runs after a restart if it is less than an hour
old (SQLite only).

**A custom template does not apply the repo toggles by itself.** A step runs
when its own `when` holds: to keep honouring a toggle, list it, e.g.
`when = { features = ["triage_issues"], repo_filters = true }`. Without it, the
step runs even when the toggle is off in Settings → Repos.

The same template drives the other entry points, as a partial run (only the
steps of one kind, recorded with their own trigger):

- the scheduler's periodic triage and retriage run the `triage` steps of each
  pending issue's template (trigger `scheduler`), still behind `[triage]
  enabled`, `triage_issues` and apply mode as before. Such a run is recorded
  only when a step actually runs. `needs` on steps outside the partial run
  (e.g. `sync`) count as met: the scheduler synced already;
- the slash commands `/wshm triage`, `analyze` and `review` run the steps of
  that kind (trigger `command`). Their conditions apply, except the toggles
  (`features`, `repo_filters`), which govern automatic processing and never
  blocked an explicit command. A command on an item whose template has no such
  step, or skips it, answers with the reason. `/wshm review` runs the
  template's whole review chain (`context`, `review`, `security`, `verify`,
  `risk`, `approval`, `status_check`, those the template has), so with a
  collect-mode review it is `verify` that posts; the reply lists what each
  step did. The other commands (`label`, `fix`, `queue`, ...) are not
  pipeline steps;
- a PR review submitted or dismissed (GitHub `pull_request_review`, Gitea /
  Forgejo review events, GitLab MR approve / unapprove) re-runs only the
  `risk`, `approval` and `status_check` steps (trigger
  `pull_request_review.submitted`): no AI call, no review round. Polling mode
  (no webhooks) does not see reviews: the status is updated on the next push.

The pipeline config is only read from `.wshm/config.toml` (default branch
checkout), the global config, or the DB override. Never from the content of an
issue or PR. It holds no secret: steps read credentials from the secret store.

```toml
[[pipelines]]
name = "docs-only"              # a-z 0-9 - _ (1-64 chars); "standard" is reserved
description = "Docs and small PRs"
max_ai_calls = 2                # AI call budget of a run; later steps are skipped

[[pipelines.steps]]
id = "sync"                     # unique in the pipeline
uses = "sync"                   # step kind

[[pipelines.steps]]
id = "analyze"
uses = "analyze"
needs = ["sync"]                # earlier steps that must have finished "done"
# after = ["x"]                 # ordering only: run after x whatever its outcome
on_failure = "continue"         # "abort" (default): stop the run and fail the event
timeout_secs = 300              # the step fails after this long
when = { item = "pr", features = ["analyze_prs"], labels_none = ["skip-ai"] }

[[pipeline_routes]]             # picks the pipeline of a run
template = "docs-only"
priority = 10                   # highest first, then declaration order
when = { item = "pr", paths = ["docs/**", "**/*.md"] }

[pipeline_runs]                 # run history retention
retention_days = 30             # 0 = no age limit
max_per_item = 20               # runs kept per issue/PR, newest first (0 = no limit)
```

No route matches: `standard` runs.

Step kinds: `sync` (refresh the issue/PR from the forge), `triage` (issues),
`review` (PRs, inline review), `analyze` (PRs, analysis and diagrams),
`memory` (store the result in ICM when `[daemon] icm_enabled`), and the review
steps `context`, `security`, `verify`, `risk`, `approval`, `status_check`
(see [Review steps](#review-steps)). A step of the other item kind is left out
of the run.

Conditions (`when`, on steps and routes; all listed must hold):

| Key | Meaning |
|-----|---------|
| `item` | `"issue"` or `"pr"` |
| `features` | repo toggles that must all be on, e.g. `["triage_issues"]` |
| `repo_filters` | apply the repo filters (skip_authors, triage labels/age, target_branches) |
| `labels_any` / `labels_none` | labels on the item (case-insensitive) |
| `authors` / `skip_authors` | item author logins |
| `forges` | `github`, `gitlab`, `gitea`, `forgejo`, `azure-devops` |
| `paths` | PR only: a changed path matches a glob (`*`, `**`, `?`) |
| `risk` | PR only: risk tier (`low`, `medium`, `high`) of the run's `risk` step when it ran, else the risk level of the analysis |
| `repos` | repo slug globs, e.g. `["my-org/*"]` |

A step that does not run is recorded as skipped with the reason
(`review_prs disabled`, `needs 'sync-pr', which was skipped`, ...).

Routes are evaluated before any step, so on a webhook they read the labels and
author from the event payload (a label just added by `pull_request.labeled`
matches); step conditions read the cached item, refreshed by the `sync` step.

Errors never stop the daemon from booting. An invalid TOML pipeline config is
logged and the repo runs `standard` (a valid `[pipeline_runs]` is kept). A
pipeline using an unknown step kind falls back to `standard` (logged). An
unknown name in `when.features` (for instance a toggle renamed by an upgrade) is
a warning and evaluates to false. `GET /api/v1/repos/{slug}/pipelines` shows
them all: `toml_error`, `override_error`, `template_errors`, `warnings`.

Limits:

- `timeout_secs` stops the step where it is: what it already did stays (a label
  set, a comment posted), so partial effects are possible. It is safest on
  `sync` and `memory`; on `triage`, `review` and `analyze` the config gets a
  warning.
- `max_ai_calls` is checked before each step, so the step that crosses the
  budget finishes. The `analyze` step's diagram runs in the background after the
  step: it is not started once the budget is used up, but a started diagram
  (up to `[pr.review_diagrams] max_summary_calls` + 1 calls) is not cut short.
  Its calls are added to the run when it finishes.
- `max_rounds` on a step skips it once it was `done` in that many earlier runs
  of the same template on the same item (e.g. review rounds of a PR), with
  the reason "round cap reached ... ask the author to reconsider the approach".
- `max_ai_calls` on a step caps that step's AI calls (on top of the run's
  budget). Steps that make several calls scale down: `verify` uses fewer
  voters, `security` skips its AI pass and keeps the pattern scan. In
  `anthropic`, `review` is capped at 36 files so that `security` and `verify`
  keep 4 of the run's 40 calls.
- `parallel = true` on a template runs consecutive steps that do not depend
  on each other side by side: a step joins the current group unless it
  `needs` or comes `after` a step of it, or has a `when.risk` condition while
  the group holds a `risk` step. Steps are still recorded in template order.
  The AI calls of the run are counted live across the group; `review`
  (collect mode), `security` and `verify` reserve their calls before making
  them, so together they never go past `max_ai_calls`. The older steps
  (`triage`, `analyze`, post-mode `review`) are checked before they start, so
  one of them can still finish past the budget.
- A failure that the wrapped pipeline already handled by logging and going on
  (a triage or review AI error) is recorded as `failed` but does not abort the
  run, as before.

### Built-in templates

| Template | For | Steps |
|----------|-----|-------|
| `standard` | default | the table above (the repo toggles) |
| `anthropic` | thorough PR review | `sync` → `context` → `review` (collect) ∥ `security` → `verify` ∥ `risk` → `approval` → `status_check`; issues as `standard` |
| `verification` | several AI models that check each other | `sync` → `context` → `review` (collect) ∥ `security` ∥ `scope` ∥ `safety` (two `check` steps) → `verify` → `status_check`; the votes are cast by every model of `[ai.models]`; issues as `standard` |
| `light` | docs and small PRs | `sync` → `analyze` → `risk`, 2 AI calls at most; issues: `sync` → `triage` |
| `triage` | issues | `sync` → `triage` → `memory`; a PR routed here runs no step |

`standard` stays the default: the others only run when a route picks them. A
user template with the name of a built-in one (other than `standard`)
replaces it. `GET /api/v1/repos/{slug}/pipelines` lists them under `builtin`,
with `default_template` (the highest-priority route without conditions, else
`standard`).

`anthropic` follows [how Anthropic reviews code](https://claude.dev/blog/solving-code-review-at-anthropic/):
repository context, bug and security reviews side by side, a verification
vote on every finding (only confirmed ones are posted), findings tagged
Important / Nit / Pre-existing, a risk tier with human approvals per tier,
and a blocking status while important findings stay open. It keeps the
`review_prs` toggle on its review steps and caps the review at 3 rounds per
PR (`max_rounds`). Route PRs to it:

```toml
[[pipeline_routes]]
template = "anthropic"
priority = 10
when = { item = "pr", repos = ["my-org/critical-*"] }

[[pipeline_routes]]
template = "light"
priority = 20
when = { item = "pr", paths = ["docs/**", "**/*.md"] }
```

`verification` makes the models of `[ai.models]` check each other. The `[ai]`
model reviews the change, then every named model votes: on each finding (only
those a majority confirms are posted), on `scope` (the PR does what its title and
description say, nothing unrelated) and on `safety` (nothing destructive: data,
tests, access checks). `wshm/review` is green only when the votes pass; a model
that does not answer is never a yes, and without any model in `[ai.models]` it
stays pending. No human approval step: add yours with a custom template, or
`[queue] required_approvals`. Name two models or more (three give a real
majority) and route the PRs:

```toml
[ai.models.claude]
provider = "claude-cli"

[ai.models.codex]
provider = "codex-cli"

[ai.models.antigravity]
provider = "antigravity-cli"

[[pipeline_routes]]
template = "verification"
priority = 10
when = { item = "pr" }
```

Cost of a run: one AI call per changed file (36 at most), one for `security`,
and up to three per named model.

### Review steps

Every step records its status (done, skipped with the reason, failed), its
duration, AI calls, a summary and its findings count. Text from the PR, the
repository and the model is wrapped as untrusted data, model output is
validated (comments must target a line of the diff; mentions, links and HTML
are removed), and nothing is posted, labelled or set for an item flagged as a
possible prompt injection.

| Kind | What it does | `with` parameters |
|------|--------------|-------------------|
| `context` | Loads `CLAUDE.md` / `REVIEW.md` and the code around the changed lines from the default branch of the local checkout, for the review steps: read from git objects (`origin/HEAD`, else `origin/<[fix] base_branch>`, else the local `<base_branch>`), never from the working tree or the PR; tracked files only, `.wshm/` excluded. Done even when nothing is found. No AI. | `files` (default `["CLAUDE.md", "REVIEW.md"]`), `lines` around each hunk (20), `max_bytes` of code (30000) |
| `review` | The inline review. On a push, unchanged files are not sent again (`[pr] reuse_review_answers`) and a comment already on the PR is not posted again; a `/wshm review` starts over. With `mode = "collect"` the findings are kept for `verify` instead of being posted, and the step's AI calls (one per file) stay within its `max_ai_calls` and the run's budget: files over the limit are not reviewed (said in the summary). | `mode` (`post` default, `collect`) |
| `security` | A separate security review: a pattern scan of the added lines for committed secrets (no AI), then an AI pass on secrets, injections and permissions. Findings go to `verify`. | `ai` (true), `secrets` (true) |
| `verify` | `voters` AI calls vote on every finding of the run; a finding is confirmed with `min_votes` votes (default: a majority of `voters`). When fewer voters than `min_votes` fit in the budget or answer, nothing is confirmed or posted and the reason is recorded (`status_check` then stays pending). Nits beyond `max_nits` are dropped. The confirmed findings are posted as one review (apply mode and `review_post_comments`), each finding once per PR (keyed by path, category, wording and the text of the targeted line; claimed in the DB before posting), and stored for the Review page. | `voters` (3, 1-5) or `models` (one voter per name of `[ai.models]`), `min_votes`, `max_nits` (3), `post` (true) |
| `check` | One requirement in plain words, `prompt`, that the change must respect. Each model of `models` reads the PR text and the diff and answers pass or fail; the check passes with `min_votes` passes (default: a majority). See [Checks by several models](#checks-by-several-models). | `prompt` (required), `models` (names of `[ai.models]`; default: the `[ai]` model), `min_votes`, `paths` (only the matching files of the diff), `blocking` (true) |
| `risk` | Classifies the change: `high` when a path matches `high_paths`, it changes more than `large_lines` lines, or an important security finding was made; `low` when every path matches `low_paths`; `medium` otherwise. A renamed or copied file counts under both its old and its new path. Read by `when.risk` and `approval`. No AI. | `high_paths` (workflows, CI, Dockerfiles, migrations, auth, security, `*.pem`), `low_paths` (`*.md`, `docs/**`, `*.txt`, `*.rst`, `LICENSE*`), `large_lines` (1000), `security_high` (true) |
| `approval` | Human approvals required per tier (default `low = 0`, `medium = 1`, `high = 2`), at least one when a path matches `always_human` or the author is not in `trusted_authors` (when set). Counts only approvals on the head commit by reviewers with write access (GitHub `author_association` OWNER, MEMBER or COLLABORATOR; Gitea / Forgejo `official` reviews; GitLab Developer or above); bots and the author never count. wshm itself only posts comment reviews, never approvals. Optionally keeps `label` on the PR while approvals are missing (apply mode). | `low`, `medium`, `high`, `always_human` (workflows, `CODEOWNERS`), `trusted_authors`, `label` |
| `status_check` | Always sets a commit status `context` on the PR head the review saw, so a required check is never left missing: `pending` while the review of that commit is not complete (review, verify or security skipped or failed, round cap, findings not verified, or part of the change not shown to the model: a diff longer than a prompt, a file left out by the AI budget or whose review failed; the step summaries say which), `failure` while important findings stay open (the verified ones when `verify` ran, else the last complete review of the same commit), `pending` while required approvals are missing or could not be counted (`approvals = true`), `success` otherwise. Use `after` (not `needs`) so it runs whatever the review steps did. Make it a required check in the branch protection to block the merge. Apply mode only; not set on forges without commit statuses or on items flagged as possible prompt injection. | `context` (`wshm/review`), `approvals` (true) |

Severity: a finding on a line the PR did not add is `Pre-existing` (not held
against the author and never blocking); on an added line, `error` / `warning`
are `Important` and the rest `Nit`.

Forge support: commit statuses on GitHub, GitLab, Gitea and Forgejo (not Azure
DevOps yet); approval counting on GitHub, Gitea and Forgejo, and on GitLab
only when the project removes all approvals when commits are added (GitLab
approvals name no commit; approvers need Developer or above). Elsewhere on
GitLab approvals are not counted, so `status_check` stays `pending` whenever
the tier requires an approval: enable that setting, set the tiers to 0 or
`approvals = false` there. A new
commit re-runs the review on `pull_request.synchronize`; a submitted or
dismissed review re-runs the approval and status steps.

#### Checks by several models

Name the models once, then use them in `check` and `verify` steps:

```toml
[ai.models.claude]
provider = "claude-cli"           # Claude Code

[ai.models.codex]
provider = "codex-cli"            # Codex

[ai.models.antigravity]
provider = "antigravity-cli"      # Antigravity (agy)

[ai.models.local]
provider = "ollama"               # on this machine
model = "qwen3-coder"

[ai.models.llama]
provider = "custom"               # any OpenAI-compatible server, like llama-server
model = "local"
base_url = "http://localhost:8080/v1/chat/completions"
timeout_secs = 600                # default: [ai] timeout_secs, CLIs 300
# max_tokens = 8000               # default: as [ai] max_tokens

[[pipelines.steps]]
id = "migrations"
uses = "check"
after = ["review"]
on_failure = "continue"
when = { paths = ["migrations/**"] }
with = { prompt = "Every migration can be rolled back without data loss.", models = ["claude", "codex", "local"], min_votes = 2, paths = ["migrations/**"] }

[[pipelines.steps]]
id = "status"
uses = "status_check"
after = ["migrations"]
```

- `models = ["*"]` asks every model of `[ai.models]`.
- `provider` takes the values of `[ai] provider`, plus the three CLIs. A CLI
  must be installed and logged in for the user that runs wshm. It runs in an
  empty directory with its tools turned off, and does not get the forge token.
- Each model costs one AI call per run. The calls run at the same time.
- A model that fails, times out or does not fit in `max_ai_calls` is a missing
  vote, never a pass. When the missing votes could change the result, the check
  has no result.
- `status_check` is `failure` when a blocking check failed, and `pending` when
  one has no result. Put it `after` the checks. A check whose `when` excludes
  the PR holds nothing back.
- When a check fails, the reason of each model is posted in one comment, which
  is updated when the check passes. Same rule as the review comments: apply mode
  and `review_post_comments`. Not on Azure DevOps.
- Models read the first 30,000 bytes of the diff. A pass on a longer diff has no
  result; use `paths` or several checks.
- The prompt comes from your wshm config only, never from the PR. A check reads
  the diff; it runs no command. Tests on several systems stay in your CI, see
  `[queue] required_checks`.

A custom template mixing the review steps:

```toml
[[pipelines]]
name = "strict"
parallel = true
max_ai_calls = 20

[[pipelines.steps]]
id = "sync"
uses = "sync"
when = { item = "pr" }

[[pipelines.steps]]
id = "context"
uses = "context"
needs = ["sync"]
with = { files = ["CLAUDE.md", "REVIEW.md", "docs/ARCHITECTURE.md"], lines = 30 }

[[pipelines.steps]]
id = "review"
uses = "review"
needs = ["context"]
max_rounds = 3
with = { mode = "collect" }

[[pipelines.steps]]
id = "security"
uses = "security"
needs = ["context"]
on_failure = "continue"

[[pipelines.steps]]
id = "verify"
uses = "verify"
needs = ["review"]
max_ai_calls = 5
with = { voters = 5, min_votes = 3, max_nits = 0 }

[[pipelines.steps]]
id = "risk"
uses = "risk"
needs = ["sync"]
with = { high_paths = ["src/billing/**", ".github/**"], large_lines = 600 }

[[pipelines.steps]]
id = "approval"
uses = "approval"
needs = ["risk"]
with = { medium = 1, high = 2, always_human = ["migrations/**"], trusted_authors = ["alice", "bob"], label = "needs-human-review" }

[[pipelines.steps]]
id = "status"
uses = "status_check"
after = ["verify", "approval"]
with = { context = "wshm/review" }
```

### Nightly review

`[pipeline_nightly]` reviews existing code of the default branch outside any
PR, a few files per night, to find old bugs. Off by default.

```toml
[pipeline_nightly]
enabled = true
hour_utc = 3                  # earliest UTC hour; runs once a day, on one pod
paths = ["src/**"]            # tracked files of the default branch matching these globs
exclude = ["src/generated/**"]
max_files = 5                 # one AI call per file; the next night goes on from there
create_issue = false          # apply mode: open one issue listing the findings
```

The scheduler starts it after its sync cycle (so it needs `collect_issues` or
`collect_prs`). Files are read from git objects of the default branch (as for
`context`), never the working tree. Files over 60 KB or 2000 lines, lock files and binaries are
skipped, as are files whose content looks like a prompt injection attempt.
Each night is recorded as a run of item kind `repo`, number 0, template
`nightly`, visible in `GET /api/v1/repos/{slug}/runs` without filter.
`pipeline_nightly` can also be set in the DB override.

DB override (multi-pod, shared by every pod): `PUT /api/v1/repos/{slug}/pipelines`
(admin) with a JSON object holding any of `pipelines`, `pipeline_routes`,
`pipeline_runs`, `pipeline_nightly`; each replaces the TOML value
(`pipeline_runs` and `pipeline_nightly` are merged key by key). `null` drops the override. The PUT rejects an invalid override; one
that became invalid later (for instance after an upgrade) only loses its
invalid sections at run time (`override_error`). `GET` on the same path returns
the effective, TOML and override values, the errors and warnings, and the
built-in templates.

Runs: `GET /api/v1/repos/{slug}/runs?item=N` (optionally `&kind=issue|pr`,
`&limit=50`) returns the runs, newest first: template, trigger, PR head sha,
status, and per step the status (done / skipped / failed), reason, timings,
AI calls, summary and findings count.

## AI providers and models

wshm knows about 40 providers. `wshm models --providers` lists them and says
which ones have a key. The list is a TOML file of the same format as your
config: https://github.com/wshm-dev/wshm/blob/main/src/ai/providers.toml

```bash
wshm models --providers            # providers, and whether their key is set
wshm models                        # models of the provider of your config
wshm models --provider groq --json
```

Listing models is free. Lists are kept in memory for one hour
(`[ai] model_list_cache_mins`).

### Choose a model

```toml
[ai]
provider = "openrouter"
model = "anthropic/claude-sonnet-*"

[triage]
model = "openai/gpt-oss-120b"      # one task only

[pr]
model = "..."                      # PR analysis
review_model = "..."               # inline review

[fix]
model = "claude-opus-*"            # auto-fix, run by the tool of [fix]
```

- A name without `*` is used as is.
- `*` stands for a version: `claude-sonnet-*` is the newest Claude Sonnet of the
  provider's list. The release date decides, then the version number. When no
  version fits, `*` stands for any text. Deprecated models are left out.
- `[ai] pattern_excludes` is the list of the words a pattern leaves out
  (`preview`, `beta`, `embed`...), unless the pattern has the word too
  (`gemini-*-pro-preview`). Your list replaces the built-in one.
- Without `model`, the `default_model` of the provider is used.
- The model found is saved in the database, shared by every pod, and looked up
  again every `[ai] model_refresh_hours` (24). A change is written in the log.
  When the list does not answer, the last model found stays in use.
- As often, the daemon checks that the configured models are still in the list.
  If one is gone, it writes a warning with possible replacements. It makes no
  paid call and never stops the start of wshm.

### Change or add a provider

Only write the fields that differ:

```toml
[ai.providers.openai]
max_tokens = 32000                 # output cap of one answer, thinking included

[ai.providers.acme]                # a new one, then: provider = "acme"
base_url = "https://llm.acme.example/v1"
key_env = ["WSHM_AI_ACME_KEY"]
default_model = "acme-large-*"
```

In the daemon, a new address also has to be accepted in `global.toml` before it
receives a key: see [API keys](#api-keys).

| Field | Meaning |
|-------|---------|
| `api` | Format of the requests: `openai` (default), `anthropic`, `google` or `azure` |
| `base_url` | Base address; the endpoint path is added |
| `models_url` | Model list: a path under `base_url` or a full address. `""`: no list |
| `key_env` | Names of the API key; the first one set is used (see [API keys](#api-keys)) |
| `key_optional` | The provider also answers without a key |
| `key_url` | Page where the key is created, shown by `wshm login` |
| `default_model` | Name or pattern used without `model` |
| `model_aliases` | Names that always mean the newest version (`sonnet`), offered when there is no list |
| `headers` | Extra HTTP headers, `{ "X-Team" = "infra" }` |
| `max_tokens`, `max_tokens_param` | Output cap, and its name in the request (`max_completion_tokens` for some) |
| `temperature` | Only sent when set: many models refuse it |
| `timeout_secs` | Longest wait for one answer |
| `api_version` | `api-version` of Azure |

`[ai] base_url` still works. A full endpoint address is used as is; an address
that ends with a version, like `/v1`, is completed.

Azure OpenAI needs `base_url = "https://<resource>.openai.azure.com"` (or
`AZURE_OPENAI_ENDPOINT`) and the name of your deployment as `model`.

### API keys

A key comes from the secret store (`POST /api/v1/secrets`, same name in lower
case: `groq_api_key`), or from the environment variable. `wshm login --ai` saves
it in `.wshm/credentials`. Keys are never logged or returned by the API.

A provider with a key must use `https`, except on this machine or a private
network. A redirect to another host is not followed.

A repository config can change `base_url`, in `[ai]` or `[ai.providers.*]`. In
the daemon, a key only goes to:

- the hosts of its provider;
- the addresses written in `[ai]` of `~/.wshm/global.toml`, and
  `AZURE_OPENAI_ENDPOINT`;
- this machine;
- the hosts of `allowed_hosts`, in `~/.wshm/global.toml` only:

```toml
[ai]
allowed_hosts = ["llm.acme.example"]
```

Any other host is refused before a request is sent, also on a private network.
The error gives the line to add; restart the daemon after the change. A server
that needs no key is not concerned. `allowed_hosts` in a repository config is
ignored, with a warning in the log.

The CLI only writes a warning when a known key goes to another public host. Set
`allowed_hosts`, even to `[]`, to apply the rule of the daemon there too.

A repository config cannot name any secret as an AI key. `key_env` takes:

- a name of the built-in list, such as `GROQ_API_KEY`;
- a name that starts with `WSHM_AI_`: use it for the providers you add;
- a name declared in `~/.wshm/global.toml`:

```toml
[ai.providers.acme]
key_env = ["ACME_API_KEY"]
```

Any other name is refused, and nothing is sent. The same rule applies to the
secret store.

### Settings shared by every pod

Settings → AI providers (admin) shows the provider and the model in use, and
changes them for all the repos or for one: provider, key, model from the live
list, one model per task if needed, and a test. The choice is saved in the
database and replaces the TOML from the next task on; "Back to the config file"
forgets it. A choice for all the repos covers the repos that exist at that time:
a repo added later starts from its TOML. Keys go to the encrypted secret store,
which needs `WSHM_MASTER_KEY`.

The same through the API: `PUT /api/v1/ai/config` (admin). `null` goes back to the
TOML. `?repo=owner/name` limits it to one repo.

```json
{"provider": "openrouter", "model": "z-ai/glm-*", "tasks": {"review": "anthropic/claude-opus-*"}}
```

Tasks: `triage`, `analysis`, `review`, `fix`. Another provider ignores `model`,
`base_url` and `max_tokens` of the TOML, which were written for the first one.

| Route | |
|-------|-|
| `GET /api/v1/ai/providers` | Providers; `has_key` says if there is a key |
| `GET /api/v1/ai/providers/{id}/models` | Models of a provider; `?refresh=true` reads the list again (admin) |
| `GET /api/v1/ai/providers/{id}/resolve?model=...` | The model a name or a pattern stands for now, and the pattern that follows its versions |
| `POST /api/v1/ai/providers/{id}/test` | One tiny paid call, body `{"model": "..."}` or `{}` (admin) |
| `GET /api/v1/ai/config` | Per repo: `override`, `toml`, and `effective` for each task with its warning and replacements |
| `PUT /api/v1/ai/config` | See above (admin) |

## Environment Variables

| Variable | Description |
|----------|-------------|
| `GITHUB_TOKEN` | GitHub personal access token |
| `ANTHROPIC_API_KEY` | Anthropic API key |
| `OPENAI_API_KEY`, `GROQ_API_KEY`... | Key of another provider, see `wshm models --providers` |
| `WSHM_LICENSE_KEY` | License key (alternative to vault/config) |
| `WSHM_TOKEN` | Alternative to GITHUB_TOKEN |
| `WSHM_MASTER_KEY` | Turns on the encrypted secret store (Settings → Secrets), kept in `~/.wshm/secrets.db`. 64 hex characters, from `openssl rand -hex 32`. Keep it: without it the secrets cannot be read |
| `WSHM_RAG_ENABLED` | Override `[ai.rag] enabled` (true/false) |
| `WSHM_RAG_TOP_K` | Override `[ai.rag] top_k` |
| `WSHM_RAG_MAX_TERMS` | Override `[ai.rag] max_terms` |
| `WSHM_RAG_MAX_CHARS` | Override `[ai.rag] max_chars` |
| `VAULT_TOKEN` | HashiCorp Vault token |
| `VAULT_ROLE_ID` | HashiCorp AppRole role ID |
| `VAULT_SECRET_ID` | HashiCorp AppRole secret ID |
| `AWS_ACCESS_KEY_ID` | AWS credentials |
| `AWS_SECRET_ACCESS_KEY` | AWS credentials |
| `AZURE_CLIENT_ID` | Azure service principal |
| `AZURE_CLIENT_SECRET` | Azure service principal |
| `AZURE_TENANT_ID` | Azure tenant |
| `GOOGLE_APPLICATION_CREDENTIALS` | GCP service account JSON path |

## Global Config (Multi-Repo)

For managing multiple repos with the daemon, use `~/.wshm/global.toml`:

```toml
[daemon]
bind = "127.0.0.1:3000"
webhook_secret = "your-secret"
apply = false
poll = true
poll_interval = 30
stop_timeout_secs = 10            # on SIGTERM / Ctrl+C, time left to the events in progress

[retry]                         # calls to the forge and the AI; the first three are also in Settings
max_attempts = 3
initial_backoff_ms = 500        # doubles at each attempt
max_backoff_ms = 5000
max_rate_limit_wait_secs = 60   # a rate limit that asks for more (Retry-After, reset time) is an
                                # error at once: the next sync tries again

[ai]                              # defaults of every repo, same keys as in the repo config
provider = "openrouter"
# allowed_hosts = ["llm.acme.example"]  # other hosts that may receive an API key

[[repos]]
slug = "owner/repo-1"
path = "/home/user/repos/repo-1"
enabled = true

[[repos]]
slug = "owner/repo-2"
path = "/home/user/repos/repo-2"
enabled = true
apply = true    # override per-repo
```

The daemon stops as soon as its events are done. `docker stop` kills it after
10 seconds and Kubernetes after 30: when you raise `stop_timeout_secs`, raise
`docker stop -t` (`stop_grace_period` in Compose) or
`terminationGracePeriodSeconds` above it too.

## Config Precedence

1. CLI flags (`--apply`, `--offline`, `--repo`)
2. Environment variables
3. Settings saved in the database (dashboard, API)
4. `.wshm/config.toml` (per-repo)
5. `~/.wshm/global.toml` (`[ai]` is the default of every repo)
6. Built-in defaults

## Updates

In `~/.wshm/global.toml`:

```toml
[update]
enabled = false                 # let the daemon look for new versions of wshm
interval_hours = 6
auto_apply = false              # also install them; otherwise they are only logged
# repo = "owner/name"           # releases of another GitHub repo (default: wshm-dev/wshm)
```

The `[update]` of a watched repo's `.wshm/config.toml` is ignored. `wshm update`
uses `repo` too. After installing a version, the daemon restarts by itself
under systemd; elsewhere, restart it. In a container or with Homebrew, wshm
does not replace its binary: it tells you to pull the new image or to run
`brew upgrade wshm`.
