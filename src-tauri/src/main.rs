#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod covers;
mod scan;

use covers::CoverCache;
use scan::Game;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, State};

/// Held while library.json is read-modified-written, so a full scan and a new-game check
/// never overwrite each other's results.
static LIBRARY_LOCK: Mutex<()> = Mutex::new(());

/// True while the main window is minimized and its WebView is hidden.
static SUSPENDED: AtomicBool = AtomicBool::new(false);
/// True while a full scan runs; the WebView is only hidden, not suspended, until it ends.
static SCANNING: AtomicBool = AtomicBool::new(false);

/// Sets SCANNING for its lifetime (also on panic); on drop, suspends a minimized window's WebView.
struct ScanGuard(AppHandle);

impl ScanGuard {
    fn new(app: AppHandle) -> Self {
        SCANNING.store(true, Ordering::SeqCst);
        ScanGuard(app)
    }
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        SCANNING.store(false, Ordering::SeqCst);
        if SUSPENDED.load(Ordering::SeqCst) {
            // Give the scan result time to reach the page before suspending it.
            let app = self.0.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                sync_webview(&app);
            });
        }
    }
}

/// Brings the WebView in line with the window: hidden and (unless a scan runs) suspended while
/// minimized, shown and resumed otherwise. State is read on the UI thread when the call runs,
/// so a late call can never re-hide a window that was restored meanwhile.
/// COM errors are ignored: older WebView2 runtimes may lack ICoreWebView2_3.
#[cfg(windows)]
fn sync_webview(app: &AppHandle) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows_core::Interface;

    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.with_webview(move |wv| unsafe {
        let ctrl = wv.controller();
        let web3 = ctrl
            .CoreWebView2()
            .ok()
            .and_then(|w| w.cast::<ICoreWebView2_3>().ok());
        if SUSPENDED.load(Ordering::SeqCst) {
            let _ = ctrl.SetIsVisible(false);
            if let (false, Some(w)) = (SCANNING.load(Ordering::SeqCst), web3) {
                let (w2, ctrl2) = (w.clone(), ctrl.clone());
                // If the window was restored while the suspend was in flight, undo it.
                let done = TrySuspendCompletedHandler::create(Box::new(move |_, ok| {
                    if ok &&!SUSPENDED.load(Ordering::SeqCst) {
                        let _ = w2.Resume();
                        let _ = ctrl2.SetIsVisible(true);
                    }
                    Ok(())
                }));
                let _ = w.TrySuspend(&done);
            }
        } else {
            if let Some(w) = web3 {
                let _ = w.Resume();
            }
            let _ = ctrl.SetIsVisible(true);
        }
    });
}

#[cfg(not(windows))]
fn sync_webview(_app: &AppHandle) {}

fn save_library(app: &AppHandle, games: &[Game]) {
    if let Ok(dir) = app.path().app_data_dir() {
        let _ = fs::create_dir_all(&dir);
        // Write then rename, so a reader never sees a half-written file.
        let tmp = dir.join("library.json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(games) {
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, dir.join("library.json"));
            }
        }
    }
}

#[tauri::command]
fn load_library(app: AppHandle) -> Vec<Game> {
    app.path()
        .app_data_dir()
        .ok()
        .and_then(|d| fs::read_to_string(d.join("library.json")).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

#[tauri::command]
async fn scan_library(app: AppHandle) -> Result<Vec<Game>, String> {
    let emit_app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _scanning = ScanGuard::new(app.clone());
        let games = scan::scan_all(move |progress| {
            let _ = emit_app.emit("scan-progress", progress);
        });
        let _guard = LIBRARY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        save_library(&app, &games);
        games
    })
    .await
    .map_err(|e| format!("scan task failed: {e}"))
}

/// Adds games installed since the last scan to the library and returns just those.
#[tauri::command]
async fn check_new_games(app: AppHandle) -> Result<Vec<Game>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = LIBRARY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut library = load_library(app.clone());
        let new_games = scan::find_new_games(&library);
        if !new_games.is_empty() {
            library.extend(new_games.iter().cloned());
            library.sort_by_key(|g| g.name.to_ascii_lowercase());
            save_library(&app, &library);
        }
        new_games
    })
    .await
    .map_err(|e| format!("new game check failed: {e}"))
}

