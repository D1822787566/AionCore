use super::super::file_prepare_transport::ENCRYPTED_HEADER;
use super::super::file_processing::execute_file_operation;
use super::*;
use std::path::PathBuf;
use tempfile::TempDir;

fn context() -> (TempDir, FileProcessingContext) {
    let temp = tempfile::tempdir().unwrap();
    let context = FileProcessingContext {
        user_id: "prepare-user".into(),
        conversation_id: "prepare-conversation".into(),
        task_directory: temp.path().to_path_buf(),
        hssf_home: None,
        prepare_home: None,
    };
    (temp, context)
}

#[tokio::test]
async fn all_four_formats_prepare_independently_without_upload_or_engine() {
    let (_temp, context) = context();
    for extension in ["xls", "xlsx", "docx", "pptx"] {
        let source = context.task_directory.join(format!("candidate.{extension}"));
        fs::write(&source, b"ordinary bytes for deferred content read").unwrap();
        let first = prepare(
            &context,
            PrepareInput {
                source_path: source.clone(),
            },
        )
        .await
        .unwrap();
        let second = prepare(
            &context,
            PrepareInput {
                source_path: source.clone(),
            },
        )
        .await
        .unwrap();
        assert_ne!(first["processing_id"], second["processing_id"]);
        assert_eq!(first["original_name"], source.file_name().unwrap().to_str().unwrap());
        assert_eq!(first["prepare"], "passed");
        assert_eq!(first["readback"], "not_run");
        assert_eq!(first["preparation"]["stages"]["upload"], "not_run");
        assert_eq!(first["source_sha256"], first["working_sha256"]);
        let inspected = execute_file_operation(
            &context,
            "file.inspect",
            json!({"processing_id":first["processing_id"],"state_only":true}),
        )
        .await
        .unwrap();
        assert_eq!(inspected["readback"], "not_run");
        let (dir, record, lock) = load(&context, first["processing_id"].as_str().unwrap()).unwrap();
        assert_eq!(record.version, 2);
        super::super::file_processing::cleanup(&dir, &record).unwrap();
        drop(lock);
        assert!(source.is_file());
    }
}

