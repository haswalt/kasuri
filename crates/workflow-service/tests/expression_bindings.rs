//! `{"$expr": …}` values in connector settings are evaluated by the engine at dispatch,
//! from graph ancestors and the trigger, and connectors receive the literal results.
use connector_sdk::Outcome;
use serde_json::{Value, json};
use workflow_service::{WebhookReply, Workspace};

fn expr(op: Value) -> Value {
    json!({ "$expr": op })
}
fn node_ref(id: &str, path: &str) -> Value {
    json!({"op":"node","nodeId":id,"path":path})
}
fn graph(http: Value, respond: Value) -> Value {
    let nodes = vec![
        json!({"id":"start","type":"Webhook","label":"Webhook","config":{"authentication":"none"}}),
        json!({"id":"calc","type":"Map / Transform","label":"Price","config":{"mapping":{"price":12,"quantity":3}}}),
        json!({"id":"http","type":"HTTP Request","label":"Ship","config":http}),
        json!({"id":"check","type":"IF / Condition","label":"Shipped?","config":{"match":"all","conditions":[
            {"field":"/body/total","operator":"equals","value":expr(json!({"op":"multiply","args":[node_ref("calc","/price"),node_ref("calc","/quantity")]}))},
            // Typed comparisons accept an expression operand; its value is checked at run time.
            {"field":"/body/total","operator":"greater_than","value":expr(node_ref("calc","/price"))},
            {"field":"/body/id","operator":"starts_with","valueType":"string","value":expr(json!({"op":"literal","value":"SHIP"}))}
        ]}}),
        json!({"id":"respond","type":"Respond to Webhook","label":"Respond","config":respond}),
    ];
    let edges = vec![
        json!({"id":"e0","source":"start","target":"calc"}),
        json!({"id":"e1","source":"calc","target":"http"}),
        json!({"id":"e2","source":"http","target":"check"}),
        json!({"id":"e3","source":"check","sourcePort":"true","target":"respond"}),
    ];
    json!({"schemaVersion":1,"id":"order","name":"Order","status":"draft","updatedAt":"","nodes":nodes,"edges":edges})
}
fn http_config() -> Value {
    json!({
        "url":"https://api.example.com/ship","method":"POST",
        "query":{"order":expr(json!({"op":"trigger","path":"/orderId"}))},
        // Editors store the body as JSON text; markers inside it count too.
        "body":json!({
            "total":expr(json!({"op":"multiply","args":[node_ref("calc","/price"),node_ref("calc","/quantity")]})),
            "note":expr(json!({"op":"concat","args":[{"op":"literal","value":"Order "},{"op":"trigger","path":"/orderId"}]})),
            "fixed":true
        }).to_string()
    })
}
fn respond_config() -> Value {
    json!({
        "status":expr(json!({"op":"literal","value":201})),
        "body":{
            "orderId":expr(json!({"op":"trigger","path":"/orderId"})),
            "total":expr(node_ref("calc","/price")),
            "shipment":expr(node_ref("http","/body/id")),
            "currency":"GBP"
        }
    })
}
fn publish(ws: &mut Workspace, doc: &Value) -> Result<(), workflow_service::ApiError> {
    ws.handle(
        "PUT",
        "/api/workflows/order",
        doc.to_string().as_bytes(),
        0,
        "",
    )?;
    ws.configure_webhook("order", "endpoint".into(), "hash".into())?;
    ws.handle("POST", "/api/workflows/order/publish", b"", 0, "")?;
    Ok(())
}

