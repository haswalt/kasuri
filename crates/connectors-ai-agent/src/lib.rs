//! AI Agent: model calls through Cloudflare AI Gateway, optionally using approved MCP tools.
//!
//! This crate holds everything that doesn't touch the network: configuration, the
//! OpenAI-compatible request, interpreting each model turn, and the node's output. The
//! Worker sends requests through the Workers AI binding (routed by AI Gateway) and runs
//! tool calls through MCP Client connections.
use connector_sdk::{Failure, FailureCode, NodeManifest, Outcome, Task};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub const KIND: &str = "AI Agent";
/// Bounds on what a node can ask for and what it can return.
pub const MAX_PROMPT_BYTES: usize = 65_536;
pub const MAX_OUTPUT_BYTES: usize = 49_152;
pub const MAX_TOKENS: u64 = 8_192;
pub const MAX_TOOLS: usize = 16;
pub const MAX_TOOL_CALLS: u64 = 16;
/// Tool results are trimmed before the model sees them, so one large result can't use
/// up the conversation budget.
pub const MAX_TOOL_RESULT_BYTES: usize = 16_384;
/// The whole conversation sent in one turn, including tool results.
pub const MAX_CONVERSATION_BYTES: usize = 196_608;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputKind {
    Text,
    Json,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRef {
    pub connection: String,
    pub tool: String,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub model: String,
    pub instructions: Option<String>,
    pub prompt: Option<Value>,
    pub output: OutputKind,
    pub schema: Option<Value>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub tools: Vec<ToolRef>,
    pub max_tool_calls: u64,
}

fn invalid(path: &str, message: &'static str) -> Failure {
    Failure::permanent(FailureCode::InvalidConfig).with_detail(path, message)
}
/// An unresolved `{"$expr": …}` value, seen only when a definition is validated.
fn deferred(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.contains_key("$expr"))
}
fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 200
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@/._:-".contains(&b))
}
fn valid_alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn valid_tool(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

/// Parse a node's settings. With `definition`, unresolved expression values are accepted
/// in place of text; at run time the engine has already replaced them.
fn parse(config: &Map<String, Value>, definition: bool) -> Result<Config, Failure> {
    const KEYS: &[&str] = &[
        "model",
        "instructions",
        "prompt",
        "output",
        "outputSchema",
        "maxTokens",
        "temperature",
        "tools",
        "maxToolCalls",
        "simulationResponse",
    ];
    if config.keys().any(|k| !KEYS.contains(&k.as_str())) {
        return Err(invalid("", "Unknown AI Agent setting"));
    }
    let model = config
        .get("model")
        .and_then(Value::as_str)
        .filter(|m| valid_model(m))
        .ok_or_else(|| {
            invalid(
                "/model",
                "Choose a model such as anthropic/claude-sonnet-5-6 or @cf/meta/llama-4-scout",
            )
        })?
        .to_string();
    let instructions = match config.get("instructions") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.len() <= MAX_PROMPT_BYTES => Some(text.clone()),
        Some(v) if definition && deferred(v) => None,
        _ => return Err(invalid("/instructions", "Instructions must be text")),
    };
    let prompt = config.get("prompt").filter(|v| !v.is_null()).cloned();
    let output = match config.get("output").and_then(Value::as_str) {
        None | Some("text") => OutputKind::Text,
        Some("json") => OutputKind::Json,
        Some(_) => return Err(invalid("/output", "Output must be text or json")),
    };
    if config.get("output").is_some_and(|v| !v.is_string()) {
        return Err(invalid("/output", "Output must be text or json"));
    }
    let schema = match config.get("outputSchema") {
        None | Some(Value::Null) => None,
        Some(schema @ Value::Object(_)) => {
            if output != OutputKind::Json {
                return Err(invalid(
                    "/outputSchema",
                    "An output schema needs output set to json",
                ));
            }
            let mut wrapper = Map::new();
            wrapper.insert("schema".into(), schema.clone());
            connectors_validation::validate(&wrapper).map_err(|_| {
                invalid(
                    "/outputSchema",
                    "Use the offline JSON Schema profile from Validate Schema",
                )
            })?;
            Some(schema.clone())
        }
        Some(_) => {
            return Err(invalid(
                "/outputSchema",
                "The output schema must be an object",
            ));
        }
    };
    let max_tokens = match config.get("maxTokens") {
        None => 1_024,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_TOKENS).contains(n))
            .ok_or_else(|| invalid("/maxTokens", "maxTokens must be 1–8192"))?,
    };
    let temperature = match config.get("temperature") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|t| (0.0..=2.0).contains(t))
                .ok_or_else(|| invalid("/temperature", "temperature must be 0–2"))?,
        ),
    };
    let mut tools = Vec::new();
    if let Some(list) = config.get("tools") {
        let list = list
            .as_array()
            .filter(|l| l.len() <= MAX_TOOLS)
            .ok_or_else(|| invalid("/tools", "Choose up to 16 tools"))?;
        for entry in list {
            let entry = entry.as_object().filter(|o| o.len() == 2);
            let connection = entry
                .and_then(|o| o.get("connection"))
                .and_then(Value::as_str)
                .filter(|c| valid_alias(c));
            let tool = entry
                .and_then(|o| o.get("tool"))
                .and_then(Value::as_str)
                .filter(|t| valid_tool(t));
            let (Some(connection), Some(tool)) = (connection, tool) else {
                return Err(invalid(
                    "/tools",
                    "Each tool needs a connection name and an approved tool name",
                ));
            };
            let tool = ToolRef {
                connection: connection.into(),
                tool: tool.into(),
            };
            if tools.contains(&tool) {
                return Err(invalid("/tools", "Each tool can be listed once"));
            }
            tools.push(tool);
        }
    }
    let max_tool_calls = match config.get("maxToolCalls") {
        None => 8,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_TOOL_CALLS).contains(n))
            .ok_or_else(|| invalid("/maxToolCalls", "maxToolCalls must be 1–16"))?,
    };
    if config.contains_key("maxToolCalls") && tools.is_empty() {
        return Err(invalid(
            "/maxToolCalls",
            "maxToolCalls needs at least one tool",
        ));
    }
    if let Some(fixture) = config.get("simulationResponse") {
        simulation_output(fixture, output, schema.as_ref()).map_err(|_| {
            invalid(
                "/simulationResponse",
                "Use {\"text\": …} or {\"json\": …} matching the output setting",
            )
        })?;
    }
    Ok(Config {
        model,
        instructions,
        prompt,
        output,
        schema,
        max_tokens,
        temperature,
        tools,
        max_tool_calls,
    })
}

