# Implemented connectors

The runtime advertises 32 node types: Manual Trigger, Webhook, Email Trigger, Schedule, Map / Transform, IF / Condition, Merge, Wait / Delay, JSON Utilities, Error Handler, Sentry, Filter, Sort, HTTP Request, Clairic, Send Email, MCP Client, Data Tables, Context Store, Request Context, Respond to Webhook, Validate Schema, Parse Body, Execute Workflow Trigger, Execute Workflow, Split / Parallel, Join, Split / Batch, Each / Loop, Aggregate, Expressions and Switch / Router. A catalogue entry marked Planned is not executable.

## Cloudflare Email

**Email Trigger** starts a published workflow for an address explicitly routed to it. **Send Email** sends a single plain-text message through the deployment's Workers binding. It can send a threaded reply or a handoff. See [setup and booking example](email.md).

## Sentry

Connect a failed node’s error output through Error Handler to report the safe failure code and run identifiers. Use the [Sentry setup and example](sentry.md) to authorize a project for your workspace.

## AI Agent

Call any model through the deployment's Cloudflare AI Gateway, optionally with approved MCP tools in a bounded loop. Answers can be text or JSON checked against a schema. See [gateway setup, tools and the booking example](ai-agent.md).

## MCP Client

Use a workspace-approved remote MCP connection to list tool schemas or call one selected tool. The connector maintains an HTTP session for the operation, and simulations use a fixture. See [connection setup and examples](mcp-client.md).

## Clairic