#[test]
fn connector_settings_receive_resolved_expression_values() {
    let mut ws = Workspace::default();
    publish(&mut ws, &graph(http_config(), respond_config())).unwrap();
    ws.receive_webhook_context(
        "order",
        "endpoint",
        json!({"orderId":"ORD-7"}),
        0,
        "run",
        json!({"trigger":"webhook","request":{}}),
    )
    .unwrap();
    // A restart between dispatch and the request reuses the pinned values.
    let mut ws = Workspace::from_json(&ws.checkpoint().unwrap()).unwrap();
    let (run, task) = ws.claim_external(0).unwrap().expect("HTTP task");
    assert_eq!(task.node.config["query"], json!({"order":"ORD-7"}));
    assert_eq!(
        task.node.config["body"],
        json!({"total":36,"note":"Order ORD-7","fixed":true})
    );
    // Resolved values don't carry ancestor outputs or the trigger along with them.
    assert!(task.context.is_null(), "{}", task.context);
    ws.complete_external(
        &run,
        &task.id,
        Outcome::success(json!({"status":200,"headers":{},"body":{"id":"SHIP-1","total":36}})),
        0,
    )
    .unwrap();
    let view = ws.runs[0].view(false).unwrap();
    let check = view["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "check")
        .unwrap();
    assert_eq!(check["status"], "succeeded", "{check}");
    // Respond is only reached through IF's true port.
    let WebhookReply::Response(spec) = ws.webhook_reply("run", 0, false).unwrap() else {
        panic!("expected a response")
    };
    assert_eq!(spec.status, 201);
    assert_eq!(
        spec.body,
        json!({"orderId":"ORD-7","total":12,"shipment":"SHIP-1","currency":"GBP"})
    );
}

#[test]
fn a_missing_value_fails_through_the_error_port() {
    let mut ws = Workspace::default();
    let mut http = http_config();
    http["query"] = json!({"order":expr(json!({"op":"trigger","path":"/missing"}))});
    publish(&mut ws, &graph(http, respond_config())).unwrap();
    ws.receive_webhook_context(
        "order",
        "endpoint",
        json!({"orderId":"ORD-7"}),
        0,
        "run",
        json!({"trigger":"webhook","request":{}}),
    )
    .unwrap();
    assert!(ws.claim_external(0).unwrap().is_none());
    let view = ws.runs[0].view(false).unwrap();
    let http = view["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "http")
        .unwrap();
    assert_eq!(http["status"], "failed", "{http}");
    assert_eq!(http["error"], "missing_input");
}

#[test]
fn misplaced_or_unreachable_expressions_are_refused_at_publish() {
    let refused = |doc: Value, needle: &str| {
        let mut ws = Workspace::default();
        let error = publish(&mut ws, &doc).expect_err("should be refused");
        let text = format!("{error:?}");
        assert!(text.contains(needle), "{text}");
    };
    // Not a setting that takes expressions: the URL must stay literal for egress checks.
    let mut http = http_config();
    http["url"] = expr(json!({"op":"literal","value":"https://api.example.com"}));
    refused(graph(http, respond_config()), "/nodes/2/config/url");
    // Headers can carry secrets, so they stay literal.
    let mut http = http_config();
    http["headers"] = json!({"X-Order":expr(json!({"op":"trigger","path":"/orderId"}))});
    refused(graph(http, respond_config()), "INVALID_EXPRESSION_BINDING");
    // Respond comes before nothing that it can read: `check` isn't upstream of http.
    let mut http = http_config();
    http["query"] = json!({"order":expr(node_ref("check","/x"))});
    refused(graph(http, respond_config()), "graph ancestors only");
    // A `$expr` key beside other keys is a mistake, not a literal.
    let mut respond = respond_config();
    respond["body"] = json!({"$expr":{"op":"literal","value":1},"other":2});
    refused(graph(http_config(), respond), "INVALID_EXPRESSION_BINDING");
    // Unknown operations are caught before anything runs.
    let mut respond = respond_config();
    respond["body"] = expr(json!({"op":"shell","args":[]}));
    refused(graph(http_config(), respond), "INVALID_EXPRESSION_BINDING");
    // Nodes without expression settings refuse markers anywhere.
    let mut doc = graph(http_config(), respond_config());
    doc["nodes"][1]["config"]["mapping"]["price"] = expr(json!({"op":"literal","value":1}));
    refused(doc, "don't accept");
}