/// Check settings when a workflow is published.
pub fn validate(config: &Map<String, Value>) -> Result<(), Failure> {
    parse(config, true).map(|_| ())
}
/// Settings of a dispatched task, with expression values already resolved.
pub fn config(config: &Map<String, Value>) -> Result<Config, Failure> {
    parse(config, false)
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The opening conversation: optional instructions, then the prompt. Without a prompt the
/// node's input is the message, as text, or as JSON for structured data.
pub fn messages(config: &Config, input: &Value) -> Result<Vec<Value>, FailureCode> {
    let mut messages = Vec::new();
    let mut system = config.instructions.clone().unwrap_or_default();
    if config.output == OutputKind::Json {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str("Reply with a single JSON value and nothing else.");
        if let Some(schema) = &config.schema {
            system.push_str(" It must match this JSON Schema: ");
            system.push_str(&schema.to_string());
        }
    }
    if !system.is_empty() {
        messages.push(json!({"role":"system","content":system}));
    }
    let user = as_text(config.prompt.as_ref().unwrap_or(input));
    if user.trim().is_empty() {
        return Err(FailureCode::MissingInput);
    }
    messages.push(json!({"role":"user","content":user}));
    if serde_json::to_vec(&messages).map_or(true, |v| v.len() > MAX_PROMPT_BYTES * 2) {
        return Err(FailureCode::BudgetExceeded);
    }
    Ok(messages)
}

/// A function name the model can call: the MCP tool's own name when it's a valid,
/// unique function name, otherwise a stable indexed name.
pub fn tool_names(tools: &[ToolRef]) -> Vec<String> {
    let valid = |name: &str| {
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    };
    let counts = |name: &str| tools.iter().filter(|t| t.tool == name).count();
    tools
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if valid(&t.tool) && counts(&t.tool) == 1 {
                t.tool.clone()
            } else {
                format!("tool_{i}")
            }
        })
        .collect()
}

