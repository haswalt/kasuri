//! Per-task outbound MCP sessions. Operators scope destinations, tools and credentials.
use crate::{api_error, now};
use connector_sdk::{FailureCode, Outcome, Task};
use connectors_http::{MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, redact};
use connectors_mcp_client as protocol;
use futures_util::{
    StreamExt,
    future::{Either, select},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, HashSet},
    time::Duration,
};
use worker::*;

type ClientResult<T> = std::result::Result<T, FailureCode>;

// Keep a full discovery below the Worker subrequest budget even with multiple pages.
const MAX_LIST_PAGES: u32 = 16;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Profile {
    url: String,
    workspace_ids: BTreeSet<String>,
    allowed_tools: BTreeSet<String>,
    bearer_token: Option<String>,
    access_service_token: Option<AccessServiceToken>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccessServiceToken {
    client_id_binding: String,
    client_secret_binding: String,
}

enum Credentials {
    Anonymous,
    Bearer(String),
    CloudflareAccess {
        client_id: String,
        client_secret: String,
    },
}

impl Credentials {
    fn apply(&self, headers: &Headers) -> ClientResult<()> {
        let set = |name, value| {
            headers
                .set(name, value)
                .map_err(|_| FailureCode::InvalidConfig)
        };
        match self {
            Self::Anonymous => Ok(()),
            Self::Bearer(token) => set("Authorization", &format!("Bearer {token}")),
            Self::CloudflareAccess {
                client_id,
                client_secret,
            } => {
                set("CF-Access-Client-Id", client_id)?;
                set("CF-Access-Client-Secret", client_secret)
            }
        }
    }

    fn redactions(&self) -> Vec<String> {
        match self {
            Self::Anonymous => Vec::new(),
            Self::Bearer(token) => vec![token.clone()],
            Self::CloudflareAccess {
                client_id,
                client_secret,
            } => {
                vec![client_id.clone(), client_secret.clone()]
            }
        }
    }
}

fn valid_credential(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

impl Profile {
    fn url(&self) -> ClientResult<Url> {
        let url = Url::parse(&self.url).map_err(|_| FailureCode::InvalidConfig)?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(FailureCode::InvalidConfig);
        }
        Ok(url)
    }

    fn valid_tools(&self) -> bool {
        !self.allowed_tools.is_empty()
            && self
                .allowed_tools
                .iter()
                .all(|tool| protocol::valid_tool(tool))
    }

    fn authentication(&self) -> &'static str {
        if self.access_service_token.is_some() {
            "cloudflare_access"
        } else if self.bearer_token.is_some() {
            "bearer"
        } else {
            "none"
        }
    }

    fn credentials(&self, env: &Env) -> ClientResult<Credentials> {
        let read_secret = |name: &str| {
            if !protocol::valid_alias(name)
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(FailureCode::InvalidConfig);
            }
            let value = env
                .secret(name)
                .map_err(|_| FailureCode::MissingInput)?
                .to_string();
            if !valid_credential(&value) {
                return Err(FailureCode::InvalidConfig);
            }
            Ok(value)
        };
        match (&self.bearer_token, &self.access_service_token) {
            (None, None) => Ok(Credentials::Anonymous),
            (Some(token), None) if valid_credential(token) => {
                Ok(Credentials::Bearer(token.clone()))
            }
            (None, Some(token)) if token.client_id_binding != token.client_secret_binding => {
                Ok(Credentials::CloudflareAccess {
                    client_id: read_secret(&token.client_id_binding)?,
                    client_secret: read_secret(&token.client_secret_binding)?,
                })
            }
            _ => Err(FailureCode::InvalidConfig),
        }
    }
}

fn profiles(env: &Env) -> ClientResult<BTreeMap<String, Profile>> {
    let setting = env
        .secret("MCP_CONNECTIONS")
        .or_else(|_| env.var("MCP_CONNECTIONS"))
        .map(|value| value.to_string())
        .unwrap_or_default();
    if setting.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&setting).map_err(|_| FailureCode::InvalidConfig)
}

pub(crate) fn list_connections(env: &Env, workspace: &str) -> Result<Response> {
    let Ok(profiles) = profiles(env) else {
        return api_error(500, "Invalid MCP connection configuration");
    };
    let connections: Vec<_> = profiles
        .into_iter()
        .filter(|(alias, profile)| {
            protocol::valid_alias(alias) && profile.workspace_ids.contains(workspace)
        })
        .map(|(alias, profile)| json!({
            "alias":alias,
            "tools":profile.allowed_tools,
            "authentication":profile.authentication(),
            "configured":profile.valid_tools() && profile.url().is_ok() && profile.credentials(env).is_ok()
        }))
        .collect();
    Response::from_json(&json!({"connections":connections}))
}