#[tauri::command]
async fn get_cover(
    app: AppHandle,
    cache: State<'_, CoverCache>,
    name: String,
    steam_appid: Option<u32>,
) -> Result<Option<String>, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("failed to resolve app data dir: {e}"))?;
    Ok(cache.get_cover(&dir, name, steam_appid).await)
}

enum LaunchTarget<'a> {
    SteamUrl(String),
    Exe(&'a Path, Option<&'a Path>),
}

fn resolve_launch_target(game: &Game) -> Result<LaunchTarget<'_>, String> {
    if let Some(appid) = game.steam_appid {
        return Ok(LaunchTarget::SteamUrl(format!("steam://rungameid/{appid}")));
    }
    if let Some(exe) = game.exe.as_deref().filter(|s| !s.trim().is_empty()) {
        let path = Path::new(exe);
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        return Ok(LaunchTarget::Exe(path, dir));
    }
    Err(format!("No launchable file found for {}", game.name))
}

#[tauri::command]
fn launch_game(app: AppHandle, id: String) -> Result<(), String> {
    let game = load_library(app)
        .into_iter()
        .find(|g| g.id == id)
        .ok_or_else(|| "Game not found in library".to_string())?;

    let mut cmd = match resolve_launch_target(&game)? {
        LaunchTarget::SteamUrl(url) => {
            let mut c = Command::new("explorer.exe");
            c.arg(url);
            c
        }
        LaunchTarget::Exe(path, dir) => {
            let mut c = Command::new(path);
            if let Some(d) = dir {
                c.current_dir(d);
            }
            c
        }
    };

    match cmd.spawn() {
        Ok(_) => Ok(()),
        // 740 = needs elevation: let the shell launch it so Windows shows the UAC prompt.
        Err(e) if e.raw_os_error() == Some(740) => Command::new("explorer.exe")
            .arg(cmd.get_program())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Failed to launch {}: {e}", game.name)),
        Err(e) => Err(format!("Failed to launch {}: {e}", game.name)),
    }
}

fn main() {
    tauri::Builder::default()
        .manage(CoverCache::new())
        .on_window_event(|window, event| {
            use tauri::WindowEvent;
            let minimized = match event {
                WindowEvent::Resized(_) => window.is_minimized().unwrap_or(false),
                // Safety net: never leave the window blank after it regains focus.
                WindowEvent::Focused(true) => false,
                _ => return,
            };
            if SUSPENDED.swap(minimized, Ordering::SeqCst) != minimized {
                sync_webview(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            load_library,
            scan_library,
            check_new_games,
            get_cover,
            launch_game
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_game(exe: Option<&str>, steam_appid: Option<u32>) -> Game {
        Game {
            id: "1".into(),
            name: "Hades".into(),
            root: r"C:\Games\Hades".into(),
            exe: exe.map(str::to_string),
            source: "Found".into(),
            steam_appid,
        }
    }

    #[test]
    fn resolves_steam_exe_and_missing_targets() {
        match resolve_launch_target(&sample_game(Some(r"C:\Games\Hades\Hades.exe"), Some(1145360))) {
            Ok(LaunchTarget::SteamUrl(url)) => assert_eq!(url, "steam://rungameid/1145360"),
            _ => panic!("expected SteamUrl"),
        }
        match resolve_launch_target(&sample_game(Some(r"C:\Games\Hades\Hades.exe"), None)) {
            Ok(LaunchTarget::Exe(path, dir)) => {
                assert_eq!(path, Path::new(r"C:\Games\Hades\Hades.exe"));
                assert_eq!(dir, Some(Path::new(r"C:\Games\Hades")));
            }
            _ => panic!("expected Exe"),
        }
        assert_eq!(
            resolve_launch_target(&sample_game(None, None)).err().as_deref(),
            Some("No launchable file found for Hades")
        );
    }
}
