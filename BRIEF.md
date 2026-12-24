# GameZahin: build brief (v1: view only)

A Windows desktop app in Rust (Tauri v2) that finds every installed game on all fixed drives and shows them in a good-looking cover grid. v1 has NO launching. The scan is strictly READ-ONLY: never create, modify, rename or delete anything in scanned folders. The app may only write inside its own app-data dir (cache files).

## Layout (create exactly this)
```
src-tauri/Cargo.toml
src-tauri/build.rs            (tauri_build::build())
src-tauri/tauri.conf.json
src-tauri/capabilities/default.json
src-tauri/src/main.rs         (windows_subsystem = "windows" in release)
src-tauri/src/scan.rs         (all detection logic)
src-tauri/src/covers.rs       (cover lookup)
ui/index.html  ui/style.css  ui/app.js
```
`src-tauri/icons/icon.ico` will be added by someone else; reference it in tauri.conf.json `bundle.icon`.
No npm, no bundler, no frontend framework. `tauri.conf.json`: `build.frontendDist = "../ui"`, no devUrl/beforeDevCommand, `app.withGlobalTauri = true`, `app.security.csp = null`, one window "GameZahin" 1200x800, min 700x500. Must build with plain `cargo build --release` inside src-tauri.

## Crates
tauri 2, serde (derive), serde_json, winreg, jwalk (parallel walk), reqwest 0.12 with `default-features = false, features = ["json","rustls-tls"]`, tokio only if needed. Release profile: `opt-level=3, lto=true, codegen-units=1, strip=true`.

## Data model
```rust
struct Game { id: String /* stable hash of root path */, name: String, root: String, exe: Option<String>,
              source: String /* "Steam" | "Epic" | "GOG" | "Found" */, steam_appid: Option<u32> }
```

## Tauri commands
- `load_library() -> Vec<Game>`: read cached `library.json` from app data dir; empty vec if missing.
- `scan_library(app) -> Vec<Game>`: run full scan on a blocking thread (`tauri::async_runtime::spawn_blocking`), save `library.json`, return result. Emit event `scan-progress` with `{ dirs: u64, found: u64, current: String }` at most every 150 ms.
- `get_cover(name: String, steam_appid: Option<u32>) -> Option<String>`: returns a cover image URL; cache answers (including misses) in `covers.json` in app data dir.

