use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct BackendConfig {
    pub base_url: String,
    pub app_data_dir: String,
    pub database_path: String,
    pub is_desktop: bool,
}

pub struct BackendState {
    inner: Mutex<Option<ManagedBackend>>,
    config: BackendConfig,
}

struct ManagedBackend {
    child: Child,
    port: u16,
    #[cfg(windows)]
    _job: Option<WindowsJobObject>,
}

impl BackendState {
    pub fn start(app_data_dir: &Path, resource_dir: Option<&Path>) -> Result<Self, String> {
        std::fs::create_dir_all(app_data_dir)
            .map_err(|err| format!("Failed to create app data directory: {err}"))?;

        let vault_dir = app_data_dir.join("vault");
        std::fs::create_dir_all(&vault_dir)
            .map_err(|err| format!("Failed to create vault directory: {err}"))?;

        let database_path = app_data_dir.join("private_search.db");
        let port = allocate_local_port()?;
        let executable = resolve_backend_executable(resource_dir)?;

        let mut cmd = Command::new(&executable);
        cmd.env("HOST", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("DATABASE_PATH", database_path.to_string_lossy().as_ref())
            .env("DOCUMENT_VAULT_DIR", vault_dir.to_string_lossy().as_ref())
            .env("ALLOW_LOCAL_FOLDER_INDEXING", "true")
            .env("LOG_SEARCH_QUERIES", "false")
            .env(
                "CORS_ORIGINS",
                "http://tauri.localhost,tauri://localhost,http://127.0.0.1:5173,http://localhost:5173",
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|err| {
            format!(
                "Failed to start local backend sidecar ({}): {err}",
                executable.display()
            )
        })?;

        #[cfg(windows)]
        let job = WindowsJobObject::assign_to_child(&child);

        if let Err(err) = wait_for_backend_ready(port, &mut child, Duration::from_secs(20)) {
            kill_process_tree(&mut child);
            return Err(err);
        }

        let config = BackendConfig {
            base_url: format!("http://127.0.0.1:{port}"),
            app_data_dir: app_data_dir.to_string_lossy().to_string(),
            database_path: database_path.to_string_lossy().to_string(),
            is_desktop: true,
        };

        Ok(Self {
            inner: Mutex::new(Some(ManagedBackend {
                child,
                port,
                #[cfg(windows)]
                _job: job,
            })),
            config,
        })
    }

    pub fn config(&self) -> BackendConfig {
        self.config.clone()
    }

    pub fn port(&self) -> Option<u16> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|m| m.port))
    }

    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(mut managed) = guard.take() {
                kill_process_tree(&mut managed.child);
            }
        }
    }
}

impl Drop for BackendState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn allocate_local_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| format!("Unable to bind ephemeral loopback port: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("Unable to inspect local port: {err}"))?
        .port();
    Ok(port)
}

fn resolve_backend_executable(resource_dir: Option<&Path>) -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            candidates.push(exe_dir.join("private-search-backend.exe"));
            candidates.push(exe_dir.join("private-search-backend"));
            candidates.push(exe_dir.join("binaries/private-search-backend-x86_64-pc-windows-msvc.exe"));
        }
    }

    if let Some(res_dir) = resource_dir {
        candidates.push(res_dir.join("private-search-backend.exe"));
        candidates.push(res_dir.join("binaries/private-search-backend-x86_64-pc-windows-msvc.exe"));
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest_dir.join("binaries/private-search-backend-x86_64-pc-windows-msvc.exe"));

    candidates
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            "Local backend sidecar binary 'private-search-backend' was not found.".to_string()
        })
}