/// An OpenAI function definition for a discovered MCP tool. Descriptions come from the
/// remote server, so they're bounded and labelled with their source.
pub fn tool_definition(name: &str, tool: &ToolRef, description: &str, schema: &Value) -> Value {
    let mut text: String = description.chars().take(1_000).collect();
    if text.is_empty() {
        text = tool.tool.clone();
    }
    let parameters = if schema.get("type").and_then(Value::as_str) == Some("object") {
        schema.clone()
    } else {
        json!({"type":"object","properties":{}})
    };
    json!({"type":"function","function":{
        "name":name,
        "description":format!("{text} (MCP tool {} on connection {})", tool.tool, tool.connection),
        "parameters":parameters
    }})
}

/// The chat completions request for one turn.
pub fn request(config: &Config, messages: &[Value], tools: &[Value]) -> Value {
    let mut body = json!({"messages":messages,"max_tokens":config.max_tokens});
    if let Some(t) = config.temperature {
        body["temperature"] = json!(t);
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if config.output == OutputKind::Json {
        body["response_format"] = match &config.schema {
            Some(schema) => {
                json!({"type":"json_schema","json_schema":{"name":"output","schema":schema}})
            }
            None => json!({"type":"json_object"}),
        };
    }
    body
}

#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// The model answered: the node's output, before usage and tool records are added.
    Answer { text: String, finish_reason: String },
    /// The model asked for tools; the assistant message goes back with their results.
    Calls { message: Value, calls: Vec<Call> },
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
}
impl Usage {
    pub fn add(&mut self, response: &Value) {
        let usage = &response["usage"];
        self.input += usage["prompt_tokens"].as_u64().unwrap_or(0);
        self.output += usage["completion_tokens"].as_u64().unwrap_or(0);
    }
}

fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
        ),
        Value::Null => Some(String::new()),
        _ => None,
    }
}

/// Read one chat completion. Tool calls naming a tool the node didn't offer are refused.
pub fn interpret(response: &Value, offered: &[String]) -> Result<Step, FailureCode> {
    let choice = response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or(FailureCode::InvalidResponse)?;
    let message = choice.get("message").ok_or(FailureCode::InvalidResponse)?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop")
        .to_string();
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty());
    if let Some(calls) = calls {
        let mut parsed = Vec::new();
        for call in calls {
            let id = call["id"].as_str().ok_or(FailureCode::InvalidResponse)?;
            let name = call["function"]["name"]
                .as_str()
                .ok_or(FailureCode::InvalidResponse)?;
            if !offered.iter().any(|o| o == name) {
                return Err(FailureCode::InvalidResponse);
            }
            let arguments = match &call["function"]["arguments"] {
                Value::String(text) if text.trim().is_empty() => json!({}),
                Value::String(text) => {
                    serde_json::from_str(text).map_err(|_| FailureCode::InvalidResponse)?
                }
                Value::Object(o) => Value::Object(o.clone()),
                Value::Null => json!({}),
                _ => return Err(FailureCode::InvalidResponse),
            };
            if !arguments.is_object() {
                return Err(FailureCode::InvalidResponse);
            }
            parsed.push(Call {
                id: id.into(),
                name: name.into(),
                arguments,
            });
        }
        // Only the fields providers need to match results to calls are sent back.
        let message = json!({"role":"assistant","content":message.get("content").cloned().unwrap_or(Value::Null),"tool_calls":calls});
        return Ok(Step::Calls {
            message,
            calls: parsed,
        });
    }
    let text = content_text(message.get("content").unwrap_or(&Value::Null))
        .ok_or(FailureCode::InvalidResponse)?;
    Ok(Step::Answer {
        text,
        finish_reason,
    })
}

