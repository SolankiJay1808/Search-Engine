mod backend;

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, RunEvent, State, WebviewBuilder,
    WebviewUrl, WindowEvent,
};
use tauri_plugin_opener::OpenerExt;

use crate::backend::{http_get_local, BackendConfig, BackendState};

const IN_APP_WEBVIEW_LABEL: &str = "inapp-browser";
const DEFAULT_HEADER_HEIGHT_PX: f64 = 56.0;

struct InAppViewerState {
    visible: AtomicBool,
    top_offset_px: Mutex<f64>,
}

impl Default for InAppViewerState {
    fn default() -> Self {
        Self {
            visible: AtomicBool::new(false),
            top_offset_px: Mutex::new(DEFAULT_HEADER_HEIGHT_PX),
        }
    }
}

#[tauri::command]
fn get_backend_config(state: State<BackendState>) -> BackendConfig {
    state.config()
}

fn validate_external_url(raw_url: &str) -> Result<url::Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Invalid external URL.".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "Malformed URL.".to_string())?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("Only http:// and https:// URLs can be opened.".to_string());
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err("External URL must include a valid host.".to_string());
    }
    Ok(parsed)
}

#[tauri::command]
async fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
    let validated = validate_external_url(&url)?;
    app.opener()
        .open_url(validated.as_str(), None::<&str>)
        .map_err(|err| format!("Failed to open URL in system browser: {err}"))
}

#[tauri::command]
async fn open_in_app_url(
    app: AppHandle,
    url: String,
    top_offset_px: Option<f64>,
    viewer_state: State<'_, InAppViewerState>,
) -> Result<(), String> {
    let parsed_url = validate_external_url(&url)?;
    let top = top_offset_px.unwrap_or(DEFAULT_HEADER_HEIGHT_PX).max(0.0);
    if let Ok(mut guard) = viewer_state.top_offset_px.lock() {
        *guard = top;
    }
    viewer_state.visible.store(true, Ordering::SeqCst);

    let main_window = app
        .get_window("main")
        .ok_or_else(|| "Main application window is unavailable.".to_string())?;

    let scale = main_window.scale_factor().unwrap_or(1.0);
    let inner = main_window
        .inner_size()
        .map_err(|err| format!("Unable to read window size: {err}"))?;
    let logical = inner.to_logical::<f64>(scale);
    let content_width = logical.width.max(320.0);
    let content_height = (logical.height - top).max(200.0);

    if let Some(existing) = app.get_webview(IN_APP_WEBVIEW_LABEL) {
        existing
            .set_position(LogicalPosition::new(0.0, top))
            .map_err(|err| format!("Failed to position in-app webview: {err}"))?;
        existing
            .set_size(LogicalSize::new(content_width, content_height))
            .map_err(|err| format!("Failed to resize in-app webview: {err}"))?;
        existing
            .navigate(parsed_url)
            .map_err(|err| format!("Failed to navigate in-app webview: {err}"))?;
        existing
            .show()
            .map_err(|err| format!("Failed to display in-app webview: {err}"))?;
        return Ok(());
    }

    // Creating a child WebView2 on Windows must run off the UI main-thread command callback
    // because Window::add_child dispatches onto run_on_main_thread and blocks on completion.
    tauri::async_runtime::spawn_blocking(move || {
        let builder = WebviewBuilder::new(IN_APP_WEBVIEW_LABEL, WebviewUrl::External(parsed_url));
        main_window
            .add_child(
                builder,
                LogicalPosition::new(0.0, top),
                LogicalSize::new(content_width, content_height),
            )
            .map(|_| ())
            .map_err(|err| format!("Failed to create in-app browser view: {err}"))
    })
    .await
    .map_err(|err| format!("In-app browser task failed: {err}"))?
}

#[tauri::command]
async fn close_in_app_url(
    app: AppHandle,
    viewer_state: State<'_, InAppViewerState>,
) -> Result<(), String> {
    viewer_state.visible.store(false, Ordering::SeqCst);
    if let Some(webview) = app.get_webview(IN_APP_WEBVIEW_LABEL) {
        webview
            .hide()
            .map_err(|err| format!("Failed to hide in-app browser view: {err}"))?;
        if let Ok(blank) = url::Url::parse("about:blank") {
            let _ = webview.navigate(blank);
        }
    }
    Ok(())
}

fn validate_open_candidate(file_path: &str) -> Result<PathBuf, String> {
    let trimmed = file_path.trim();
    if trimmed.is_empty() {
        return Err("File path cannot be empty.".to_string());
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return Err("Network UNC paths are not permitted.".to_string());
    }

    let candidate = Path::new(trimmed);
    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("Only absolute local paths without parent traversal are permitted.".to_string());
    }

    let meta = std::fs::symlink_metadata(candidate)
        .map_err(|_| "Indexed file does not exist on disk.".to_string())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("Target must be a regular non-symlink file.".to_string());
    }

    let ext = candidate
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "pdf" | "txt" | "docx" | "md") {
        return Err("Only supported indexed document types (PDF, TXT, DOCX, MD) can be opened.".to_string());
    }

    std::fs::canonicalize(candidate).map_err(|err| format!("Failed to resolve file path: {err}"))
}

