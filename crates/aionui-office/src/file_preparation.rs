//! Prepare-first Office workflow; preparation and actual content reads stay separate.
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::file_prepare_transport::{self as transfer, Transport};
use super::file_processing::{
    PREFIX, copy_new, hash, io, load, no_link, regular_file, root, save_record, valid_filename, working,
};
use super::file_processing_runtime::failure;
use super::file_processing_types::{
    FileProcessingContext, FileProcessingError, PreparationState, PrepareInput, ProcessingRecord,
};

pub(super) async fn prepare(
    context: &FileProcessingContext,
    input: PrepareInput,
) -> Result<Value, FileProcessingError> {
    if !input.source_path.is_absolute() {
        return Err(failure("file_source_invalid", "source_path must be absolute"));
    }
    regular_file(&input.source_path)?;
    let original_name = input
        .source_path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_filename(name))
        .ok_or_else(|| failure("file_source_invalid", "invalid source filename"))?
        .to_owned();
    let extension = input
        .source_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !["xls", "xlsx", "docx", "pptx"].contains(&extension.as_str()) {
        return Err(failure(
            "file_format_unsupported",
            "file.prepare supports XLS, XLSX, DOCX and PPTX",
        ));
    }
    let source = input.source_path.canonicalize().map_err(io)?;
    let protected = transfer::encrypted(&source).map_err(|mut error| {
        error.data = Box::new(json!({"protection":"unknown","stage":"detect","prepare":"failed","readback":"not_run"}));
        error
    })?;
    let task_directory = root(context)?;
    let id = format!("{PREFIX}{}", Uuid::now_v7());
    let dir = task_directory.join(&id);
    fs::create_dir(&dir).map_err(io)?;
    fs::create_dir(dir.join("work")).map_err(io)?;
    let stages = [
        "copy",
        "runtime",
        "upload",
        "wait",
        "retrieve",
        "rename",
        "validate",
        "engine_copy",
        "staging_cleanup",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), "not_run".to_owned()))
    .collect::<BTreeMap<_, _>>();
    let mut record = ProcessingRecord {
        version: 2,
        user_id: context.user_id.clone(),
        conversation_id: context.conversation_id.clone(),
        task_directory,
        source_path: source,
        source_sha256: String::new(),
        working_sha256: String::new(),
        format: extension.clone(),
        recalculation: "not_run".into(),
        changes: Vec::new(),
        final_path: None,
        final_sha256: None,
        accepted_uncalculated: false,
        working_name: Some(original_name.clone()),
        preparation: Some(PreparationState {
            status: "in_progress".into(),
            stage: "copy".into(),
            protection: if protected { "known_protected" } else { "not_detected" }.into(),
            original_name: original_name.clone(),
            detected_format: "unrecognized".into(),
            stages,
            remote_name: None,
            remote_id: None,
            server_save_path: None,
            work_files: vec![original_name],
            root_files: Vec::new(),
        }),
    };
    save_record(&dir, &record)?;
    let (_, _, _lock) = load(context, &id)?;
    let start = tokio::time::Instant::now();
    let mut commands = transfer::CommandScope::default();
    let result = match tokio::time::timeout(
        Duration::from_secs(210),
        run(context, &dir, &mut record, protected, &extension, &mut commands),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            let mut error = failure(
                "file_prepare_timeout",
                "preparation timed out; inspect this processing record before continuing",
            );
            error.execution = "unknown";
            Err(error)
        }
    };
    commands.shutdown().await;
    let staging_cleanup = clean_staging(&dir, &record);
    state(&mut record).stages.insert(
        "staging_cleanup".into(),
        if staging_cleanup.is_ok() { "passed" } else { "failed" }.into(),
    );
    if let Err(mut error) = result {
        let phase = state(&mut record).stage.clone();
        state(&mut record).stages.insert(phase, "failed".into());
        state(&mut record).status = if error.execution == "unknown" {
            "unknown"
        } else {
            "failed"
        }
        .into();
        if error.execution != "unknown" {
            error.execution = "failed";
        }
        let saved = save_record(&dir, &record).is_ok();
        let mut data = receipt(&id, &dir, &record);
        data["record"] = json!(if saved { "passed" } else { "failed" });
        data["diagnostic"] = (*error.data).clone();
        data["staging_cleanup"] = json!(if staging_cleanup.is_ok() { "passed" } else { "failed" });
        error.data = Box::new(data);
        tracing::warn!(processing_id = %id, stage = %state(&mut record).stage, code = error.code, elapsed_ms = start.elapsed().as_millis(), "File preparation failed");
        return Err(error);
    }
    state(&mut record).status = "passed".into();
    state(&mut record).stage = "completed".into();
    save_record(&dir, &record).map_err(|mut error| {
        error.execution = "succeeded";
        error.data = Box::new(receipt(&id, &dir, &record));
        error
    })?;
    tracing::info!(processing_id = %id, elapsed_ms = start.elapsed().as_millis(), "File preparation completed; content read pending");
    let mut data = receipt(&id, &dir, &record);
    data["staging_cleanup"] = json!(if staging_cleanup.is_ok() { "passed" } else { "failed" });
    Ok(data)
}

