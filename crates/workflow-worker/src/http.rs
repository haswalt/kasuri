//! Outbound HTTP execution. Checkpoint dispatch before calling this function.
use connector_sdk::{FailureCode, Outcome, Task};
use connectors_http::{MAX_RESPONSE_BYTES, RequestSpec, failure};
use futures_util::{
    StreamExt,
    future::{Either, select},
};
use std::time::Duration;
use worker::*;
pub(crate) async fn public_dns(url: &Url, signal: &AbortSignal) -> Result<bool> {
    let Some(host) = url.host_str() else {
        return Ok(false);
    };
    if host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok()
    {
        return Ok(true);
    }
    let mut found = false;
    for kind in ["A", "AAAA"] {
        let mut endpoint = Url::parse("https://cloudflare-dns.com/dns-query").unwrap();
        endpoint
            .query_pairs_mut()
            .append_pair("name", host)
            .append_pair("type", kind);
        let headers = Headers::new();
        headers.set("Accept", "application/dns-json")?;
        let mut init = RequestInit::new();
        init.with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let mut response = Fetch::Request(Request::new_with_init(endpoint.as_str(), &init)?)
            .send_with_signal(signal)
            .await?;
        if response.status_code() != 200 {
            return Ok(false);
        }
        let mut body = Vec::new();
        let mut stream = response.stream()?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() + chunk.len() > 16_384 {
                return Ok(false);
            }
            body.extend(chunk);
        }
        let value: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return Ok(false),
        };
        if value["Status"] != 0 {
            return Ok(false);
        }
        if let Some(answers) = value["Answer"].as_array() {
            for answer in answers {
                if matches!(answer["type"].as_u64(), Some(1 | 28)) {
                    let Some(ip) = answer["data"].as_str().and_then(|s| s.parse().ok()) else {
                        return Ok(false);
                    };
                    if !connectors_http::public_ip(ip) {
                        return Ok(false);
                    }
                    found = true;
                }
            }
        }
    }
    Ok(found)
}
async fn prepare(
    task: &Task,
    spec: &RequestSpec,
    env: &Env,
    workspace: &str,
    signal: &AbortSignal,
) -> Result<Outcome> {
    let url = Url::parse(&spec.url).unwrap();
    let private_hosts = env
        .var("HTTP_PRIVATE_HOSTS")
        .map(|v| v.to_string())
        .unwrap_or_default();
    if !connectors_http::private_opt_in(spec, &private_hosts)
        && (!connectors_http::public_destination(spec)
            || !public_dns(&url, signal).await.unwrap_or(false))
    {
        return Ok(failure(FailureCode::EgressDenied, false));
    }
    let references = spec
        .secret_headers
        .values()
        .chain(spec.basic.iter().map(|(_, reference)| reference));
    let needs_installation_secrets = references
        .clone()
        .any(|reference| connectors_http::managed_secret(reference).is_none());
    let origin = url.origin().ascii_serialization();
    let mut secrets = std::collections::BTreeMap::new();
    if needs_installation_secrets {
        // Workspaces are otherwise anonymous browser capabilities. Never expose installation
        // credentials to arbitrary public workflow authors merely because they know an alias.
        let authentication = env
            .secret("BASIC_AUTH")
            .map(|v| v.to_string())
            .or_else(|_| env.var("BASIC_AUTH").map(|v| v.to_string()))
            .unwrap_or_default();
        if authentication.trim().is_empty() {
            return Ok(failure(FailureCode::EgressDenied, false));
        }
        let raw = env
            .secret("HTTP_SECRETS")
            .map(|v| v.to_string())
            .or_else(|_| env.var("HTTP_SECRETS").map(|v| v.to_string()))
            .unwrap_or_default();
        let Ok(installation) = connectors_http::installation_secrets(&raw) else {
            return Ok(failure(FailureCode::MissingInput, false));
        };
        let allowed_hosts = env
            .var("HTTP_ALLOWED_HOSTS")
            .map(|v| v.to_string())
            .unwrap_or_default();
        for reference in references.clone() {
            if connectors_http::managed_secret(reference).is_some() {
                continue;
            }
            let Some(secret) = installation.get(reference) else {
                continue;
            };
            // An installation credential goes only where the operator bound it,
            // never to whatever host a workflow names.
            if !secret.sendable_to(&origin, &allowed_hosts) {
                return Ok(Outcome::Failed {
                    failure: connector_sdk::Failure::permanent(FailureCode::EgressDenied)
                        .with_detail(
                            "",
                            "This installation secret isn't bound to this destination. Add its origin to the alias's \"origins\" in HTTP_SECRETS, or use a workspace secret.",
                        ),
                });
            }
            secrets.insert(reference.clone(), secret.value.clone());
        }
    }
    for reference in references {
        if let Some((prefix, alias)) = connectors_http::managed_secret(reference) {
            let value = match crate::secrets::resolve(env, workspace, &origin, alias).await {
                Ok(value) => value,
                Err(code) => return Ok(failure(code, false)),
            };
            secrets.insert(reference.clone(), format!("{prefix}{value}"));
        }
    }
    let (headers, redactions) = match connectors_http::authorization_headers(spec, &secrets) {
        Ok(v) => v,
        Err(code) => return Ok(failure(code, false)),
    };
    let mut authorized = spec.clone();
    authorized.headers = headers;
    let files = match &spec.body {
        Some(body) => {
            match crate::files::load_bytes(env, workspace, body.files().into_iter()).await {
                Ok(files) => files,
                Err(code) => return Ok(failure(code, false)),
            }
        }
        None => Vec::new(),
    };
    let mut outcome = request(task, &authorized, files, env, workspace, signal).await?;
    if let Outcome::Complete { output, .. } = &mut outcome {
        connectors_http::redact(output, &redactions);
        if output.to_string().len() > 65_536 {
            return Ok(failure(FailureCode::BudgetExceeded, false));
        }
    }
    Ok(outcome)
}
async fn request(
    task: &Task,
    spec: &RequestSpec,
    files: Vec<Vec<u8>>,
    env: &Env,
    workspace: &str,
    signal: &AbortSignal,
) -> Result<Outcome> {
    use connectors_http::Body;
    let headers = Headers::new();
    for (name, value) in &spec.headers {
        headers.set(name, value)?;
    }
    headers.set("Idempotency-Key", &task.idempotency_key)?;
    let body: Option<Vec<u8>> = match &spec.body {
        None => None,
        Some(Body::Text(text)) => Some(text.clone().into_bytes()),
        Some(Body::File(_)) => files.into_iter().next(),
        Some(Body::Multipart(parts)) => {
            let slices: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
            let boundary = connectors_http::boundary(&task.idempotency_key, &slices);
            headers.set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )?;
            Some(connectors_http::encode_multipart(parts, &files, &boundary))
        }
    };
    let mut init = RequestInit::new();
    init.with_method(Method::from(spec.method.clone()))
        .with_headers(headers)
        .with_redirect(RequestRedirect::Manual);
    if let Some(body) = body {
        let array = js_sys::Uint8Array::from(body.as_slice());
        init.with_body(Some(array.into()));
    }
    let mut response = Fetch::Request(Request::new_with_init(&spec.url, &init)?)
        .send_with_signal(signal)
        .await?;
    let status = response.status_code();
    if !(200..300).contains(&status) {
        return Ok(connectors_http::with_retry_after(
            connectors_http::response(task, spec, status, None, &[]),
            response.headers().get("Retry-After")?.as_deref(),
            Date::now().as_millis(),
        ));
    }
    let to_file = spec.response_type == "file";
    let limit = if to_file {
        workflow_files::MAX_FILE_BYTES as usize
    } else {
        MAX_RESPONSE_BYTES
    };
    if response
        .headers()
        .get("Content-Length")?
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|size| size > limit)
    {
        return Ok(failure(FailureCode::BudgetExceeded, false));
    }
    let content_type = response.headers().get("Content-Type")?;
    let mut bytes = Vec::new();
    if spec.method != "HEAD" && status != 204 {
        let mut stream = response.stream()?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Ok(failure(FailureCode::BudgetExceeded, false));
            }
            bytes.extend(chunk);
        }
    }
    if to_file && spec.method != "HEAD" && status != 204 && !bytes.is_empty() {
        let name = connectors_http::download_name(
            response.headers().get("Content-Disposition")?.as_deref(),
            &spec.url,
        );
        return Ok(
            match crate::files::store_download(env, workspace, name, bytes).await {
                Ok(file) => connectors_http::file_response(status, content_type.as_deref(), &file),
                Err(code) => failure(code, false),
            },
        );
    }
    Ok(connectors_http::response(
        task,
        spec,
        status,
        content_type.as_deref(),
        &bytes,
    ))
}
pub async fn execute(task: &Task, env: &Env, workspace: &str) -> Outcome {
    let spec = match connectors_http::validate(task) {
        Ok(v) => v,
        Err(code) => return failure(code, false),
    };
    let hosts = env
        .var("HTTP_ALLOWED_HOSTS")
        .map(|v| v.to_string())
        .unwrap_or_default();
    if !connectors_http::allowed(&spec, &hosts) {
        return failure(FailureCode::EgressDenied, false);
    }
    let remaining = task.deadline_ms.saturating_sub(Date::now().as_millis());
    if remaining == 0 {
        return failure(FailureCode::Timeout, connectors_http::is_read(task));
    }
    let controller = AbortController::default();
    let signal = controller.signal();
    let fetch = Box::pin(prepare(task, &spec, env, workspace, &signal));
    let timeout = Box::pin(Delay::from(Duration::from_millis(remaining)));
    let outcome = match select(fetch, timeout).await {
        Either::Left((result, _)) => result.unwrap_or_else(|_| {
            failure(
                if connectors_http::is_read(task) {
                    FailureCode::External
                } else {
                    FailureCode::OutcomeUnknown
                },
                connectors_http::is_read(task),
            )
        }),
        Either::Right((_, _)) => failure(FailureCode::Timeout, connectors_http::is_read(task)),
    };
    // Also cancel the body stream on oversize or any early return.
    controller.abort();
    outcome
}
