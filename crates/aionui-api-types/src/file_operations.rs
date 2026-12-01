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
            "file.prepare",
            "Prepare every existing .xls, .xlsx, .docx or .pptx before reading or editing. Preserve the original and use this task's frozen session directory. Ordinary files get a local working copy. Known-protected files follow the complete internal workflow: staging copy -> HTTP upload -> returned uploaded_files[0].save_path (including the server's unlock_ prefix) -> poll shared metadata without opening contents -> CMD invokes bundled SCP -> check the local download's protection marker -> CMD move restores the original name -> validate. The host supplies service and runtime bundle configuration; prefix handling stays internal. Return processing_id, actual working_path, original_working_path, source_sha256, working_sha256, format, detected_format, engine and preparation stage/protection/stages facts with readback: not_run. Preparation success does not prove content readability; use the returned working path and engine for subsequent operations.",
            json!({"source_path":{"type":"string","minLength":1,"description":"Absolute path of the original existing Office file."}}),
            vec!["source_path"],
        ),
        (
            "file.inspect",
            "Inspect processing state, the actual working path and current working_sha256. state_only defaults to false; true queries state and hashes without launching HSSF or OfficeCLI and leaves readback: not_run (omit sheet and range). After modern-format edits are saved and closed, use state_only: true to obtain the current hash for file.finish. With state_only: false, a completed actual XLS preparation may read workbook structure or a sheet and A1 range (supply both, at most 10000 cells) with HSSF. Incomplete preparation only reports state and never launches an engine. Errors and successful state queries do not prove content readability.",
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
            "Verify and deliver the prepared Office file in its actual format to the frozen session directory, then clean only this processing record's files. Use the current working_sha256 as expected_sha256. Modern formats require nonempty checks from saved and reopened OfficeCLI get output (expected is a JSON subset); obtain the current hash with file.inspect state_only: true after edits are saved and closed. XLS uses HSSF verification. accept_uncalculated requires the user's explicit choice for this file and never waives content or readback failures. Preparation or state-query success alone is not delivery success.",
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