fn state(record: &mut ProcessingRecord) -> &mut PreparationState {
    record
        .preparation
        .as_mut()
        .expect("new preparation records have progress")
}

fn phase(dir: &Path, record: &mut ProcessingRecord, name: &str, status: &str) -> Result<(), FileProcessingError> {
    state(record).stage = name.into();
    state(record).stages.insert(name.into(), status.into());
    save_record(dir, record)?;
    tracing::info!(processing_id = %dir.file_name().and_then(|name| name.to_str()).unwrap_or("unknown"), phase = name, result = status, "File preparation stage");
    Ok(())
}

async fn run(
    context: &FileProcessingContext,
    dir: &Path,
    record: &mut ProcessingRecord,
    protected: bool,
    extension: &str,
    commands: &mut transfer::CommandScope,
) -> Result<(), FileProcessingError> {
    let path = working(dir, record);
    phase(dir, record, "copy", "in_progress")?;
    if protected {
        let suffix = Uuid::now_v7().simple().to_string();
        let upload_name = format!("upload-{suffix}.{extension}");
        let temporary_name = format!("download-{suffix}.{extension}");
        // Generated upload names stay compatible with the server's unlock_ convention.
        let remote_name = format!("{}.{extension}", &suffix[suffix.len() - 12..]);
        state(record).root_files.push(upload_name.clone());
        state(record).work_files.push(temporary_name.clone());
        state(record).remote_name = Some(remote_name.clone());
        save_record(dir, record)?;
        let upload = dir.join(upload_name);
        transfer::copy_upload_new(&record.source_path, &upload)?;
        record.source_sha256 = hash(&record.source_path)?;
        phase(dir, record, "copy", "passed")?;
        phase(dir, record, "runtime", "in_progress")?;
        let transport = Transport::load(context.prepare_home.as_deref())?;
        phase(dir, record, "runtime", "passed")?;
        phase(dir, record, "upload", "in_progress")?;
        let share = transport.upload(&upload, &remote_name).await?;
        state(record).remote_id = share.file_name().and_then(|value| value.to_str()).map(str::to_owned);
        state(record).server_save_path = Some(share.clone());
        phase(dir, record, "upload", "passed")?;
        phase(dir, record, "wait", "in_progress")?;
        transfer::wait_ready(&share).await?;
        phase(dir, record, "wait", "passed")?;
        let temporary = dir.join("work").join(temporary_name);
        phase(dir, record, "retrieve", "in_progress")?;
        transfer::retrieve(commands, &transport.scp, &share, &temporary).await?;
        if transfer::encrypted(&temporary)? {
            return Err(failure(
                "file_retrieved_result_invalid",
                "retrieved temporary file still has the known encrypted marker",
            ));
        }
        phase(dir, record, "retrieve", "passed")?;
        phase(dir, record, "rename", "in_progress")?;
        transfer::restore(commands, &temporary, &path).await?;
        if temporary.exists() {
            return Err(failure(
                "file_rename_failed",
                "temporary download remains after the CMD move",
            ));
        }
        phase(dir, record, "rename", "passed")?;
    } else {
        record.source_sha256 = copy_new(&record.source_path, &path)?;
        phase(dir, record, "copy", "passed")?;
    }
    phase(dir, record, "validate", "in_progress")?;
    if transfer::encrypted(&path)? {
        return Err(failure(
            "file_retrieved_result_invalid",
            "working file still has the known encrypted marker",
        ));
    }
    let detected = detected_format(&path);
    state(record).detected_format = detected.clone();
    if ["xls", "xlsx", "docx", "pptx"].contains(&detected.as_str()) && detected != extension {
        // Keep the restored original name and provide an additional engine-compatible suffix.
        let name = format!("engine-{}.{detected}", Uuid::now_v7().simple());
        state(record).work_files.push(name.clone());
        phase(dir, record, "engine_copy", "in_progress")?;
        let engine_path = dir.join("work").join(&name);
        if protected {
            transfer::engine_copy(commands, &path, &engine_path).await?;
        } else {
            copy_new(&path, &engine_path)?;
        }
        if hash(&path)? != hash(&engine_path)? {
            return Err(failure(
                "file_engine_copy_failed",
                "engine input differs from the restored working file",
            ));
        }
        record.working_name = Some(name);
        phase(dir, record, "engine_copy", "passed")?;
        record.format = detected;
    }
    phase(dir, record, "validate", "in_progress")?;
    record.working_sha256 = hash(&working(dir, record))?;
    phase(dir, record, "validate", "passed")?;
    Ok(())
}

