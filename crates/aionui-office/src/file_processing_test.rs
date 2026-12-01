use super::*;
use tempfile::TempDir;

fn fixture() -> (TempDir, FileProcessingContext, String, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let context = FileProcessingContext {
        user_id: "user-a".into(),
        conversation_id: "conversation-a".into(),
        task_directory: temp.path().to_path_buf(),
        hssf_home: None,
        prepare_home: None,
    };
    let id = format!("{PREFIX}{}", Uuid::now_v7());
    let dir = temp.path().join(&id);
    fs::create_dir(&dir).unwrap();
    let source = temp.path().join("original.xls");
    fs::write(&source, b"original").unwrap();
    let record = ProcessingRecord {
        version: 1,
        user_id: context.user_id.clone(),
        conversation_id: context.conversation_id.clone(),
        task_directory: root(&context).unwrap(),
        source_path: source.clone(),
        source_sha256: hash(&source).unwrap(),
        working_sha256: hash(&source).unwrap(),
        format: "xls".into(),
        recalculation: "not_run".into(),
        changes: vec![],
        final_path: None,
        final_sha256: None,
        accepted_uncalculated: false,
        working_name: None,
        preparation: None,
    };
    fs::write(dir.join("working.xls"), b"original").unwrap();
    save_record(&dir, &record).unwrap();
    (temp, context, id, dir)
}

#[test]
fn processing_record_rejects_another_user_and_conversation() {
    let (_temp, mut context, id, _dir) = fixture();
    context.user_id = "user-b".into();
    assert_eq!(load(&context, &id).unwrap_err().code, "file_context_mismatch");
    context.user_id = "user-a".into();
    context.conversation_id = "conversation-b".into();
    assert_eq!(load(&context, &id).unwrap_err().code, "file_context_mismatch");
}

#[test]
fn processing_id_cannot_escape_frozen_task_directory() {
    let (_temp, context, _id, _dir) = fixture();
    for value in ["../another", "C:\\another", ".aion-file-../x", ".aion-file-not-a-uuid"] {
        assert_eq!(load(&context, value).unwrap_err().code, "file_processing_id_invalid");
    }
}

#[test]
fn operations_on_one_record_are_serialized_by_an_os_lock() {
    let (_temp, context, id, _dir) = fixture();
    let (_dir, _record, lock) = load(&context, &id).unwrap();
    assert_eq!(load(&context, &id).unwrap_err().code, "file_processing_busy");
    drop(lock);
    assert!(load(&context, &id).is_ok());
}

#[test]
fn output_names_do_not_overwrite_original_or_other_files() {
    let (temp, _context, _id, _dir) = fixture();
    let output = output_path(temp.path(), "original.xls", "xls").unwrap();
    assert_eq!(output.file_name().unwrap(), "original (1).xls");
    for name in [
        "../result.xls",
        "a\\result.xls",
        "result.xlsx",
        "a:result.xls",
        "result.xls.",
    ] {
        assert_eq!(
            output_path(temp.path(), name, "xls").unwrap_err().code,
            "file_output_name_invalid"
        );
    }
}

#[test]
fn cleanup_preserves_unknown_entries_and_can_be_retried() {
    let (temp, context, id, dir) = fixture();
    let (_, record, lock) = load(&context, &id).unwrap();
    fs::write(dir.join("unrecorded.txt"), b"retain").unwrap();
    assert_eq!(cleanup(&dir, &record).unwrap_err().code, "file_cleanup_incomplete");
    assert!(dir.join("working.xls").exists());
    fs::remove_file(dir.join("unrecorded.txt")).unwrap();
    cleanup(&dir, &record).unwrap();
    drop(lock);
    assert!(!dir.exists());
    assert_eq!(fs::read(temp.path().join("original.xls")).unwrap(), b"original");
}

#[test]
fn changed_file_hash_is_not_silently_accepted() {
    let (_temp, _context, _id, dir) = fixture();
    let path = dir.join("working.xls");
    let baseline = hash(&path).unwrap();
    fs::write(&path, b"external edit").unwrap();
    assert_eq!(expected_hash(&path, &baseline).unwrap_err().code, "file_hash_conflict");
}

