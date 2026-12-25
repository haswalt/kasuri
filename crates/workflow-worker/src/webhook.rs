//! Public webhook ingress is separate from browser management sessions.
use crate::{WorkflowWorkspace, api_error, now};
use connectors_webhook::{MAX_WEBHOOK_BYTES, bearer, hash, verify_signature, verify_signature_v2};
use futures_util::StreamExt;
use serde_json::{Value, json};
use worker::*;
struct DisconnectObserver {
    signal: AbortSignal,
    callback: worker::wasm_bindgen::closure::Closure<dyn FnMut()>,
    disconnected: std::rc::Rc<std::cell::Cell<bool>>,
}
impl DisconnectObserver {
    fn new(signal: AbortSignal) -> Result<Self> {
        use worker::wasm_bindgen::JsCast;
        let disconnected = std::rc::Rc::new(std::cell::Cell::new(signal.aborted()));
        let flag = disconnected.clone();
        let callback = worker::wasm_bindgen::closure::Closure::wrap(
            Box::new(move || flag.set(true)) as Box<dyn FnMut()>,
        );
        signal.add_event_listener_with_callback("abort", callback.as_ref().unchecked_ref())?;
        Ok(Self {
            signal,
            callback,
            disconnected,
        })
    }
}
impl Drop for DisconnectObserver {
    fn drop(&mut self) {
        use worker::wasm_bindgen::JsCast;
        let _ = self
            .signal
            .remove_event_listener_with_callback("abort", self.callback.as_ref().unchecked_ref());
    }
}
impl WorkflowWorkspace {
    /// The committed auth descriptor for an endpoint: `None` when the table has not
    /// been written yet (fall back to the full path), `Some(None)` when the endpoint
    /// is not registered.
    fn committed_webhook_auth(
        &self,
        endpoint: &str,
        legacy_workflow: Option<&str>,
    ) -> Result<Option<Option<workflow_service::WebhookAuth>>> {
        #[derive(serde::Deserialize)]
        struct Exists {
            present: u32,
        }
        let sql = self.state.storage().sql();
        let present = sql
            .exec(
                "SELECT count(*) AS present FROM sqlite_master WHERE type='table' AND name='webhook_auth'",
                None,
            )?
            .one::<Exists>()?
            .present;
        if present == 0 {
            return Ok(None);
        }
        #[derive(serde::Deserialize)]
        struct Row {
            body: String,
        }
        let rows = sql
            .exec(
                "SELECT body FROM webhook_auth WHERE endpoint_id=?",
                Some(vec![endpoint.into()]),
            )?
            .to_array::<Row>()?;
        let found = rows
            .iter()
            .filter_map(|row| serde_json::from_str::<workflow_service::WebhookAuth>(&row.body).ok())
            .find(|auth| legacy_workflow.is_none_or(|id| auth.workflow_id == id));
        Ok(Some(found))
    }
    /// Verify a delivery's credentials for one trigger configuration.
    fn authenticate_delivery(
        &self,
        req: &Request,
        body: &[u8],
        mode: &str,
        token_hash: &str,
        query_parameter: &str,
        signing_secret: &str,
    ) -> Result<bool> {
        Ok(match mode {
            "none" => true,
            "query" => {
                let url = req.url()?;
                let values: Vec<_> = url
                    .query_pairs()
                    .filter(|(key, _)| key == query_parameter)
                    .collect();
                values.len() == 1 && connectors_webhook::token(&values[0].1, token_hash)
            }
            "bearer" => bearer(
                &req.headers().get("Authorization")?.unwrap_or_default(),
                token_hash,
            ),
            mode @ ("hmac" | "hmac_sha256") => {
                let raw = self
                    .env
                    .secret("HTTP_SECRETS")
                    .map(|s| s.to_string())
                    .or_else(|_| self.env.var("HTTP_SECRETS").map(|s| s.to_string()))
                    .unwrap_or_default();
                // Plain or origin-bound entries both sign inbound webhooks.
                let secrets: std::collections::BTreeMap<String, String> =
                    connectors_http::installation_secrets(&raw)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(alias, secret)| (alias, secret.value))
                        .collect();
                let timestamp = req.headers().get("X-Kasuri-Timestamp")?.unwrap_or_default();
                let supplied = req.headers().get("X-Kasuri-Signature")?.unwrap_or_default();
                secrets.get(signing_secret).is_some_and(|secret| {
                    if mode == "hmac" {
                        let event = req
                            .headers()
                            .get("X-Kasuri-Event-Id")
                            .ok()
                            .flatten()
                            .unwrap_or_default();
                        verify_signature(
                            secret.as_bytes(),
                            &timestamp,
                            &event,
                            body,
                            &supplied,
                            now() / 1000,
                        )
                    } else {
                        verify_signature_v2(
                            secret.as_bytes(),
                            &timestamp,
                            body,
                            &supplied,
                            now() / 1000,
                        )
                    }
                })
            }
            _ => false,
        })
    }
    pub(crate) fn authorize_session(&self, token: &str) -> Result<bool> {
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(false);
        }
        let sql = self.state.storage().sql();
        sql.exec("CREATE TABLE IF NOT EXISTS session_auth (id INTEGER PRIMARY KEY CHECK(id=1), hash TEXT NOT NULL)",None)?;
        #[derive(serde::Deserialize)]
        struct Row {
            hash: String,
        }
        let rows = sql
            .exec("SELECT hash FROM session_auth WHERE id=1", None)?
            .to_array::<Row>()?;
        let digest = hash(token.as_bytes());
        if let Some(row) = rows.first() {
            use subtle::ConstantTimeEq;
            Ok(bool::from(row.hash.as_bytes().ct_eq(digest.as_bytes())))
        } else {
            // Fail closed if a partial restore kept public webhook routing but lost session auth.
            if {
                let workspace = self.load()?;
                !workspace.webhooks.is_empty()
                    || !workspace.workflows.is_empty()
                    || !workspace.management.is_null()
            } {
                return Ok(false);
            }
            sql.exec(
                "INSERT INTO session_auth(id,hash) VALUES(1,?)",
                Some(vec![digest.into()]),
            )?;
            Ok(true)
        }
    }
    pub(crate) async fn webhook_management(
        &self,
        path: &str,
        method: Method,
    ) -> Result<Option<Response>> {
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        if parts.len() < 4 || parts[0] != "api" || parts[1] != "workflows" || parts[3] != "webhook"
        {
            return Ok(None);
        }
        let id = parts[2];
        let mut workspace = self.load()?;
        let result = if method == Method::Get && parts.len() == 4 {
            workspace.webhook_info(id)
        } else if method == Method::Post && parts.len() == 5 && parts[4] == "rotate" {
            let namespace = self.env.durable_object("WORKSPACES")?;
            let endpoint = namespace.unique_id()?.to_string();
            let token = namespace.unique_id()?.to_string();
            match workspace.configure_webhook(id, endpoint, hash(token.as_bytes())) {
                Ok(mut value) => {
                    let name = workspace
                        .workflows
                        .iter()
                        .find(|w| w.graph.id == id)
                        .map(|w| w.graph.name.clone())
                        .unwrap_or_else(|| id.into());
                    workspace.record_audit(
                        "browser",
                        "webhook.credential_rotated",
                        id,
                        "succeeded",
                        now(),
                        "",
                    );
                    if let Some(event) = workspace.audit.last_mut() {
                        event["entity"] = json!({"type":"workflow","id":id,"name":name});
                        event["summary"] = json!(format!("{name}: webhook credential rotated"));
                    }
                    self.save(&mut workspace).await?;
                    if matches!(value["authentication"].as_str(), Some("bearer" | "query"))
                        || workspace
                            .workflows
                            .iter()
                            .find(|w| w.graph.id == id)
                            .and_then(|w| w.graph.nodes.iter().find(|n| n.kind == "Webhook"))
                            .is_some_and(|n| {
                                matches!(
                                    n.config.get("authentication").and_then(Value::as_str),
                                    Some("bearer" | "query")
                                )
                            })
                    {
                        value["token"] = json!(token)
                    }
                    Ok(value)
                }
                Err(error) => Err(error),
            }
        } else {
            return Ok(Some(api_error(404, "Route not found")?));
        };
        let response = match result {
            Ok(mut value) => {
                if let Some(endpoint) = value["endpointId"].as_str() {
                    let endpoint = endpoint.to_string();
                    value["path"] = json!(format!("/hooks/{}/{endpoint}", self.state.id()));
                }
                Response::from_json(&value)?
            }
            Err(error) => api_error(error.status, &error.message)?,
        };
        Ok(Some(response))
    }
    /// The methods and CORS origins of an active endpoint, from the committed
    /// auth records (or the workspace, for one saved before they existed).
    fn webhook_policy(
        &self,
        endpoint: &str,
        legacy_workflow: Option<&str>,
    ) -> Result<Option<(Vec<String>, Vec<String>)>> {
        let auth = match self.committed_webhook_auth(endpoint, legacy_workflow)? {
            Some(auth) => auth,
            None => self.load()?.webhook_auth().into_iter().find(|auth| {
                auth.endpoint_id == endpoint
                    && legacy_workflow.is_none_or(|id| auth.workflow_id == id)
            }),
        };
        Ok(auth
            .filter(|auth| auth.state == "active")
            .map(|auth| (auth.methods, auth.cors_origins)))
    }
    /// A webhook request: CORS preflight, the endpoint's method check, then
    /// delivery. Responses to an allowed browser origin carry CORS headers.
    pub(crate) async fn incoming_webhook(&self, req: Request) -> Result<Response> {
        use connectors_webhook::ingress;
        let path = req.url()?.path().to_string();
        let Some((endpoint, legacy_workflow)) = self.webhook_route(&path) else {
            return api_error(404, "Webhook not found");
        };
        let method = req.method().to_string().to_ascii_uppercase();
        let origin = req.headers().get("Origin")?;
        let policy = self.webhook_policy(&endpoint, legacy_workflow.as_deref())?;
        let allowed = origin
            .as_deref()
            .zip(policy.as_ref())
            .and_then(|(origin, (_, origins))| ingress::allowed_origin(origins, origin));
        let mut response = if method == "OPTIONS" {
            let requested = req
                .headers()
                .get("Access-Control-Request-Method")?
                .unwrap_or_default();
            match &policy {
                None => api_error(404, "Webhook not found")?,
                Some((methods, _)) if allowed.is_some() && methods.contains(&requested) => {
                    let mut response = Response::empty()?.with_status(204);
                    let headers = response.headers_mut();
                    headers.set("Access-Control-Allow-Methods", &methods.join(", "))?;
                    headers.set("Access-Control-Allow-Headers", ingress::ALLOWED_HEADERS)?;
                    headers.set("Access-Control-Max-Age", "600")?;
                    response
                }
                Some(_) => api_error(403, "This origin or method may not call this webhook")?,
            }
        } else if !ingress::METHODS.contains(&method.as_str()) {
            api_error(405, "Method not allowed")?
        } else if let Some((methods, _)) = policy.as_ref().filter(|(m, _)| !m.contains(&method)) {
            let mut response = api_error(405, "This webhook doesn't accept this method")?;
            response.headers_mut().set("Allow", &methods.join(", "))?;
            response
        } else {
            self.deliver_webhook(req, &method).await?
        };
        if let Some(allowed) = allowed {
            let headers = response.headers_mut();
            headers.set("Access-Control-Allow-Origin", &allowed)?;
            headers.append("Vary", "Origin")?;
        }
        Ok(response)
    }
    /// The endpoint and (for legacy URLs) workflow a webhook path addresses in
    /// this workspace.
    fn webhook_route(&self, path: &str) -> Option<(String, Option<String>)> {
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        let (workspace_id, legacy_workflow, endpoint) = match parts.as_slice() {
            ["hooks", workspace, endpoint] => (*workspace, None, *endpoint),
            ["api", "hooks", workspace, workflow, endpoint] => {
                (*workspace, Some(*workflow), *endpoint)
            }
            _ => return None,
        };
        (workspace_id == self.state.id().to_string())
            .then(|| (endpoint.to_owned(), legacy_workflow.map(str::to_owned)))
    }
    async fn deliver_webhook(&self, mut req: Request, method: &str) -> Result<Response> {
        let path = req.url()?.path().to_string();
        let Some((endpoint, legacy_workflow)) = self.webhook_route(&path) else {
            return api_error(404, "Webhook not found");
        };
        let (endpoint, legacy_workflow) = (endpoint.as_str(), legacy_workflow.as_deref());
        let content_type = req.headers().get("Content-Type")?.unwrap_or_default();
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let json_body = media_type == "application/json" || media_type.ends_with("+json");
        let mut body = Vec::new();
        // A request without a body (typically GET or DELETE) has no stream to read.
        if req.inner().body().is_some() {
            let mut stream = req.stream()?;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if body.len() + chunk.len() > MAX_WEBHOOK_BYTES {
                    return api_error(413, "Webhook payload exceeds 32 KiB");
                }
                body.extend(chunk);
            }
        }
        // Reject unknown endpoints and bad credentials from the committed auth table
        // before loading the workspace, so failed requests stay cheap. Accepted
        // deliveries are authenticated again below against the loaded workspace.
        if let Some(auth) = self.committed_webhook_auth(endpoint, legacy_workflow)? {
            match auth.as_ref().map(|a| a.state.as_str()) {
                None | Some("missing") => return api_error(404, "Webhook not found"),
                Some("active") => {}
                Some(_) => return api_error(404, "Webhook is not active"),
            }
            let auth = auth.unwrap();
            if !self.authenticate_delivery(
                &req,
                &body,
                &auth.authentication,
                &auth.token_hash,
                &auth.query_parameter,
                &auth.signing_secret,
            )? {
                return api_error(401, "Webhook authentication failed");
            }
        }
        // Reload after all network/body awaits. Authentication headers never enter workflow input.
        let mut workspace = self.load()?;
        let registration = match workspace.webhooks.iter().find(|w| {
            w.endpoint_id == endpoint && legacy_workflow.is_none_or(|id| w.workflow_id == id)
        }) {
            Some(r) => r,
            None => return api_error(404, "Webhook not found"),
        };
        let id = registration.workflow_id.clone();
        let id = id.as_str();
        let doc = match workspace.live_document(id) {
            Ok(doc) => doc,
            Err(_) => return api_error(404, "Webhook not found"),
        };
        if doc.status != workflow_service::Publication::Active {
            return api_error(404, "Webhook is not active");
        }
        let trigger = doc.graph.nodes.iter().find(|n| n.kind == "Webhook");
        let Some(trigger) = trigger else {
            return api_error(404, "Webhook is not active");
        };
        let text = |key: &str, default: &str| {
            trigger
                .config
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_string()
        };
        let authenticated = self.authenticate_delivery(
            &req,
            &body,
            &text("authentication", "bearer"),
            &registration.token_hash,
            &text("queryParameter", "key"),
            &text("signingSecret", ""),
        )?;
        if !authenticated {
            return api_error(401, "Webhook authentication failed");
        }
        // The committed records may predate the setting: the live trigger decides.
        if !connectors_webhook::ingress::methods(&trigger.config)
            .unwrap_or_default()
            .iter()
            .any(|m| m == method)
        {
            return api_error(405, "This webhook doesn't accept this method");
        }
        let mut context = match connectors_webhook::context::capture(
            &trigger.config,
            method,
            &path,
            req.headers().entries(),
            req.url()?
                .query_pairs()
                .map(|(key, value)| (key.into_owned(), value.into_owned())),
        ) {
            Ok(context) => context,
            Err(connectors_webhook::context::ContextError::BudgetExceeded) => {
                return api_error(413, "Selected request metadata exceeds context budget");
            }
            Err(_) => return api_error(400, "Invalid request context selection"),
        };
        if doc.graph.nodes.iter().any(|n| {
            n.kind == "Request Context"
                && n.config.get("part").and_then(serde_json::Value::as_str) == Some("raw_body")
        }) {
            let text = match std::str::from_utf8(&body) {
                Ok(text) => text,
                Err(_) => return api_error(400, "Webhook body must be UTF-8"),
            };
            context["rawBody"] = json!(text);
        }
        let text = match std::str::from_utf8(&body) {
            Ok(text) => text,
            Err(_) => return api_error(400, "Webhook body must be UTF-8"),
        };
        let payload = if body.is_empty() && matches!(method, "GET" | "DELETE") {
            // Nothing was sent: read the query or headers through Request Context.
            Value::Null
        } else if json_body {
            serde_json::from_slice(&body).unwrap_or_else(|_| json!(text))
        } else {
            json!(text)
        };
        let run_id = self
            .env
            .durable_object("WORKSPACES")?
            .unique_id()?
            .to_string();
        match workspace.receive_webhook_context(id, endpoint, payload, now(), &run_id, context) {
            Ok(value) => {
                self.save(&mut workspace).await?;
                // The run may already have finished and been archived.
                if workspace
                    .find_run(&run_id)
                    .map_err(crate::internal)?
                    .is_some_and(|r| {
                        r.webhook_response
                            .as_ref()
                            .is_some_and(|w| w.deadline_ms.is_some())
                    })
                {
                    self.keep_webhook_response(&run_id, req.signal()).await
                } else {
                    let mut response = Response::from_json(&value)?.with_status(202);
                    response.headers_mut().set("Cache-Control", "no-store")?;
                    Ok(response)
                }
            }
            Err(error) => api_error(error.status, &error.message),
        }
    }
    async fn keep_webhook_response(&self, id: &str, signal: AbortSignal) -> Result<Response> {
        // The bounded responder outlives cancellation of its awaiting HTTP future,
        // so client disconnect can be recorded without cancelling the durable run.
        use worker::wasm_bindgen::JsCast;
        let raw: &worker::wasm_bindgen::JsValue = self.state.as_raw().as_ref();
        let host = WorkflowWorkspace {
            state: State::from(
                raw.clone()
                    .unchecked_into::<worker::worker_sys::DurableObjectState>(),
            ),
            env: self.env.clone(),
            cache: self.cache.clone(),
        };
        let id = id.to_string();
        let result = std::rc::Rc::new(std::cell::RefCell::new(None));
        let wake = std::rc::Rc::new(std::cell::RefCell::new(None::<std::task::Waker>));
        let output = result.clone();
        let notify = wake.clone();
        self.state.wait_until(async move {
            let response = host.await_webhook_response(&id, signal).await;
            *output.borrow_mut() = Some(response);
            if let Some(waker) = notify.borrow_mut().take() {
                waker.wake()
            }
        });
        futures_util::future::poll_fn(move |cx| {
            if let Some(result) = result.borrow_mut().take() {
                return std::task::Poll::Ready(result);
            }
            *wake.borrow_mut() = Some(cx.waker().clone());
            std::task::Poll::Pending
        })
        .await
    }
    async fn await_webhook_response(&self, id: &str, signal: AbortSignal) -> Result<Response> {
        let observer = DisconnectObserver::new(signal)?;
        loop {
            let disconnected = observer.disconnected.get() || observer.signal.aborted();
            // A run executing in a run object holds its own response window: ask
            // it, as the workspace would be asked. Its reply is saved there before
            // it returns.
            if let Some(reply) = self.remote_webhook_reply(id, disconnected).await? {
                if matches!(reply, workflow_service::WebhookReply::Pending) {
                    Delay::from(std::time::Duration::from_millis(100)).await;
                    continue;
                }
                return webhook_reply_response(id, reply);
            }
            // Always reload: alarms and management requests can advance or cancel
            // this run while the original request is awaiting its response.
            let mut workspace = self.load()?;
            let reply = workspace
                .webhook_reply(id, now(), disconnected)
                .map_err(crate::internal)?;
            if matches!(reply, workflow_service::WebhookReply::Pending) {
                Delay::from(std::time::Duration::from_millis(100)).await;
                continue;
            }
            // No await or network write occurs before the submission checkpoint.
            self.save(&mut workspace).await?;
            return webhook_reply_response(id, reply);
        }
    }
    /// The reply for a run executing in a run object, or `None` if the run isn't
    /// active in one (then the workspace has its final state). A run object that
    /// can't answer yet (its start is being retried) counts as pending until the
    /// response window's deadline.
    async fn remote_webhook_reply(
        &self,
        id: &str,
        disconnected: bool,
    ) -> Result<Option<workflow_service::WebhookReply>> {
        let sql = self.state.storage().sql();
        let Some(root) = crate::storage::tables(&sql)
            .remote_active_root(id)
            .map_err(crate::storage::store_error)?
        else {
            return Ok(None);
        };
        let stub = self
            .env
            .durable_object("RUNS")?
            .id_from_name(&format!("{}/{root}", self.state.id()))?
            .get_stub()?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post).with_body(Some(
            json!({"run": id, "disconnected": disconnected})
                .to_string()
                .into(),
        ));
        let answered = match stub
            .fetch_with_request(Request::new_with_init("https://run/reply", &init)?)
            .await
        {
            Ok(mut response) if response.status_code() == 200 => response.json().await.ok(),
            _ => None,
        };
        if let Some(reply) = answered {
            return Ok(Some(reply));
        }
        let deadline = self
            .load()?
            .find_run(id)
            .map_err(crate::internal)?
            .and_then(|r| r.webhook_response.as_ref().and_then(|w| w.deadline_ms));
        Ok(Some(if deadline.is_some_and(|at| now() >= at) {
            workflow_service::WebhookReply::TimedOut
        } else {
            workflow_service::WebhookReply::Pending
        }))
    }
}

