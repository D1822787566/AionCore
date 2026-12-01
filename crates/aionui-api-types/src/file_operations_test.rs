use crate::aion_operation_contract;
use serde_json::{Value, json};

fn descriptor(operation: &str) -> Value {
    aion_operation_contract()["operations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["operation"] == operation)
        .unwrap()
        .clone()
}

#[test]
fn file_prepare_keeps_host_context_and_runtime_configuration_out_of_model_input() {
    let entry = descriptor("file.prepare");
    let schema = &entry["input_schema"];
    assert_eq!(schema["required"], json!(["source_path"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"].as_object().unwrap().len(), 1);
    assert_eq!(schema["properties"]["source_path"]["type"], "string");
    assert_eq!(schema["properties"]["source_path"]["minLength"], 1);
    assert_eq!(entry["requires_confirmation"], true);
}

#[test]
fn file_inspect_state_only_is_an_optional_boolean_defaulting_to_false() {
    let entry = descriptor("file.inspect");
    let schema = &entry["input_schema"];
    assert_eq!(schema["required"], json!(["processing_id"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["state_only"]["type"], "boolean");
    assert_eq!(schema["properties"]["state_only"]["default"], false);
    assert_eq!(schema["properties"]["sheet"]["type"], "string");
    assert_eq!(schema["properties"]["range"]["type"], "string");
    assert_eq!(entry["requires_confirmation"], false);
}

#[test]
fn file_lifecycle_keeps_four_actions_and_hash_checked_delivery() {
    let catalog = aion_operation_contract();
    let names: Vec<_> = catalog["operations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["operation"].as_str())
        .filter(|name| name.starts_with("file."))
        .collect();
    assert_eq!(names, ["file.prepare", "file.inspect", "file.xls.write", "file.finish"]);

    let write = descriptor("file.xls.write");
    assert_eq!(
        write["input_schema"]["required"],
        json!(["processing_id", "expected_sha256", "changes"])
    );
    let finish = descriptor("file.finish");
    assert_eq!(
        finish["input_schema"]["required"],
        json!(["processing_id", "expected_sha256", "output_name"])
    );
    assert_eq!(finish["requires_confirmation"], true);
    assert_eq!(
        finish["input_schema"]["properties"]["checks"]["items"]["required"],
        json!(["selector", "expected"])
    );
    assert_eq!(
        finish["input_schema"]["properties"]["checks"]["items"]["properties"]["expected"]["type"],
        "object"
    );
}
