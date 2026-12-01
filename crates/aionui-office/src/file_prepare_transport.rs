//! Existing intranet upload contract and fixed Windows CMD transfer commands.
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use aionui_runtime::Builder;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

use super::file_processing::{MAX_FILE_BYTES, hash, no_link, regular_file};
use super::file_processing_runtime::failure;
use super::file_processing_types::FileProcessingError;

pub(super) const ENCRYPTED_HEADER: [u8; 4] = [0x62, 0x14, 0x23, 0x65];

#[cfg(windows)]
pub(super) fn copy_upload_new(source: &Path, target: &Path) -> Result<(), FileProcessingError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        COPY_FILE_ALLOW_DECRYPTED_DESTINATION, COPY_FILE_FAIL_IF_EXISTS, COPYFILE2_EXTENDED_PARAMETERS, CopyFile2,
    };

    regular_file(source)?;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    let parameters = COPYFILE2_EXTENDED_PARAMETERS {
        dwSize: std::mem::size_of::<COPYFILE2_EXTENDED_PARAMETERS>() as u32,
        // Match copy2's CopyFile2 flag while retaining our no-overwrite contract.
        dwCopyFlags: COPY_FILE_ALLOW_DECRYPTED_DESTINATION | COPY_FILE_FAIL_IF_EXISTS,
        ..Default::default()
    };
    // SAFETY: both path buffers are NUL-terminated and live through this synchronous
    // call; the sized parameters contain no callbacks or borrowed context.
    let result = unsafe { CopyFile2(source.as_ptr(), destination.as_ptr(), &parameters) };
    if result < 0 {
        return Err(super::file_processing::io(std::io::Error::other(format!(
            "CopyFile2 failed with HRESULT 0x{:08x}",
            result as u32
        ))));
    }
    regular_file(target)?;
    tracing::info!(copy_method = "windows_copyfile2", "Upload staging copy completed");
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn copy_upload_new(_source: &Path, _target: &Path) -> Result<(), FileProcessingError> {
    Err(failure(
        "file_prepare_platform_unsupported",
        "the protected-file upload copy requires Windows",
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub upload_url: String,
    pub share_root: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    product: String,
    files: BTreeMap<String, String>,
}

pub(super) struct Transport {
    pub scp: PathBuf,
    settings: Settings,
}

impl Transport {
    pub fn load(home: Option<&Path>) -> Result<Self, FileProcessingError> {
        if !cfg!(windows) {
            return Err(failure(
                "file_prepare_platform_unsupported",
                "the protected-file transfer requires Windows CMD",
            ));
        }
        let home = home.filter(|path| path.is_absolute()).ok_or_else(|| {
            failure(
                "file_prepare_runtime_missing",
                "the bundled file preparation runtime is not configured",
            )
        })?;
        no_link(home)?;
        let manifest_path = home.join("manifest.json");
        regular_file(&manifest_path)?;
        let manifest: Manifest = serde_json::from_slice(&fs::read(manifest_path).map_err(super::file_processing::io)?)
            .map_err(|_| failure("file_prepare_runtime_invalid", "invalid preparation runtime manifest"))?;
        if manifest.schema_version != 1
            || manifest.product != "file-prepare"
            || !manifest.files.contains_key("scp.exe")
            || !manifest.files.contains_key("config.json")
            || manifest.files.len() > 128
        {
            return Err(failure(
                "file_prepare_runtime_invalid",
                "incomplete preparation runtime manifest",
            ));
        }
        for (name, expected) in &manifest.files {
            let relative = Path::new(name);
            if relative.is_absolute()
                || relative.components().any(|part| !matches!(part, Component::Normal(_)))
                || name.contains('\\')
                || expected.len() != 64
            {
                return Err(failure(
                    "file_prepare_runtime_invalid",
                    "invalid preparation resource entry",
                ));
            }
            let mut parent = home.to_path_buf();
            for part in relative.components() {
                parent.push(part.as_os_str());
                no_link(&parent)?;
            }
            if !hash(&parent)?.eq_ignore_ascii_case(expected) {
                return Err(failure(
                    "file_prepare_runtime_invalid",
                    "preparation resource hash mismatch",
                ));
            }
        }
        let settings: Settings = serde_json::from_slice(
            &fs::read(home.join("config.json")).map_err(super::file_processing::io)?,
        )
        .map_err(|_| {
            failure(
                "file_prepare_config_invalid",
                "invalid file preparation connection settings",
            )
        })?;
        let url = reqwest::Url::parse(&settings.upload_url)
            .map_err(|_| failure("file_prepare_config_invalid", "invalid upload service URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || !settings.share_root.is_absolute()
            || settings
                .share_root
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(failure(
                "file_prepare_config_invalid",
                "invalid upload service or shared root",
            ));
        }
        Ok(Self {
            scp: home.join("scp.exe"),
            settings,
        })
    }

    pub async fn upload(&self, source: &Path, remote_name: &str) -> Result<PathBuf, FileProcessingError> {
        regular_file(source)?;
        let mut bytes = Vec::new();
        fs::File::open(source)
            .map_err(super::file_processing::io)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(super::file_processing::io)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(failure("file_size_invalid", "upload grew beyond 256 MiB"));
        }
        let part = reqwest::multipart::Part::bytes(bytes).file_name(remote_name.to_owned());
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| failure("file_upload_failed", "upload client initialization failed"))?;
        let mut response = client
            .post(&self.settings.upload_url)
            .multipart(reqwest::multipart::Form::new().part("files", part))
            .send()
            .await
            .map_err(|_| failure("file_upload_failed", "the intranet upload did not complete"))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(failure(
                "file_upload_failed",
                format!("the upload service returned HTTP {}", response.status().as_u16()),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| failure("file_upload_response_invalid", "upload response read failed"))?
        {
            if body.len() + chunk.len() > 64 * 1024 {
                return Err(failure("file_upload_response_invalid", "upload response is too large"));
            }
            body.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&body)
            .map_err(|_| failure("file_upload_response_invalid", "upload response must be JSON"))?;
        let path = body["uploaded_files"][0]["save_path"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| failure("file_upload_response_invalid", "upload response omitted save_path"))?;
        self.shared_path(path, remote_name)
    }

    fn shared_path(&self, returned: &str, remote_name: &str) -> Result<PathBuf, FileProcessingError> {
        let path = PathBuf::from(if cfg!(windows) {
            returned.replace('/', "\\")
        } else {
            returned.to_owned()
        });
        let root = &self.settings.share_root;
        let components: Vec<_> = path.components().collect();
        let root_components: Vec<_> = root.components().collect();
        let nested = components.len() == root_components.len() + 1
            && components.iter().zip(&root_components).all(|(left, right)| {
                if cfg!(windows) {
                    left.as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
                } else {
                    left == right
                }
            });
        if !path.is_absolute()
            || !nested
            || components
                .iter()
                .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
            || !path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
                super::file_processing::valid_filename(name)
                    && name.eq_ignore_ascii_case(&format!("unlock_{remote_name}"))
            })
        {
            return Err(failure(
                "file_upload_response_invalid",
                "save_path must name the unlock_ result inside the configured shared root",
            ));
        }
        Ok(path)
    }
}