#[tokio::test]
async fn untrusted_context_fields_are_rejected_before_file_creation() {
    let (_temp, context, _id, _dir) = fixture();
    let error = execute_file_operation(
        &context,
        "file.prepare",
        json!({"source_path":"example.xls","user_id":"other-user"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "file_input_invalid");
    assert_eq!(error.execution, "not_executed");
}

#[tokio::test]
async fn prepare_copies_xls_without_rewriting_any_bytes_or_starting_hssf() {
    let (_temp, context, _id, _dir) = fixture();
    let source = context.task_directory.join("input.XLS");
    let original = b"PK\x03\x04\x14\x00\x09\x08fixture";
    fs::write(&source, original).unwrap();
    let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
        .await
        .unwrap();
    let path = Path::new(prepared["working_path"].as_str().unwrap());
    assert!(path.starts_with(root(&context).unwrap()));
    assert_ne!(path, source);
    assert_eq!(prepared["format"], "xls");
    assert_eq!(prepared["engine"], "hssf");
    assert_eq!(prepared["prepare"], "passed");
    assert_eq!(prepared["readback"], "not_run");
    assert_eq!(prepared["source_sha256"], hash(&source).unwrap());
    assert_eq!(prepared["working_sha256"], hash(path).unwrap());
    assert_eq!(prepared["protection"], "not_detected");
    assert_eq!(prepared["preparation"]["stages"]["upload"], "not_run");
    for field in ["pk_flags", "intranet_trigger", "preparation_method"] {
        assert!(prepared.get(field).is_none(), "unexpected {field}");
    }
    assert_eq!(fs::read(path).unwrap(), original);
    assert_eq!(fs::read(source).unwrap(), original);
}

#[tokio::test]
async fn prepare_rejects_unsupported_formats_without_creating_a_working_copy() {
    let (_temp, context, _id, _dir) = fixture();
    for extension in ["doc", "ppt", "pdf"] {
        let source = context.task_directory.join(format!("input.{extension}"));
        fs::write(&source, b"synthetic input").unwrap();
        let before = fs::read_dir(&context.task_directory).unwrap().count();
        let error = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "file_format_unsupported", "{extension}");
        assert_eq!(fs::read_dir(&context.task_directory).unwrap().count(), before);
    }
}

#[tokio::test]
async fn existing_modern_record_can_still_be_inspected() {
    let (_temp, context, id, dir) = fixture();
    let (_, mut record, lock) = load(&context, &id).unwrap();
    drop(lock);
    record.format = "xlsx".into();
    fs::rename(dir.join("working.xls"), dir.join("working.xlsx")).unwrap();
    save_record(&dir, &record).unwrap();
    let inspected = execute_file_operation(&context, "file.inspect", json!({"processing_id":id}))
        .await
        .unwrap();
    assert_eq!(inspected["format"], "xlsx");
    assert_eq!(inspected["working_sha256"], record.working_sha256);
}

#[tokio::test]
async fn prepare_rejects_oversized_input_before_creating_a_working_copy() {
    let temp = tempfile::tempdir().unwrap();
    let context = FileProcessingContext {
        user_id: "user-a".into(),
        conversation_id: "conversation-a".into(),
        task_directory: temp.path().to_path_buf(),
        hssf_home: None,
        prepare_home: None,
    };
    let source = temp.path().join("oversized.xls");
    File::create(&source).unwrap().set_len(MAX_FILE_BYTES + 1).unwrap();
    let error = prepare(&context, PrepareInput { source_path: source })
        .await
        .unwrap_err();
    assert_eq!(error.code, "file_size_invalid");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[tokio::test]
#[ignore = "set AIONUI_TEST_HSSF_HOME to a verified bundled runtime and run with --ignored"]
async fn xls_can_be_read_edited_and_delivered_without_changing_the_original() {
    let (_temp, mut context, _id, _dir) = fixture();
    context.hssf_home = Some(std::env::var_os("AIONUI_TEST_HSSF_HOME").unwrap().into());
    let source = context.task_directory.join("input.xls");
    let original = include_bytes!("../../aionui-app/tests/fixtures/file-processing/normal.xls");
    fs::write(&source, original).unwrap();
    let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
        .await
        .unwrap();
    assert_eq!(prepared["prepare"], "passed");
    assert_eq!(prepared["readback"], "not_run");
    assert!(prepared.get("metadata").is_none());
    assert_eq!(prepared["source_sha256"], prepared["working_sha256"]);
    let id = &prepared["processing_id"];
    let inspected = execute_file_operation(
        &context,
        "file.inspect",
        json!({"processing_id":id,"sheet":"报表","range":"B1:C1"}),
    )
    .await
    .unwrap();
    assert_eq!(inspected["readback"], "passed");
    assert_eq!(inspected["metadata"]["cells"][0]["value"], 12.5);
    let written = execute_file_operation(
        &context,
        "file.xls.write",
        json!({"processing_id":id,"expected_sha256":prepared["working_sha256"],
            "changes":[{"sheet":"报表","cell":"B1","type":"number","value":100}]}),
    )
    .await
    .unwrap();
    assert_eq!(written["recalculation"], "passed");
    let finished = execute_file_operation(
        &context,
        "file.finish",
        json!({"processing_id":id,"expected_sha256":written["working_sha256"],"output_name":"final.xls"}),
    )
    .await
    .unwrap();
    assert_eq!(finished["delivery"], "passed");
    assert_eq!(finished["cleanup"], "passed");
    let verified = hssf(
        context.hssf_home.as_deref(),
        json!({"action":"inspect","path":finished["final_path"],"sheet":"报表","range":"B1:C1"}),
    )
    .await
    .unwrap();
    assert_eq!(verified["cells"][0]["value"], 100.0);
    assert_eq!(verified["cells"][1]["cached_value"], 200.0);
    assert_eq!(fs::read(source).unwrap(), original);
    assert!(!Path::new(prepared["working_path"].as_str().unwrap()).exists());
}

#[tokio::test]
#[ignore = "set AIONUI_TEST_HSSF_HOME to a verified bundled runtime and run with --ignored"]
async fn unrecognized_header_reaches_real_hssf_and_reports_the_engine_failure() {
    let (_temp, mut context, _id, _dir) = fixture();
    context.hssf_home = Some(std::env::var_os("AIONUI_TEST_HSSF_HOME").unwrap().into());
    let source = context.task_directory.join("unrecognized.xls");
    let original = b"not an XLS workbook";
    fs::write(&source, original).unwrap();
    let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
        .await
        .unwrap();
    assert_eq!(prepared["readback"], "not_run");
    let error = execute_file_operation(
        &context,
        "file.inspect",
        json!({"processing_id":prepared["processing_id"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "hssf_operation_failed");
    assert_eq!(error.execution, "failed");
    assert_eq!(error.data["readback"], "failed");
    assert_eq!(error.data["cleanup"], "not_run");
    {
        let (dir, record, _lock) = load(&context, prepared["processing_id"].as_str().unwrap()).unwrap();
        assert_eq!(fs::read(working(&dir, &record)).unwrap(), original);
    }
    let finish_error = execute_file_operation(
        &context,
        "file.finish",
        json!({"processing_id":prepared["processing_id"],"expected_sha256":prepared["working_sha256"],
            "output_name":"invalid-result.xls"}),
    )
    .await
    .unwrap_err();
    assert_eq!(finish_error.code, "hssf_operation_failed");
    assert!(!context.task_directory.join("invalid-result.xls").exists());
    assert!(Path::new(prepared["working_path"].as_str().unwrap()).exists());
    assert_eq!(fs::read(source).unwrap(), original);
    println!("ENGINE_OPEN_ATTEMPT code={} message={}", error.code, error.message);
}

#[tokio::test]
async fn mismatched_xls_package_is_routed_to_officecli_with_a_separate_engine_copy() {
    let (_temp, context, _id, _dir) = fixture();
    let source = context.task_directory.join("mismatched.xls");
    let mut book = rust_xlsxwriter::Workbook::new();
    book.add_worksheet().write_string(0, 0, "content").unwrap();
    let original = book.save_to_buffer().unwrap();
    fs::write(&source, &original).unwrap();
    let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
        .await
        .unwrap();
    assert_eq!(prepared["format"], "xlsx");
    assert_eq!(prepared["detected_format"], "xlsx");
    assert_eq!(prepared["engine"], "officecli");
    assert_eq!(prepared["readback"], "not_run");
    assert_eq!(
        Path::new(prepared["working_path"].as_str().unwrap())
            .extension()
            .unwrap(),
        "xlsx"
    );
    assert_eq!(
        Path::new(prepared["original_working_path"].as_str().unwrap())
            .file_name()
            .unwrap(),
        "mismatched.xls"
    );
    assert_eq!(fs::read(prepared["working_path"].as_str().unwrap()).unwrap(), original);
    assert_eq!(
        fs::read(prepared["original_working_path"].as_str().unwrap()).unwrap(),
        original
    );
    assert_eq!(fs::read(source).unwrap(), original);
    let inspected = execute_file_operation(
        &context,
        "file.inspect",
        json!({"processing_id":prepared["processing_id"],"state_only":true}),
    )
    .await
    .unwrap();
    assert_eq!(inspected["format"], "xlsx");
    assert_eq!(inspected["readback"], "not_run");
}

#[tokio::test]
async fn actual_xls_with_modern_suffix_uses_hssf_without_a_prepare_time_content_read() {
    let (_temp, context, _id, _dir) = fixture();
    let source = context.task_directory.join("legacy-content.xlsx");
    let bytes = include_bytes!("../../aionui-app/tests/fixtures/file-processing/normal.xls");
    fs::write(&source, bytes).unwrap();
    let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
        .await
        .unwrap();
    assert_eq!(prepared["detected_format"], "xls");
    assert_eq!(prepared["format"], "xls");
    assert_eq!(prepared["engine"], "hssf");
    assert_eq!(prepared["readback"], "not_run");
    assert_eq!(
        Path::new(prepared["working_path"].as_str().unwrap())
            .extension()
            .unwrap(),
        "xls"
    );
    assert_eq!(fs::read(prepared["working_path"].as_str().unwrap()).unwrap(), bytes);
    assert_eq!(fs::read(source).unwrap(), bytes);
}

#[cfg(windows)]
#[tokio::test]
async fn dangling_record_and_lock_reparse_points_never_escape_the_processing_directory() {
    async fn dangling_junction(link: &Path, target: &Path) {
        fs::create_dir(target).unwrap();
        let mut command = aionui_runtime::Builder::clean_cli("powershell.exe");
        command.args(["-NoProfile","-NonInteractive","-Command","New-Item -ItemType Junction -Path $env:FPO_TEST_LINK -Target $env:FPO_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("FPO_TEST_LINK",link).env("FPO_TEST_TARGET",target);
        let result = command.output().await.unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        fs::remove_dir(target).unwrap();
        assert!(fs::symlink_metadata(link).is_ok());
        assert!(!link.exists());
    }
    // Junctions exercise the same dangling Windows reparse-point guard without file-symlink privilege.
    let (temp, context, id, dir) = fixture();
    let (_, record, lock) = load(&context, &id).unwrap();
    drop(lock);
    let outside = temp.path().join("missing-outside");
    dangling_junction(&dir.join("record.next"), &outside).await;
    let before = fs::read(dir.join("record.json")).unwrap();
    assert_eq!(save_record(&dir, &record).unwrap_err().code, "file_path_invalid");
    assert!(!outside.exists());
    assert_eq!(fs::read(dir.join("record.json")).unwrap(), before);
    fs::remove_dir(dir.join("record.next")).unwrap();
    let outside_file = temp.path().join("keep-outside.json");
    fs::write(&outside_file, b"outside bytes must survive").unwrap();
    fs::hard_link(&outside_file, dir.join("record.next")).unwrap();
    save_record(&dir, &record).unwrap();
    assert_eq!(fs::read(&outside_file).unwrap(), b"outside bytes must survive");
    fs::remove_file(dir.join("operation.lock")).unwrap();
    dangling_junction(&dir.join("operation.lock"), &outside).await;
    assert_eq!(load(&context, &id).unwrap_err().code, "file_path_invalid");
    assert!(!outside.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn cleanup_directory_lock_keeps_the_record_retryable_for_both_versions() {
    use std::os::windows::fs::OpenOptionsExt;
    for modern_record in [false, true] {
        let (_temp, context, id, dir) = fixture();
        let (id, dir) = if modern_record {
            let source = context.task_directory.join("retry.xls");
            fs::write(&source, b"ordinary workbook placeholder").unwrap();
            let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
                .await
                .unwrap();
            let id = prepared["processing_id"].as_str().unwrap().to_owned();
            let dir = context.task_directory.join(&id);
            (id, dir)
        } else {
            (id, dir)
        };
        let (_, mut record, lock) = load(&context, &id).unwrap();
        let final_path = root(&context).unwrap().join("final-retry.xls");
        fs::write(&final_path, b"already delivered bytes").unwrap();
        record.final_path = Some(final_path.clone());
        record.final_sha256 = Some(hash(&final_path).unwrap());
        save_record(&dir, &record).unwrap();
        let directory_handle = OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x0200_0000)
            .open(&dir)
            .unwrap();
        assert!(cleanup(&dir, &record).is_err());
        assert!(dir.join("record.json").is_file());
        drop(directory_handle);
        drop(lock);
        let (_, recovered, lock) = load(&context, &id).unwrap();
        assert_eq!(recovered.final_path, Some(final_path.clone()));
        cleanup(&dir, &recovered).unwrap();
        drop(lock);
        assert!(!dir.exists());
        assert_eq!(fs::read(final_path).unwrap(), b"already delivered bytes");
    }
}

#[tokio::test]
#[ignore = "set AIONUI_TEST_OFFICECLI and managed OfficeCLI environment to run actual engine delivery"]
async fn modern_formats_prepare_edit_verify_finish_and_cleanup_with_real_officecli() {
    async fn run(args: Vec<String>) -> Value {
        let binary = std::env::var_os("AIONUI_TEST_OFFICECLI").expect("verified OfficeCLI required");
        let mut command = aionui_runtime::Builder::clean_cli(binary);
        command
            .args(args)
            .env("OFFICECLI_NO_AUTO_RESIDENT", "1")
            .env("OFFICECLI_SKIP_UPDATE", "1");
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["success"], true, "{result}");
        result
    }
    for (format, suffix) in [("xlsx", "xlsx"), ("docx", "docx"), ("pptx", "pptx"), ("xlsx", "xls")] {
        let (_temp, context, _id, _dir) = fixture();
        let generated = context.task_directory.join(format!("generated.{format}"));
        run(vec![
            "create".into(),
            generated.to_string_lossy().into_owned(),
            "--json".into(),
        ])
        .await;
        let source = context.task_directory.join(format!("original-source.{suffix}"));
        fs::rename(generated, &source).unwrap();
        let before = fs::read(&source).unwrap();
        let prepared = execute_file_operation(&context, "file.prepare", json!({"source_path":source}))
            .await
            .unwrap();
        assert_eq!(prepared["engine"], "officecli");
        assert_eq!(prepared["format"], format);
        let working = prepared["working_path"].as_str().unwrap().to_owned();
        run(vec![
            "set".into(),
            working.clone(),
            "/".into(),
            "--prop".into(),
            "author=FilePrepareTest".into(),
            "--json".into(),
        ])
        .await;
        run(vec!["close".into(), working.clone(), "--json".into()]).await;
        let changed = run(vec![
            "get".into(),
            working.clone(),
            "/".into(),
            "--depth".into(),
            "0".into(),
            "--json".into(),
        ])
        .await;
        assert_eq!(changed["data"]["results"][0]["format"]["author"], "FilePrepareTest");
        let state = execute_file_operation(
            &context,
            "file.inspect",
            json!({"processing_id":prepared["processing_id"],"state_only":true}),
        )
        .await
        .unwrap();
        assert_ne!(state["working_sha256"], prepared["working_sha256"]);
        assert_eq!(state["readback"], "not_run");
        let finished=execute_file_operation(&context,"file.finish",json!({"processing_id":prepared["processing_id"],"expected_sha256":state["working_sha256"],"output_name":format!("final.{format}"),"checks":[{"selector":"/","expected":{"success":true,"data":{"matches":1}}}]})).await.unwrap();
        assert_eq!(finished["delivery"], "passed");
        assert_eq!(finished["cleanup"], "passed");
        let final_path = finished["final_path"].as_str().unwrap().to_owned();
        let verified = run(vec![
            "get".into(),
            final_path,
            "/".into(),
            "--depth".into(),
            "0".into(),
            "--json".into(),
        ])
        .await;
        assert_eq!(verified["data"]["results"][0]["format"]["author"], "FilePrepareTest");
        assert_eq!(fs::read(source).unwrap(), before);
        assert!(!Path::new(&working).exists());
    }
}
