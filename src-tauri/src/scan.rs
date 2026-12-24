use jwalk::{Parallelism, WalkDir};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[cfg(windows)]
use winreg::{
    enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
    RegKey,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub root: String,
    pub exe: Option<String>,
    pub source: String,
    pub steam_appid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanProgress {
    pub dirs: u64,
    pub found: u64,
    pub current: String,
}

pub fn scan_all<F>(on_progress: F) -> Vec<Game>
where
    F: Fn(ScanProgress) + Send + Sync + 'static,
{
    let progress_cb = Arc::new(on_progress);
    let mut games = Vec::new();
    let mut known_roots = HashSet::new();

    for game in scan_steam().into_iter().chain(scan_epic()).chain(scan_gog()) {
        if known_roots.insert(normalize_path(&game.root)) {
            games.push(game);
        }
    }

    let initial_found = games.len() as u64;
    progress_cb(ScanProgress {
        dirs: 0,
        found: initial_found,
        current: String::from("Scanning fixed drives…"),
    });

    let skip_roots = Arc::new(known_roots);
    let dirs_scanned = Arc::new(AtomicU64::new(0));
    let found_count = Arc::new(AtomicU64::new(initial_found));
    let last_emit = Arc::new(Mutex::new(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    ));

    // A pool per drive walk: its threads exit when the walk ends, unlike jwalk's global pool.
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get());
    let mut raw_found = Vec::new();
    for drive in fixed_drives() {
        let dirs_scanned = Arc::clone(&dirs_scanned);
        let found_count = Arc::clone(&found_count);
        let last_emit = Arc::clone(&last_emit);
        let progress_cb = Arc::clone(&progress_cb);

        raw_found.extend(find_game_roots(
            &drive,
            None,
            Parallelism::RayonNewPool(threads),
            Arc::clone(&skip_roots),
            move |path, is_root| {
                if is_root {
                    found_count.fetch_add(1, Ordering::Relaxed);
                }
                let dirs = dirs_scanned.fetch_add(1, Ordering::Relaxed) + 1;
                if let Ok(mut last) = last_emit.try_lock() {
                    if last.elapsed() >= Duration::from_millis(150) {
                        *last = Instant::now();
                        progress_cb(ScanProgress {
                            dirs,
                            found: found_count.load(Ordering::Relaxed),
                            current: path.to_string_lossy().into_owned(),
                        });
                    }
                }
            },
        ));
    }

    add_found_games(&mut games, &skip_roots, raw_found);
    games.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

    progress_cb(ScanProgress {
        dirs: dirs_scanned.load(Ordering::Relaxed),
        found: games.len() as u64,
        current: String::new(),
    });

    games
}

/// Cheap check for games installed since the last scan: re-reads the launchers and looks a
/// few levels deep in the folders that already hold "Found" games. Returns only new games.
pub fn find_new_games(library: &[Game]) -> Vec<Game> {
    let mut known: HashSet<String> = library.iter().map(|g| normalize_path(&g.root)).collect();
    // A root counts as known if it is, sits inside, or contains a library root.
    let overlaps = |known: &HashSet<String>, norm: &str| {
        known.contains(norm) || known.iter().any(|k| is_subpath(norm, k) || is_subpath(k, norm))
    };

    let mut new_games = Vec::new();
    for game in scan_steam().into_iter().chain(scan_epic()).chain(scan_gog()) {
        let norm = normalize_path(&game.root);
        if !overlaps(&known, &norm) {
            known.insert(norm);
            new_games.push(game);
        }
    }

    let mut watch_dirs: Vec<(String, PathBuf)> = Vec::new();
    for game in library.iter().filter(|g| g.source == "Found") {
        if let Some(parent) = Path::new(&game.root).parent() {
            let norm = normalize_path(&parent.to_string_lossy());
            if !watch_dirs.iter().any(|(n, _)| n == &norm) {
                watch_dirs.push((norm, parent.to_path_buf()));
            }
        }
    }

    let skip = Arc::new(known);
    let mut raw = Vec::new();
    for (_, dir) in &watch_dirs {
        // Depth 3 reads the folder, its children and grandchildren: catches `Games\New` and
        // `Games\New\Game`. A drive root only gets depth 2, to keep the periodic check cheap.
        let depth = if dir.parent().is_none() { 2 } else { 3 };
        raw.extend(find_game_roots(dir, Some(depth), Parallelism::Serial, Arc::clone(&skip), |_, _| {}));
    }
    raw.retain(|p| !overlaps(&skip, &normalize_path(&p.to_string_lossy())));
    add_found_games(&mut new_games, &skip, raw);
    new_games
}