Extract named text, number, date, boolean and enum fields from text, images or PDFs in one [Workers AI request](https://developers.cloudflare.com/workers-ai/models/clairic/). In the editor, select the input text and add each field using the type picker. Use the whole input when it is already a string, or select a field such as `/body` on an email object. For relative dates, an optional reference date uses `YYYY-MM-DD`.

Use `/values/<field>` in IF or Switch. An absent or incomplete answer is null, and `/confidence/<field>` contains the model's score when available. Route incomplete results to review using `/truncated` and check the fields the workflow requires. A provider failure, timeout or invalid provider response follows the error output.

For simulations, set `simulationResponse` to an object such as `{"answers":{"guest_count":{"value":80,"confidence":0.95}}}`, with one answer per configured field. Simulations validate the selected input and use the fixture without calling Workers AI. Try the [booking reply](../examples/workflows/32-clairic-booking-reply.json) and [human handoff](../examples/workflows/33-clairic-booking-handoff.json) examples with the default `{}` input.

For live runs on a trusted deployment, enable the `"ai": { "binding": "AI" }` entry in `wrangler.jsonc` and deploy. Use that installation configuration for future deployments. The Worker uses the installation's Workers AI binding and account usage. If the binding is absent, a live run reports `missing_binding` with setup instructions. Workflow validation reports invalid extraction settings at their configuration paths. Only selected text and configured field definitions are sent. For image and PDF inputs, point **Attachments** at an array of [file references](files.md), such as the email trigger's `/attachments`. Text is optional when the file list is nonempty.

## Data Tables and Context Store

Use typed `command` JSON for explicit dataset creation, reads, writes, atomic claims, version checks, TTL and queries. Simulations use isolated snapshots; real runs persist their effects transactionally with checkpoints. See [data semantics](data-storage.md) and [importable examples](../examples/README.md).

## Request Context

Read immutable trigger metadata, original body, selected headers or query fields. Webhook capture is opt-in and excludes consumed credentials. Context survives waits/restarts and stays separate from persistent Context Store values. See [capture configuration](webhooks.md#request-context) and [example 12](../examples/workflows/12-request-context.json).

## Respond to Webhook

Set a JSON/text HTTP response at the selected point in the workflow, then pass input onward for background work. A second response attempt is a workflow error. Manual/simulation runs preview the decision. See [response lifecycle](webhooks.md#respond-to-webhook) and [example 13](../examples/workflows/13-webhook-response.json).

## Webhook

Public or explicitly authenticated JSON delivery, generated/rotatable endpoints, publish/pause activation, bearer/query keys and timestamped HMAC signatures are implemented. Accepted deliveries start independent runs; business-event deduplication belongs in workflow logic. See [webhook setup and API](webhooks.md).

## Validate Schema

Validate required fields, types, ranges, enums and supported formats offline. The result includes `valid`, safe structured errors and the unchanged checked value. IF chooses the next path. See [supported profile and examples](validation.md).

## IF / Condition

Build typed field/operator/value conditions with All/Any matching, existence/empty checks, containment and numeric comparisons. Legacy equality definitions remain supported. See [condition semantics](conditions.md) and [example 14](../examples/workflows/14-structured-conditions.json).

## HTTP Request

HTTP Request supports GET, HEAD, POST, PUT, PATCH and DELETE against public HTTPS destinations by default. Requests run asynchronously from persisted checkpoints. The node emits:

```json
{"status":200,"contentType":"application/json","body":{"items":[]}}
```

Configure `url`, optional `method` (GET by default), `query` (JSON object), `headers` (JSON object), `body` (JSON value for write methods), and `responseType` (`json` or `text`). The editor accepts JSON text for object fields. Query and body values can reference incoming data with an object containing exactly one `$input` JSON Pointer:

```json
{
  "query": {"search": {"$input": "/search"}},
  "body": {"customer": {"$input": "/customer"}}
}
```

Pointers refer to the node's incoming payload. A single parent passes its output directly; multiple active parents produce an object keyed by parent node ID. Put a Map / Transform node before HTTP to prepare fields and after HTTP to extract `/body` when needed.

In the HTTP Request node’s **Input** tab, add, edit, or remove rows in **Query parameters** and **Custom headers**. A query row can use a fixed value or select an incoming field. For a credential header, choose **Workspace secret** and enter its alias and optional scheme. Imported workflow objects and legacy JSON strings both open in the list editor.

With `authentication` set to `none`, custom headers can include `Authorization` with any scheme, or an `Api-Key` or `X-Api-Key` header. Literal strings are saved in the workflow and included in exports. Use a workspace secret for a real credential.

Header names are case-insensitive. The runtime manages transport/proxy headers and `Idempotency-Key`. Header names and values are checked for injection. A JSON body gets Content-Type automatically unless you set it explicitly.

### Workspace secrets

Open **Connections → Secrets** to create an alias and enter its allowed HTTPS origin, such as `https://api.example.com`. The origin includes the port if it is nonstandard. Use an origin you trust with the credential. The vault supports rotation and deletion. Existing references pick up a replacement value on the next dispatch.

Use a credential expression in a custom header. The value may be the expression alone or a single authentication scheme followed by the expression.

```json
{"authentication":"none","headers":{"Authorization":"Bearer {{ secrets.service_token }}","X-Api-Key":"{{ secrets.service_key }}"}}
```

For Basic authentication, reference the password directly. A custom `Authorization` header conflicts with Basic authentication.

```json
{"authentication":"basic","username":"api-user","passwordSecret":"{{ secrets.service_password }}"}
```

The HTTP host resolves these references after persisting dispatch. It only sends them to the configured origin and never follows redirects. Workflow definitions, exports, expressions that process workflow data, simulations and run checkpoints have no access to the stored values. Successful responses redact known echoed credentials and Basic authorization encodings. An upstream can still disclose a credential it transforms, so only authorize trusted services. Simulations use fixtures and never resolve vault credentials.

### Installation-managed HTTP aliases

Existing `HTTP_SECRETS` aliases continue to work. Use `{"$secret":"service_bearer"}` as a custom header value, or `"passwordSecret":"service_password"` for Basic authentication. The header alias contains the complete value, including the scheme when needed. Installation aliases still require the deployment’s `BASIC_AUTH` gate, and each alias is sent only to the origins it is bound to: write it as `{"value":"Bearer …","origins":["https://api.example.com"]}`. A plain string alias is not bound, so outbound HTTP sends it only when `HTTP_ALLOWED_HOSTS` restricts all egress; otherwise the step fails with `egress_denied`. Plain strings still sign inbound webhooks. Store the JSON as a Worker secret, or in ignored `.dev.vars` for local development. Workspace expressions never fall back to those installation aliases.

### Optional destination restrictions

`HTTP_ALLOWED_HOSTS` is optional. Unset or empty allows public HTTPS destinations without per-API deployment changes. Setting a nonempty comma-separated list restricts outbound requests to those exact hostnames (case-insensitive). Wildcards and implicit subdomain matching are unsupported.

```json
{"vars":{"HTTP_ALLOWED_HOSTS":"api.example.com,other.example.com"}}
```

URLs cannot contain credentials or fragments. Private, loopback, link-local, metadata, special-use addresses and local hostnames are blocked by default. Before dispatch, the Rust host checks A and AAAA DNS answers through Cloudflare's public DNS-over-HTTPS resolver and rejects the destination if any answer is nonpublic. DNS lookup failures fail closed. The trusted DNS endpoint is independent of the optional application host allowlist.

Redirects are rejected, including redirects to another public host, so credentials are never automatically forwarded to a new destination. Cloudflare enforces outbound networking policy. Kasuri does not provision private connectivity.

### Explicit private-host opt-in

An operator can set `HTTP_PRIVATE_HOSTS` to exact destination hostnames or IP addresses that may bypass the public-destination/DNS checks. Leave it empty unless deliberately enabling a trusted private service. If `HTTP_ALLOWED_HOSTS` is also set, the destination must satisfy that restriction too. HTTPS and header/redirect protections still apply.

This setting grants permission; it does not create connectivity. Cloudflare private connectivity requires separately configured platform networking.

### Simulations and failures

Simulate makes no outbound request. Supply `simulationResponse` in the node configuration, for example:

```json
{"status":200,"body":{"items":[{"name":"Ada","active":true}]}}
```

This is an explicit author-supplied fixture, not a seeded workspace or deployment mode. Missing fixtures fail with `missing_input`. Simulations use the same status classification and response shape as real requests.

GET/HEAD can retry network failures, 408, 429 and server errors according to the node's retry policy. A `Retry-After` header (seconds or an HTTP date) on those responses makes the retry wait at least that long; asking for longer than the node's `maxDelayMs` ends the retries instead (see [retry policy](workflow-engine.md)). A simulation fixture can rehearse this with `"headers":{"Retry-After":"2"}` (seconds only). Other status codes fail without retrying. Non-success upstream bodies and upstream response headers are not stored. JSON parsing failures use `invalid_response`; excessive bodies use `budget_exceeded`. Connect the `error` output to an Error Handler or recovery branch.

Writes require `maxAttempts: 1`. A stable Idempotency-Key is sent, but support depends on the upstream API. A restart after dispatch leaves the attempt pending until its deadline and then fails it rather than sending it again. A transport failure on a write reports `outcome_unknown`: the remote service may have committed it. Cancel prevents further graph execution and ignores late results; it cannot undo an external write already in progress. Deadlines abort network I/O when the host is still running. There is no exactly-once guarantee.

Request bodies and response bodies are limited to 32 KiB, within the engine's existing value/checkpoint budgets. Non-JSON text output can also reach the encoded value budget due to escaping. Files are the exception, below; streaming larger bodies is not supported.

`body` and `query` values can also be `{"$expr": …}` expressions that read the trigger and earlier steps; see [expressions in connector settings](expressions.md#expressions-in-connector-settings).

### Body types and files

`bodyType` chooses how a write sends `body`:

| `bodyType` | `body` | Sent as |
| --- | --- | --- |
| `json` (default) | Any JSON value | `application/json` |
| `text` | A string, or `{"$input": ...}` resolving to one; plain text typed in the editor is sent as written | `text/plain; charset=utf-8` |
| `form` | An object of strings, numbers and booleans, or arrays of them for repeated fields | `application/x-www-form-urlencoded` |
| `file` | One [workspace file reference](files.md), such as `{"$input":"/attachments/0"}` | The file's bytes, with its content type |
| `multipart` | An object whose values are scalars, file references, or arrays of them | `multipart/form-data` with a generated boundary |

A configured `Content-Type` header overrides the default, except for `multipart`, where it's refused because the boundary must match. Multipart bodies take up to 32 fields, 4 files and 8 MiB of files. File references are checked against the workspace's stored size and type before anything is sent. The boundary is derived from the task's idempotency key, so the same task always sends the same bytes.

`"responseType": "file"` saves a successful response to the workspace's private file storage and returns a file reference as `body` instead of the bytes. It requires the optional `FILES` R2 bucket ([workspace files](files.md)) and keeps PDF, PNG, JPEG and WebP responses (detected from the bytes) of up to 4 MiB; other types fail with `invalid_response`, larger ones with `budget_exceeded`, and a missing bucket with `invalid_config`. The name comes from `Content-Disposition`, else the URL's last path segment. Each attempt stores its own object; the bucket's lifecycle rule removes unused ones. In a simulation, `simulationResponse.body` must itself be a file reference, since nothing is stored.

```json
{"type":"HTTP Request","config":{"url":"https://api.example.com/upload","method":"POST","bodyType":"multipart","body":{"reference":{"$input":"/subject"},"document":{"$input":"/attachments/0"}}}}
```

## Filter

Select an array using `arrayPointer` (empty means the input itself). `pointer` selects a value within each item; `equals` is a JSON value, or JSON text in the editor. Missing keys do not match explicit null. Output is the filtered array.

For an HTTP response containing `/body/items`, use:

```json
{"arrayPointer":"/body/items","pointer":"/active","equals":true}
```

In the editor enter `true` for a boolean or `"active"` including quotes for a string.

## Sort

Select an array with `arrayPointer` and a sort key with `pointer`; both default to the input/item itself. Set `order` to `asc` (default) or `desc`. Sorting is stable, numeric for number keys and lexicographic for strings. Missing keys, mixed key types, booleans and objects fail instead of silently coercing values. Output is the sorted array.

A useful flow is Manual/Schedule → HTTP Request → Filter → Sort → Map / Transform.

## Parse Body

Decode JSON, XML, text and form data with an explicit validity result. Select the format in the editor; branch on `valid` and validate `/value` separately. See [parsing](parsing.md) and [example 17](../examples/workflows/17-body-parsing.json).

## Workflow invocation

Publish a reusable workflow with Execute Workflow Trigger, then call it using Execute Workflow in await or background mode. Targets and revisions are selectable. Definitions and parent/child links are durable and simulation mode propagates. See [workflow invocation](workflow-invocation.md).

## Parallel execution

Split / Parallel explicitly enables bounded concurrent branches. Join waits for all parents and either returns active outputs or collects per-branch errors. Existing multi-edge graphs remain serial. See [parallel semantics](parallel.md) and [example 20](../examples/workflows/20-parallel-context.json).

Data Tables and Context Store also support `increment` and transactional `import_rows`. Their existing scopes, receipt semantics and simulation isolation apply; [example 21](../examples/workflows/21-bulk-import-counter.json) demonstrates both. The dashboard provides JSON/CSV transfer and guided filter/counter controls; see [data transfer](data-transfer.md).

## Item processing

Split / Batch creates explicit ordered batches. Each / Loop runs a pinned reusable workflow per item with bounded concurrency, stable identities and child-node retries. Aggregate collects, counts or sums ordered results. See [item semantics and examples](items.md).

## Expressions and routing

Expressions builds typed fields from bounded Rust operations and approved upstream references. Switch / Router selects one named route or fallback. Merge supports explicit append, by-key and branch-selection policies while preserving empty-config behavior. See [configuration and semantics](expressions.md) and public examples 26–28.
