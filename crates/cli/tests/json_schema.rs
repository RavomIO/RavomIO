use serde_json::Value;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn load_json(rel: &str) -> Value {
    let path = repo_root().join(rel);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()))
}

fn validate_against_schema(value: &Value, schema: &Value, path: &str) {
    if let Some(expected_type) = schema.get("type").and_then(Value::as_str) {
        let ok = match expected_type {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            other => panic!("unsupported schema type '{other}' at {path}"),
        };
        assert!(ok, "{path}: expected type '{expected_type}', got {value}");
    }

    if let Some(expected_const) = schema.get("const") {
        assert_eq!(
            value, expected_const,
            "{path}: expected const {expected_const}, got {value}"
        );
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array) {
        assert!(
            allowed.contains(value),
            "{path}: value {value} not in enum {allowed:?}"
        );
    }

    if let Some(min) = schema.get("minimum").and_then(Value::as_i64)
        && let Some(actual) = value.as_i64()
    {
        assert!(
            actual >= min,
            "{path}: value {actual} is less than minimum {min}"
        );
    }

    if let Some(obj) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for req in required {
                let key = req.as_str().expect("required key must be string");
                assert!(
                    obj.contains_key(key),
                    "{path}: missing required property '{key}'"
                );
            }
        }
        if let Some(props) = schema.get("properties").and_then(Value::as_object) {
            for (k, prop_schema) in props {
                if let Some(field_val) = obj.get(k) {
                    validate_against_schema(field_val, prop_schema, &format!("{path}.{k}"));
                }
            }
        }
        // Extra unknown properties are allowed when additionalProperties is true.
        if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            for k in obj.keys() {
                assert!(
                    props.contains_key(k),
                    "{path}: unexpected additional property '{k}'"
                );
            }
        }
    }

    if let Some(arr) = value.as_array()
        && let Some(items_schema) = schema.get("items")
    {
        for (i, item) in arr.iter().enumerate() {
            validate_against_schema(item, items_schema, &format!("{path}[{i}]"));
        }
    }
}

#[test]
fn v1_schemas_are_valid_and_allow_additive_fields() {
    for rel in [
        "schemas/cli/v1/doctor.schema.json",
        "schemas/cli/v1/build.schema.json",
        "schemas/cli/v1/run-timings.schema.json",
    ] {
        let schema = load_json(rel);
        assert_eq!(
            schema.get("$schema").and_then(Value::as_str),
            Some("https://json-schema.org/draft/2020-12/schema"),
            "{rel}: unexpected $schema"
        );
        assert_eq!(
            schema.get("additionalProperties").and_then(Value::as_bool),
            Some(true),
            "{rel}: must allow additionalProperties for forward compatibility"
        );
        assert_eq!(
            schema["properties"]["schema_version"]["const"].as_u64(),
            Some(1),
            "{rel}: schema_version const must be 1"
        );
    }
}

#[test]
fn v1_examples_match_their_schemas() {
    let cases = [
        (
            "schemas/cli/v1/doctor.schema.json",
            "schemas/cli/v1/examples/doctor-ok.json",
        ),
        (
            "schemas/cli/v1/doctor.schema.json",
            "schemas/cli/v1/examples/doctor-error.json",
        ),
        (
            "schemas/cli/v1/doctor.schema.json",
            "schemas/cli/v1/examples/doctor-future-field.json",
        ),
        (
            "schemas/cli/v1/build.schema.json",
            "schemas/cli/v1/examples/build-ok.json",
        ),
        (
            "schemas/cli/v1/build.schema.json",
            "schemas/cli/v1/examples/build-error.json",
        ),
        (
            "schemas/cli/v1/build.schema.json",
            "schemas/cli/v1/examples/build-minimal.json",
        ),
        (
            "schemas/cli/v1/run-timings.schema.json",
            "schemas/cli/v1/examples/run-timings-ok.json",
        ),
        (
            "schemas/cli/v1/run-timings.schema.json",
            "schemas/cli/v1/examples/run-timings-timeout.json",
        ),
        (
            "schemas/cli/v1/run-timings.schema.json",
            "schemas/cli/v1/examples/run-timings-minimal.json",
        ),
    ];

    for (schema_rel, example_rel) in cases {
        let schema = load_json(schema_rel);
        let example = load_json(example_rel);
        validate_against_schema(&example, &schema, example_rel);
    }
}