struct Session<'a> {
    url: Url,
    credentials: Credentials,
    version: Option<String>,
    id: Option<String>,
    signal: &'a AbortSignal,
}
impl Session<'_> {
    async fn send(&self, method: Method, payload: Option<Value>) -> ClientResult<Response> {
        let headers = Headers::new();
        headers
            .set("Accept", "application/json, text/event-stream")
            .map_err(|_| FailureCode::InvalidConfig)?;
        self.credentials.apply(&headers)?;
        if let Some(version) = &self.version {
            headers
                .set("MCP-Protocol-Version", version)
                .map_err(|_| FailureCode::InvalidConfig)?;
        }
        if let Some(id) = &self.id {
            headers
                .set("Mcp-Session-Id", id)
                .map_err(|_| FailureCode::InvalidConfig)?;
        }
        let mut init = RequestInit::new();
        init.with_method(method)
            .with_headers(headers.clone())
            .with_redirect(RequestRedirect::Manual);
        if let Some(payload) = payload {
            let text = payload.to_string();
            if text.len() > MAX_REQUEST_BYTES {
                return Err(FailureCode::BudgetExceeded);
            }
            headers
                .set("Content-Type", "application/json")
                .map_err(|_| FailureCode::InvalidConfig)?;
            init.with_headers(headers).with_body(Some(text.into()));
        }
        let request = Request::new_with_init(self.url.as_str(), &init)
            .map_err(|_| FailureCode::InvalidConfig)?;
        let response = Fetch::Request(request)
            .send_with_signal(self.signal)
            .await
            .map_err(|_| FailureCode::External)?;
        if (300..400).contains(&response.status_code()) {
            return Err(FailureCode::EgressDenied);
        }
        Ok(response)
    }

    async fn connect(&mut self) -> ClientResult<()> {
        let mut response = self
            .send(Method::Post, Some(protocol::initialize()))
            .await?;
        let result = read_rpc(&mut response, 1).await?;
        self.version = Some(protocol::negotiate(&result)?.to_owned());
        self.id = response
            .headers()
            .get("Mcp-Session-Id")
            .map_err(|_| FailureCode::InvalidResponse)?;
        if self.id.as_ref().is_some_and(|id| {
            id.is_empty() || id.len() > 1024 || !id.bytes().all(|byte| byte.is_ascii_graphic())
        }) {
            self.id = None;
            return Err(FailureCode::InvalidResponse);
        }
        let response = self
            .send(
                Method::Post,
                Some(json!({
                    "jsonrpc":"2.0","method":"notifications/initialized"
                })),
            )
            .await?;
        if response.status_code() != 202 {
            return Err(FailureCode::External);
        }
        Ok(())
    }

    async fn request(&self, id: u32, method: &str, params: Value) -> ClientResult<Value> {
        let mut response = self
            .send(Method::Post, Some(protocol::rpc(id, method, params)))
            .await?;
        read_rpc(&mut response, id).await
    }

    async fn discover(&self, allowed: &BTreeSet<String>) -> ClientResult<Value> {
        let mut tools = BTreeMap::new();
        let mut cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut output_bytes = 0;
        for id in 2..2 + MAX_LIST_PAGES {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |value| json!({"cursor":value}));
            let result = self.request(id, "tools/list", params).await?;
            let page = protocol::list_page(&result)?;
            for tool in page.tools {
                let name = tool["name"].as_str().unwrap();
                if allowed.contains(name) && !tools.contains_key(name) {
                    let contract = protocol::tool_contract(tool);
                    output_bytes += contract.to_string().len();
                    if output_bytes > protocol::MAX_OUTPUT_BYTES {
                        return Err(FailureCode::BudgetExceeded);
                    }
                    tools.insert(name.to_owned(), contract);
                }
            }
            if tools.len() == allowed.len() || page.cursor.is_none() {
                return Ok(
                    json!({"tools":tools.into_values().collect::<Vec<_>>(),"truncated":false}),
                );
            }
            cursor = page.cursor.map(str::to_owned);
            if !cursors.insert(cursor.clone()) {
                return Err(FailureCode::InvalidResponse);
            }
        }
        Ok(json!({"tools":tools.into_values().collect::<Vec<_>>(),"truncated":true}))
    }

    async fn close(&self, deadline: u64) {
        if self.id.is_some() && deadline.saturating_sub(now()) > 250 {
            let request = Box::pin(self.send(Method::Delete, None));
            let grace = Box::pin(Delay::from(Duration::from_millis(150)));
            let _ = select(request, grace).await;
        }
    }
}

