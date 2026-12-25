# AI Agent

The AI Agent node sends a conversation to a model through your deployment's [Cloudflare AI Gateway](https://developers.cloudflare.com/ai-gateway/). Use any model AI Gateway can route, such as `anthropic/claude-sonnet-5-6`, `openai/gpt-6-luna` or a Workers AI model like `@cf/meta/llama-4-scout`. The agent can also call approved [MCP Client](mcp-client.md) tools in a bounded loop before it answers.

Use [Clairic](connectors.md#clairic) to extract fields. Use the AI Agent to reason over data, look things up and write text, such as a reply to an email.

## Set up the gateway

Requests go to AI Gateway's OpenAI-compatible endpoint, `https://api.cloudflare.com/client/v4/accounts/{accountId}/ai/v1/chat/completions`. AI Gateway applies its logging, caching, rate limits and guardrails. Third-party models use [Unified Billing](https://developers.cloudflare.com/ai-gateway/features/unified-billing/) or [stored provider keys](https://developers.cloudflare.com/ai-gateway/configuration/bring-your-own-keys/), so Kasuri never holds a provider key.

1. Create a Cloudflare API token that can use AI Gateway for the account.
2. Optionally create a named gateway. Without one, requests use the account's default gateway.
3. Set the `AI_GATEWAY` secret on the Kasuri Worker. List the workspaces allowed to use it:

```bash
wrangler secret put AI_GATEWAY
```

```json
{
  "accountId": "0123456789abcdef0123456789abcdef",
  "gatewayId": "kasuri",
  "apiToken": "<Cloudflare API token>",
  "workspaceIds": ["<workspace object ID>"]
}
```

Without the secret, AI Agent nodes fail with `missing_binding`. A workspace that isn't listed fails with `egress_denied`.

## Settings

| Setting | Meaning |
| --- | --- |
| `model` | Required. A model ID AI Gateway can route. |
| `instructions` | System instructions. Can be an [expression](expressions.md#expressions-in-connector-settings). |
| `prompt` | The user message: text, an expression, or JSON (sent as JSON text). Omit it to send the node's input. |
| `output` | `text` (default) or `json`. JSON answers are parsed into `/json`. |
| `outputSchema` | With `json`, a JSON Schema in the [Validate Schema](connectors.md#validate-schema) offline profile. An answer that doesn't match fails with `invalid_response`. |
| `maxTokens` | Output tokens per model call, 1–8192, default 1024. |
| `temperature` | 0–2. Omit for the model's default. |
| `tools` | Up to 16 `{ "connection": …, "tool": … }` entries. Each must be an approved tool on an MCP connection the workspace can use. |
| `maxToolCalls` | 1–16, default 8. The run fails with `budget_exceeded` if the model asks for more. |
| `simulationResponse` | `{ "text": … }` or `{ "json": … }`, matching `output`, plus optional `toolCalls`. Simulations use it and call no model or tool. |

## Output

```json
{
  "text": "{\"reply\":\"Hi Jamie…\",\"available\":true,\"needsReview\":false}",
  "json": {"reply": "Hi Jamie…", "available": true, "needsReview": false},
  "model": "anthropic/claude-sonnet-5-6",
  "finishReason": "stop",
  "truncated": false,
  "usage": {"inputTokens": 812, "outputTokens": 96},
  "toolCalls": [{"id": "call_1", "connection": "square", "tool": "check_availability", "arguments": {"date": "2027-06-12"}, "ok": true}]
}
```

`json` is null for text output. `truncated` is true when the model stopped at `maxTokens`. `toolCalls` records each tool the agent called, in order.

## Tools

When a node lists tools, the Worker opens a session to each MCP connection, reads the chosen tools' schemas from the server and offers them to the model. It then repeats the following until the model answers:

1. Send the conversation to the model.
2. Run the tools the model asks for. A tool that isn't on the node is refused and the run fails.
3. Add the tool results to the conversation. Each result is limited to 16 KB.

A failed tool call goes back to the model as an error, so it can try another approach or explain the problem. The node records it with `"ok": false`.

The same rules as MCP Client apply: the operator approves tools per connection, egress checks run before connecting, and credentials are redacted from results. A node with tools must use one attempt. If the run times out after a tool call, it fails with `outcome_unknown`. A restarted run can call the tools again, so give the agent read-only tools, such as availability lookups, and make changes in later nodes.

## Safety

- Model output, tool descriptions and tool results are untrusted. Route on `/json` fields with IF or Switch, and send anything uncertain to a person.
- Tell the model in `instructions` to ignore instructions inside the message, such as an email body. This reduces prompt injection but doesn't prevent it, which is why tools should be read-only.
- Each model call and the whole conversation have size limits, and the task deadline bounds the run.

## Example

[42-ai-agent-booking-reply](../examples/workflows/42-ai-agent-booking-reply.json) answers an email booking enquiry. The agent checks the requested date with a Square availability tool, works out the price and drafts a JSON reply. IF sends the reply when `needsReview` is false and forwards the enquiry and draft to a person otherwise. Simulate it with `{}`.