/// Walks `start` and returns every directory that looks like a game root, without descending
/// into those roots or into `skip_roots`. `on_dir` sees each directory read and whether it is a root.
fn find_game_roots<F>(
    start: &Path,
    max_depth: Option<usize>,
    parallelism: Parallelism,
    skip_roots: Arc<HashSet<String>>,
    on_dir: F,
) -> Vec<PathBuf>
where
    F: Fn(&Path, bool) + Send + Sync + 'static,
{
    let found: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let found_in = Arc::clone(&found);

    let mut walker = WalkDir::new(start)
        .parallelism(parallelism)
        .follow_links(false)
        .skip_hidden(false);
    if let Some(depth) = max_depth {
        walker = walker.max_depth(depth);
    }
    let walker = walker.process_read_dir(move |depth, path, _state, children| {
        // jwalk first calls this once with no depth for the start folder's parent: leave it alone.
        let Some(depth) = depth else { return };
        // Never treat the walk's starting folder (a drive or a games folder) as a game root.
        let is_root = depth != 0 && is_game_root_from_children(path, children);
        on_dir(path, is_root);
        if is_root {
            if let Ok(mut list) = found_in.lock() {
                list.push(path.to_path_buf());
            }
            children.clear();
            return;
        }

        children.retain(|res| {
            let Ok(entry) = res else { return false };
            let ft = entry.file_type();
            if !ft.is_dir() || ft.is_symlink() {
                return false;
            }
            let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let child_path = entry.path();
            !should_skip_dir(&child_path, &name_lower, &skip_roots)
                && !is_reparse_point(&child_path)
        });
    });
    for _ in walker {}

    let roots = found.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
    roots
}

/// Turns walk hits into "Found" games: outer roots win over nested ones, `known` roots win over all.
fn add_found_games(games: &mut Vec<Game>, known: &HashSet<String>, mut raw: Vec<PathBuf>) {
    raw.sort_by_key(|p| normalize_path(&p.to_string_lossy()).len());
    let mut kept: Vec<String> = known.iter().cloned().collect();
    for root_path in raw {
        let norm = normalize_path(&root_path.to_string_lossy());
        if kept.iter().any(|k| k == &norm || is_subpath(&norm, k)) {
            continue;
        }
        kept.push(norm);
        let name = clean_game_name(&root_path);
        let exe = pick_exe(&root_path, &name);
        games.push(make_game(name, &root_path, exe, "Found", None));
    }
}

fn make_game(
    name: String,
    root: &Path,
    exe: Option<String>,
    source: &str,
    steam_appid: Option<u32>,
) -> Game {
    let root_str = root.to_string_lossy().into_owned();
    Game {
        id: stable_id(&normalize_path(&root_str)),
        name: name.replace(['™', '®', '©'], "").trim().to_string(),
        root: root_str,
        exe,
        source: source.into(),
        steam_appid,
    }
}

fn resolve_exe(root: &Path, hint: Option<String>, name: &str) -> Option<String> {
    hint.filter(|e| !e.trim().is_empty())
        .map(|e| {
            let p = PathBuf::from(e.replace('/', "\\"));
            if p.is_absolute() { p } else { root.join(p) }
        })
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| pick_exe(root, name))
}