async fn read_rpc(response: &mut Response, id: u32) -> ClientResult<Value> {
    if response.status_code() != 200 {
        return Err(FailureCode::External);
    }
    let content_type = response
        .headers()
        .get("Content-Type")
        .map_err(|_| FailureCode::InvalidResponse)?
        .unwrap_or_default();
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let sse = match media_type.as_str() {
        "text/event-stream" => true,
        "application/json" => false,
        _ => return Err(FailureCode::InvalidResponse),
    };
    let mut bytes = Vec::new();
    let mut total: usize = 0;
    let mut decoder = Sse::default();
    let mut stream = response
        .stream()
        .map_err(|_| FailureCode::InvalidResponse)?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| FailureCode::External)?;
        total = total.saturating_add(chunk.len());
        if total > MAX_RESPONSE_BYTES {
            return Err(FailureCode::BudgetExceeded);
        }
        if sse {
            for byte in chunk {
                if let Some(event) = decoder.push(byte)? {
                    if let Some(value) = protocol::rpc_result(event, id)? {
                        return Ok(value);
                    }
                }
            }
        } else {
            bytes.extend(chunk);
        }
    }
    if sse {
        return Err(FailureCode::InvalidResponse);
    }
    let document = serde_json::from_slice(&bytes).map_err(|_| FailureCode::InvalidResponse)?;
    protocol::rpc_result(document, id)?.ok_or(FailureCode::InvalidResponse)
}

#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    cr: bool,
    saw_line: bool,
}
impl Sse {
    fn push(&mut self, byte: u8) -> ClientResult<Option<Value>> {
        let cr = std::mem::replace(&mut self.cr, byte == b'\r');
        if cr && byte == b'\n' {
            return Ok(None);
        }
        if !matches!(byte, b'\r' | b'\n') {
            self.line.push(byte);
            return Ok(None);
        }
        if self.line.is_empty() && !self.data.is_empty() {
            let data = std::mem::take(&mut self.data);
            // Priming events and keepalives can have an empty data field.
            if data.iter().all(u8::is_ascii_whitespace) {
                return Ok(None);
            }
            return serde_json::from_slice(&data)
                .map(Some)
                .map_err(|_| FailureCode::InvalidResponse);
        }
        let line = if std::mem::replace(&mut self.saw_line, true) {
            &self.line
        } else {
            self.line
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.line)
        };
        if let Some(data) = line.strip_prefix(b"data:") {
            self.data.extend(data.strip_prefix(b" ").unwrap_or(data));
            self.data.push(b'\n');
        }
        self.line.clear();
        Ok(None)
    }
}

