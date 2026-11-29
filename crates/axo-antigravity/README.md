# axo-antigravity

The `google-antigravity` provider: Google desktop OAuth with PKCE and a loopback callback, the account's curated Cloud Code chat catalog, account quota, and direct Cloud Code streaming over axo's Google adapter. OAuth only; no API-key fallback. The root [README](../../README.md#antigravity-registration) has the host registration example.

## Host contract

- The host supplies an AGY-enabled Google desktop OAuth registration that accepts `http://127.0.0.1:51121/oauth-callback`, its registered scopes, and any required installed-client secret (`DesktopOAuthClient::new`). The crate ships no OAuth credentials.
- The host supplies the public Antigravity CLI build (`CliClientIdentity::new`): a version of at most 64 ASCII bytes, starting with a digit and containing only letters, digits, `.`, `-`, `+` or `_`, and a positive changelist. The resulting User-Agent names the actual runtime target (Linux, macOS or Windows on x86-64 or ARM64) and goes only to the fixed Cloud Code origin (discovery, onboarding and polling, model listing, usage, inference), never to Google's OAuth endpoints.
- The host passes a `reqwest::ClientBuilder` carrying its own client settings (proxy, TLS roots, pool). The crate finalizes it into one dedicated client shared by OAuth and Cloud Code, and always disables redirects and reqwest retries, enables gzip decoding, and applies its own connection deadline. A built client is not accepted, because its redirect policy could not be enforced. Origins and token, account and onboarding deadlines are fixed.
- The credential lives in `registered/<owner>/google-antigravity`. No models are listed before sign-in.

## Login

The login binds `127.0.0.1:51121` before opening the browser; if the port is occupied it fails without opening anything. While the browser callback is pending, a masked prompt accepts the entire matching callback URL (not a bare code). If the host's prompt returns `Error::InputUnavailable` (no interactive input, or end of input), the login keeps waiting on the same callback. Any other prompt error, an invalid paste, a provider denial, or the host dropping the login future ends the attempt and stores nothing.

The token exchange requires a `Bearer` token type (any case), a usable access token and a positive expiry, and on login a renewable grant. Refresh keeps the absolute expiry, rotates the refresh token only when Google returns a new one, and asks for a new login when Google rejects the grant. Token errors never echo token values or upstream text.

## Account discovery and onboarding

If discovery shows an already provisioned account (a current or paid tier) or returns a project, no onboarding runs. Otherwise the provider onboards only a single explicitly eligible default tier, once; a missing or null `isDefault` is not eligibility. If the completed operation supplies no project, discovery runs once more. Omitted, null and empty `allowedTiers`/`ineligibleTiers` mean the same thing; other shapes are malformed. A missing, null or empty protobuf project ID means no project: the credential then stores no `projectId`, and model listing, usage and streaming omit the `project` member, matching the native client's request encoding.

Entitlement, validation and operation failures stop login. Errors carry only fixed reasons from known RPC codes, plus an account-validation link when it is a safe Google HTTPS URL that does not contain the token. Malformed responses report only known field shapes, never payload values.

## Catalog

The catalog follows the account's native agent menu (`agentModelSorts`), not the full roster. Disabled and internal rows and image-generation models are excluded, as are specialized routes Antigravity lists without internal flags: `tab_*`, and `gemini-pro-orchestrator` and `gemini-flash-worker-agy` with their dash variants. Being listed is not proof of entitlement or available quota; Cloud Code decides at request time.

Missing or invalid `agentModelSorts` fails the listing rather than exposing the uncurated roster; an explicitly empty menu is valid. Roster responses are read under an 8 MiB decoded-size cap (separate from small account replies); a malformed, oversized or rejected roster fails the refresh, and axo keeps the last good listing. Listing errors carry the HTTP status, known RPC status and reason codes, or the shapes of unrecognized fields, never the upstream message.

## Routing

Each usable native `groupedModels` family appears once under its group ID. A variant needs an actual roster row at `<groupId>-<thinkingSuffix>` included by the agent menu, directly or through the group ID. The machine suffix gives its reasoning effort, falling back to the row's native thinking level; display names and `defaultThinkingSuffix` do not route. A family advertises the smallest context and output limits of its variants, and image input only if every variant supports it. Missing or null group metadata leaves only curated standalone rows; families are never inferred from names.

The picker chooses a logical effort; the wire setting is the selected SKU's own. `encode_request` picks the SKU from the normalized reasoning selection in the request context, not from the adapter or rewritten body, then writes that SKU's thinking level or budget and caps output at its limit. `Off` exists for a family only when it has an Off variant, which always runs with `thinkingBudget: 0` (an explicit `includeThoughts` is kept); otherwise axo clamps Off to the lowest supported effort. Standalone models keep the Google adapter's normal Off behavior. Because the transport sets the final wire value, the recorded assistant message carries the requested `thinking_level` but no `provider_thinking_level`.

`encode_request` builds the envelope from the Google adapter request and a caller-supplied correlation ID without sending it or reading authentication headers. An ordinary model without provider options uses its own ID and output limit; an invalid saved profile requires a model refresh. A stable Cloud Code session ID is derived from axo's session ID when one is supplied.

Tool declarations move from `parametersJsonSchema` to Cloud Code's `parameters` shape. Supported `anyOf` branches are kept, not collapsed to the first; a two-type array with `null` becomes `nullable: true`; other multi-type arrays, `oneOf`, and other unsupported keywords fail locally with the tool's name instead of being weakened. Successful encoding does not imply Cloud Code accepts the declaration.

## Inference failures

Successful SSE streams through unbuffered. An unsuccessful response reaches axo with its status and retry headers (`x-should-retry`, `retry-after-ms`, `retry-after`), never the provider's body. Only when axo reads the body of an HTTP 400 does the crate read a bounded, time-limited diagnostic; if it names an input-length overflow under axo's overflow rules (`axo_ai::is_overflow_diagnostic`), axo receives a fixed `context_length_exceeded` error. Quota, rate-limit and `RESOURCE_EXHAUSTED` text, unknown, malformed or oversized bodies, and other statuses stay status-only. This covers HTTP rejections, not in-band SSE errors, which axo's Google adapter reduces to safe codes itself.

## Usage

Usage refresh calls `retrieveUserQuotaSummary` with the same credential and optional project as model listing. It deduplicates buckets by ID, skips disabled buckets, shows a group scope only when one group owns a bucket, reports valid fractions as usage (`1 - remainingFraction`) and exact unit balances as remaining amounts. Reset instants and windows come only from valid native values; no plan, spend, cap or entitlement is inferred. A disabled-only summary is a known empty report, and a zero balance is a real zero.

A summary with a non-null `error` fails the refresh, even on HTTP 200 or alongside buckets. Only HTTP 404 or 501, or a valid summary with no buckets, falls back to quota on the `fetchAvailableModels` rows (read through the same bounded roster path, without chat-model filtering). The summary is reprobed on every due refresh rather than cached as unsupported, so a deployment that starts reporting buckets is picked up at once; that costs at most one extra request per refresh on older deployments. axo throttles refreshes to one per five minutes per credential and keeps the previous report on failure.

## Testing

Offline tests cover the Cloud Code request headers, login on test-owned loopback sockets, token parsing, project resolution and persistence, catalog normalization, routing and reload, wrapped SSE and parallel tool replay through axo's Google adapter, rejection signalling, and redirect refusal. They use only synthetic payloads. Live login, quota rendering and inference (including server acceptance of projectless requests and of encoded tool schemas) are not covered. Image generation and automatic long-generation continuation are not supported.
