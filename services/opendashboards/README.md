# OpenDashboards container

Packages the independent MIT-licensed [junr03/opendashboards fork](https://github.com/junr03/opendashboards)
at `695569c8c295af4294e024e978fb949ac1c332ad`, pinned by archive checksum and frozen
pnpm lockfile. Node and PostgreSQL images are digest-pinned. Inference orchestration,
dashboard generation/repair, QuickJS execution, dashboard versions, chat history,
password login and signed sessions are supplied by the fork. No Thesys key or
OpenUI Cloud/Gateway service is required.

This package retains the existing operator-mounted private destination rules,
state-file initialization and legacy encrypted credential reader. It uses the
existing `self-hosted-admin` identity and encryption key, preserving ownership and
saved connection credentials. New credentials use the fork's native AES-GCM format;
old records are read without rewriting them. Reverting to the older image cannot
read newly written credentials or locally generated dashboards/history.

## Runtime contract

- Port: 3000, HTTP behind an HTTPS reverse proxy; no host publication needed.
- `APP_ORIGIN`: exact external HTTPS origin, without a trailing slash or path.
- `LLM_BASE_URL` and `LLM_MODEL`: required, operator-owned OpenAI-compatible endpoint
  and actual model ID. Optional `LLM_DASHBOARD_MODEL` selects another model on that
  endpoint. Optional `LLM_API_KEY_FILE` loads a token from a read-only secret mount.
  `LLM_WAIT_FOR_MODELS=true` waits for the selected model IDs in `/v1/models`
  before migrating and starting. The app waits for PostgreSQL itself.
- `/data`: persistent credential state, read-only for the application. Run the
  same image with `init` and a writable mount before starting PostgreSQL.
  Init creates random 256-bit `database-password`, `admin-password`, `encryption-key`
  and `session-secret` files with mode 0600. Existing files are never overwritten;
  an upgrade adds only the missing session signing key. Run as UID 1000, GID 100.
- PostgreSQL 17 at `opendashboards-db:5432` (override `DATABASE_HOST`), database and
  user `opendashboards`. Mount `database-password` as `POSTGRES_PASSWORD_FILE`.
  This database stores application state, separately from analytics/transactions.
- `OPENDASHBOARDS_PRIVATE_DESTINATIONS_FILE`: optional operator JSON rules file.
  It is validated once at startup using the fork's destination policy. Missing or
  invalid configured files fail closed. No file means the typed settings apply.
- Sign in at `/login` using the existing `admin-password` (no username field).
  Passwords are never printed by the image. Login issues a 12-hour HttpOnly,
  SameSite=Strict, Secure session cookie. This remains a single-operator service.

The entrypoint waits for PostgreSQL, then applies additive migrations before starting. Use Docker's init
process. A read-only filesystem needs tmpfs at `/tmp` and `/app/.next/cache`.
Init needs no network. The app connects only to its PostgreSQL, configured model
endpoint and selected data sources; product telemetry is off by default.

Back up PostgreSQL and `/data`, keeping an additional separate backup of the
credential encryption key. Changing the database password file alone does not
update an initialized database role. Changing `session-secret` signs out sessions.
Old Cloud dashboards and messages require explicit archive/import as described in
the fork's `docs/self-hosting.md`; no automatic Cloud fallback remains.

## Validation

```sh
docker build -t opendashboards:test services/opendashboards
bash scripts/smoke-opendashboards.sh opendashboards:test
docker build --target build -t opendashboards:source-tests services/opendashboards
bash scripts/smoke-opendashboards-private-source.sh opendashboards:source-tests
```

The build tests native/legacy encrypted credentials and operator policy loading,
then performs a production Next.js build. The smoke test uses disposable PostgreSQL,
checks init retention, native login/session rejection, workspace pages, eight versioned
migrations, restart retention, invalid policy and absent inference configuration.
The TLS fixture exercises private source queries without production data.
The fork's own browser suite covers generation, edits, local history and filters
with a model stand-in. Actual model quality/capacity needs separate validation.

## Local inference container

`ollama/Dockerfile` adds a startup wrapper to the digest-pinned official Ollama
image. Ollama has no built-in environment setting to pull models at startup;
the wrapper uses its own CLI to serve, wait, and provision missing models.
Set `OLLAMA_INITIAL_MODELS` to whitespace-separated model IDs and mount a persistent
volume at `/root/.ollama`. Health becomes ready only after provisioning succeeds.
Cached models are retained. Failed pulls stop the container; termination stops
its server. Model ID, context length, parallelism and endpoint belong in Compose.
The deployment shares `qwen3:8b` between app and Ollama using a YAML anchor.

The inference image publishes in the existing public package with the tag
`opendashboards:ollama-sha-COMMIT`; app tags remain `opendashboards:sha-COMMIT`.
Deploy each by its immutable digest.

```sh
docker build -t opendashboards-ollama:test services/opendashboards/ollama
bash scripts/smoke-opendashboards-ollama.sh opendashboards-ollama:test
```

The inference smoke test uses a CLI fixture to check missing-model downloads,
cached restart, failed downloads and shutdown without fetching real weights.

## Inference performance

Set `LLM_PERFORMANCE_METRICS=true` in deployment Compose to enable the fork's
expandable per-turn Build panel and numeric `inference_call`/`inference_turn`
stdout records. The default is false. No Nix setting, secret, extra container or
DB migration is required. The feature measures actual SDK attempts (including
retries), separates chat and dashboard generation, and excludes prompts, outputs,
SQL, tool arguments, user/data-source identities and credentials from metrics.
Unknown usage and first-token latency for buffered calls remain unavailable.

From a checkout of the matching fork, aggregate a real usage session:

```sh
docker logs --since 30m opendashboards 2>&1 | node scripts/inference-performance-report.mjs
```

The reporter supports `--json`. Effective token throughput includes loading,
queueing and prompt processing. A separate fixed-prompt native Ollama baseline
measures load/prefill/decode durations:

```sh
docker exec -i opendashboards node --input-type=module < scripts/benchmark-ollama.mjs
```

These tools and metric definitions are documented in the fork's self-hosting
guide. Container log retention controls the history; in-app summaries are
transient. The image build runs transport/privacy and report-statistics checks
alongside the existing packaging compatibility and readiness tests.

## Alternate ChatGPT plan backend

`LLM_BACKEND=openai-compatible` retains the current Ollama/vLLM/API-key contract.
`LLM_BACKEND=chatgpt` selects the public Responses API with the operator's ChatGPT
plan credentials. Set `CHATGPT_AUTH_DIR` to a protected writable container path;
the image's init command creates it when configured. Its only writable content is
OAuth runtime state. Auth tokens are never Compose environment values.

The fork's `docs/chatgpt-inference.md` describes the local loopback sign-in helper,
secure credential import, model catalog, explicit account/plan consent, sign-out
and reconnection. Use the exact signed-in account's model slug in `LLM_MODEL` and
optionally `LLM_DASHBOARD_MODEL`. Ollama readiness checks and API-key files apply
only to the OpenAI-compatible backend. ChatGPT setup can start without a connected
account so the operator can inspect connection status and perform import.

The image includes the helper at `scripts/chatgpt-auth.mjs`. ChatGPT mode uses no
local inference endpoint or published port, and there is no silent fallback to
Ollama or another billing path. Keep model provisioning separate from the app's
selected model so switching to ChatGPT cannot ask Ollama to pull an OpenAI model.
The packaging tests exercise both startup modes; source tests cover signed OAuth
identity and the actual SDK tool loop through a local Responses fixture.

## Claude subscription backend

`LLM_BACKEND=claude-code` runs the official Agent SDK’s bundled, unmodified Claude
Code runtime. Set `LLM_MODEL=sonnet` (or an explicit supported model ID) and
`CLAUDE_CONFIG_DIR=/claude`. Mount a separate writable persistent directory at
that path, owned by the app user with mode `0700`. Supply `CLAUDE_CONFIG_DIR` to
the image’s `init` command to initialize it; the normal entrypoint validates it.
No additional inference container, port or Nix service option is required.

Sign in interactively using Claude Code’s own browser flow:

```sh
docker exec -it opendashboards node scripts/claude-auth.mjs login
docker exec opendashboards node scripts/claude-auth.mjs status
```

Select the Claude subscription account. The runtime owns credential storage and
refresh; do not import tokens into OpenDashboards or set API credentials for this
backend. It exposes only the app’s registered tools through in-process MCP,
clears inherited API/provider settings, and does not fall back to API billing.
The source fork’s `docs/claude-inference.md` documents plan eligibility, sign-out,
usage limits, history and native model-round performance measurement semantics.

ChatGPT and Ollama remain alternatives. Both hosted modes skip local model
readiness and start while signed out. Credential directories are separate;
Ollama’s provisioned model remains independent from the selected hosted model.
Packaging smoke tests check native CLI availability, signed-out startup, protected
mounts and authenticated status/settings pages without making paid model calls.

### Model picker

Set `LLM_MODELS` in Compose to a JSON array of additional choices, each with
`id`, `label`, `backend`, and `model` (optional `dashboardModel`). The existing
`LLM_BACKEND`/`LLM_MODEL` pair remains the default. For example:

```yaml
LLM_MODELS: >-
  [{"id":"opus","label":"Claude Opus","backend":"claude-code","model":"opus"},
   {"id":"qwen","label":"Local Qwen","backend":"openai-compatible","model":"qwen3:8b"}]
```

Each configured hosted backend needs its existing protected auth mount and login.
Startup validates the catalog and prepares all enabled auth directories, and loads
`LLM_API_KEY_FILE` whenever an OpenAI-compatible choice is enabled. Optional local
models do not block a hosted default's startup; provision their Ollama models
separately. The picker remembers choices per app in the browser, and each turn
uses its choice for chat and nested dashboard generation.

## Claude tool names

The image includes [opendashboards#10](https://github.com/junr03/opendashboards/pull/10).
Claude can call registered app tools using the short names found in instructions
and saved history or their full MCP names. Both resolve to the same registered
tool; disabled built-ins and unregistered tools remain rejected. The image build
runs the upstream Claude regression tests, including short-name resolution.

## Workspace upgrade

This image adopts [opendashboards#9](https://github.com/junr03/opendashboards/pull/9):
workspace routes and sharing, editor-only Sources with executed query evidence,
and automatic dashboard/access refresh. `/apps` selects the operator's workspace;
connections now live at `/w/<workspace-id>/connections`. The password login still
represents one operator; additional identities require Supabase configuration.

Back up PostgreSQL and its encryption key before deploying. The original six
migration records remain unchanged; `0006_orgs` and `0007_billing` follow them.
Existing apps, connections, dashboards and chats are adopted into the same owner's
workspace. OAuth tokens move into per-member sign-in rows. Reverting across that
migration requires restoring the backup or moving those tokens back explicitly.
Billing remains disabled unless the operator supplies Stripe configuration.

The packaging overlay preserves the fork's optional plan settings while applying
operator-mounted network rules and disabling demo datasets. Build checks include
nested-query provenance and editor/viewer trace permissions. Container smoke checks
exercise workspace app, connection and settings pages in every inference mode.
