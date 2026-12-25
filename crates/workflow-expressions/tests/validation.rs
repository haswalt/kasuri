use serde_json::{Map, Value, json};
use workflow_expressions::{validate, validate_fields};

fn fields(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}
fn same(fields: Map<String, Value>) {
    let config = fields_config(&fields);
    assert_eq!(validate(&config), validate_fields(&fields), "{fields:?}");
}
fn fields_config(fields: &Map<String, Value>) -> Map<String, Value> {
    json!({"fields":fields}).as_object().unwrap().clone()
}

#[test]
fn bindings_validation_matches_expressions_config_validation() {
    same(fields(json!({"a":{"op":"node","nodeId":"x","path":"/v"}})));
    same(Map::new());
    same(fields(json!({"a":{"op":"unknown"}})));
    same(fields(json!({"":{"op":"literal","value":1}})));
    // Probe either side of the byte budget so both entry points share one limit.
    let overhead = serde_json::to_vec(&json!({"fields":{"a":{"op":"literal","value":""}}}))
        .unwrap()
        .len();
    for padding in [
        65_536 - overhead - 1,
        65_536 - overhead,
        65_536 - overhead + 1,
    ] {
        let value = "x".repeat(padding);
        same(fields(json!({"a":{"op":"literal","value":value}})));
    }
    let at_limit = "x".repeat(65_536 - overhead);
    assert!(validate_fields(&fields(json!({"a":{"op":"literal","value":at_limit}}))).is_ok());
}

#[test]
fn config_bindings_are_bounded_and_limited_to_expression_settings() {
    use workflow_expressions::{allow_bindings, validate_config};
    let config = |v: Value| -> Map<String, Value> { serde_json::from_value(v).unwrap() };
    let lit = json!({"$expr":{"op":"literal","value":1}});
    // Switch operands take expressions inside each rule's condition.
    let switch = config(
        json!({"rules":[{"port":"big","condition":{"match":"all","conditions":[{"field":"/n","operator":"greater_than","value":lit}]}}]}),
    );
    assert!(validate_config("Switch / Router", &switch).is_ok());
    // Shared budget: 32 markers per node.
    let many: Vec<_> = (0..33).map(|_| lit.clone()).collect();
    assert!(validate_config("HTTP Request", &config(json!({"body":many}))).is_err());
    let enough: Vec<_> = (0..32).map(|_| lit.clone()).collect();
    assert!(validate_config("HTTP Request", &config(json!({"body":enough}))).is_ok());
    // Text that isn't JSON stays text, whatever it says.
    assert!(validate_config("HTTP Request", &config(json!({"body":"{\"$expr\": nope"}))).is_ok());
    // Schemas accept a marker in place of any value, without making a oneOf ambiguous.
    let mut schema = json!({"type":"object","properties":{"status":{"oneOf":[{"type":"integer"},{"type":"object","properties":{"$input":{"type":"string"}},"required":["$input"],"additionalProperties":false}]}}});
    allow_bindings("Respond to Webhook", &mut schema);
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&json!({"status":{"$expr":{"op":"literal","value":201}}})));
    assert!(validator.is_valid(&json!({"status":201})));
    assert!(!validator.is_valid(&json!({"status":{"$expr":{"op":"shell","args":[]}}})));
}
