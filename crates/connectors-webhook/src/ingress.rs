//! Which requests a Webhook trigger accepts: its HTTP methods and the browser
//! origins allowed to call it (CORS).
use serde_json::{Map, Value};

/// Methods a trigger can accept. `OPTIONS` is reserved for CORS preflight.
pub const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
const MAX_ORIGINS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidIngress(pub &'static str);

/// The trigger's `methods`: absent means `["POST"]`, as before the setting
/// existed. Each must be one of [`METHODS`], uppercase, once.
pub fn methods(config: &Map<String, Value>) -> Result<Vec<String>, InvalidIngress> {
    let Some(value) = config.get("methods") else {
        return Ok(vec!["POST".into()]);
    };
    let invalid =
        InvalidIngress("methods must be a non-empty list of GET, POST, PUT, PATCH or DELETE");
    let list = value
        .as_array()
        .filter(|l| !l.is_empty())
        .ok_or(invalid.clone())?;
    let mut methods = Vec::new();
    for method in list {
        let method = method
            .as_str()
            .filter(|m| METHODS.contains(m))
            .ok_or(invalid.clone())?;
        if methods.iter().any(|m: &String| m == method) {
            return Err(invalid);
        }
        methods.push(method.to_owned());
    }
    Ok(methods)
}

/// The trigger's `corsOrigins`: absent means no browser origin may call it.
/// Each entry is an exact origin (`https://app.example.com`, or plain HTTP on a
/// loopback host for development), or `*` on its own for any origin.
pub fn cors_origins(config: &Map<String, Value>) -> Result<Vec<String>, InvalidIngress> {
    let Some(value) = config.get("corsOrigins") else {
        return Ok(Vec::new());
    };
    let invalid = InvalidIngress(
        "corsOrigins must list up to 16 origins such as https://app.example.com, or only \"*\"",
    );
    let list = value
        .as_array()
        .filter(|l| l.len() <= MAX_ORIGINS)
        .ok_or(invalid.clone())?;
    let origins: Vec<String> = list
        .iter()
        .map(|origin| origin.as_str().map(str::to_owned).ok_or(invalid.clone()))
        .collect::<Result<_, _>>()?;
    if origins.iter().any(|o| o == "*") {
        return if origins.len() == 1 {
            Ok(origins)
        } else {
            Err(invalid)
        };
    }
    for origin in &origins {
        if !canonical_origin(origin) {
            return Err(invalid);
        }
    }
    Ok(origins)
}

fn canonical_origin(origin: &str) -> bool {
    let Ok(url) = url::Url::parse(origin) else {
        return false;
    };
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (url.scheme() == "https" || (url.scheme() == "http" && loopback))
        && url.origin().ascii_serialization() == origin
}

/// The `Access-Control-Allow-Origin` value for a request from `origin`, if the
/// trigger allows it.
pub fn allowed_origin(origins: &[String], origin: &str) -> Option<String> {
    if origins.iter().any(|o| o == "*") {
        Some("*".into())
    } else {
        origins.iter().find(|o| *o == origin).cloned()
    }
}

/// Headers a browser may send to a webhook: content negotiation and the
/// trigger's own authentication headers.
pub const ALLOWED_HEADERS: &str =
    "Authorization, Content-Type, X-Kasuri-Timestamp, X-Kasuri-Signature, X-Kasuri-Event-Id";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn config(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }
    #[test]
    fn methods_default_to_post_and_are_validated() {
        assert_eq!(methods(&Map::new()).unwrap(), ["POST"]);
        assert_eq!(
            methods(&config(json!({"methods":["GET","POST"]}))).unwrap(),
            ["GET", "POST"]
        );
        for bad in [
            json!([]),
            json!(["post"]),
            json!(["OPTIONS"]),
            json!(["GET", "GET"]),
            json!("POST"),
            json!([1]),
        ] {
            assert!(methods(&config(json!({"methods": bad}))).is_err(), "{bad}");
        }
    }
    #[test]
    fn cors_origins_are_exact_origins_or_a_lone_wildcard() {
        assert!(cors_origins(&Map::new()).unwrap().is_empty());
        let ok = config(json!({"corsOrigins":["https://app.example.com","http://localhost:5173"]}));
        let origins = cors_origins(&ok).unwrap();
        assert_eq!(
            allowed_origin(&origins, "https://app.example.com").as_deref(),
            Some("https://app.example.com")
        );
        assert_eq!(allowed_origin(&origins, "https://evil.example"), None);
        let any = cors_origins(&config(json!({"corsOrigins":["*"]}))).unwrap();
        assert_eq!(
            allowed_origin(&any, "https://evil.example").as_deref(),
            Some("*")
        );
        for bad in [
            json!(["*", "https://app.example.com"]),
            json!(["http://app.example.com"]),
            json!(["https://app.example.com/"]),
            json!(["https://app.example.com/path"]),
            json!(["app.example.com"]),
            json!("https://app.example.com"),
        ] {
            assert!(
                cors_origins(&config(json!({"corsOrigins": bad}))).is_err(),
                "{bad}"
            );
        }
    }
}