fn clean_staging(dir: &Path, record: &ProcessingRecord) -> Result<(), FileProcessingError> {
    for name in &record.preparation.as_ref().expect("new preparation").root_files {
        let path = dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                no_link(&path)?;
                #[cfg(windows)]
                {
                    // Native copying preserves read-only attributes on our staging file.
                    let mut permissions = path.metadata().map_err(io)?.permissions();
                    if permissions.readonly() {
                        #[allow(
                            clippy::permissions_set_readonly_false,
                            reason = "Windows-only: clear the copied DOS read-only attribute"
                        )]
                        permissions.set_readonly(false);
                        fs::set_permissions(&path, permissions).map_err(io)?;
                    }
                }
                fs::remove_file(path).map_err(io)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io(error)),
        }
    }
    Ok(())
}

fn receipt(id: &str, dir: &Path, record: &ProcessingRecord) -> Value {
    let state = record.preparation.as_ref().expect("new preparation");
    json!({"processing_id":id,"working_path":working(dir,record),"working_sha256":record.working_sha256,
        "source_sha256":record.source_sha256,"format":record.format,"detected_format":state.detected_format,
        "engine":if record.format=="xls" {"hssf"} else {"officecli"},
        "original_name":state.original_name,"original_working_path":dir.join("work").join(&state.original_name),
        "protection":state.protection,"remote_name":state.remote_name,"remote_id":state.remote_id,
        "server_save_path":state.server_save_path,"stage":state.stage,"preparation":state,
        "prepare":state.status,"readback":"not_run","cleanup":"not_run"})
}

fn detected_format(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return "unrecognized".into();
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        let mut header = [0u8; 8];
        return if fs::File::open(path)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
            && header == [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]
        {
            if super::file_format::has_xls_workbook(path) {
                "xls"
            } else {
                "ole2"
            }
        } else {
            "unrecognized"
        }
        .into();
    };
    let mut content_types = String::new();
    if let Ok(types) = archive.by_name("[Content_Types].xml") {
        let _ = types.take(1024 * 1024).read_to_string(&mut content_types);
    }
    for (format, part, mime) in [
        (
            "xlsx",
            "xl/workbook.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        ),
        (
            "docx",
            "word/document.xml",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        ),
        (
            "pptx",
            "ppt/presentation.xml",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        ),
    ] {
        if content_types.contains(mime) && archive.by_name(part).is_ok() {
            return format.into();
        }
    }
    "zip".into()
}

#[cfg(test)]
#[path = "file_preparation_test.rs"]
mod tests;