/// The HTTP response a webhook reply becomes.
fn webhook_reply_response(id: &str, reply: workflow_service::WebhookReply) -> Result<Response> {
    let mut response = match reply {
        workflow_service::WebhookReply::Response(spec) => {
            let mut response = if matches!(spec.status, 204 | 205 | 304) {
                Response::empty()?
            } else if spec.response_type == "text" {
                Response::ok(spec.body.as_str().unwrap_or_default())?
            } else {
                Response::from_json(&spec.body)?
            };
            response = response.with_status(spec.status);
            response.headers_mut().set(
                "Content-Type",
                if spec.response_type == "text" {
                    "text/plain; charset=utf-8"
                } else {
                    "application/json"
                },
            )?;
            for (name, value) in spec.headers {
                response.headers_mut().set(&name, &value)?;
            }
            response
        }
        workflow_service::WebhookReply::TimedOut => {
            Response::from_json(&json!({"runId":id,"error":"webhook_response_timeout"}))?
                .with_status(504)
        }
        workflow_service::WebhookReply::Disconnected => Response::empty()?.with_status(499),
        workflow_service::WebhookReply::NoResponse => {
            Response::from_json(&json!({"runId":id,"error":"workflow_completed_without_response"}))?
                .with_status(502)
        }
        workflow_service::WebhookReply::Failed => {
            Response::from_json(&json!({"runId":id,"error":"workflow_failed_before_response"}))?
                .with_status(500)
        }
        _ => Response::from_json(&json!({"runId":id,"error":"response_window_unavailable"}))?
            .with_status(409),
    };
    response.headers_mut().set("Cache-Control", "no-store")?;
    response
        .headers_mut()
        .set("X-Content-Type-Options", "nosniff")?;
    response.headers_mut().set("X-Kasuri-Run-Id", id)?;
    Ok(response)
}
