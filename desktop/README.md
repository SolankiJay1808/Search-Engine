# Desktop Application (Tauri v2)

Neural Search packages the shared React + Vite frontend and a local FastAPI sidecar (`private-search-backend`) inside a Tauri v2 desktop shell.

## Architecture & Security

- **Managed Sidecar Lifecycle** ([backend.rs](file:///d:/Search%20Engine/desktop/src-tauri/src/backend.rs)):
  - Allocates an ephemeral local loopback port (`127.0.0.1:0`) on startup.
  - Stores `private_search.db` and `vault/` inside the OS AppData directory (`app.path().app_data_dir()`).
  - Launches `private-search-backend` with `CREATE_NO_WINDOW`, `ALLOW_LOCAL_FOLDER_INDEXING=true`, and `LOG_SEARCH_QUERIES=false`.
  - Terminates the entire backend process tree cleanly on `RunEvent::Exit` / `ExitRequested` / `Drop`.
- **Minimal Capabilities** ([default.json](file:///d:/Search%20Engine/desktop/src-tauri/capabilities/default.json)):
  - Grants only `core:default` and `dialog:allow-open` for native file/folder pickers.
  - Opening files natively (`open_indexed_file` in [lib.rs](file:///d:/Search%20Engine/desktop/src-tauri/src/lib.rs)) validates that the target is a regular non-symlink `.pdf`/`.txt`/`.docx`/`.md` file **and** is registered in the local SQLite `documents` table before invoking `tauri_plugin_opener`.

## Build & Run Commands

### Rebuild Backend Sidecar (if Python backend code changed)
```powershell
cd "d:\Search Engine\backend"
.\.venv\Scripts\pyinstaller.exe --noconfirm --clean --onefile --name "private-search-backend-x86_64-pc-windows-msvc" --distpath "..\desktop\src-tauri\binaries" --workpath "build\pyinstaller" --specpath "build" --paths "." --hidden-import "uvicorn.logging" --hidden-import "uvicorn.loops" --hidden-import "uvicorn.loops.auto" --hidden-import "uvicorn.protocols" --hidden-import "uvicorn.protocols.http" --hidden-import "uvicorn.protocols.http.auto" --hidden-import "uvicorn.lifespan" --hidden-import "uvicorn.lifespan.on" --collect-all "pymupdf" --collect-all "docx" run_server.py
```

### Run Desktop App in Development Mode
```powershell
cd "d:\Search Engine\desktop"
npm run dev
```

### Build Desktop Executable & Windows Installer
```powershell
cd "d:\Search Engine\desktop"
npm run build
```

Outputs:
- Standalone executable: `desktop/src-tauri/target/release/neural-search.exe`
- Windows NSIS installer: `desktop/src-tauri/target/release/bundle/nsis/Neural Search_0.1.0_x64-setup.exe`