#[tauri::command]
fn open_indexed_file(
    app: AppHandle,
    file_path: String,
    state: State<BackendState>,
) -> Result<(), String> {
    let canonical = validate_open_candidate(&file_path)?;

    // Verify with the local SQLite-backed FastAPI service that this path is an indexed document.
    let port = state
        .port()
        .ok_or_else(|| "Local backend is not running.".to_string())?;
    if !is_path_indexed_in_backend(port, &canonical)? {
        return Err("Refusing to open a file that is not in your indexed documents.".to_string());
    }

    app.opener()
        .open_path(canonical.to_string_lossy().as_ref(), None::<&str>)
        .map_err(|err| format!("Failed to open file with system application: {err}"))
}

fn is_path_indexed_in_backend(port: u16, target: &Path) -> Result<bool, String> {
    let (status, body) = http_get_local(port, "/api/documents?limit=500")?;
    if status != 200 {
        return Err(format!("Failed to verify indexed document (HTTP {status})."));
    }

    let parsed: serde_json::Value = serde_json::from_str(&body)
        .map_err(|err| format!("Invalid response from local backend: {err}"))?;

    let docs = parsed
        .get("documents")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "Missing documents list in backend response.".to_string())?;

    for doc in docs {
        if let Some(path_str) = doc.get("file_path").and_then(|v| v.as_str()) {
            let doc_path = PathBuf::from(path_str);
            if doc_path == target {
                return Ok(true);
            }
            if let Ok(canon_doc) = std::fs::canonicalize(&doc_path) {
                if canon_doc == target {
                    return Ok(true);
                }
            }
        }
    }

    Ok(false)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(InAppViewerState::default())
        .on_window_event(|window, event| {
            if let WindowEvent::Resized(new_size) = event {
                if window.label() == "main" {
                    let app = window.app_handle();
                    let is_visible = app
                        .try_state::<InAppViewerState>()
                        .map(|s| s.visible.load(Ordering::SeqCst))
                        .unwrap_or(false);
                    if is_visible {
                        if let Some(child) = app.get_webview(IN_APP_WEBVIEW_LABEL) {
                            let top = app
                                .try_state::<InAppViewerState>()
                                .and_then(|s| s.top_offset_px.lock().ok().map(|v| *v))
                                .unwrap_or(DEFAULT_HEADER_HEIGHT_PX);
                            let scale = window.scale_factor().unwrap_or(1.0);
                            let logical = new_size.to_logical::<f64>(scale);
                            let _ = child.set_position(LogicalPosition::new(0.0, top));
                            let _ = child.set_size(LogicalSize::new(
                                logical.width.max(320.0),
                                (logical.height - top).max(200.0),
                            ));
                        }
                    }
                }
            }
        })
        .setup(|app| {
            let app_data_dir = app
                .path()
                .app_data_dir()
                .map_err(|err| format!("Unable to resolve OS app data directory: {err}"))?;
            let resource_dir = app.path().resource_dir().ok();

            let backend_state = BackendState::start(&app_data_dir, resource_dir.as_deref())
                .map_err(std::io::Error::other)?;
            app.manage(backend_state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_backend_config,
            open_indexed_file,
            open_external_url,
            open_in_app_url,
            close_in_app_url
        ])
        .build(tauri::generate_context!())
        .expect("Failed to build Neural Search desktop application");

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::Exit | RunEvent::ExitRequested { .. }) {
            if let Some(state) = app_handle.try_state::<BackendState>() {
                state.shutdown();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_open_candidate_rejects_unsafe_paths_and_extensions() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("private_search_open_test_{unique}"));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let valid_md = temp_dir.join("note.md");
        let bad_exe = temp_dir.join("tool.exe");
        std::fs::write(&valid_md, "# Valid note").unwrap();
        std::fs::write(&bad_exe, "MZ").unwrap();

        assert!(validate_open_candidate("").is_err());
        assert!(validate_open_candidate("relative\\note.md").is_err());
        assert!(validate_open_candidate("\\\\attacker\\share\\note.md").is_err());
        assert!(validate_open_candidate(&format!("{}\\..\\note.md", temp_dir.display())).is_err());
        assert!(validate_open_candidate(&bad_exe.to_string_lossy()).is_err());
        assert!(validate_open_candidate(&valid_md.to_string_lossy()).is_ok());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn validate_external_url_allows_only_http_https() {
        assert!(validate_external_url("https://www.python.org/downloads/").is_ok());
        assert!(validate_external_url("http://example.com").is_ok());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("file:///C:/Windows/System32/cmd.exe").is_err());
        assert!(validate_external_url("https://").is_err());
        assert!(validate_external_url("   ").is_err());
    }
}
