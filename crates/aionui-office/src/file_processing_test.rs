use super::*;
use tempfile::TempDir;

fn fixture() -> (TempDir, FileProcessingContext, String, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let context = FileProcessingContext {
        user_id: "user-a".into(),
        conversation_id: "conversation-a".into(),
        task_directory: temp.path().to_path_buf(),
        hssf_home: None,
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