pub(crate) async fn execute(task: &Task, env: &Env, workspace: &str) -> Outcome {
    let fail = protocol::failed;
    let config = match protocol::config(&task.node.config) {
        Ok(config) => config,
        Err(code) => return fail(code),
    };
    let mut profiles = match profiles(env) {
        Ok(profiles) => profiles,
        Err(code) => return fail(code),
    };
    let Some(profile) = profiles.remove(&config.connection) else {
        return fail(FailureCode::MissingInput);
    };
    if !profile.workspace_ids.contains(workspace)
        || config
            .tool
            .as_ref()
            .is_some_and(|tool| !profile.allowed_tools.contains(tool))
    {
        return fail(FailureCode::EgressDenied);
    }
    if !profile.valid_tools() {
        return fail(FailureCode::InvalidConfig);
    }
    let credentials = match profile.credentials(env) {
        Ok(credentials) => credentials,
        Err(code) => return fail(code),
    };
    let url = match profile.url() {
        Ok(url) => url,
        Err(code) => return fail(code),
    };
    let arguments = if config.operation == protocol::Operation::Call {
        match config.arguments(&task.input) {
            Ok(arguments) => Some(arguments),
            Err(code) => return fail(code),
        }
    } else {
        None
    };
    let remaining = task.deadline_ms.saturating_sub(now());
    if remaining == 0 {
        return fail(FailureCode::Timeout);
    }
    let controller = AbortController::default();
    let signal = controller.signal();
    let call_dispatched = Cell::new(false);
    let run = Box::pin(async {
        if !egress_allowed(env, &url, &signal).await {
            return Err(FailureCode::EgressDenied);
        }
        let mut session = Session {
            url,
            credentials,
            version: None,
            id: None,
            signal: &signal,
        };
        let result = async {
            session.connect().await?;
            if let Some(arguments) = arguments {
                let tool = config.tool.as_deref().unwrap();
                call_dispatched.set(true);
                let result = session
                    .request(2, "tools/call", json!({"name":tool,"arguments":arguments}))
                    .await?;
                protocol::call_result(tool, result)
            } else {
                session.discover(&profile.allowed_tools).await
            }
        }
        .await;
        session.close(task.deadline_ms).await;
        let mut result = result?;
        let mut secrets = session.credentials.redactions();
        secrets.extend(session.id);
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        redact(&mut result, &secrets);
        protocol::bounded_output(result)
    });
    let timeout = Box::pin(Delay::from(Duration::from_millis(remaining)));
    let outcome = match select(run, timeout).await {
        Either::Left((result, _)) => result.map_or_else(fail, Outcome::success),
        Either::Right(_) if call_dispatched.get() => fail(FailureCode::OutcomeUnknown),
        Either::Right(_) => fail(FailureCode::Timeout),
    };
    controller.abort();
    outcome
}

async fn egress_allowed(env: &Env, url: &Url, signal: &AbortSignal) -> bool {
    let variable = |key| {
        env.var(key)
            .map(|value| value.to_string())
            .unwrap_or_default()
    };
    connectors_http::allowed_url(url, &variable("HTTP_ALLOWED_HOSTS"))
        && (connectors_http::private_url_opt_in(url, &variable("HTTP_PRIVATE_HOSTS"))
            || (connectors_http::public_url_destination(url)
                && crate::http::public_dns(url, signal).await.unwrap_or(false)))
}

/// An open session to one approved connection, for the AI Agent's tool calls. Only tools
/// that are both approved on the connection and chosen on the node can be described or
/// called.
pub(crate) struct Connection<'a> {
    session: Session<'a>,
    tools: BTreeSet<String>,
    next_id: u32,
}

impl<'a> Connection<'a> {
    pub(crate) async fn open(
        env: &Env,
        workspace: &str,
        alias: &str,
        tools: BTreeSet<String>,
        signal: &'a AbortSignal,
    ) -> ClientResult<Connection<'a>> {
        let mut profiles = profiles(env)?;
        let profile = profiles.remove(alias).ok_or(FailureCode::MissingInput)?;
        if !profile.workspace_ids.contains(workspace) || !tools.is_subset(&profile.allowed_tools) {
            return Err(FailureCode::EgressDenied);
        }
        if !profile.valid_tools() {
            return Err(FailureCode::InvalidConfig);
        }
        let credentials = profile.credentials(env)?;
        let url = profile.url()?;
        if !egress_allowed(env, &url, signal).await {
            return Err(FailureCode::EgressDenied);
        }
        let mut session = Session {
            url,
            credentials,
            version: None,
            id: None,
            signal,
        };
        session.connect().await?;
        Ok(Connection {
            session,
            tools,
            next_id: 2,
        })
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// The chosen tools' contracts, as `tools/list` describes them.
    pub(crate) async fn describe(&mut self) -> ClientResult<Vec<Value>> {
        let result = self.session.discover(&self.tools).await?;
        self.next_id += MAX_LIST_PAGES;
        Ok(result["tools"].as_array().cloned().unwrap_or_default())
    }

    pub(crate) async fn call(&mut self, tool: &str, arguments: Value) -> ClientResult<Value> {
        if !self.tools.contains(tool) {
            return Err(FailureCode::EgressDenied);
        }
        let id = self.id();
        let result = self
            .session
            .request(id, "tools/call", json!({"name":tool,"arguments":arguments}))
            .await?;
        let mut result = protocol::call_result(tool, result)?;
        let mut secrets = self.session.credentials.redactions();
        secrets.extend(self.session.id.clone());
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        redact(&mut result, &secrets);
        Ok(result)
    }

    pub(crate) async fn close(&self, deadline: u64) {
        self.session.close(deadline).await;
    }
}
