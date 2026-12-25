use connector_sdk::{FailureCode, Outcome, Task};
use connectors_ai_agent::*;
use serde_json::{Map, Value, json};

fn map(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}
fn task(config: Value, input: Value) -> Task {
    serde_json::from_value(json!({
        "id":"t","idempotencyKey":"k","attempt":1,"deadlineMs":1000,"input":input,"context":null,
        "node":{"id":"agent","type":KIND,"label":"Agent","config":config}
    }))
    .unwrap()
}

#[test]
fn settings_are_validated_with_expression_values_deferred() {
    assert!(validate(&map(json!({"model":"anthropic/claude-sonnet-5-6"}))).is_ok());
    assert!(validate(&map(json!({"model":"@cf/meta/llama-4-scout","instructions":{"$expr":{"op":"literal","value":"Be brief"}}}))).is_ok());
    // At run time the engine has resolved expressions, so a marker is refused.
    assert!(config(&map(json!({"model":"m/x","instructions":{"$expr":{}}}))).is_err());
    for bad in [
        json!({}),
        json!({"model":"has space"}),
        json!({"model":"m/x","output":"xml"}),
        json!({"model":"m/x","outputSchema":{"type":"object"}}),
        json!({"model":"m/x","maxTokens":0}),
        json!({"model":"m/x","maxTokens":9000}),
        json!({"model":"m/x","temperature":3}),
        json!({"model":"m/x","tools":[{"connection":"sq","tool":"a"},{"connection":"sq","tool":"a"}]}),
        json!({"model":"m/x","tools":[{"connection":"bad alias","tool":"a"}]}),
        json!({"model":"m/x","maxToolCalls":4}),
        json!({"model":"m/x","unknown":1}),
        json!({"model":"m/x","simulationResponse":{"json":{}}}),
    ] {
        assert!(validate(&map(bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn requests_carry_instructions_prompt_tools_and_output_format() {
    let c = config(&map(json!({
        "model":"openai/gpt-6-luna","instructions":"You are a booking assistant.",
        "prompt":{"enquiry":"Is 12 June free?","available":["2027-06-12"]},
        "output":"json","outputSchema":{"type":"object","required":["reply"],"properties":{"reply":{"type":"string"}}},
        "maxTokens":400,"temperature":0.2
    })))
    .unwrap();
    let messages = messages(&c, &json!("ignored")).unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You are a booking assistant.")
    );
    // Structured prompts are sent as JSON text.
    assert_eq!(
        messages[1],
        json!({"role":"user","content":"{\"available\":[\"2027-06-12\"],\"enquiry\":\"Is 12 June free?\"}"})
    );
    let tools = vec![tool_definition(
        "check_availability",
        &ToolRef {
            connection: "square".into(),
            tool: "check_availability".into(),
        },
        "Check dates",
        &json!({"type":"object","properties":{"date":{"type":"string"}}}),
    )];
    let body = request(&c, &messages, &tools);
    assert_eq!(body["max_tokens"], 400);
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(body["tools"][0]["function"]["name"], "check_availability");
    assert_eq!(body["response_format"]["type"], "json_schema");
    // Without a prompt the input is the message.
    let plain = config(&map(json!({"model":"m/x"}))).unwrap();
    assert_eq!(
        messages_for(&plain, json!("Hello")),
        json!([{"role":"user","content":"Hello"}])
    );
    assert_eq!(
        connectors_ai_agent::messages(&plain, &json!("  ")),
        Err(FailureCode::MissingInput)
    );
}
fn messages_for(c: &Config, input: Value) -> Value {
    json!(messages(c, &input).unwrap())
}

#[test]
fn turns_are_interpreted_and_unknown_tools_refused() {
    let offered = vec!["check_availability".to_string()];
    let answer = json!({"choices":[{"message":{"role":"assistant","content":"Yes, it's free."},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}});
    assert_eq!(
        interpret(&answer, &offered).unwrap(),
        Step::Answer {
            text: "Yes, it's free.".into(),
            finish_reason: "stop".into()
        }
    );
    let call = json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"check_availability","arguments":"{\"date\":\"2027-06-12\"}"}}]},"finish_reason":"tool_calls"}]});
    let Step::Calls { message, calls } = interpret(&call, &offered).unwrap() else {
        panic!()
    };
    assert_eq!(
        calls,
        vec![Call {
            id: "c1".into(),
            name: "check_availability".into(),
            arguments: json!({"date":"2027-06-12"})
        }]
    );
    assert_eq!(message["tool_calls"][0]["id"], "c1");
    let rogue = json!({"choices":[{"message":{"tool_calls":[{"id":"c1","function":{"name":"delete_everything","arguments":"{}"}}]}}]});
    assert_eq!(
        interpret(&rogue, &offered),
        Err(FailureCode::InvalidResponse)
    );
    assert_eq!(
        interpret(&json!({"error":"x"}), &offered),
        Err(FailureCode::InvalidResponse)
    );
    // Tool results are trimmed before they go back to the model.
    let long = "x".repeat(MAX_TOOL_RESULT_BYTES + 100);
    let message = tool_message(&calls[0], &json!(long));
    assert!(message["content"].as_str().unwrap().len() < MAX_TOOL_RESULT_BYTES + 20);
    let mut usage = Usage::default();
    usage.add(&answer);
    usage.add(&answer);
    assert_eq!(
        usage,
        Usage {
            input: 20,
            output: 10
        }
    );
}