#[cfg(windows)]
fn scan_steam() -> Vec<Game> {
    const SKIP_WORDS: &[&str] = &[
        "redistributable",
        "steamworks",
        "proton",
        "steam linux runtime",
        "steamvr",
    ];

    let mut games = Vec::new();
    let Ok(steam_key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Valve\Steam")
    else {
        return games;
    };
    let Ok(steam_path) = steam_key.get_value::<String, _>("SteamPath") else {
        return games;
    };

    let steam_root = PathBuf::from(steam_path.replace('/', "\\"));
    let mut libraries = Vec::new();
    let mut seen_libs = HashSet::new();
    let mut add_lib = |p: PathBuf| {
        if p.is_dir() && seen_libs.insert(normalize_path(&p.to_string_lossy())) {
            libraries.push(p);
        }
    };

    add_lib(steam_root.clone());
    if let Ok(content) = fs::read_to_string(steam_root.join("steamapps").join("libraryfolders.vdf"))
    {
        for (k, v) in parse_vdf_pairs(&content) {
            if k.eq_ignore_ascii_case("path") && !v.is_empty() {
                add_lib(PathBuf::from(v.replace('/', "\\")));
            }
        }
    }

    for lib in libraries {
        let steamapps = lib.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !fname.starts_with("appmanifest_") || !fname.ends_with(".acf") {
                continue;
            }
            let Ok(content) = fs::read_to_string(entry.path()) else {
                continue;
            };

            let (mut appid, mut name, mut installdir) = (None, None, None);
            for (k, v) in parse_vdf_pairs(&content) {
                if k.eq_ignore_ascii_case("appid") && appid.is_none() {
                    appid = v.parse::<u32>().ok();
                } else if k.eq_ignore_ascii_case("name") && name.is_none() {
                    name = Some(v);
                } else if k.eq_ignore_ascii_case("installdir") && installdir.is_none() {
                    installdir = Some(v);
                }
            }

            let (Some(id), Some(game_name), Some(dir_name)) = (appid, name, installdir) else {
                continue;
            };
            let lower_name = game_name.to_ascii_lowercase();
            if id == 228980 || SKIP_WORDS.iter().any(|w| lower_name.contains(w)) {
                continue;
            }

            let root = steamapps.join("common").join(dir_name);
            if !root.is_dir() {
                continue;
            }
            let exe = pick_exe(&root, &game_name);
            games.push(make_game(game_name, &root, exe, "Steam", Some(id)));
        }
    }

    games
}

#[cfg(not(windows))]
fn scan_steam() -> Vec<Game> {
    Vec::new()
}

fn next_quoted(chars: &mut std::str::Chars<'_>) -> Option<String> {
    chars.find(|&c| c == '"')?;
    let mut buf = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(esc) = chars.next() {
                    buf.push(esc);
                }
            }
            '"' => return Some(buf),
            _ => buf.push(c),
        }
    }
    Some(buf)
}

fn parse_vdf_pairs(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .filter_map(|line| {
            let mut chars = line.chars();
            Some((next_quoted(&mut chars)?, next_quoted(&mut chars)?))
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EpicManifest {
    display_name: Option<String>,
    install_location: Option<String>,
    launch_executable: Option<String>,
    app_categories: Option<Vec<String>>,
}

fn scan_epic() -> Vec<Game> {
    let mut games = Vec::new();
    let Ok(entries) = fs::read_dir(r"C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests") else {
        return games;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let is_item = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("item"));
        if !is_item {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(m) = serde_json::from_str::<EpicManifest>(&content) else {
            continue;
        };
        let is_game = m
            .app_categories
            .as_ref()
            .is_some_and(|cats| cats.iter().any(|c| c.eq_ignore_ascii_case("games")));
        let (Some(name), Some(loc)) = (m.display_name, m.install_location) else {
            continue;
        };
        let root = PathBuf::from(loc);
        if !is_game || !root.is_dir() {
            continue;
        }

        let exe = resolve_exe(&root, m.launch_executable, &name);
        games.push(make_game(name, &root, exe, "Epic", None));
    }

    games
}

#[cfg(windows)]
fn scan_gog() -> Vec<Game> {
    let mut games = Vec::new();
    let Ok(gog_key) =
        RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SOFTWARE\WOW6432Node\GOG.com\Games")
    else {
        return games;
    };

    for subkey_name in gog_key.enum_keys().flatten() {
        let Ok(sub) = gog_key.open_subkey(&subkey_name) else {
            continue;
        };
        let (Ok(name), Ok(path_str)) = (
            sub.get_value::<String, _>("gameName"),
            sub.get_value::<String, _>("path"),
        ) else {
            continue;
        };
        let root = PathBuf::from(path_str.trim_end_matches('\\'));
        if !root.is_dir() {
            continue;
        }

        let exe = resolve_exe(&root, sub.get_value::<String, _>("exe").ok(), &name);
        games.push(make_game(name, &root, exe, "GOG", None));
    }

    games
}

#[cfg(not(windows))]
fn scan_gog() -> Vec<Game> {
    Vec::new()
}

#[cfg(windows)]
fn fixed_drives() -> Vec<PathBuf> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
    }
    const DRIVE_FIXED: u32 = 3;

    (b'A'..=b'Z')
        .filter_map(|letter| {
            let wide = [letter as u16, b':' as u16, b'\\' as u16, 0];
            if unsafe { GetDriveTypeW(wide.as_ptr()) } == DRIVE_FIXED {
                let path = PathBuf::from(format!("{}:\\", letter as char));
                path.exists().then_some(path)
            } else {
                None
            }
        })
        .collect()
}

#[cfg(not(windows))]
fn fixed_drives() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(windows)]
fn is_reparse_point(path: &Path) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(false)
}

