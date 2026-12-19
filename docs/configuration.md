# Configuration

## Real model provider

The default provider is **stub**: an offline scripted model with no network access. For a live OpenAI-compatible tool loop, use the desktop app: **Settings > Run** sets the provider, models, base URL, round budget and API key, **Test** makes a real authenticated call and shows the provider's answer, and **Apply** takes effect without a restart. The key is never written to `settings.json`, logs or diagnostics. On Windows it is saved in Windows Credential Manager and comes back after an app restart; elsewhere it is held in the app's memory and must be typed again after the app restarts. Once model settings have been applied in the app, they and the key are re-sent automatically when the host restarts. Settings wins over `.env` while the host runs.

To configure it through the environment instead (CI, compose without the app):

1. Copy `.env.example` to `.env` (gitignored).
2. Set:

```text
PETARD_MODEL_PROVIDER=openai
PETARD_MODEL_API_KEY=sk-...
# optional: PETARD_MODEL_BASE_URL=https://api.openai.com/v1
# optional: PETARD_MODEL=gpt-4o-mini

# xAI (Grok) - same OpenAI-compatible HTTP path; default base https://api.x.ai/v1
# Default model is grok-4.7 with reasoning effort high.
# PETARD_MODEL_PROVIDER=xai
# PETARD_MODEL_API_KEY=...
# PETARD_MODEL=grok-4.7
# PETARD_REASONING_EFFORT=high
# PETARD_MODEL_FAST=grok-4-fast-non-reasoning

# OpenRouter - same path; default base https://openrouter.ai/api/v1
# PETARD_MODEL_PROVIDER=openrouter
# PETARD_MODEL_API_KEY=...   # or OPENROUTER_API_KEY
# PETARD_MODEL=anthropic/claude-opus-4.5

# Gemini - same path; default base https://generativelanguage.googleapis.com/v1beta/openai
# Default model is gemini-4-neon with reasoning effort high. extra-high is sent as xhigh.
# Fast mechanical rounds use gemini-4-hydrogen.
# PETARD_MODEL_PROVIDER=gemini
# GEMINI_API_KEY=...         # or GOOGLE_API_KEY or PETARD_MODEL_API_KEY
# PETARD_MODEL=gemini-4-neon
```

`OPENAI_API_KEY` / `XAI_API_KEY` / `OPENROUTER_API_KEY` / `GEMINI_API_KEY` / `GOOGLE_API_KEY` are also accepted if `PETARD_MODEL_API_KEY` is empty. The variable that matches the selected provider is used first. `PETARD_MODEL_NAME` is an alias for `PETARD_MODEL`. Never commit `.env` or paste keys into the repo.

3. `docker compose up --build`. `/api/host/status` then reports the provider and `provider_ready=true`.

Model turns use the host system playbook (`provider::system_prompt`): inspect live state, prove a fix live when useful, verify, promote with `workspace_write`, then propose with `project`.

## Create projects through the API

Chat and upload projects can also be created through the API. An upload takes `zip_base64`, or a workspace-relative zip path in `source`, such as `uploads/repo.zip`:

```bash
curl -X POST http://127.0.0.1:7410/api/project -H "Content-Type: application/json" \
  -d '{"name":"demo","kind":"upload","source":"uploads/repo.zip"}'
```

A GitHub clone is a human-only action: the desktop app signs it, and an unsigned clone request gets `401`. A private repository is cloned with the GitHub read token set in **Settings > Connection** ([GitHub read token](quickstart.md#github-read-token)). A token given in the request instead must be a fine-grained `github_pat_…` one, or the clone is refused.

## Run the host by hand

Manual host (the compose entrypoint already starts it):

```bash
petard-host --control 127.0.0.1:7400 --bind 127.0.0.1:7420 --workspace /workspace
```
