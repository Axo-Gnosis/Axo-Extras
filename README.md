# Axo-Extras

Optional capabilities for [axo](https://git.ryot.foo/toph/axo) hosts, kept out of axo's core. These are features worth having that not every host wants, or wants done this way. Each crate is built only on axo's public API, to axo's engineering standards, and assumes nothing about its host ([Axome](https://github.com/tophc7/Axome) is one consumer). A host embeds only the crates it wants.

| Crate | What it adds |
|---|---|
| `axo-memory` | Long-term memory: linked Markdown notes in banks, hybrid keyword and vector search (bundled BGE-small embedder), a `memory://` scheme and `memory_search` tool, and capture of durable facts from sessions by a writer agent. AGPL-3.0-or-later ([README](crates/axo-memory/README.md)) |
| `axo-models` | Pinned local model files: verified download onto disk and a typed state (missing, downloading, ready, failed) |
| `axo-predict` | Local predictive text for prompt editors: word completion from a personal n-gram engine, plus next-word suggestion with an optional on-device language model ([README](crates/axo-predict/README.md)) |

## Licences

Every crate is MIT except `axo-memory`, which is AGPL-3.0-or-later because it ports [Basic Memory](https://github.com/basicmachines-co/basic-memory) (see its `NOTICE`).

## Subscription providers

axo speaks wire protocols; these crates sign in to a subscription and plug into axo's provider seam (`Provider::login`, `Provider::transport`, `Provider::list_models`, `Provider::usage`, `compat.toolNamePrefix`).

| Crate | Provider id | What it adds |
|---|---|---|
| `axo-codex` | `openai-codex` | ChatGPT OAuth (browser + loopback on `127.0.0.1:1455`), the account's Codex model list priced from the catalog's `openai` rows (a fixed offline floor until the first listing), usage limits (`wham/usage`: plan, 5-hour and weekly windows, per-model meters, spend cap; `x-codex-*` headers on every response), and the Codex exchange over axo's OpenAI Responses adapter |
| `axo-anthropic-auth` | `anthropic-auth` | claude.ai OAuth (pasted code), the account's Claude models (`/v1/models`, described by the catalog's first-party rows without API pricing; every first-party row while logged out), usage limits (`/api/oauth/usage` and `/api/oauth/profile`: plan, email, 5-hour, weekly and per-model weekly windows, extra usage; `anthropic-ratelimit-unified-*` headers on every response), and the subscription exchange over axo's Anthropic Messages adapter |
| `axo-antigravity` | `google-antigravity` | Browser OAuth with PKCE and loopback, the account's curated chat model catalog, account quota from Cloud Code's `retrieveUserQuotaSummary`, and direct Cloud Code streaming over axo's Google adapter. OAuth only; no API-key fallback. |

## Registering

```rust
models.register("axo-extras", axo_codex::provider(http.clone()))?;
models.register("axo-extras", axo_anthropic_auth::provider()?)?;
```

Credentials live in the `registered/axo-extras/<id>` slots of the host's credential store; axo lists and caches each provider's models per slot.

Usage limits are read through axo: `Models::usage(id)` returns what is known without a request, `Models::refresh_usage(id)` asks the account at most once every five minutes, and `Models::subscribe_usage()` signals changes.

### Antigravity registration

The host supplies an AGY-enabled Google desktop OAuth registration that accepts `http://127.0.0.1:51121/oauth-callback`, its registered scopes, and any required installed-client secret. It also configures the public Antigravity CLI build version and positive changelist. The crate ships neither OAuth credentials nor a default CLI build, and does not use an API key, native client, or native credential file:

```rust
let client = axo_antigravity::DesktopOAuthClient::new(client_id, client_secret, scopes)?;
let identity = axo_antigravity::CliClientIdentity::new(cli_version, cli_changelist)?;
models.register("axo-extras", axo_antigravity::provider(client, identity)?)?;
```

`cli_version` is a `String` of at most 64 ASCII bytes, starting with a digit and containing only letters, digits, `.`, `-`, `+`, or `_`; `cli_changelist` is a positive `u64`. The CLI User-Agent identifies the actual runtime target (Linux, macOS, or Windows on x86-64 or ARM64). It is sent to the fixed Cloud Code origin for discovery, onboarding and polling, model listing, usage refresh, and inference, not to Google's OAuth endpoints.

Sign in through the browser. If the callback does not complete, the masked prompt accepts the entire matching callback URL, not a bare code. If port 51121 is occupied, login fails before opening the browser. If discovery shows an already provisioned account or returns a project, no onboarding is needed. Otherwise, the provider onboards only an explicitly eligible default tier, once. If the completed operation supplies no project, discovery runs once more. A missing, null or empty protobuf project ID means no project. A successful account can have no project: the credential then stores no `projectId`, and model listing, usage refresh, and streaming omit the `project` member, matching the native client's request encoding. Entitlement, validation and operation failures still stop login. Malformed discovery and onboarding responses report only known field shapes, never payload values. An OAuth grant that Google rejects on refresh requires login again. The slot for this registration is `registered/axo-extras/google-antigravity`. No models are listed before sign-in, and the cache retains the last good roster if listing fails.

The catalog follows the account's native agent menu (`agentModelSorts`), not the full model roster. Disabled and internal rows and image-generation models are excluded. Antigravity also lists some specialized routes without internal flags: the chat adapter excludes `tab_*`, `gemini-pro-orchestrator` and its dash variants, and `gemini-flash-worker-agy` and its dash variants. A chat model can still be listed if the native client also uses it for tasks like commands or search. Being listed is not proof of entitlement or available quota; Cloud Code decides at request time.

Usage refresh calls Cloud Code's `retrieveUserQuotaSummary` with the same OAuth credential and optional project as model listing. It deduplicates native quota buckets by ID, skips disabled buckets, and shows a group scope only when one group owns the bucket. It reports valid fractions as usage (`1 - remainingFraction`) and exact unit balances as remaining amounts, not percentages. Reset instants and window lengths come only from valid native values; no plan, spend, cap, or entitlement is inferred. If Cloud Code returns HTTP 404 or 501, or a valid summary has no buckets, usage falls back to quota reported on individual `fetchAvailableModels` rows. An all-disabled summary does not fall back, nor does an auth, network, or malformed-response error. Inference responses do not update these meters; axo timestamps and caches successful usage refreshes and retains the previous snapshot on a failed refresh.

Each usable native `groupedModels` family appears once under the group ID. A variant must have an actual roster row at `<groupId>-<thinkingSuffix>` and be included by the agent menu, directly or through the group ID. The machine suffix gives its reasoning effort, falling back to the row's native thinking level; display names and `defaultThinkingSuffix` do not determine routing. The reasoning picker sends the exact SKU for the selected effort. `Off` is available for a family only when it has an eligible Off variant, which receives Google's normal zero thinking budget. Otherwise axo clamps Off to the lowest supported effort. Standalone models keep the Google adapter's normal Off behavior. A family advertises the smallest context and output limits of its included variants, and image input only if every included variant supports it.

Missing or null group metadata leaves only curated standalone rows; the adapter never infers families from names. Missing or invalid top-level `agentModelSorts` fails the listing rather than exposing the uncurated roster; an explicitly empty menu is valid.

`axo_antigravity::encode_request` builds the Cloud Code envelope from the Google adapter request and a caller-supplied correlation ID without sending it or reading authentication headers. It uses the normalized reasoning selection from the request context, not the rewritten body, to choose the SKU. An ordinary model without provider options uses its own ID and output limit; an invalid saved wire profile requires a model refresh. The encoder derives a stable Cloud Code session ID from axo's session ID when supplied, and otherwise omits it. Offline tests exercise the shared Cloud Code request headers, optional project resolution and persistence, catalog routing and reload, wrapped SSE and parallel tool replay. Live inference, including server acceptance of projectless requests, is not covered by these tests. The encoder preserves tool-schema unions as `anyOf`; whether Cloud Code accepts those declarations is unverified. Image generation and automatic long-generation continuation are not supported.

## Versioning

`axo`, `axo-agent` and `axo-ai` are pinned by one git rev in `Cargo.toml`. It must equal the host's axo rev, or Cargo builds two copies of each and `Provider`, `Scheme` and `Tool` do not type-check. Bump both together. Crates without an axo dependency (`axo-models`, `axo-predict`) are exempt from this rule.

`axo-memory` depends on `rusqlite` with bundled SQLite; its version must equal the host's, because two bundled SQLite copies do not link.

`candle-core` is temporarily patched to a fork carrying an unreleased fix (see `[patch.crates-io]` in `Cargo.toml`). Patches do not propagate to dependents: a host that uses `axo-predict` or `axo-memory` must carry the same `[patch.crates-io]` line.

To develop against a local axo checkout, add an untracked `.cargo/config.toml`:

```toml
[patch."https://git.ryot.foo/toph/axo.git"]
axo = { path = "../axo/crates/axo" }
axo-agent = { path = "../axo/crates/axo-agent" }
axo-ai = { path = "../axo/crates/axo-ai" }
```

## Checks

```sh
nix develop -c cargo nextest run --workspace   # fast parallel runner (or `cargo test --workspace`)
nix develop -c cargo check --workspace --all-targets
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix develop -c cargo fmt --check
cargo run -p axo-codex --example login -- --dir <dir> openai-codex            # login, then print usage
cargo run -p axo-codex --example login -- --dir <dir> anthropic-auth --usage   # usage only
```