#[tokio::test]
async fn protected_input_without_bundle_keeps_queryable_failure_and_cleans_staging() {
    let (_temp, context) = context();
    let source = context.task_directory.join("unlock_原名.xls");
    let bytes = [ENCRYPTED_HEADER.as_slice(), b"protected original"].concat();
    fs::write(&source, &bytes).unwrap();
    let error = prepare(
        &context,
        PrepareInput {
            source_path: source.clone(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "file_prepare_runtime_missing");
    assert_eq!(error.execution, "failed");
    assert_eq!(error.data["stage"], "runtime");
    assert_eq!(error.data["prepare"], "failed");
    assert_eq!(error.data["staging_cleanup"], "passed");
    let id = error.data["processing_id"].as_str().unwrap();
    let inspected = execute_file_operation(&context, "file.inspect", json!({"processing_id":id}))
        .await
        .unwrap();
    assert_eq!(inspected["prepare"], "failed");
    assert_eq!(inspected["readback"], "not_run");
    let (dir, record, _lock) = load(&context, id).unwrap();
    for name in &record.preparation.as_ref().unwrap().root_files {
        assert!(!dir.join(name).exists());
    }
    drop(_lock);
    let error = execute_file_operation(
        &context,
        "file.finish",
        json!({"processing_id":id,"expected_sha256":"unknown","output_name":"final.xls"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "file_prepare_incomplete");
    assert_eq!(fs::read(source).unwrap(), bytes);
}

#[tokio::test]
async fn short_header_is_rejected_before_creating_processing_artifacts() {
    let (_temp, context) = context();
    let source = context.task_directory.join("truncated.xlsx");
    fs::write(&source, b"abc").unwrap();
    let error = prepare(&context, PrepareInput { source_path: source })
        .await
        .unwrap_err();
    assert_eq!(error.code, "file_header_invalid");
    assert_eq!(error.data["protection"], "unknown");
    assert_eq!(error.data["stage"], "detect");
    assert_eq!(fs::read_dir(&context.task_directory).unwrap().count(), 1);
}

#[tokio::test]
async fn new_record_paths_and_unknown_files_are_checked_before_cleanup() {
    let (_temp, context) = context();
    let source = context.task_directory.join("candidate.xls");
    fs::write(&source, b"unknown workbook bytes").unwrap();
    let prepared = prepare(
        &context,
        PrepareInput {
            source_path: source.clone(),
        },
    )
    .await
    .unwrap();
    let id = prepared["processing_id"].as_str().unwrap();
    let (dir, mut record, lock) = load(&context, id).unwrap();
    fs::write(dir.join("work/unknown.txt"), b"keep").unwrap();
    assert_eq!(
        super::super::file_processing::cleanup(&dir, &record).unwrap_err().code,
        "file_cleanup_incomplete"
    );
    assert!(working(&dir, &record).is_file());
    record.working_name = Some("../source.xls".into());
    save_record(&dir, &record).unwrap();
    drop(lock);
    assert_eq!(load(&context, id).unwrap_err().code, "file_record_invalid");
    assert!(source.exists());
}

#[tokio::test(start_paused = true)]
async fn missing_empty_and_short_shared_files_do_not_pass_polling() {
    let (_temp, context) = context();
    for (name, bytes) in [("empty", b"".as_slice()), ("short", b"abc".as_slice())] {
        let path = context.task_directory.join(name);
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            transfer::wait_ready(&path).await.unwrap_err().code,
            "file_shared_result_timeout"
        );
    }
    assert_eq!(
        transfer::wait_ready(&context.task_directory.join("missing"))
            .await
            .unwrap_err()
            .code,
        "file_shared_result_timeout"
    );
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn shared_wait_uses_metadata_without_opening_protected_contents() {
    use std::os::windows::fs::OpenOptionsExt;

    let (_temp, context) = context();
    let path = context.task_directory.join("unlock_shared.xls");
    fs::write(&path, ENCRYPTED_HEADER).unwrap();
    let _exclusive = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    assert!(fs::symlink_metadata(&path).is_ok());
    assert!(fs::File::open(&path).is_err());

    transfer::wait_ready(&path).await.unwrap();
}

#[cfg(windows)]
fn bundle(home: &Path, upload_url: &str, share_root: &Path) {
    fs::create_dir_all(home).unwrap();
    let scp = std::env::var_os("AIONUI_TEST_SCP_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:/Windows/System32/OpenSSH/scp.exe"));
    assert!(
        scp.is_file(),
        "Windows test fixture requires AIONUI_TEST_SCP_PATH or installed OpenSSH scp"
    );
    fs::copy(&scp, home.join("scp.exe")).unwrap();
    fs::write(
        home.join("config.json"),
        serde_json::to_vec(&json!({"upload_url":upload_url,"share_root":share_root})).unwrap(),
    )
    .unwrap();
    let mut files = BTreeMap::new();
    for name in ["scp.exe", "config.json"] {
        files.insert(name, hash(&home.join(name)).unwrap());
    }
    fs::write(
        home.join("manifest.json"),
        serde_json::to_vec(&json!({"schemaVersion":1,"product":"file-prepare","files":files})).unwrap(),
    )
    .unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn protected_upload_preserves_native_copy_metadata_before_http() {
    use axum::{Router, extract::Multipart, http::StatusCode, routing::post};
    use std::sync::{Arc, Mutex};

    let (_temp, mut context) = context();
    let source = context.task_directory.join("中文 source & (1).xlsx");
    let bytes = [ENCRYPTED_HEADER.as_slice(), b"synthetic upload bytes"].concat();
    fs::write(&source, &bytes).unwrap();
    fs::write(
        format!("{}:copy-metadata", source.display()),
        b"synthetic alternate stream",
    )
    .unwrap();
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let mut permissions = source.metadata().unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&source, permissions).unwrap();

    let received = Arc::new(Mutex::new(None));
    let received_handler = received.clone();
    let task = context.task_directory.clone();
    let app = Router::new().route(
        "/upload",
        post(move |mut multipart: Multipart| {
            let received = received_handler.clone();
            let task = task.clone();
            async move {
                let field = multipart.next_field().await.unwrap().unwrap();
                assert_eq!(field.name(), Some("files"));
                let uploaded = field.bytes().await.unwrap().to_vec();
                let dir = fs::read_dir(task)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| path.file_name().unwrap().to_string_lossy().starts_with(PREFIX))
                    .unwrap();
                let copy = fs::read_dir(dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| path.file_name().unwrap().to_string_lossy().starts_with("upload-"))
                    .unwrap();
                let metadata = copy.metadata().unwrap();
                let stream = fs::read(format!("{}:copy-metadata", copy.display())).ok();
                *received.lock().unwrap() = Some((
                    uploaded,
                    metadata.modified().unwrap(),
                    stream,
                    metadata.permissions().readonly(),
                ));
                // Stop at the upload response: this fixture never starts SCP.
                StatusCode::BAD_REQUEST
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/upload", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let home = context.task_directory.join("bundle");
    bundle(&home, &url, &context.task_directory);
    context.prepare_home = Some(home);
    let error = prepare(
        &context,
        PrepareInput {
            source_path: source.clone(),
        },
    )
    .await
    .unwrap_err();
    server.abort();
    let mut permissions = source.metadata().unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false, reason = "Windows-only fixture cleanup")]
    permissions.set_readonly(false);
    fs::set_permissions(&source, permissions).unwrap();

    assert_eq!(error.code, "file_upload_failed");
    assert_eq!(error.data["stage"], "upload");
    assert_eq!(error.data["preparation"]["stages"]["copy"], "passed");
    assert_eq!(error.data["preparation"]["stages"]["retrieve"], "not_run");
    assert_eq!(error.data["staging_cleanup"], "passed");
    assert_eq!(error.data["source_sha256"], hash(&source).unwrap());
    assert_eq!(fs::read(&source).unwrap(), bytes);
    let (uploaded, actual_modified, stream, readonly) = received.lock().unwrap().take().unwrap();
    assert_eq!(uploaded, bytes);
    assert_eq!(
        actual_modified, modified,
        "upload copy must preserve the source modification time"
    );
    assert_eq!(stream.as_deref(), Some(b"synthetic alternate stream".as_slice()));
    assert!(
        readonly,
        "native copy must preserve the source read-only attribute until staging cleanup"
    );
}

#[cfg(windows)]
#[test]
fn native_upload_copy_preserves_existing_targets_and_rejects_invalid_sources() {
    let (_temp, context) = context();
    let source = context.task_directory.join("source.xlsx");
    let target = context.task_directory.join("existing.xlsx");
    fs::write(&source, b"source bytes").unwrap();
    fs::write(&target, b"existing target").unwrap();
    assert_eq!(
        transfer::copy_upload_new(&source, &target).unwrap_err().code,
        "file_io_failed"
    );
    assert_eq!(fs::read(&target).unwrap(), b"existing target");
    assert_eq!(fs::read(&source).unwrap(), b"source bytes");
    let missing_target = context.task_directory.join("not-created.xlsx");
    assert_eq!(
        transfer::copy_upload_new(&context.task_directory, &missing_target)
            .unwrap_err()
            .code,
        "file_size_invalid"
    );
    assert!(!missing_target.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn protected_http_cmd_scp_and_restore_use_the_returned_unlock_path() {
    use axum::{Router, extract::Multipart, routing::post};
    use std::sync::{Arc, Mutex};
    let (_temp, mut context) = context();
    let share = context.task_directory.join("shared space & !literal!");
    fs::create_dir(&share).unwrap();
    let text = share.to_string_lossy().replace('/', "\\");
    let (drive, rest) = text.split_once(':').expect("local test directory must use a drive");
    let unc_share = PathBuf::from(format!(r"\\localhost\{}$\{}", drive, rest.trim_start_matches('\\')));
    let original = context.task_directory.join("unlock_中文 & %PATH% !literal! (1).xls");
    let protected = [ENCRYPTED_HEADER.as_slice(), b"protected input bytes"].concat();
    fs::write(&original, &protected).unwrap();
    let received = Arc::new(Mutex::new(None));
    let received_handler = received.clone();
    let share_handler = share.clone();
    let unc_share_handler = unc_share.clone();
    let output = include_bytes!("../../aionui-app/tests/fixtures/file-processing/normal.xls").to_vec();
    let served = output.clone();
    let app = Router::new().route(
        "/upload",
        post(move |mut multipart: Multipart| {
            let share = share_handler.clone();
            let unc_share = unc_share_handler.clone();
            let received = received_handler.clone();
            let output = served.clone();
            async move {
                let field = multipart.next_field().await.unwrap().unwrap();
                assert_eq!(field.name(), Some("files"));
                let name = field.file_name().unwrap().to_owned();
                assert!(!name.starts_with("unlock_"));
                assert_eq!(name.split('.').next().unwrap().len(), 12);
                let bytes = field.bytes().await.unwrap();
                *received.lock().unwrap() = Some(bytes.to_vec());
                let result = share.join(format!("unlock_{name}"));
                fs::write(&result, output).unwrap();
                let result_unc = unc_share.join(format!("unlock_{name}"));
                axum::Json(json!({"uploaded_files":[{"save_path":result_unc.to_string_lossy().replace('\\',"/")}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/upload", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let home = context.task_directory.join("bundle & %PATH% !literal!");
    bundle(&home, &url, &unc_share);
    context.prepare_home = Some(home);
    context.hssf_home = std::env::var_os("AIONUI_TEST_HSSF_HOME").map(PathBuf::from);
    let result = prepare(
        &context,
        PrepareInput {
            source_path: original.clone(),
        },
    )
    .await;
    server.abort();
    let prepared = result.unwrap();
    assert_eq!(received.lock().unwrap().as_ref().unwrap(), &protected);
    assert_eq!(prepared["prepare"], "passed");
    assert_eq!(prepared["protection"], "known_protected");
    assert_eq!(prepared["readback"], "not_run");
    let remote = prepared["remote_name"].as_str().unwrap();
    assert_eq!(prepared["remote_id"], format!("unlock_{remote}"));
    assert_eq!(
        Path::new(prepared["server_save_path"].as_str().unwrap())
            .file_name()
            .unwrap(),
        format!("unlock_{remote}").as_str()
    );
    assert_eq!(
        Path::new(prepared["working_path"].as_str().unwrap()).file_name(),
        original.file_name()
    );
    assert_eq!(fs::read(prepared["working_path"].as_str().unwrap()).unwrap(), output);
    assert_eq!(fs::read(original).unwrap(), protected);
    assert_ne!(prepared["source_sha256"], prepared["working_sha256"]);
    for phase in [
        "copy",
        "upload",
        "wait",
        "retrieve",
        "rename",
        "validate",
        "staging_cleanup",
    ] {
        assert_eq!(prepared["preparation"]["stages"][phase], "passed", "{phase}");
    }
    let (dir, record, _lock) = load(&context, prepared["processing_id"].as_str().unwrap()).unwrap();
    for name in record.preparation.as_ref().unwrap().root_files.iter() {
        assert!(!dir.join(name).exists());
    }
    assert_eq!(fs::read_dir(dir.join("work")).unwrap().count(), 1);
    drop(_lock);
    if context.hssf_home.is_some() {
        let id = &prepared["processing_id"];
        let read = execute_file_operation(
            &context,
            "file.inspect",
            json!({"processing_id":id,"sheet":"报表","range":"B1:C1"}),
        )
        .await
        .unwrap();
        assert_eq!(read["metadata"]["cells"][0]["value"], 12.5);
        let write=execute_file_operation(&context,"file.xls.write",json!({"processing_id":id,"expected_sha256":prepared["working_sha256"],"changes":[{"sheet":"报表","cell":"B1","type":"number","value":456}]})).await.unwrap();
        let finish = execute_file_operation(
            &context,
            "file.finish",
            json!({"processing_id":id,"expected_sha256":write["working_sha256"],"output_name":"protected-result.xls"}),
        )
        .await
        .unwrap();
        assert_eq!(finish["delivery"], "passed");
        assert_eq!(finish["cleanup"], "passed");
        let reopened = super::super::file_processing_runtime::hssf(
            context.hssf_home.as_deref(),
            json!({"action":"inspect","path":finish["final_path"],"sheet":"报表","range":"B1:C1"}),
        )
        .await
        .unwrap();
        assert_eq!(reopened["cells"][0]["value"], 456.0);
        assert_eq!(reopened["cells"][1]["cached_value"], 912.0);
        assert!(!Path::new(prepared["working_path"].as_str().unwrap()).exists());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn protected_download_is_rejected_after_scp_before_restore() {
    use axum::{Router, extract::Multipart, routing::post};

    let (_temp, mut context) = context();
    let share = context.task_directory.join("shared");
    fs::create_dir(&share).unwrap();
    let text = share.to_string_lossy().replace('/', "\\");
    let (drive, rest) = text.split_once(':').expect("local test directory must use a drive");
    let unc_share = PathBuf::from(format!(r"\\localhost\{}$\{}", drive, rest.trim_start_matches('\\')));
    let original = context.task_directory.join("protected.xlsx");
    let protected = [ENCRYPTED_HEADER.as_slice(), b"still protected after retrieval"].concat();
    fs::write(&original, &protected).unwrap();
    let returned_bytes = protected.clone();
    let shared_path = unc_share.clone();
    let app = Router::new().route(
        "/upload",
        post(move |mut multipart: Multipart| {
            let share = share.clone();
            let shared_path = shared_path.clone();
            let bytes = returned_bytes.clone();
            async move {
                let field = multipart.next_field().await.unwrap().unwrap();
                assert_eq!(field.name(), Some("files"));
                let name = field.file_name().unwrap().to_owned();
                assert_eq!(field.bytes().await.unwrap().as_ref(), bytes.as_slice());
                let result = format!("unlock_{name}");
                fs::write(share.join(&result), &bytes).unwrap();
                axum::Json(json!({"uploaded_files":[{"save_path":shared_path.join(result)}]}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/upload", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = context.task_directory.join("bundle");
    bundle(&home, &url, &unc_share);
    context.prepare_home = Some(home);

    let result = prepare(
        &context,
        PrepareInput {
            source_path: original.clone(),
        },
    )
    .await;
    server.abort();
    let error = result.unwrap_err();
    assert_eq!(error.code, "file_retrieved_result_invalid");
    assert_eq!(error.execution, "failed");
    assert_eq!(error.data["stage"], "retrieve");
    let stages = &error.data["preparation"]["stages"];
    assert_eq!(stages["wait"], "passed");
    assert_eq!(stages["retrieve"], "failed");
    assert_eq!(stages["rename"], "not_run");
    assert_eq!(error.data["staging_cleanup"], "passed");
    let id = error.data["processing_id"].as_str().unwrap();
    let (dir, record, _lock) = load(&context, id).unwrap();
    let state = record.preparation.as_ref().unwrap();
    let download = state
        .work_files
        .iter()
        .find(|name| name.starts_with("download-"))
        .unwrap();
    assert_eq!(fs::read(dir.join("work").join(download)).unwrap(), protected);
    assert!(!working(&dir, &record).exists());
    assert!(state.root_files.iter().all(|name| !dir.join(name).exists()));
    assert_eq!(fs::read(original).unwrap(), protected);
}

#[cfg(windows)]
#[tokio::test]
async fn malformed_upload_and_outside_response_fail_before_scp_and_leave_a_record() {
    use axum::{Router, routing::post};
    for response in [
        json!({}),
        json!({"uploaded_files":[{"save_path":"C:/outside/unlock_result.xls"}]}),
    ] {
        let (_temp, mut context) = context();
        let share = context.task_directory.join("shared");
        fs::create_dir(&share).unwrap();
        let source = context.task_directory.join("input.xls");
        fs::write(&source, [ENCRYPTED_HEADER.as_slice(), b"data"].concat()).unwrap();
        let app = Router::new().route(
            "/upload",
            post(move || {
                let body = response.clone();
                async move { axum::Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/upload", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let home = context.task_directory.join("bundle");
        bundle(&home, &url, &share);
        context.prepare_home = Some(home);
        let error = prepare(&context, PrepareInput { source_path: source })
            .await
            .unwrap_err();
        server.abort();
        assert_eq!(error.code, "file_upload_response_invalid");
        assert_eq!(error.data["stage"], "upload");
        assert_eq!(error.data["preparation"]["stages"]["retrieve"], "not_run");
        assert_eq!(error.data["staging_cleanup"], "passed");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn cmd_move_refuses_old_destination_and_runtime_manifest_rejects_changed_binary() {
    let (_temp, context) = context();
    let source = context.task_directory.join("source.xls");
    let target = context.task_directory.join("target.xls");
    fs::write(&source, b"new data").unwrap();
    fs::write(&target, b"old data").unwrap();
    assert_eq!(
        transfer::restore(&mut transfer::CommandScope::default(), &source, &target)
            .await
            .unwrap_err()
            .code,
        "file_rename_failed"
    );
    assert_eq!(fs::read(&source).unwrap(), b"new data");
    assert_eq!(fs::read(target).unwrap(), b"old data");
    let home = context.task_directory.join("bundle");
    bundle(&home, "http://127.0.0.1/upload", &context.task_directory);
    fs::write(home.join("scp.exe"), b"corrupt").unwrap();
    assert_eq!(
        Transport::load(Some(&home)).err().unwrap().code,
        "file_prepare_runtime_invalid"
    );
}