/// The message carrying one tool result back to the model, trimmed to a bound.
pub fn tool_message(call: &Call, result: &Value) -> Value {
    let mut text = as_text(result);
    if text.len() > MAX_TOOL_RESULT_BYTES {
        let mut end = MAX_TOOL_RESULT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(" …[truncated]");
    }
    json!({"role":"tool","tool_call_id":call.id,"content":text})
}

fn parse_json(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|t| t.strip_suffix("```"))
        .unwrap_or(trimmed);
    serde_json::from_str(unfenced.trim()).ok()
}

/// The node's output for a final answer. JSON output must parse and, with a schema,
/// match it; otherwise the node fails with `invalid_response`.
pub fn output(
    config: &Config,
    text: String,
    finish_reason: &str,
    usage: Usage,
    tool_calls: Vec<Value>,
) -> Result<Value, FailureCode> {
    let json_value = match config.output {
        OutputKind::Text => Value::Null,
        OutputKind::Json => {
            let value = parse_json(&text).ok_or(FailureCode::InvalidResponse)?;
            if let Some(schema) = &config.schema {
                let mut wrapper = Map::new();
                wrapper.insert("schema".into(), schema.clone());
                let validator = connectors_validation::validate(&wrapper)
                    .map_err(|_| FailureCode::InvalidConfig)?;
                if !validator.is_valid(&value) {
                    return Err(FailureCode::InvalidResponse);
                }
            }
            value
        }
    };
    let output = json!({
        "text": text,
        "json": json_value,
        "model": config.model,
        "finishReason": finish_reason,
        "truncated": finish_reason == "length",
        "usage": {"inputTokens": usage.input, "outputTokens": usage.output},
        "toolCalls": tool_calls,
    });
    if serde_json::to_vec(&output).map_or(true, |v| v.len() > MAX_OUTPUT_BYTES) {
        return Err(FailureCode::BudgetExceeded);
    }
    Ok(output)
}

fn simulation_output(
    fixture: &Value,
    kind: OutputKind,
    schema: Option<&Value>,
) -> Result<(String, Value), FailureCode> {
    let fixture = fixture.as_object().ok_or(FailureCode::InvalidConfig)?;
    if fixture
        .keys()
        .any(|k| !matches!(k.as_str(), "text" | "json" | "toolCalls"))
    {
        return Err(FailureCode::InvalidConfig);
    }
    let calls = fixture.get("toolCalls").cloned().unwrap_or(json!([]));
    if !calls
        .as_array()
        .is_some_and(|c| c.len() <= MAX_TOOL_CALLS as usize)
    {
        return Err(FailureCode::InvalidConfig);
    }
    let text = match (kind, fixture.get("text"), fixture.get("json")) {
        (OutputKind::Text, Some(Value::String(text)), None) => text.clone(),
        (OutputKind::Json, None, Some(value)) => {
            if let Some(schema) = schema {
                let mut wrapper = Map::new();
                wrapper.insert("schema".into(), schema.clone());
                let validator = connectors_validation::validate(&wrapper)
                    .map_err(|_| FailureCode::InvalidConfig)?;
                if !validator.is_valid(value) {
                    return Err(FailureCode::InvalidConfig);
                }
            }
            value.to_string()
        }
        _ => return Err(FailureCode::InvalidConfig),
    };
    Ok((text, calls))
}

