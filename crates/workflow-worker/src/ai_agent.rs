//! AI Agent tasks: chat completions through Cloudflare AI Gateway, with an optional bounded
//! loop over approved MCP tools.
use crate::mcp_client::Connection;
use crate::now;
use connector_sdk::{FailureCode, Outcome, Task};
use connectors_ai_agent as agent;
use futures_util::future::{Either, select};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use worker::*;

type AgentResult<T> = std::result::Result<T, FailureCode>;

/// The installation's AI Gateway, from the `AI_GATEWAY` secret.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Gateway {
    account_id: String,
    gateway_id: Option<String>,
    api_token: String,
    workspace_ids: BTreeSet<String>,
}

impl Gateway {
    fn load(env: &Env) -> AgentResult<Option<Self>> {
        let setting = env
            .secret("AI_GATEWAY")
            .or_else(|_| env.var("AI_GATEWAY"))
            .map(|value| value.to_string())
            .unwrap_or_default();
        if setting.trim().is_empty() {
            return Ok(None);
        }
        let gateway: Self =
            serde_json::from_str(&setting).map_err(|_| FailureCode::InvalidConfig)?;
        let hex = |v: &str| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit());
        let slug = |v: &str| {
            !v.is_empty()
                && v.len() <= 64
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        };
        if !hex(&gateway.account_id)
            || gateway.gateway_id.as_deref().is_some_and(|id| !slug(id))
            || gateway.api_token.is_empty()
            || !gateway.api_token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(FailureCode::InvalidConfig);
        }
        Ok(Some(gateway))
    }

    /// AI Gateway's OpenAI-compatible REST endpoint. The host is fixed, so no destination
    /// checks are needed beyond this.
    fn url(&self) -> String {
        format!(
            "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1/chat/completions",
            self.account_id
        )
    }

    async fn complete(&self, body: &Value, signal: &AbortSignal) -> AgentResult<Value> {
        let text = body.to_string();
        if text.len() > agent::MAX_CONVERSATION_BYTES {
            return Err(FailureCode::BudgetExceeded);
        }
        let headers = Headers::new();
        let set = |name: &str, value: &str| {
            headers
                .set(name, value)
                .map_err(|_| FailureCode::InvalidConfig)
        };
        set("Authorization", &format!("Bearer {}", self.api_token))?;
        set("Content-Type", "application/json")?;
        if let Some(id) = &self.gateway_id {
            set("cf-aig-gateway-id", id)?;
        }
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_redirect(RequestRedirect::Manual)
            .with_body(Some(text.into()));
        let request =
            Request::new_with_init(&self.url(), &init).map_err(|_| FailureCode::InvalidConfig)?;
        let mut response = Fetch::Request(request)
            .send_with_signal(signal)
            .await
            .map_err(|_| FailureCode::External)?;
        match response.status_code() {
            200 => {}
            429 | 500..=599 => return Err(FailureCode::External),
            _ => return Err(FailureCode::InvalidConfig),
        }
        let bytes = response.bytes().await.map_err(|_| FailureCode::External)?;
        if bytes.len() > connectors_http::MAX_RESPONSE_BYTES {
            return Err(FailureCode::BudgetExceeded);
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| FailureCode::InvalidResponse)?;
        // Accept a Cloudflare API envelope as well as a bare chat completion.
        Ok(match value.get("result") {
            Some(result) if result.get("choices").is_some() => result.clone(),
            _ => value,
        })
    }
}

fn failed(code: FailureCode) -> Outcome {
    let detail = match code {
        FailureCode::MissingBinding => {
            Some("Set the AI_GATEWAY secret on this Kasuri deployment to run AI Agent nodes.")
        }
        FailureCode::EgressDenied => {
            Some("This workspace isn't allowed to use the AI Gateway or one of the chosen tools.")
        }
        _ => None,
    };
    let outcome = agent::failed(code);
    match (outcome, detail) {
        (Outcome::Failed { failure }, Some(message)) => Outcome::Failed {
            failure: failure.with_detail("", message),
        },
        (outcome, _) => outcome,
    }
}

struct Toolbox<'a> {
    connections: BTreeMap<String, Connection<'a>>,
    /// Function name offered to the model → (connection, MCP tool name).
    names: BTreeMap<String, (String, String)>,
    definitions: Vec<Value>,
}

