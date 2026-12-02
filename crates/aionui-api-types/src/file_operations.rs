//! File-operation input contracts. Identity, the frozen task directory and runtime configuration
//! come from the host, never from model input.
use serde_json::{Value, json};

pub(super) fn file_operation_entries() -> Vec<Value> {
    let text = || json!({"type":"string","minLength":1});
    let changes: Vec<Value> = ["string", "number", "boolean", "date", "blank", "formula"]
        .into_iter()
        .map(|kind| {
            let mut fields = json!({"sheet":text(),"cell":text(),"type":{"const":kind}});
            let mut required = vec!["sheet", "cell", "type"];
            if kind != "blank" {
                fields["value"] = json!({"type":match kind {"number"=>"number","boolean"=>"boolean",_=>"string"}});
                required.push("value");
            }
            json!({"type":"object","additionalProperties":false,"required":required,"properties":fields})
        })
        .collect();
    let mut result = Vec::new();
    let definitions = [
        (
            "file.inspect",
            "Inspect an existing processing record, the actual working path and current working_sha256. state_only defaults to false; true queries state and hashes without launching HSSF or OfficeCLI and leaves readback: not_run (omit sheet and range). After modern-format edits are saved and closed, use state_only: true to obtain the current hash for file.finish. With state_only: false, an existing XLS record may read workbook structure or a sheet and A1 range (supply both, at most 10000 cells) with HSSF. Errors and successful state queries do not prove content readability.",
            json!({
                "processing_id":text(),"sheet":text(),"range":text(),
                "state_only":{"type":"boolean","default":false,"description":"Query state and hashes only; do not open the file with an engine."}
            }),
            vec!["processing_id"],
        ),
        (
            "file.xls.write",
            "Write explicitly typed XLS cells, preserve formatting and other cells, recalculate, save and reopen. Use file.inspect state_only: true after a timeout; never replay blindly.",
            json!({
                "processing_id":text(),"expected_sha256":text(),
                "changes":{"type":"array","minItems":1,"items":{"oneOf":changes}}
            }),
            vec!["processing_id", "expected_sha256", "changes"],
        ),
        (
            "file.finish",
            "Verify and deliver an existing processing record's Office file in its actual format to the frozen session directory, then clean only this processing record's files. Use the current working_sha256 as expected_sha256. Modern formats require nonempty checks from saved and reopened OfficeCLI get output (expected is a JSON subset); obtain the current hash with file.inspect state_only: true after edits are saved and closed. XLS uses HSSF verification. accept_uncalculated requires the user's explicit choice for this file and never waives content or readback failures.",
            json!({
                "processing_id":text(),"expected_sha256":text(),"output_name":text(),
                "accept_uncalculated":{"type":"boolean"},
                "checks":{"type":"array","items":{
                    "type":"object","additionalProperties":false,"required":["selector","expected"],
                    "properties":{"selector":text(),"expected":{"type":"object"}}
                }}
            }),
            vec!["processing_id", "expected_sha256", "output_name"],
        ),
    ];
    for (name, description, properties, required) in definitions {
        let schema = json!({"type":"object","additionalProperties":false,"properties":properties,"required":required});
        result.push(super::operation_contract::entry(name, description, schema));
    }
    result
}

#[cfg(test)]
#[path = "file_operations_test.rs"]
mod tests;