pub(super) fn encrypted(path: &Path) -> Result<bool, FileProcessingError> {
    regular_file(path)?;
    let mut header = [0u8; 4];
    fs::File::open(path)
        .map_err(super::file_processing::io)?
        .read_exact(&mut header)
        .map_err(|_| failure("file_header_invalid", "file header has fewer than four bytes"))?;
    Ok(header == ENCRYPTED_HEADER)
}

pub(super) async fn wait_ready(path: &Path) -> Result<(), FileProcessingError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut previous = None;
    loop {
        let observation = if let Ok(metadata) = fs::symlink_metadata(path) {
            no_link(path)?;
            if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
                return Err(failure(
                    "file_shared_result_invalid",
                    "shared result is not a bounded regular file",
                ));
            }
            // Inspect downloaded bytes only after SCP; shared readiness uses metadata.
            if metadata.len() >= 4 {
                Some((metadata.len(), metadata.modified().ok()))
            } else {
                None
            }
        } else {
            None
        };
        if observation.is_some() && observation == previous {
            return Ok(());
        }
        previous = observation;
        if tokio::time::Instant::now() >= deadline {
            return Err(failure(
                "file_shared_result_timeout",
                "shared result metadata did not become stable within 30 seconds",
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

pub(super) async fn retrieve(
    commands: &mut CommandScope,
    scp: &Path,
    source: &Path,
    target: &Path,
) -> Result<(), FileProcessingError> {
    cmd(
        "\"!AION_PREP_SCP!\" \"!AION_PREP_SOURCE!\" \"!AION_PREP_TARGET!\"",
        commands,
        Some(scp),
        source,
        target,
        "file_scp_failed",
        60,
    )
    .await
}

pub(super) async fn restore(
    commands: &mut CommandScope,
    source: &Path,
    target: &Path,
) -> Result<(), FileProcessingError> {
    cmd(
        "move /-Y \"%AION_PREP_SOURCE%\" \"%AION_PREP_TARGET%\"",
        commands,
        None,
        source,
        target,
        "file_rename_failed",
        10,
    )
    .await
}

pub(super) async fn engine_copy(
    commands: &mut CommandScope,
    source: &Path,
    target: &Path,
) -> Result<(), FileProcessingError> {
    cmd(
        "copy /b /-Y \"%AION_PREP_SOURCE%\" \"%AION_PREP_TARGET%\"",
        commands,
        None,
        source,
        target,
        "file_engine_copy_failed",
        10,
    )
    .await
}

fn cmd_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

async fn cmd(
    command: &str,
    commands: &mut CommandScope,
    scp: Option<&Path>,
    source: &Path,
    target: &Path,
    code: &'static str,
    seconds: u64,
) -> Result<(), FileProcessingError> {
    if !cfg!(windows) {
        return Err(failure(
            "file_prepare_platform_unsupported",
            "CMD file transfer requires Windows",
        ));
    }
    regular_file(source)?;
    if target.try_exists().map_err(super::file_processing::io)? {
        return Err(failure(code, "transfer destination already exists"));
    }
    for path in [Some(source), Some(target), scp].into_iter().flatten() {
        if !path.is_absolute()
            || path
                .as_os_str()
                .to_string_lossy()
                .chars()
                .any(|c| c == '"' || c.is_control())
        {
            return Err(failure(code, "invalid CMD path argument"));
        }
    }
    let windows = std::env::var_os("SystemRoot").ok_or_else(|| failure(code, "Windows system directory is missing"))?;
    let mut builder = Builder::clean_cli(PathBuf::from(windows).join("System32").join("cmd.exe"));
    // Fixed commands receive paths through environment expansion, never interpolated script text.
    // OpenSSH's local UNC copy retains another pair of quotes for its internal Windows copy call.
    let source_for_cmd = cmd_path(source);
    let target_for_cmd = cmd_path(target);
    let scp_for_cmd = scp.map(cmd_path);
    let is_scp = scp.is_some();
    builder
        .args(["/d", if is_scp { "/v:on" } else { "/v:off" }, "/q"])
        .current_dir(
            target_for_cmd
                .parent()
                .ok_or_else(|| failure(code, "transfer directory is missing"))?,
        )
        .stdin(Stdio::piped());
    if let Some(scp) = &scp_for_cmd {
        if source_for_cmd.to_string_lossy().contains('%') {
            return Err(failure(
                "file_scp_path_unsupported",
                "the configured shared path contains a percent expansion unsupported by bundled SCP",
            ));
        }
        let relative_target = target_for_cmd
            .file_name()
            .ok_or_else(|| failure(code, "transfer filename is missing"))?;
        builder
            .env("AION_PREP_SCP", scp)
            .env("AION_PREP_SOURCE", format!("\\\"{}\\\"", source_for_cmd.display()))
            .env("AION_PREP_TARGET", relative_target);
    } else {
        builder
            .env("AION_PREP_SOURCE", &source_for_cmd)
            .env("AION_PREP_TARGET", &target_for_cmd);
    }
    commands.child = Some(
        builder
            .spawn()
            .map_err(|_| failure(code, "CMD transfer process did not start"))?,
    );
    let child = commands.child.as_mut().expect("running command");
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failure(code, "CMD stdin is missing"))?;
    use tokio::io::AsyncWriteExt;
    stdin
        .write_all(
            format!(
                "{command}\r\nexit {}\r\n",
                if is_scp { "!errorlevel!" } else { "%errorlevel%" }
            )
            .as_bytes(),
        )
        .await
        .map_err(|_| failure(code, "CMD command input failed"))?;
    drop(stdin);
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| failure(code, "CMD stdout is missing"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| failure(code, "CMD stderr is missing"))?;
    commands.readers.push(tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stdout.take(16384).read_to_end(&mut bytes).await;
        bytes
    }));
    commands.readers.push(tokio::spawn(async move {
        let mut bytes = Vec::new();
        let _ = stderr.take(16384).read_to_end(&mut bytes).await;
        bytes
    }));
    let status = match tokio::time::timeout(Duration::from_secs(seconds), child.wait()).await {
        Ok(result) => result.map_err(|_| failure(code, "CMD transfer execution failed"))?,
        Err(_) => {
            commands.shutdown().await;
            let mut error = failure(
                code,
                "CMD transfer timed out; inspect the recorded artifacts before continuing",
            );
            error.execution = "unknown";
            return Err(error);
        }
    };
    while let Some(reader) = commands.readers.last_mut() {
        let _ = reader.await;
        commands.readers.pop();
    }
    commands.child.take();
    if !status.success() || !target.is_file() {
        let mut error = failure(code, format!("CMD transfer failed (exit {:?})", status.code()));
        error.data = Box::new(json!({"exit_code":status.code()}));
        return Err(error);
    }
    regular_file(target)?;
    Ok(())
}