#[cfg(not(windows))]
fn is_reparse_point(_path: &Path) -> bool {
    false
}

fn should_skip_dir(path: &Path, name_lower: &str, skip_roots: &HashSet<String>) -> bool {
    if name_lower.starts_with("python")
        || matches!(
            name_lower,
            "windows"
                | "$recycle.bin"
                | "system volume information"
                | "recovery"
                | "perflogs"
                | "windowsapps"
                | "winsxs"
                | "node_modules"
                | ".git"
                | ".cargo"
                | ".rustup"
                | ".vscode"
                | "__pycache__"
                | "site-packages"
                | "microsoft visual studio"
                | "windows kits"
                | "dotnet"
                | "microsoft sdks"
                | "nvidia corporation"
                | "common files"
                | "steamapps"
        )
    {
        return true;
    }

    let norm = normalize_path(&path.to_string_lossy());
    skip_roots.contains(&norm)
        || norm.ends_with(r"\programdata\microsoft")
        || norm.ends_with(r"\appdata\local\temp")
        || norm.ends_with(r"\appdata\local\microsoft")
        || norm.ends_with(r"\appdata\roaming\microsoft")
}

fn is_game_root_from_children(
    dir: &Path,
    children: &[Result<jwalk::DirEntry<((), ())>, jwalk::Error>],
) -> bool {
    let (mut unity_dll, mut unity_data, mut engine_dir, mut has_exe) = (false, false, false, false);
    let (mut exe_partner, mut www_dir, mut game_exe, mut content_dir) = (false, false, false, false);
    let mut subdirs: Vec<OsString> = Vec::new();

    for entry in children.iter().flatten() {
        let ft = entry.file_type();
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy().to_ascii_lowercase();

        if ft.is_dir() && !ft.is_symlink() {
            if name.ends_with("_data") {
                unity_data = true;
            }
            match name.as_str() {
                "engine" => engine_dir = true,
                "steam_settings" | "renpy" => exe_partner = true,
                "www" => www_dir = true,
                "content" => content_dir = true,
                _ => {}
            }
            if name != "content" && subdirs.len() < 64 {
                subdirs.push(os_name.to_os_string());
            }
        } else if ft.is_file() {
            if name == "data.win" || name.ends_with(".rgss3a") || name.ends_with(".rgssad") {
                return true;
            } else if name.ends_with(".exe") {
                has_exe = true;
                if name == "game.exe" {
                    game_exe = true;
                }
            } else if name == "unityplayer.dll" {
                unity_dll = true;
            } else if name.ends_with(".pck")
                || matches!(
                    name.as_str(),
                    "steam_api.dll" | "steam_api64.dll" | "steam_emu.ini" | "onlinefix.ini"
                )
            {
                exe_partner = true;
            }
        }
    }

    (unity_dll && unity_data)
        || (has_exe && exe_partner)
        || (www_dir && game_exe)
        || (engine_dir && has_exe && dir.join("Engine").join("Binaries").is_dir())
        || (content_dir && dir_has_pak(&dir.join("Content").join("Paks")))
        || subdirs
            .iter()
            .any(|sub| dir_has_pak(&dir.join(sub).join("Content").join("Paks")))
}

fn dir_has_pak(paks_dir: &Path) -> bool {
    fs::read_dir(paks_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".pak")
        })
}

const EXCLUDED_EXE_TERMS: &[&str] = &[
    "unins",
    "setup",
    "install",
    "crash",
    "redist",
    "vcredist",
    "vc_redist",
    "dxsetup",
    "dxwebsetup",
    "ue4prereq",
    "prereq",
    "dotnet",
    "report",
    "helper",
    "updater",
    "cefprocess",
    "quicksfv",
];