## Detection (scan.rs)
1. **Steam**: Steam path from `HKCU\Software\Valve\Steam` value `SteamPath`. Parse `steamapps/libraryfolders.vdf` for every `"path"`; in each library read `steamapps/appmanifest_*.acf` for `appid`, `name`, `installdir` -> root = `<lib>/steamapps/common/<installdir>`. Skip if root missing, and skip appid 228980 and names containing "Redistributable", "Steamworks", "Proton", "Steam Linux Runtime", "SteamVR".
2. **Epic**: `C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests\*.item` (JSON): `DisplayName`, `InstallLocation`, `LaunchExecutable`; keep only if `AppCategories` contains "games" and folder exists.
3. **GOG**: registry `HKLM\SOFTWARE\WOW6432Node\GOG.com\Games\*`: `gameName`, `path`, `exe`.
4. **Full drive walk** (source "Found"): every fixed drive letter A..Z (use `GetDriveTypeW == DRIVE_FIXED` via the `windows-sys` crate, or just check that `X:\` exists and is not removable/network if simpler). Walk with jwalk, parallel, skipping symlinks/junctions. Do NOT descend into: `Windows`, `$Recycle.Bin`, `System Volume Information`, `Recovery`, `PerfLogs`, `ProgramData\Microsoft`, `AppData\Local\Temp`, `AppData\Local\Microsoft`, `AppData\Roaming\Microsoft`, `WindowsApps`, `WinSxS`, `node_modules`, `.git`, `.cargo`, `.rustup`, `.vscode`, `__pycache__`, `site-packages`, `Microsoft Visual Studio`, `Windows Kits`, `dotnet`, `Microsoft SDKs`, `NVIDIA Corporation`, `Common Files`, any `Python*` dir, `steamapps` (Steam handled above), Epic/GOG roots already found. Folder names compared case-insensitively.
   A directory is a **game root** if any of these hold (check its direct children only):
   - `UnityPlayer.dll` plus a `*_Data` dir (Unity)
   - an `Engine` dir with `Engine\Binaries` plus a `*.exe` at root (Unreal)
   - `steam_api.dll` / `steam_api64.dll` / `steam_emu.ini` / `steam_settings` dir / `OnlineFix.ini` next to an exe
   - `data.win` (GameMaker), `*.pck` next to an exe (Godot), `renpy` dir + exe (Ren'Py), `www` dir + `Game.exe` (RPG Maker), `*.rgss3a`/`*.rgssad`
   - a `Content\Paks` or `*\Content\Paks` dir containing `*.pak`
   Once a dir is a game root, record it and do not descend into it. If a found root lies inside another found root, keep the outer one. Dedupe against Steam/Epic/GOG roots (case-insensitive path compare); launcher entries win.
   **Pick exe**: candidates = `*.exe` in root, then `Binaries\Win64`, `*\Binaries\Win64` (prefer `*-Shipping.exe`). Exclude names containing (case-insensitive): unins, setup, install, crash, redist, vcredist, vc_redist, dxsetup, dxwebsetup, ue4prereq, prereq, dotnet, report, helper, updater, cefprocess, quicksfv. Prefer exe whose stem matches the folder name (ignoring spaces/punctuation), else largest file.
   **Name**: folder name, cleaned: remove bracketed/parenthesized tags (`[FitGirl Repack]`, `(v1.2)`), trailing version tokens (`v1.0.3`, `Build 123`), words like `Repack`, `GOG`, `DODI`, `ElAmigos`; replace `_` and `.` with spaces; collapse spaces; trim. If the folder name is generic (`Game`, `bin`, `Binaries`, `Win64`, `x64`), use the parent folder's name.
   Must stay fast: no hashing, no reading file contents during the walk except the small manifest files above. Errors on unreadable dirs are ignored silently.

## Covers (covers.rs)
- If `steam_appid` known: `https://cdn.cloudflare.steamstatic.com/steam/apps/{id}/library_600x900.jpg`.
- Else query `https://store.steampowered.com/api/storesearch/?term=<urlencoded name>&l=english&cc=US`, take `items[0].id` only if the normalized (lowercase alphanumerics) result name equals the normalized game name, or one starts with the other. Then same URL pattern. Otherwise `None`.
- 8 s timeout, no retries, failures -> cache as None.

## UI (ui/)
Style it after this reference: a soft light panel (page bg `#e9e6ee`, panel `#f4f2f7`, rounded 18px, subtle shadow), title "My Games" (semibold, ~18px, near-black `#1d1b22`) with a muted subtitle ("37 games on 4 drives"), a square rounded "+"-style icon button top right (here: a rescan button with a refresh icon, inline SVG). Grid of portrait cover cards, aspect ratio 3:4, ~150px wide on desktop (`grid-template-columns: repeat(auto-fill, minmax(140px, 1fr))`, gap 14px), radius 10px, soft shadow; hover: lift 3px, slightly stronger shadow, and a bottom gradient overlay showing the game name + source badge. Font: `"Segoe UI Variable", "Segoe UI", system-ui`.
- Top bar inside the panel: search input (filters by name, instant), source filter chips (All / Steam / Epic / GOG / Found) with counts.
- Covers load lazily (IntersectionObserver), at most 4 `get_cover` calls in flight. While loading / on miss / on `<img>` error: a generated placeholder tile with a gradient picked from a hash of the name and the name in bold white text, centered.
- Clicking a card opens a small details drawer/modal: name, source, root path, exe path (selectable text). No launch button in v1.
- On start: call `load_library`; if empty, call `scan_library` automatically. During a scan show a slim progress line under the title: "Scanning… 12,345 folders · 8 games found · D:\Games\…". Rescan button re-runs it.
- Empty state: friendly message.
- Use `window.__TAURI__.core.invoke` and `window.__TAURI__.event.listen`.

## Rules for you
- Only create/edit the files listed above. Don't run git, don't touch other files, don't run shell commands.
- Code must compile on stable Rust, Tauri 2.x. Keep it clean and reasonably small; no placeholder TODOs.
- When done, reply with a short summary of files and any assumptions.
