use connector_sdk::{FailureCode, Outcome, Task};
use connectors_http::*;
use serde_json::{Value, json};
fn task(config: Value) -> Task {
    Task {
        context: Value::Null,
        id: "task".into(),
        idempotency_key: "stable".into(),
        node: serde_json::from_value(
            json!({"id":"http","type":"HTTP Request","label":"HTTP","config":config}),
        )
        .unwrap(),
        input: json!({"term":"a & b","payload":{"name":"Ada"}}),
        attempt: 1,
        deadline_ms: 1000,
    }
}
#[test]
fn constructs_queries_and_body_from_input_without_interpolation() {
    let task = task(
        json!({"url":"https://api.example.com/data","method":"POST","query":{"q":{"$input":"/term"}},"body":{"record":{"$input":"/payload"}}}),
    );
    let spec = validate(&task).unwrap();
    assert!(spec.url.contains("q=a+%26+b"));
    assert_eq!(
        spec.body.unwrap(),
        connectors_http::Body::Text(r#"{"record":{"name":"Ada"}}"#.into())
    );
}
#[test]
fn public_https_is_default_and_private_destinations_need_explicit_opt_in() {
    for url in [
        "http://example.com",
        "https://user:secret@example.com",
        "https://example.com/#fragment",
    ] {
        assert!(validate(&task(json!({"url":url}))).is_err());
    }
    for url in [
        "https://127.0.0.1",
        "https://[::1]",
        "https://2130706433",
        "https://169.254.169.254/latest/meta-data",
        "https://foo.internal",
        "https://localhost",
        "https://[::ffff:10.1.2.3]",
    ] {
        let spec = validate(&task(json!({"url":url}))).unwrap();
        assert!(!public_destination(&spec), "{url}");
        assert!(!private_opt_in(&spec, ""));
    }
    let spec = validate(&task(json!({"url":"https://api.example.com:8443"}))).unwrap();
    assert!(allowed(&spec, ""));
    assert!(allowed(&spec, "other.example.com, api.example.com"));
    assert!(!allowed(&spec, "example.com"));
    assert!(!allowed(&spec, "*"));
    assert!(public_destination(&spec));
    let private = validate(&task(json!({"url":"https://api.internal"}))).unwrap();
    assert!(private_opt_in(&private, "api.internal"));
}
#[test]
fn custom_headers_basic_auth_and_secret_references_are_resolved_only_at_dispatch() {
    let t = task(
        json!({"url":"https://api.example.com","authentication":"basic","username":"user","passwordSecret":"password","headers":{"X-Trace":"request-123","X-Api-Key":{"$secret":"api_key"},"X-Tenant":"team-a"}}),
    );
    let spec = validate(&t).unwrap();
    assert!(!spec.headers.contains_key("authorization"));
    let secrets = std::collections::BTreeMap::from([
        ("password".into(), "pass:word".into()),
        ("api_key".into(), "private-key".into()),
    ]);
    let (headers, redactions) = authorization_headers(&spec, &secrets).unwrap();
    assert_eq!(headers["authorization"], "Basic dXNlcjpwYXNzOndvcmQ=");
    assert_eq!(headers["x-api-key"], "private-key");
    assert_eq!(headers["x-trace"], "request-123");
    let mut output =
        json!({"echo":"Basic dXNlcjpwYXNzOndvcmQ=","nested":["private-key","user:pass:word"]});
    redact(&mut output, &redactions);
    assert!(!output.to_string().contains("private-key"));
    assert!(!output.to_string().contains("pass:word"));
    assert!(!output.to_string().contains("dXNlcj"));
    assert!(authorization_headers(&spec, &std::collections::BTreeMap::new()).is_err());
}
#[test]
fn refuses_header_injection_transport_headers_and_conflicting_credentials() {
    for (name, value) in [
        ("Host", json!("attacker.example")),
        ("Content-Length", json!("0")),
        ("Connection", json!("upgrade")),
        ("X-Forwarded-For", json!("127.0.0.1")),
        ("Bad Header", json!("x")),
        ("X-Trace", json!("one\r\ninjected: yes")),
        ("Authorization", json!("Bearer one\r\ninjected: yes")),
        ("Cookie", json!("session=plaintext")),
    ] {
        assert!(
            validate(&task(
                json!({"url":"https://api.example.com","headers":{name:value}})
            ))
            .is_err(),
            "{name}"
        );
    }
    assert!(validate(&task(json!({"url":"https://api.example.com","headers":{"Authorization":{"$secret":"bearer"}}}))).is_ok());
    assert!(validate(&task(json!({"url":"https://api.example.com","authentication":"basic","username":"u","passwordSecret":"p","headers":{"Authorization":{"$secret":"bearer"}}}))).is_err());
}
#[test]
fn custom_authorization_schemes_and_api_keys_validate_and_redact() {
    for (name, value, credential) in [
        ("Authorization", "Bearer fixture-bearer", "fixture-bearer"),
        ("Authorization", "Api-Key fixture-key", "fixture-key"),
        ("Authorization", "Custom auth parameters", "auth parameters"),
        ("Api-Key", "fixture-key", "fixture-key"),
        ("X-Api-Key", "fixture-key", "fixture-key"),
    ] {
        let spec = validate(&task(json!({
            "url":"https://api.example.com", "authentication":"none",
            "headers":{name:value}
        })))
        .unwrap();
        let (headers, redactions) = authorization_headers(&spec, &Default::default()).unwrap();
        assert_eq!(headers[&name.to_ascii_lowercase()], value);
        let mut output = json!([value, credential]);
        redact(&mut output, &redactions);
        assert_eq!(output, json!(["[REDACTED]", "[REDACTED]"]));
    }
    assert!(validate(&task(json!({"url":"https://api.example.com","authentication":"basic","username":"u","passwordSecret":"p","headers":{"Authorization":"Bearer fixture"}}))).is_err());
}
#[test]
fn private_and_reserved_ip_ranges_are_not_public() {
    for ip in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "192.168.0.1",
        "198.18.0.1",
        "224.0.0.1",
        "::1",
        "fc00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
        "2001:db8::1",
        "64:ff9b::a00:1",
    ] {
        assert!(!public_ip(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        assert!(public_ip(ip.parse().unwrap()), "{ip}");
    }
}
#[test]
fn writes_cannot_enable_automatic_retries() {
    let mut t = task(json!({"url":"https://api.example.com","method":"POST"}));
    t.node.retry.max_attempts = 2;
    assert!(validate(&t).is_err());
    t.node.config.insert("method".into(), json!("GET"));
    assert!(validate(&t).is_ok());
}
#[test]
fn classifies_statuses_bounds_bodies_and_omits_error_payloads() {
    let t = task(json!({"url":"https://api.example.com"}));
    let spec = validate(&t).unwrap();
    assert!(
        matches!(response(&t,&spec,429,None,b"secret"),Outcome::Failed{failure} if failure.retryable&&failure.code==FailureCode::External)
    );
    assert!(
        matches!(response(&t,&spec,302,None,b""),Outcome::Failed{failure} if !failure.retryable)
    );
    assert!(
        matches!(response(&t,&spec,200,None,&vec![b'x';MAX_RESPONSE_BYTES+1]),Outcome::Failed{failure} if failure.code==FailureCode::BudgetExceeded)
    );
    assert!(
        matches!(response(&t,&spec,200,None,b"invalid"),Outcome::Failed{failure} if failure.code==FailureCode::InvalidResponse)
    );
    assert_eq!(
        response(&t, &spec, 204, None, b""),
        Outcome::success(json!({"status":204,"contentType":null,"body":null}))
    );
}
#[test]
fn simulations_require_an_explicit_fixture_and_use_the_same_response_parser() {
    let t = task(
        json!({"url":"https://api.example.com","simulationResponse":"{\"status\":200,\"body\":{\"ok\":true}}"}),
    );
    assert!(matches!(simulate(&t),Outcome::Complete{output,..} if output["body"]["ok"]==true));
    assert!(
        matches!(simulate(&task(json!({"url":"https://api.example.com"}))),Outcome::Failed{failure} if failure.code==FailureCode::MissingInput)
    );
}

#[test]
fn redaction_does_not_reprocess_replacement_markers_or_expand_recursively() {
    let mut output = json!({"text":"a[b","a":"b"});
    redact(&mut output, &["a".into(), "[".into(), "b".into()]);
    assert_eq!(
        output,
        json!({"text":"[REDACTED][REDACTED][REDACTED]","[REDACTED]":"[REDACTED]"})
    );
}

#[test]
fn installation_secrets_bind_to_origins_or_require_an_egress_allow_list() {
    use connectors_http::installation_secrets;
    let secrets = installation_secrets(
        r#"{"legacy":"Bearer plain","bound":{"value":"Bearer bound","origins":["https://api.example.com"]}}"#,
    )
    .unwrap();
    let bound = &secrets["bound"];
    assert_eq!(bound.value, "Bearer bound");
    assert!(bound.sendable_to("https://api.example.com", ""));
    assert!(!bound.sendable_to("https://attacker.example", ""));
    assert!(!bound.sendable_to("https://attacker.example", "attacker.example"));
    // A plain string isn't bound: only an operator-restricted egress list makes
    // sending it safe.
    let legacy = &secrets["legacy"];
    assert!(!legacy.sendable_to("https://attacker.example", ""));
    assert!(legacy.sendable_to("https://api.example.com", "api.example.com"));
    // Malformed bindings are errors, never silently unbound.
    for raw in [
        r#"{"x":{"value":"v"}}"#,
        r#"{"x":{"value":"v","origins":[]}}"#,
        r#"{"x":{"value":"v","origins":["http://api.example.com"]}}"#,
        r#"{"x":{"value":"v","origins":["https://api.example.com/path"]}}"#,
        r#"{"x":{"origins":["https://api.example.com"]}}"#,
        r#"{"x":1}"#,
        r#"[]"#,
    ] {
        assert!(installation_secrets(raw).is_err(), "{raw}");
    }
    assert!(installation_secrets("").unwrap().is_empty());
}

#[test]
fn retry_after_reads_seconds_and_http_dates() {
    use connectors_http::retry_after_ms;
    assert_eq!(retry_after_ms("120", 0), Some(120_000));
    assert_eq!(retry_after_ms(" 0 ", 0), Some(0));
    // 1994-11-06T08:49:37Z is 784111777 s after the epoch.
    let at = 784_111_777_000;
    assert_eq!(
        retry_after_ms("Sun, 06 Nov 1994 08:49:37 GMT", at - 3_000),
        Some(3_000)
    );
    assert_eq!(
        retry_after_ms("Sun, 06 Nov 1994 08:49:37 GMT", at + 1),
        Some(0)
    );
    assert_eq!(
        retry_after_ms("Thu, 29 Feb 2024 00:00:00 GMT", 0),
        Some(1_709_164_800_000)
    );
    for invalid in [
        "",
        "-1",
        "1.5",
        "soon",
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun Nov  6 08:49:37 1994",
        "Sun, 06 Nov 1994 25:00:00 GMT",
        "12345678901",
    ] {
        assert_eq!(retry_after_ms(invalid, 0), None, "{invalid}");
    }
}
#[test]
fn retry_after_only_annotates_retryable_failures() {
    use connector_sdk::{Failure, FailureCode, Outcome};
    use connectors_http::with_retry_after;
    let failed = |retryable| Outcome::Failed {
        failure: Failure::new(FailureCode::External, retryable),
    };
    let Outcome::Failed { failure } = with_retry_after(failed(true), Some("2"), 0) else {
        panic!()
    };
    assert_eq!(failure.retry_after_ms, Some(2_000));
    let Outcome::Failed { failure } = with_retry_after(failed(false), Some("2"), 0) else {
        panic!()
    };
    assert_eq!(failure.retry_after_ms, None);
    assert_eq!(
        with_retry_after(Outcome::success(serde_json::json!(1)), Some("2"), 0),
        Outcome::success(serde_json::json!(1))
    );
}

fn pdf(name: &str) -> Value {
    json!({"id":"a".repeat(64),"name":name,"contentType":"application/pdf","size":1200})
}
fn with_input(config: Value, input: Value) -> Task {
    let mut t = task(config);
    t.input = input;
    t
}
#[test]
fn text_and_form_bodies_are_sent_as_written() {
    let text = validate(&task(json!({"url":"https://api.example.com/notes","method":"POST","bodyType":"text","body":"plain words, not JSON"}))).unwrap();
    assert_eq!(text.body, Some(Body::Text("plain words, not JSON".into())));
    assert_eq!(text.headers["content-type"], "text/plain; charset=utf-8");
    let from_input = validate(&task(json!({"url":"https://api.example.com/notes","method":"POST","bodyType":"text","body":{"$input":"/term"}}))).unwrap();
    assert_eq!(from_input.body, Some(Body::Text("a & b".into())));
    let form = validate(&task(json!({"url":"https://api.example.com/token","method":"POST","bodyType":"form","body":{"grant_type":"client_credentials","scope":["a","b c"],"q":{"$input":"/term"},"n":2}}))).unwrap();
    assert_eq!(
        form.body,
        Some(Body::Text(
            "grant_type=client_credentials&n=2&q=a+%26+b&scope=a&scope=b+c".into()
        ))
    );
    assert_eq!(
        form.headers["content-type"],
        "application/x-www-form-urlencoded"
    );
    for (body_type, body) in [
        ("text", json!({"$input":"/payload"})),
        ("form", json!({"nested":{"x":1}})),
        ("form", json!("a=b")),
        ("xml", json!("x")),
    ] {
        let result = validate(&task(
            json!({"url":"https://api.example.com","method":"POST","bodyType":body_type,"body":body}),
        ));
        assert_eq!(
            result.err(),
            Some(FailureCode::InvalidConfig),
            "{body_type} {body}"
        );
    }
}
#[test]
fn file_and_multipart_bodies_carry_validated_references() {
    let input = json!({"attachments":[pdf("invoice.pdf"), pdf("receipt.pdf")],"ref":"INV-1"});
    let file = validate(&with_input(json!({"url":"https://api.example.com/upload","method":"PUT","bodyType":"file","body":{"$input":"/attachments/0"}}), input.clone())).unwrap();
    assert_eq!(file.headers["content-type"], "application/pdf");
    assert_eq!(file.body.as_ref().unwrap().files().len(), 1);
    let multipart = validate(&with_input(json!({"url":"https://api.example.com/upload","method":"POST","headers":{"Content-Type":"application/json"},"bodyType":"multipart","body":{"reference":{"$input":"/ref"},"documents":{"$input":"/attachments"}}}), input.clone())).unwrap();
    // The host sets the multipart type with its boundary.
    assert!(!multipart.headers.contains_key("content-type"));
    let Some(Body::Multipart(parts)) = &multipart.body else {
        panic!()
    };
    assert_eq!(parts.len(), 3);
    assert_eq!(
        multipart
            .body
            .as_ref()
            .unwrap()
            .files()
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["invoice.pdf", "receipt.pdf"]
    );
    // Something that isn't a valid reference is refused, not sent as text.
    let mut forged = pdf("x.pdf");
    forged["id"] = json!("../../etc");
    let refused = validate(&with_input(
        json!({"url":"https://api.example.com/upload","method":"PUT","bodyType":"file","body":{"$input":"/f"}}),
        json!({"f":forged}),
    ));
    assert_eq!(refused.err(), Some(FailureCode::InvalidConfig));
    let too_many =
        json!({"files":[pdf("1.pdf"),pdf("2.pdf"),pdf("3.pdf"),pdf("4.pdf"),pdf("5.pdf")]});
    let refused = validate(&with_input(
        json!({"url":"https://api.example.com/upload","method":"POST","bodyType":"multipart","body":{"f":{"$input":"/files"}}}),
        too_many,
    ));
    assert_eq!(refused.err(), Some(FailureCode::BudgetExceeded));
    // Reads never send bodies.
    let read = validate(&with_input(
        json!({"url":"https://api.example.com/upload","bodyType":"file","body":{"$input":"/attachments/0"}}),
        input,
    ));
    assert_eq!(read.err(), Some(FailureCode::InvalidConfig));
}
#[test]
fn multipart_encoding_escapes_names_and_keeps_a_stable_unique_boundary() {
    let parts = vec![
        Part::Text {
            name: "note \"x\"\r\n".into(),
            value: "hello".into(),
        },
        Part::File {
            name: "doc".into(),
            file: serde_json::from_value(pdf("a\"b.pdf")).unwrap(),
        },
    ];
    let file = b"%PDF-1.7 bytes".to_vec();
    let boundary = boundary("task-key", &[&file]);
    assert_eq!(
        boundary,
        connectors_http::boundary("task-key", &[&file]),
        "retries send identical bytes"
    );
    let body = String::from_utf8(encode_multipart(&parts, &[file.clone()], &boundary)).unwrap();
    assert_eq!(
        body,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"note %22x%22%0D%0A\"\r\n\r\nhello\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"a%22b.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.7 bytes\r\n--{boundary}--\r\n"
        )
    );
    // A file that happens to contain the boundary gets a different one.
    let clash = format!("%PDF {boundary} end").into_bytes();
    let other = connectors_http::boundary("task-key", &[&clash]);
    assert_ne!(other, boundary);
    assert!(!String::from_utf8_lossy(&clash).contains(&other));
}
#[test]
fn downloads_are_named_from_the_response_or_url() {
    assert_eq!(
        download_name(
            Some("attachment; filename=\"report.pdf\""),
            "https://x.example/a"
        ),
        "report.pdf"
    );
    assert_eq!(
        download_name(None, "https://x.example/files/My%20Scan.png?sig=1"),
        "My Scan.png"
    );
    assert_eq!(
        download_name(
            Some("attachment; filename=\"../../etc/passwd\""),
            "https://x.example/"
        ),
        "....etcpasswd"
    );
    assert_eq!(download_name(None, "https://x.example/"), "download");
}
#[test]
fn file_responses_simulate_from_a_fixture_reference() {
    let config = json!({"url":"https://api.example.com/report.pdf","responseType":"file","simulationResponse":{"status":200,"body":pdf("report.pdf")}});
    let Outcome::Complete { output, .. } = simulate(&task(config)) else {
        panic!()
    };
    assert_eq!(output["body"]["name"], "report.pdf");
    assert_eq!(output["contentType"], "application/pdf");
    let bad = json!({"url":"https://api.example.com/report.pdf","responseType":"file","simulationResponse":{"status":200,"body":{"text":"not a file"}}});
    assert!(matches!(simulate(&task(bad)), Outcome::Failed { .. }));
}