impl<'a> Toolbox<'a> {
    async fn open(
        config: &agent::Config,
        env: &Env,
        workspace: &str,
        signal: &'a AbortSignal,
    ) -> AgentResult<Toolbox<'a>> {
        let mut toolbox = Toolbox {
            connections: BTreeMap::new(),
            names: BTreeMap::new(),
            definitions: Vec::new(),
        };
        let names = agent::tool_names(&config.tools);
        for alias in agent::connections(config) {
            let chosen: BTreeSet<String> = config
                .tools
                .iter()
                .filter(|t| t.connection == alias)
                .map(|t| t.tool.clone())
                .collect();
            let opened = Connection::open(env, workspace, alias, chosen, signal).await;
            let mut connection = match opened {
                Ok(connection) => connection,
                Err(code) => {
                    toolbox.close(0).await;
                    return Err(code);
                }
            };
            let described = connection.describe().await;
            toolbox.connections.insert(alias.to_owned(), connection);
            let contracts = described?;
            for (tool, name) in config.tools.iter().zip(&names) {
                if tool.connection != alias {
                    continue;
                }
                // A chosen tool the server no longer offers is a configuration problem.
                let contract = contracts
                    .iter()
                    .find(|c| c["name"].as_str() == Some(tool.tool.as_str()))
                    .ok_or(FailureCode::InvalidConfig)?;
                toolbox.definitions.push(agent::tool_definition(
                    name,
                    tool,
                    contract["description"].as_str().unwrap_or(""),
                    &contract["inputSchema"],
                ));
                toolbox
                    .names
                    .insert(name.clone(), (tool.connection.clone(), tool.tool.clone()));
            }
        }
        Ok(toolbox)
    }

    async fn close(&self, deadline: u64) {
        for connection in self.connections.values() {
            connection.close(deadline).await;
        }
    }
}

async fn converse(
    task: &Task,
    config: &agent::Config,
    gateway: &Gateway,
    toolbox: &mut Toolbox<'_>,
    signal: &AbortSignal,
    dispatched: &Cell<bool>,
) -> AgentResult<Value> {
    let mut messages = agent::messages(config, &task.input)?;
    let offered: Vec<String> = toolbox.names.keys().cloned().collect();
    let mut usage = agent::Usage::default();
    let mut records = Vec::new();
    let mut calls_made = 0;
    loop {
        let mut body = agent::request(config, &messages, &toolbox.definitions);
        body["model"] = json!(config.model);
        let response = gateway.complete(&body, signal).await?;
        usage.add(&response);
        match agent::interpret(&response, &offered)? {
            agent::Step::Answer {
                text,
                finish_reason,
            } => return agent::output(config, text, &finish_reason, usage, records),
            agent::Step::Calls { message, calls } => {
                calls_made += calls.len() as u64;
                if calls_made > config.max_tool_calls {
                    return Err(FailureCode::BudgetExceeded);
                }
                messages.push(message);
                for call in calls {
                    let (alias, tool) = &toolbox.names[&call.name];
                    let connection = toolbox
                        .connections
                        .get_mut(alias)
                        .ok_or(FailureCode::InvalidConfig)?;
                    dispatched.set(true);
                    // A failed tool is reported to the model, which can try another approach
                    // or explain the problem in its answer.
                    let result = connection.call(tool, call.arguments.clone()).await;
                    let ok = result.is_ok();
                    let content = result.unwrap_or_else(
                        |code| json!({"error":serde_json::to_value(code).unwrap_or(Value::Null)}),
                    );
                    messages.push(agent::tool_message(&call, &content));
                    records.push(json!({
                        "id":call.id,"connection":alias,"tool":tool,"arguments":call.arguments,"ok":ok
                    }));
                }
            }
        }
    }
}

pub(crate) async fn execute(task: &Task, env: &Env, workspace: &str) -> Outcome {
    let config = match agent::config(&task.node.config) {
        Ok(config) => config,
        Err(failure) => return Outcome::Failed { failure },
    };
    let gateway = match Gateway::load(env) {
        Ok(Some(gateway)) => gateway,
        Ok(None) => return failed(FailureCode::MissingBinding),
        Err(code) => return failed(code),
    };
    if !gateway.workspace_ids.contains(workspace) {
        return failed(FailureCode::EgressDenied);
    }
    let remaining = task.deadline_ms.saturating_sub(now());
    if remaining == 0 {
        return failed(FailureCode::Timeout);
    }
    let controller = AbortController::default();
    let signal = controller.signal();
    let dispatched = Cell::new(false);
    let run = Box::pin(async {
        let mut toolbox = Toolbox::open(&config, env, workspace, &signal).await?;
        let result = converse(task, &config, &gateway, &mut toolbox, &signal, &dispatched).await;
        toolbox.close(task.deadline_ms).await;
        result
    });
    let timeout = Box::pin(Delay::from(Duration::from_millis(remaining)));
    let outcome = match select(run, timeout).await {
        Either::Left((Ok(output), _)) => Outcome::success(output),
        Either::Left((Err(code), _)) => failed(code),
        Either::Right(_) if dispatched.get() => failed(FailureCode::OutcomeUnknown),
        Either::Right(_) => failed(FailureCode::Timeout),
    };
    controller.abort();
    outcome
}
