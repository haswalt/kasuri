//! Runtime-independent HTTP configuration, policy and response handling.
use base64::{Engine, engine::general_purpose::STANDARD};
use connector_sdk::{Failure, FailureCode, NodeManifest, Outcome, Task};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};
use url::{Host, Url};
pub const MAX_RESPONSE_BYTES: usize = 32_768;
pub const MAX_REQUEST_BYTES: usize = 32_768;
/// Fields in one multipart body.
pub const MAX_MULTIPART_PARTS: usize = 32;
pub use workflow_files::FileReference;
/// What a request sends. Text bodies (JSON, text and form) are ready to send;
/// file bytes are loaded by the host from the workspace's private storage.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Text(String),
    File(FileReference),
    Multipart(Vec<Part>),
}
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Text { name: String, value: String },
    File { name: String, file: FileReference },
}
impl Body {
    /// Files the host must load, in the order [`encode_multipart`] takes them.
    pub fn files(&self) -> Vec<&FileReference> {
        match self {
            Body::Text(_) => vec![],
            Body::File(file) => vec![file],
            Body::Multipart(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    Part::File { file, .. } => Some(file),
                    Part::Text { .. } => None,
                })
                .collect(),
        }
    }
}
#[derive(Clone)]
pub struct RequestSpec {
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub secret_headers: BTreeMap<String, String>,
    pub basic: Option<(String, String)>,
    pub body: Option<Body>,
    pub response_type: String,
}
pub fn failure(code: FailureCode, retryable: bool) -> Outcome {
    Outcome::Failed {
        failure: Failure::new(code, retryable),
    }
}
pub fn is_read(task: &Task) -> bool {
    matches!(
        task.node
            .config
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase()
            .as_str(),
        "GET" | "HEAD"
    )
}
fn parse(value: &Value) -> Option<Value> {
    match value {
        Value::String(s) => serde_json::from_str(s).ok(),
        v => Some(v.clone()),
    }
}
fn resolve(value: &Value, input: &Value) -> Option<Value> {
    match value {
        Value::Object(map) if map.len() == 1 && map.contains_key("$input") => {
            input.pointer(map["$input"].as_str()?).cloned()
        }
        Value::Object(map) => Some(Value::Object(
            map.iter()
                .map(|(k, v)| Some((k.clone(), resolve(v, input)?)))
                .collect::<Option<_>>()?,
        )),
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .map(|v| resolve(v, input))
                .collect::<Option<_>>()?,
        )),
        v => Some(v.clone()),
    }
}
pub fn validate(task: &Task) -> Result<RequestSpec, FailureCode> {
    let config = &task.node.config;
    let mut url = Url::parse(
        config
            .get("url")
            .and_then(Value::as_str)
            .ok_or(FailureCode::InvalidConfig)?,
    )
    .map_err(|_| FailureCode::InvalidConfig)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.host().is_none()
    {
        return Err(FailureCode::InvalidConfig);
    }
    let method = config
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    if !matches!(
        method.as_str(),
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE"
    ) {
        return Err(FailureCode::InvalidConfig);
    }
    // Until external write reconciliation exists, write attempts cannot be retried automatically.
    if !is_read(task) && task.node.retry.max_attempts != 1 {
        return Err(FailureCode::InvalidConfig);
    }
    if let Some(query) = config.get("query").filter(|v| v.as_str() != Some("")) {
        let value = parse(query)
            .and_then(|v| resolve(&v, &task.input))
            .ok_or(FailureCode::InvalidConfig)?;
        let object = value.as_object().ok_or(FailureCode::InvalidConfig)?;
        for (key, value) in object {
            let value = match value {
                Value::String(s) => s.clone(),
                Value::Null | Value::Bool(_) | Value::Number(_) => value.to_string(),
                _ => return Err(FailureCode::InvalidConfig),
            };
            url.query_pairs_mut().append_pair(key, &value);
        }
    }
    let authentication = config
        .get("authentication")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let mut headers = BTreeMap::new();
    let mut secret_headers = BTreeMap::new();
    headers.insert("accept".into(), "application/json".into());
    if let Some(value) = config.get("headers").filter(|v| v.as_str() != Some("")) {
        let value = parse(value).ok_or(FailureCode::InvalidConfig)?;
        for (name, value) in value.as_object().ok_or(FailureCode::InvalidConfig)? {
            let name = name.to_ascii_lowercase();
            if !valid_header_name(&name)
                || reserved_header(&name)
                || headers.contains_key(&name) && name != "accept"
                || secret_headers.contains_key(&name)
            {
                return Err(FailureCode::InvalidConfig);
            }
            if let Some(alias) = value
                .as_object()
                .filter(|v| v.len() == 1)
                .and_then(|v| v.get("$secret"))
                .and_then(Value::as_str)
            {
                if !valid_secret_name(alias) && managed_secret(alias).is_none() {
                    return Err(FailureCode::InvalidConfig);
                }
                secret_headers.insert(name, alias.into());
            } else if let Some(reference) = value.as_str().filter(|s| managed_secret(s).is_some()) {
                secret_headers.insert(name, reference.into());
            } else {
                if sensitive_header(&name)
                    && !(matches!(authentication, "none" | "") && custom_auth_header(&name))
                {
                    return Err(FailureCode::InvalidConfig);
                }
                let value = value
                    .as_str()
                    .filter(|s| valid_header_value(s))
                    .ok_or(FailureCode::InvalidConfig)?;
                headers.insert(name, value.into());
            }
        }
    }
    let basic = match authentication {
        "none" | "" => None,
        "basic" => {
            if headers.contains_key("authorization") || secret_headers.contains_key("authorization")
            {
                return Err(FailureCode::InvalidConfig);
            }
            let username = config
                .get("username")
                .and_then(Value::as_str)
                .filter(|s| !s.contains(':') && valid_header_value(s))
                .ok_or(FailureCode::InvalidConfig)?;
            let password = config
                .get("passwordSecret")
                .and_then(Value::as_str)
                .filter(|s| {
                    valid_secret_name(s)
                        || managed_secret(s).is_some_and(|(prefix, _)| prefix.is_empty())
                })
                .ok_or(FailureCode::InvalidConfig)?;
            Some((username.into(), password.into()))
        }
        _ => return Err(FailureCode::InvalidConfig),
    };
    let body_type = config
        .get("bodyType")
        .and_then(Value::as_str)
        .unwrap_or("json");
    if !matches!(body_type, "json" | "text" | "form" | "file" | "multipart") {
        return Err(FailureCode::InvalidConfig);
    }
    let body = if let Some(value) = config.get("body").filter(|v| v.as_str() != Some("")) {
        if is_read(task) {
            return Err(FailureCode::InvalidConfig);
        }
        let (body, content_type) = request_body(body_type, value, &task.input)?;
        if !secret_headers.contains_key("content-type") {
            match &body {
                // The host sets the boundary; a configured type would break it.
                Body::Multipart(_) => {
                    headers.remove("content-type");
                }
                _ => {
                    headers.entry("content-type".into()).or_insert(content_type);
                }
            }
        } else if matches!(body, Body::Multipart(_)) {
            return Err(FailureCode::InvalidConfig);
        }
        Some(body)
    } else {
        None
    };
    let response_type = config
        .get("responseType")
        .and_then(Value::as_str)
        .unwrap_or("json");
    if !matches!(response_type, "json" | "text" | "file") {
        return Err(FailureCode::InvalidConfig);
    }
    if url.as_str().len() > 8192 {
        return Err(FailureCode::BudgetExceeded);
    }
    Ok(RequestSpec {
        url: url.to_string(),
        method,
        headers,
        secret_headers,
        basic,
        body,
        response_type: response_type.into(),
    })
}
/// Build a request body of `body_type` from the configured value, with the
/// content type it implies.
fn request_body(
    body_type: &str,
    value: &Value,
    input: &Value,
) -> Result<(Body, String), FailureCode> {
    let text_limit = |text: String| {
        if text.len() > MAX_REQUEST_BYTES {
            Err(FailureCode::BudgetExceeded)
        } else {
            Ok(text)
        }
    };
    // Text bodies may be typed directly into the editor, so a string that
    // isn't JSON is the text itself.
    let resolved = match (body_type, value) {
        ("text", Value::String(raw)) if serde_json::from_str::<Value>(raw).is_err() => {
            Value::String(raw.clone())
        }
        _ => parse(value)
            .and_then(|v| resolve(&v, input))
            .ok_or(FailureCode::InvalidConfig)?,
    };
    match body_type {
        "json" => Ok((
            Body::Text(text_limit(resolved.to_string())?),
            "application/json".into(),
        )),
        "text" => {
            let text = resolved.as_str().ok_or(FailureCode::InvalidConfig)?;
            Ok((
                Body::Text(text_limit(text.to_owned())?),
                "text/plain; charset=utf-8".into(),
            ))
        }
        "form" => {
            let fields = resolved.as_object().ok_or(FailureCode::InvalidConfig)?;
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            for (name, value) in fields {
                for item in scalar_items(value)? {
                    form.append_pair(name, &item);
                }
            }
            Ok((
                Body::Text(text_limit(form.finish())?),
                "application/x-www-form-urlencoded".into(),
            ))
        }
        "file" => {
            let file = file_reference(&resolved).ok_or(FailureCode::InvalidConfig)?;
            let content_type = file.content_type.clone();
            Ok((Body::File(file), content_type))
        }
        _ => {
            let fields = resolved.as_object().ok_or(FailureCode::InvalidConfig)?;
            let mut parts = Vec::new();
            let (mut text_bytes, mut file_bytes, mut files) = (0usize, 0u64, 0usize);
            for (name, value) in fields {
                let items: Vec<&Value> = match value {
                    Value::Array(items) => items.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    if let Some(file) = file_reference(item) {
                        files += 1;
                        file_bytes += file.size;
                        parts.push(Part::File {
                            name: name.clone(),
                            file,
                        });
                    } else {
                        let value = scalar(item).ok_or(FailureCode::InvalidConfig)?;
                        text_bytes += name.len() + value.len();
                        parts.push(Part::Text {
                            name: name.clone(),
                            value,
                        });
                    }
                }
            }
            if parts.is_empty() || parts.len() > MAX_MULTIPART_PARTS {
                return Err(FailureCode::InvalidConfig);
            }
            if text_bytes > MAX_REQUEST_BYTES
                || files > workflow_files::MAX_MEDIA_ITEMS
                || file_bytes > workflow_files::MAX_MEDIA_BYTES
            {
                return Err(FailureCode::BudgetExceeded);
            }
            Ok((Body::Multipart(parts), "multipart/form-data".into()))
        }
    }
}
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
fn scalar_items(value: &Value) -> Result<Vec<String>, FailureCode> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| scalar(item).ok_or(FailureCode::InvalidConfig))
            .collect(),
        other => Ok(vec![scalar(other).ok_or(FailureCode::InvalidConfig)?]),
    }
}
fn file_reference(value: &Value) -> Option<FileReference> {
    serde_json::from_value::<FileReference>(value.clone())
        .ok()
        .filter(FileReference::valid)
}
/// A multipart boundary derived from the task's idempotency key, so retries
/// send identical bytes, and absent from every part.
pub fn boundary(idempotency_key: &str, parts: &[&[u8]]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut boundary = String::new();
    for round in 0u8.. {
        for byte in idempotency_key.bytes().chain([round]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        boundary = format!("kasuri-{hash:016x}{:016x}", hash.rotate_left(29));
        if !parts.iter().any(|part| {
            part.windows(boundary.len())
                .any(|window| window == boundary.as_bytes())
        }) {
            break;
        }
    }
    boundary
}
/// Quote a multipart field or file name as browsers do: escape `"`, CR and LF.
fn quoted(name: &str) -> String {
    name.replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}
/// A `multipart/form-data` body. `files` holds the bytes of each file part, in
/// order.
pub fn encode_multipart(parts: &[Part], files: &[Vec<u8>], boundary: &str) -> Vec<u8> {
    let mut body = Vec::new();
    let mut files = files.iter();
    for part in parts {
        body.extend(format!("--{boundary}\r\n").as_bytes());
        match part {
            Part::Text { name, value } => {
                body.extend(
                    format!(
                        "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                        quoted(name)
                    )
                    .as_bytes(),
                );
                body.extend(value.as_bytes());
            }
            Part::File { name, file } => {
                body.extend(
                    format!(
                        "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                        quoted(name),
                        quoted(&file.name),
                        file.content_type
                    )
                    .as_bytes(),
                );
                body.extend(files.next().map(Vec::as_slice).unwrap_or_default());
            }
        }
        body.extend(b"\r\n");
    }
    body.extend(format!("--{boundary}--\r\n").as_bytes());
    body
}
/// The output of a successful response saved as a file.
pub fn file_response(status: u16, content_type: Option<&str>, file: &FileReference) -> Outcome {
    Outcome::success(
        json!({"status":status,"contentType":content_type.map(|s|s.chars().take(256).collect::<String>()),"body":file}),
    )
}
/// A name for a downloaded file: the `Content-Disposition` filename, else the
/// URL's last path segment, else `download`.
pub fn download_name(disposition: Option<&str>, url: &str) -> String {
    let from_header = disposition.and_then(|value| {
        value.split(';').find_map(|param| {
            let (key, value) = param.trim().split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("filename")
                .then(|| value.trim().trim_matches('"').to_owned())
        })
    });
    let from_url = || {
        Url::parse(url)
            .ok()?
            .path_segments()?
            .next_back()
            .filter(|s| !s.is_empty())
            .map(|s| {
                url::form_urlencoded::parse(format!("n={s}").as_bytes())
                    .next()
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_else(|| s.to_owned())
            })
    };
    let mut name = String::new();
    for ch in from_header
        .or_else(from_url)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
    {
        if name.len() + ch.len_utf8() > 255 {
            break;
        }
        name.push(ch);
    }
    if name.trim().is_empty() {
        "download".into()
    } else {
        name
    }
}
fn listed(host: &str, hosts: &str) -> bool {
    hosts
        .split(',')
        .map(str::trim)
        .any(|entry| !entry.is_empty() && entry.eq_ignore_ascii_case(host.trim_matches(['[', ']'])))
}
pub fn allowed(spec: &RequestSpec, hosts: &str) -> bool {
    allowed_url(&Url::parse(&spec.url).unwrap(), hosts)
}
pub fn allowed_url(url: &Url, hosts: &str) -> bool {
    hosts.trim().is_empty() || private_url_opt_in(url, hosts)
}
pub fn private_opt_in(spec: &RequestSpec, hosts: &str) -> bool {
    private_url_opt_in(&Url::parse(&spec.url).unwrap(), hosts)
}
pub fn private_url_opt_in(url: &Url, hosts: &str) -> bool {
    url.host_str().is_some_and(|host| listed(host, hosts))
}
pub fn public_destination(spec: &RequestSpec) -> bool {
    public_url_destination(&Url::parse(&spec.url).unwrap())
}
pub fn public_url_destination(url: &Url) -> bool {
    match url.host() {
        None => false,
        Some(Host::Ipv4(ip)) => public_ip(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => public_ip(IpAddr::V6(ip)),
        Some(Host::Domain(host)) => {
            host.contains('.')
                && !host.ends_with('.')
                && ![
                    "localhost",
                    "local",
                    "internal",
                    "home",
                    "lan",
                    "invalid",
                    "test",
                    "onion",
                    "arpa",
                ]
                .iter()
                .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
                && !matches!(
                    host,
                    "metadata.google" | "metadata.azure.com" | "instance-data.ec2.internal"
                )
        }
    }
}
fn v4_public(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(matches!(a, 0 | 10 | 127)
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && (b == 168 || b == 0 || b == 2))
        || (a == 198 && (b == 18 || b == 19 || b == 51 && c == 100))
        || (a == 203 && b == 0 && c == 113))
}
fn v6_public(ip: Ipv6Addr) -> bool {
    if let Some(ip) = ip.to_ipv4_mapped() {
        return v4_public(ip);
    }
    let segments = ip.segments();
    // Only global unicast; exclude special-use, transition and documentation networks.
    (segments[0] & 0xe000) == 0x2000
        && !(segments[0] == 0x2001 && segments[1] < 0x200)
        && !(segments[0] == 0x2001 && segments[1] == 0xdb8)
        && segments[0] != 0x2002
        && !(segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
}
pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => v4_public(ip),
        IpAddr::V6(ip) => v6_public(ip),
    }
}
pub fn valid_secret_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
/// An entry of the installation's `HTTP_SECRETS` map: a plain string, or
/// `{"value": "...", "origins": ["https://api.example.com"]}` to bind it to the
/// destinations it may be sent to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationSecret {
    pub value: String,
    /// The HTTPS origins this secret may be sent to; `None` for a plain string.
    pub origins: Option<Vec<String>>,
}
impl InstallationSecret {
    /// Whether outbound HTTP may send this secret to `origin`. A bound secret goes
    /// only to its origins. A plain string is not bound to anything, so it is sent
    /// only when the operator restricts all egress with `HTTP_ALLOWED_HOSTS`;
    /// otherwise anyone who can run a workflow could send it to their own server.
    pub fn sendable_to(&self, origin: &str, allowed_hosts: &str) -> bool {
        match &self.origins {
            Some(origins) => origins.iter().any(|allowed| allowed == origin),
            None => !allowed_hosts.trim().is_empty(),
        }
    }
}
/// Parse the installation's `HTTP_SECRETS` JSON. Invalid JSON, a value that isn't
/// a string or `{value, origins}`, or an origin that isn't a bare HTTPS origin is
/// an error, so a typo never silently disables binding.
pub fn installation_secrets(raw: &str) -> Result<BTreeMap<String, InstallationSecret>, String> {
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let map: serde_json::Map<String, Value> =
        serde_json::from_str(raw).map_err(|_| "HTTP_SECRETS must be a JSON object".to_owned())?;
    map.into_iter()
        .map(|(alias, entry)| {
            let secret = match entry {
                Value::String(value) => InstallationSecret {
                    value,
                    origins: None,
                },
                Value::Object(object) => {
                    let value = object
                        .get("value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("HTTP_SECRETS.{alias} needs a string \"value\""))?;
                    let origins = object
                        .get("origins")
                        .and_then(Value::as_array)
                        .filter(|origins| !origins.is_empty())
                        .ok_or_else(|| format!("HTTP_SECRETS.{alias} needs a non-empty \"origins\" list"))?
                        .iter()
                        .map(|origin| {
                            origin
                                .as_str()
                                .and_then(|text| {
                                    let url = Url::parse(text).ok()?;
                                    (url.scheme() == "https"
                                        && url.origin().ascii_serialization() == text)
                                        .then(|| text.to_owned())
                                })
                                .ok_or_else(|| {
                                    format!("HTTP_SECRETS.{alias} origins must be HTTPS origins such as https://api.example.com")
                                })
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    InstallationSecret {
                        value: value.to_owned(),
                        origins: Some(origins),
                    }
                }
                _ => return Err(format!("HTTP_SECRETS.{alias} must be a string or {{value, origins}}")),
            };
            Ok((alias, secret))
        })
        .collect()
}
/// A credential-field expression. It is resolved by the HTTP host only.
pub fn managed_secret(reference: &str) -> Option<(&str, &str)> {
    let (prefix, expression) = if reference.starts_with("{{") {
        ("", reference)
    } else {
        let (scheme, expression) = reference.split_once(' ')?;
        if !valid_header_name(scheme) {
            return None;
        }
        (&reference[..scheme.len() + 1], expression)
    };
    let alias = expression
        .strip_prefix("{{")?
        .strip_suffix("}}")?
        .trim()
        .strip_prefix("secrets.")?;
    valid_secret_name(alias).then_some((prefix, alias))
}
fn valid_header_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}
pub fn valid_header_value(s: &str) -> bool {
    s.len() <= 8192 && s.bytes().all(|b| b == b'\t' || b >= 32 && b != 127)
}
fn reserved_header(s: &str) -> bool {
    matches!(
        s,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "te"
            | "trailer"
            | "upgrade"
            | "idempotency-key"
    ) || s.starts_with("proxy-")
        || s.starts_with("cf-")
        || s.starts_with("sec-")
        || s.starts_with("x-forwarded-")
        || s == "forwarded"
}
fn custom_auth_header(name: &str) -> bool {
    matches!(name, "authorization" | "x-api-key" | "api-key")
}
fn sensitive_header(s: &str) -> bool {
    custom_auth_header(s)
        || s == "cookie"
        || s.contains("token")
        || s.contains("secret")
        || s.ends_with("-key")
}
/// Resolve only in the network host, after checkpoints are saved. Never serialize this result.
pub fn authorization_headers(
    spec: &RequestSpec,
    secrets: &BTreeMap<String, String>,
) -> Result<(BTreeMap<String, String>, Vec<String>), FailureCode> {
    let mut headers = spec.headers.clone();
    let mut redactions = Vec::new();
    for (name, value) in &headers {
        if custom_auth_header(name) {
            redact_credential(name, value, &mut redactions);
        }
    }
    for (name, alias) in &spec.secret_headers {
        let value = secrets
            .get(alias)
            .filter(|s| valid_header_value(s))
            .ok_or(FailureCode::MissingInput)?;
        headers.insert(name.clone(), value.clone());
        redact_credential(name, value, &mut redactions);
        if let Some((prefix, _)) = managed_secret(alias) {
            redactions.extend(value.strip_prefix(prefix).map(str::to_owned));
        }
    }
    if let Some((username, alias)) = &spec.basic {
        let password = secrets.get(alias).ok_or(FailureCode::MissingInput)?;
        let pair = format!("{username}:{password}");
        let encoded = STANDARD.encode(pair.as_bytes());
        let value = format!("Basic {encoded}");
        if !valid_header_value(&value) {
            return Err(FailureCode::InvalidConfig);
        }
        headers.insert("authorization".into(), value.clone());
        redactions.extend([password.clone(), pair, encoded, value]);
    }
    redactions.retain(|s| !s.is_empty());
    redactions.sort_by_key(|s| std::cmp::Reverse(s.len()));
    Ok((headers, redactions))
}
fn redact_credential(name: &str, value: &str, redactions: &mut Vec<String>) {
    redactions.push(value.to_owned());
    if name == "cookie" {
        redactions.extend(value.split(';').filter_map(|part| {
            part.trim()
                .split_once('=')
                .map(|(_, token)| token.to_owned())
        }));
    }
    if name == "authorization"
        && let Some((scheme, token)) = value.split_once(' ')
    {
        let token = token.trim();
        redactions.push(token.to_owned());
        if scheme.eq_ignore_ascii_case("basic")
            && let Some(pair) = STANDARD
                .decode(token)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            if let Some((_, password)) = pair.split_once(':') {
                redactions.push(password.to_owned());
            }
            redactions.push(pair);
        }
    }
}
fn redact_text(text: &str, secrets: &[String]) -> String {
    let mut output = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        if let Some(secret) = secrets
            .iter()
            .filter(|s| !s.is_empty())
            .find(|s| text[cursor..].starts_with(s.as_str()))
        {
            output.push_str("[REDACTED]");
            cursor += secret.len();
        } else {
            let next = text[cursor..].chars().next().unwrap();
            output.push(next);
            cursor += next.len_utf8();
        }
    }
    output
}
pub fn redact(output: &mut Value, secrets: &[String]) {
    match output {
        Value::String(value) => *value = redact_text(value, secrets),
        Value::Array(items) => {
            for item in items {
                redact(item, secrets)
            }
        }
        Value::Object(map) => {
            let original = std::mem::take(map);
            for (key, mut value) in original {
                redact(&mut value, secrets);
                map.insert(redact_text(&key, secrets), value);
            }
        }
        value @ (Value::Number(_) | Value::Bool(_)) => {
            if secrets.iter().any(|s| *s == value.to_string()) {
                *value = Value::String("[REDACTED]".into());
            }
        }
        _ => {}
    }
}
pub fn response(
    task: &Task,
    spec: &RequestSpec,
    status: u16,
    content_type: Option<&str>,
    bytes: &[u8],
) -> Outcome {
    if bytes.len() > MAX_RESPONSE_BYTES {
        return failure(FailureCode::BudgetExceeded, false);
    }
    if !(200..300).contains(&status) {
        return failure(
            FailureCode::External,
            is_read(task) && (status == 408 || status == 429 || status >= 500),
        );
    }
    let body = if spec.method == "HEAD" || status == 204 || bytes.is_empty() {
        Value::Null
    } else if spec.response_type == "json" {
        match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(_) => return failure(FailureCode::InvalidResponse, false),
        }
    } else {
        match String::from_utf8(bytes.to_vec()) {
            Ok(s) => Value::String(s),
            Err(_) => return failure(FailureCode::InvalidResponse, false),
        }
    };
    // No upstream headers such as Set-Cookie or auth tokens are checkpointed.
    let output = json!({"status":status,"contentType":content_type.map(|s|s.chars().take(256).collect::<String>()),"body":body});
    if output.to_string().len() > 65_536 {
        return failure(FailureCode::BudgetExceeded, false);
    }
    Outcome::success(output)
}
/// The delay an HTTP `Retry-After` value asks for: delay-seconds, or an
/// IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) relative to `now_ms`. A date in
/// the past asks for no delay. Other forms are ignored.
pub fn retry_after_ms(value: &str, now_ms: u64) -> Option<u64> {
    let value = value.trim();
    if !value.is_empty() && value.len() <= 10 && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse::<u64>().ok()?.checked_mul(1000);
    }
    let parts: Vec<&str> = value.split_ascii_whitespace().collect();
    let [weekday, day, month, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    if weekday.len() != 4 || !weekday.ends_with(',') || day.len() != 2 || year.len() != 4 {
        return None;
    }
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| m == month)? as i64
        + 1;
    let number = |s: &str| -> Option<i64> {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (day, year) = (number(day)?, number(year)?);
    let clock: Vec<&str> = time.split(':').collect();
    let [hour, minute, second] = clock.as_slice() else {
        return None;
    };
    let (hour, minute, second) = (number(hour)?, number(minute)?, number(second)?);
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    // Days since 1970-01-01 for a proleptic Gregorian date (H. Hinnant).
    let (y, m) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let day_of_year = (153 * m + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let at_ms = ((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000).max(0) as u64;
    Some(at_ms.saturating_sub(now_ms))
}
/// Attach an upstream's `Retry-After` to a retryable failure.
pub fn with_retry_after(outcome: Outcome, header: Option<&str>, now_ms: u64) -> Outcome {
    match (
        outcome,
        header.and_then(|value| retry_after_ms(value, now_ms)),
    ) {
        (Outcome::Failed { failure }, Some(delay)) if failure.retryable => Outcome::Failed {
            failure: failure.with_retry_after(delay),
        },
        (outcome, _) => outcome,
    }
}
pub fn simulate(task: &Task) -> Outcome {
    let spec = match validate(task) {
        Ok(v) => v,
        Err(code) => return failure(code, false),
    };
    let Some(mock) = task.node.config.get("simulationResponse").and_then(parse) else {
        return failure(FailureCode::MissingInput, false);
    };
    let Some(status) = mock
        .get("status")
        .and_then(Value::as_u64)
        .filter(|s| (100..=599).contains(s))
    else {
        return failure(FailureCode::InvalidConfig, false);
    };
    let Some(body) = mock.get("body") else {
        return failure(FailureCode::InvalidConfig, false);
    };
    if spec.response_type == "file" && (200..300).contains(&status) {
        // Simulations store nothing: the fixture supplies the file reference.
        return match file_reference(body) {
            Some(file) => file_response(status as u16, Some(&file.content_type), &file),
            None => failure(FailureCode::InvalidConfig, false),
        };
    }
    let bytes = if spec.response_type == "text" {
        match body.as_str() {
            Some(s) => s.as_bytes().to_vec(),
            None => return failure(FailureCode::InvalidConfig, false),
        }
    } else {
        body.to_string().into_bytes()
    };
    // A fixture can rehearse `Retry-After` in delay-seconds; simulations have no
    // wall clock to compare a date with.
    let retry_after = mock
        .get("headers")
        .and_then(Value::as_object)
        .and_then(|headers| {
            headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        })
        .and_then(|(_, value)| value.as_str());
    with_retry_after(
        response(
            task,
            &spec,
            status as u16,
            Some(if spec.response_type == "json" {
                "application/json"
            } else {
                "text/plain"
            }),
            &bytes,
        ),
        retry_after.filter(|value| value.trim().bytes().all(|b| b.is_ascii_digit())),
        0,
    )
}
pub fn manifest() -> NodeManifest {
    NodeManifest {
        kind: "HTTP Request".into(),
        version: 1,
        output_ports: vec!["success".into(), "error".into()],
        has_external_side_effects: true,
        config_schema: json!({"type":"object","required":["url"],"properties":{"url":{"type":"string","format":"uri"},"method":{"anyOf":[{"enum":["GET","HEAD","POST","PUT","PATCH","DELETE"]},{"type":"string","pattern":"^(?:[Gg][Ee][Tt]|[Hh][Ee][Aa][Dd]|[Pp][Oo][Ss][Tt]|[Pp][Uu][Tt]|[Pp][Aa][Tt][Cc][Hh]|[Dd][Ee][Ll][Ee][Tt][Ee])$"}],"description":"HTTP method; uppercase recommended, case-insensitive for compatibility"},"query":{"oneOf":[{"type":"object"},{"type":"string"}]},"headers":{"oneOf":[{"type":"object"},{"type":"string"}]},"body":{},"bodyType":{"enum":["json","text","form","file","multipart"],"default":"json","description":"json sends the body as JSON; text sends a string; form sends an object of scalars (or arrays of them) URL-encoded; file sends one workspace file reference's bytes; multipart sends an object whose values are scalars or file references as multipart/form-data."},"authentication":{"enum":["none","basic"]},"username":{"type":"string"},"passwordSecret":{"type":"string"},"responseType":{"enum":["json","text","file"],"description":"file saves a PDF, PNG, JPEG or WebP response of up to 4 MiB to workspace file storage (requires the FILES bucket) and returns a file reference as body."},"simulationResponse":{}}}),
    }
}