#[test]
fn tool_names_are_valid_function_names() {
    let tools = vec![
        ToolRef {
            connection: "square".into(),
            tool: "search_availability".into(),
        },
        ToolRef {
            connection: "square".into(),
            tool: "catalog.list".into(),
        },
        ToolRef {
            connection: "other".into(),
            tool: "same".into(),
        },
        ToolRef {
            connection: "third".into(),
            tool: "same".into(),
        },
    ];
    assert_eq!(
        tool_names(&tools),
        vec!["search_availability", "tool_1", "tool_2", "tool_3"]
    );
}

#[test]
fn json_answers_must_parse_and_match_the_schema() {
    let c = config(&map(json!({"model":"m/x","output":"json","outputSchema":{"type":"object","required":["available"],"properties":{"available":{"type":"boolean"}}}}))).unwrap();
    let out = output(
        &c,
        "```json\n{\"available\":true}\n```".into(),
        "stop",
        Usage {
            input: 3,
            output: 4,
        },
        vec![],
    )
    .unwrap();
    assert_eq!(out["json"], json!({"available":true}));
    assert_eq!(out["usage"], json!({"inputTokens":3,"outputTokens":4}));
    assert_eq!(
        output(&c, "not json".into(), "stop", Usage::default(), vec![]),
        Err(FailureCode::InvalidResponse)
    );
    assert_eq!(
        output(
            &c,
            "{\"available\":\"yes\"}".into(),
            "stop",
            Usage::default(),
            vec![]
        ),
        Err(FailureCode::InvalidResponse)
    );
    let text = config(&map(json!({"model":"m/x"}))).unwrap();
    let out = output(&text, "cut".into(), "length", Usage::default(), vec![]).unwrap();
    assert_eq!(out["truncated"], true);
    assert_eq!(out["json"], Value::Null);
}

#[test]
fn simulation_uses_the_fixture() {
    let outcome = simulate(&task(
        json!({"model":"m/x","simulationResponse":{"text":"Hi Jamie, 12 June is free."}}),
        json!("enquiry"),
    ));
    let Outcome::Complete { output, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(output["text"], "Hi Jamie, 12 June is free.");
    let missing = simulate(&task(json!({"model":"m/x"}), json!("enquiry")));
    assert!(
        matches!(missing, Outcome::Failed{failure} if failure.code == FailureCode::MissingInput)
    );
}