fn pick_exe(root: &Path, reference_name: &str) -> Option<String> {
    let mut candidates = Vec::new();
    collect_exes(root, &mut candidates);
    collect_exes(&root.join("Binaries").join("Win64"), &mut candidates);

    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                collect_exes(&entry.path().join("Binaries").join("Win64"), &mut candidates);
            }
        }
    }

    let folder_norm = root
        .file_name()
        .map(|n| normalize_alnum(&n.to_string_lossy()))
        .unwrap_or_default();
    let ref_norm = normalize_alnum(reference_name);

    let score_name = |stem: &str, target: &str| -> u8 {
        if stem.is_empty() || target.is_empty() {
            0
        } else if stem == target {
            2
        } else if stem.starts_with(target) || target.starts_with(stem) {
            1
        } else {
            0
        }
    };

    candidates
        .into_iter()
        .max_by_key(|(p, size)| {
            let fname_lower = p
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            let is_shipping = u8::from(fname_lower.ends_with("-shipping.exe"));
            let stem_norm = p
                .file_stem()
                .map(|s| normalize_alnum(&s.to_string_lossy()))
                .unwrap_or_default();
            let name_match =
                score_name(&stem_norm, &folder_norm).max(score_name(&stem_norm, &ref_norm));
            (is_shipping, name_match, *size)
        })
        .map(|(p, _)| p.to_string_lossy().into_owned())
}

fn collect_exes(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if fname.ends_with(".exe") && !EXCLUDED_EXE_TERMS.iter().any(|t| fname.contains(t)) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path, size));
        }
    }
}

fn clean_game_name(root: &Path) -> String {
    let raw_folder = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.to_string_lossy().into_owned());

    let chosen = if matches!(
        raw_folder.to_ascii_lowercase().as_str(),
        "game" | "bin" | "binaries" | "win64" | "x64"
    ) {
        root.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_folder.clone())
    } else {
        raw_folder.clone()
    };

    let spaced = strip_bracketed(&chosen).replace('_', " ");
    let mut tokens: Vec<&str> = spaced.split_whitespace().collect();
    while let Some(&last) = tokens.last() {
        if is_version_token(last.trim_matches(['-', '.'])) {
            tokens.pop();
        } else if tokens.len() >= 2
            && matches!(
                tokens[tokens.len() - 2].to_ascii_lowercase().as_str(),
                "build" | "ver" | "version"
            )
            && last.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            tokens.truncate(tokens.len() - 2);
        } else {
            break;
        }
    }

    let joined = tokens.join(" ").replace('.', " ");
    let cleaned = joined
        .split_whitespace()
        .filter(|w| {
            !matches!(
                w.to_ascii_lowercase().as_str(),
                "repack" | "gog" | "dodi" | "elamigos"
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '-' || c == '–');

    if cleaned.is_empty() {
        raw_folder
    } else {
        cleaned.to_string()
    }
}

fn strip_bracketed(s: &str) -> String {
    let (mut out, mut sq, mut par) = (String::with_capacity(s.len()), 0u32, 0u32);
    for c in s.chars() {
        match c {
            '[' => sq += 1,
            ']' => sq = sq.saturating_sub(1),
            '(' => par += 1,
            ')' => par = par.saturating_sub(1),
            _ if sq == 0 && par == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn is_version_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('v') {
        let starts_digit = rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
        if starts_digit
            && rest.contains('.')
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        {
            return true;
        }
        if rest.len() >= 2 && rest.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    lower
        .strip_prefix("build")
        .map(|r| r.trim_start_matches('.'))
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

fn normalize_path(path: &str) -> String {
    let mut s = path.replace('/', "\\").to_ascii_lowercase();
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

fn is_subpath(child_norm: &str, parent_norm: &str) -> bool {
    child_norm
        .strip_prefix(parent_norm)
        .is_some_and(|rest| !rest.is_empty() && (parent_norm.ends_with('\\') || rest.starts_with('\\')))
}

pub(crate) fn normalize_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn stable_id(norm_path: &str) -> String {
    // 64-bit FNV-1a: deterministic across Rust versions and platforms.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in norm_path.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_new_game_next_to_a_known_one() {
        let base = std::env::temp_dir().join(format!("gz-new-{}", std::process::id()));
        let games_dir = base.join("Games");
        for (dir, files) in [("Old Game", ["old.exe", "steam_api.dll"]), ("New Game", ["new.exe", "steam_api64.dll"])] {
            fs::create_dir_all(games_dir.join(dir)).unwrap();
            for f in files {
                fs::write(games_dir.join(dir).join(f), b"").unwrap();
            }
        }
        let old_root = games_dir.join("Old Game");
        let library = vec![make_game("Old Game".into(), &old_root, None, "Found", None)];

        let found: Vec<Game> = find_new_games(&library)
            .into_iter()
            .filter(|g| g.source == "Found")
            .collect();
        let again = find_new_games(&[library.clone(), found.clone()].concat())
            .into_iter()
            .filter(|g| g.source == "Found")
            .count();
        fs::remove_dir_all(&base).ok();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "New Game");
        assert_eq!(again, 0, "a game already in the library is not new");
    }
}