pub fn failed(code: FailureCode) -> Outcome {
    Outcome::Failed {
        failure: {
            let retryable = matches!(code, FailureCode::External | FailureCode::Timeout);
            Failure::new(code, retryable)
        },
    }
}

/// Simulations use the node's fixture and call neither the model nor any tool.
pub fn simulate(task: &Task) -> Outcome {
    let config = match config(&task.node.config) {
        Ok(config) => config,
        Err(failure) => return Outcome::Failed { failure },
    };
    if let Err(code) = messages(&config, &task.input) {
        return failed(code);
    }
    let Some(fixture) = task.node.config.get("simulationResponse") else {
        return Outcome::Failed {
            failure: Failure::permanent(FailureCode::MissingInput).with_detail(
                "/simulationResponse",
                "Add a simulation response to preview this node without calling a model",
            ),
        };
    };
    let (text, calls) = match simulation_output(fixture, config.output, config.schema.as_ref()) {
        Ok(result) => result,
        Err(code) => return failed(code),
    };
    let calls = calls.as_array().cloned().unwrap_or_default();
    match output(&config, text, "stop", Usage::default(), calls) {
        Ok(value) => Outcome::success(value),
        Err(code) => failed(code),
    }
}

/// The connections a node's tools come from, for checking them against an installation.
pub fn connections(config: &Config) -> BTreeSet<&str> {
    config.tools.iter().map(|t| t.connection.as_str()).collect()
}

pub fn output_schema(config: &Map<String, Value>) -> Value {
    let json_schema = match config.get("output").and_then(Value::as_str) {
        Some("json") => config.get("outputSchema").cloned().unwrap_or(json!({})),
        _ => json!({"type":"null"}),
    };
    json!({"type":"object","properties":{
        "text":{"type":"string"},
        "json":json_schema,
        "model":{"type":"string"},
        "finishReason":{"type":"string"},
        "truncated":{"type":"boolean"},
        "usage":{"type":"object","properties":{"inputTokens":{"type":"integer"},"outputTokens":{"type":"integer"}}},
        "toolCalls":{"type":"array","items":{"type":"object","properties":{"connection":{"type":"string"},"tool":{"type":"string"},"arguments":{"type":"object"},"ok":{"type":"boolean"}}}}
    },"required":["text","json","model","finishReason","truncated","usage","toolCalls"]})
}

pub fn manifest() -> NodeManifest {
    NodeManifest {
        kind: KIND.into(),
        version: 1,
        config_schema: json!({
            "type":"object",
            "properties":{
                "model":{"type":"string","minLength":1,"maxLength":200,"description":"A model AI Gateway can route, such as anthropic/claude-sonnet-5-6, openai/gpt-6-luna or @cf/meta/llama-4-scout."},
                "instructions":{"type":"string","maxLength":MAX_PROMPT_BYTES,"description":"System instructions."},
                "prompt":{"description":"The message for the model: text, or JSON sent as text. Omit to send the node's input."},
                "output":{"enum":["text","json"]},
                "outputSchema":{"type":"object","description":"With output json, a JSON Schema the answer must match."},
                "maxTokens":{"type":"integer","minimum":1,"maximum":MAX_TOKENS},
                "temperature":{"type":"number","minimum":0,"maximum":2},
                "tools":{"type":"array","maxItems":MAX_TOOLS,"items":{"type":"object","properties":{"connection":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,64}$"},"tool":{"type":"string","minLength":1,"maxLength":128}},"required":["connection","tool"],"additionalProperties":false},"description":"Approved MCP Client tools the model may call."},
                "maxToolCalls":{"type":"integer","minimum":1,"maximum":MAX_TOOL_CALLS},
                "simulationResponse":{"type":"object","properties":{"text":{"type":"string"},"json":{},"toolCalls":{"type":"array"}},"additionalProperties":false}
            },
            "required":["model"],
            "additionalProperties":false
        }),
        output_ports: vec!["success".into(), "error".into()],
        has_external_side_effects: true,
    }
}