fn wait_for_backend_ready(port: u16, child: &mut Child, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "Local backend exited unexpectedly during startup with status {status}."
            ));
        }

        if let Ok((status_code, _)) = http_get_local(port, "/api/health") {
            if status_code == 200 {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    Err(format!(
        "Timed out waiting for local backend on 127.0.0.1:{port} to become healthy."
    ))
}

pub fn http_get_local(port: u16, path: &str) -> Result<(u16, String), String> {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("Invalid local address: {e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|err| format!("Failed to connect to local backend: {err}"))?;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| format!("Failed to write local HTTP request: {err}"))?;

    let mut raw = String::new();
    stream
        .read_to_string(&mut raw)
        .map_err(|err| format!("Failed to read local HTTP response: {err}"))?;

    let (head, body) = raw
        .split_once("\r\n\r\n")
        .unwrap_or((raw.as_str(), ""));
    let status_code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);

    Ok((status_code, body.to_string()))
}

fn kill_process_tree(child: &mut Child) {
    let pid = child.id();

    #[cfg(windows)]
    {
        let mut killer = Command::new("taskkill");
        killer
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = killer.status();
    }

    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
struct WindowsJobObject {
    handle: isize,
}

#[cfg(windows)]
impl WindowsJobObject {
    /// Bind the spawned backend process tree to a Job Object with KILL_ON_JOB_CLOSE
    /// so the OS guarantees immediate cleanup even on unexpected desktop termination.
    fn assign_to_child(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

        #[repr(C)]
        struct JobObjectBasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        struct JobObjectExtendedLimitInformation {
            basic_limit_information: JobObjectBasicLimitInformation,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        extern "system" {
            fn CreateJobObjectW(security_attributes: *const std::ffi::c_void, name: *const u16) -> isize;
            fn SetInformationJobObject(
                job: isize,
                info_class: i32,
                info: *const std::ffi::c_void,
                info_len: u32,
            ) -> i32;
            fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return None;
            }

            let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }

            let proc_handle = child.as_raw_handle() as isize;
            if AssignProcessToJobObject(job, proc_handle) == 0 {
                CloseHandle(job);
                return None;
            }

            Some(Self { handle: job })
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobObject {
    fn drop(&mut self) {
        extern "system" {
            fn CloseHandle(handle: isize) -> i32;
        }
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_post_json(port: u16, path: &str, json_body: &str) -> Result<(u16, String), String> {
        let addr = format!("127.0.0.1:{port}");
        let mut stream = TcpStream::connect_timeout(
            &addr.parse().map_err(|e| format!("Invalid local address: {e}"))?,
            Duration::from_secs(2),
        )
        .map_err(|err| format!("Failed to connect: {err}"))?;

        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
            json_body.len()
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|err| format!("Write failed: {err}"))?;

        let mut raw = String::new();
        stream
            .read_to_string(&mut raw)
            .map_err(|err| format!("Read failed: {err}"))?;

        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
        let status_code = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);

        Ok((status_code, body.to_string()))
    }

    #[test]
    fn backend_lifecycle_persists_appdata_across_restarts() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("private_search_tauri_test_{unique}"));
        let app_data_dir = temp_dir.join("appdata");
        let docs_dir = temp_dir.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        let sample_doc = docs_dir.join("desktop-note.md");
        std::fs::write(&sample_doc, "Tauri desktop SQLite persistence check.").unwrap();

        // 1. First launch: start sidecar, index local doc, record search history, shut down.
        let state1 = BackendState::start(&app_data_dir, None).expect("first backend start failed");
        let port1 = state1.port().expect("missing port1");

        let (health_status, _) = http_get_local(port1, "/api/health").unwrap();
        assert_eq!(health_status, 200);
        assert!(app_data_dir.join("private_search.db").is_file());

        let index_payload = serde_json::json!({
            "file_paths": [sample_doc.to_string_lossy().to_string()]
        })
        .to_string();
        let (idx_status, idx_body) =
            http_post_json(port1, "/api/documents/index", &index_payload).unwrap();
        assert_eq!(idx_status, 200, "index response: {idx_body}");

        let hist_payload = serde_json::json!({
            "query": "persistence",
            "search_type": "all"
        })
        .to_string();
        let (hist_status, _) = http_post_json(port1, "/api/history", &hist_payload).unwrap();
        assert_eq!(hist_status, 201);

        state1.shutdown();
        assert!(state1.port().is_none());

        // 2. Second launch against same AppData dir: verify documents & history persist.
        let state2 = BackendState::start(&app_data_dir, None).expect("second backend start failed");
        let port2 = state2.port().expect("missing port2");

        let (docs_status, docs_body) = http_get_local(port2, "/api/documents").unwrap();
        assert_eq!(docs_status, 200);
        assert!(docs_body.contains("desktop-note.md"), "docs: {docs_body}");

        let (h_status, h_body) = http_get_local(port2, "/api/history").unwrap();
        assert_eq!(h_status, 200);
        assert!(h_body.contains("persistence"), "history: {h_body}");

        let (search_status, search_body) =
            http_get_local(port2, "/api/search?q=persistence&type=all").unwrap();
        assert_eq!(search_status, 200);
        assert!(search_body.contains("desktop-note.md"), "search: {search_body}");

        state2.shutdown();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