/// The caller owns active children across cancellation of the inner preparation future.
#[derive(Default)]
pub(super) struct CommandScope {
    child: Option<tokio::process::Child>,
    readers: Vec<tokio::task::JoinHandle<Vec<u8>>>,
}

impl CommandScope {
    pub async fn shutdown(&mut self) {
        if let Some(child) = self.child.as_mut()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = aionui_runtime::kill_process_tree(child).await;
        }
        self.child.take();
        while let Some(reader) = self.readers.last_mut() {
            reader.abort();
            let _ = reader.await;
            self.readers.pop();
        }
    }
}

impl Drop for CommandScope {
    fn drop(&mut self) {
        // The normal helper timeout path awaits shutdown before cleaning or returning.
        // This is a last-resort guard for a caller cancelling the whole API future.
        if let Some(mut child) = self.child.take()
            && child.try_wait().ok().flatten().is_none()
        {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = aionui_runtime::kill_process_tree(&mut child).await;
                });
            } else {
                let _ = child.start_kill();
            }
        }
        for reader in self.readers.drain(..) {
            reader.abort();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_inner_future_is_terminated_before_command_scope_returns() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.xls");
        let target = temp.path().join("late-result.xls");
        fs::write(&source, b"keep source").unwrap();
        let mut commands = CommandScope::default();
        let delayed = "ping -n 5 127.0.0.1 >nul\r\nmove /-Y \"%AION_PREP_SOURCE%\" \"%AION_PREP_TARGET%\"";
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            cmd(delayed, &mut commands, None, &source, &target, "file_rename_failed", 20),
        )
        .await;
        assert!(result.is_err());
        assert!(commands.child.is_some());
        let interrupted_shutdown = tokio::time::timeout(Duration::ZERO, commands.shutdown()).await;
        assert!(interrupted_shutdown.is_err());
        assert!(commands.child.is_some());
        commands.shutdown().await;
        assert!(commands.child.is_none());
        assert!(commands.readers.is_empty());
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!target.exists());
        assert_eq!(fs::read(source).unwrap(), b"keep source");
    }

    #[test]
    fn shared_response_must_match_this_upload_inside_its_root() {
        let temp = tempfile::tempdir().unwrap();
        let transport = Transport {
            scp: temp.path().join("scp.exe"),
            settings: Settings {
                upload_url: "http://127.0.0.1/upload".into(),
                share_root: temp.path().to_path_buf(),
            },
        };
        let expected = temp.path().join("unlock_abc123.xlsx");
        assert_eq!(
            transport
                .shared_path(&expected.to_string_lossy().replace('\\', "/"), "abc123.xlsx")
                .unwrap(),
            expected
        );
        for name in ["abc123.xlsx", "unlock_unlock_abc123.xlsx", "unlock_another.xlsx"] {
            assert_eq!(
                transport
                    .shared_path(&temp.path().join(name).to_string_lossy(), "abc123.xlsx")
                    .unwrap_err()
                    .code,
                "file_upload_response_invalid"
            );
        }
        assert_eq!(
            transport
                .shared_path(
                    &temp.path().join("../unlock_abc123.xlsx").to_string_lossy(),
                    "abc123.xlsx"
                )
                .unwrap_err()
                .code,
            "file_upload_response_invalid"
        );
    }
}
