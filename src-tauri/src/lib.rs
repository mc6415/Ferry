mod copy;
mod joblog;
mod net;
mod readahead;
mod steam;
mod trim;
mod vdf;

use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GameList {
    steamapps: String,
    games: Vec<steam::Game>,
    /// Set when the source is one of this PC's own Steam libraries, which allows moving games.
    local_library: Option<String>,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())
}

/// What Ferry is busy with. Copying, deleting and TRIM all change what's on a drive, so only
/// one can run at a time.
#[derive(Default)]
enum Busy {
    #[default]
    No,
    Copying(Arc<copy::Job>),
    Deleting,
    Trimming,
}

#[derive(Default)]
struct BusyState(Mutex<Busy>);

/// Marks Ferry as no longer busy when dropped.
struct BusyGuard(AppHandle);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.state::<BusyState>().set(Busy::No);
    }
}

impl BusyState {
    fn set(&self, what: Busy) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = what;
    }

    /// Switches to `what`, or says what Ferry is already doing.
    fn begin(&self, what: Busy) -> Result<(), String> {
        let mut busy = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match *busy {
            Busy::No => {
                *busy = what;
                Ok(())
            }
            Busy::Copying(_) => Err("Wait for the current copy or move to finish first".into()),
            Busy::Deleting => Err("Wait for games to finish being deleted first".into()),
            Busy::Trimming => Err("Wait for TRIM to finish first".into()),
        }
    }

    /// The running copy or move, if there is one.
    fn job(&self) -> Option<Arc<copy::Job>> {
        match &*self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            Busy::Copying(job) => Some(job.clone()),
            _ => None,
        }
    }
}

fn begin(app: &AppHandle, what: Busy) -> Result<BusyGuard, String> {
    app.state::<BusyState>().begin(what)?;
    Ok(BusyGuard(app.clone()))
}

/// Starts a log in Ferry's log folder. `None` if there's nowhere to put it.
fn start_log(app: &AppHandle, kind: &'static str) -> Option<joblog::JobLog> {
    app.path().app_log_dir().ok().map(|dir| joblog::JobLog::start(dir, kind))
}

/// The `steamapps` folder of the connected share, used to serve cached game art.
#[derive(Default)]
struct ImageSource(Mutex<Option<PathBuf>>);

#[tauri::command]
async fn list_games(source: String, images: State<'_, ImageSource>) -> Result<GameList, String> {
    let (steamapps, games, local_library) = blocking(move || {
        let (steamapps, games) = steam::list_games(&source)?;
        let local = steam::local_library_of(std::path::Path::new(&steamapps));
        Ok::<_, String>((steamapps, games, local))
    })
    .await??;
    *images.0.lock().unwrap() = Some(PathBuf::from(&steamapps));
    Ok(GameList { steamapps, games, local_library })
}

/// Serves `ssimg://localhost/<appid>` (header art) and `ssimg://localhost/hero-<appid>`
/// (library banner) from Steam's local art cache on the share.
fn image_response(app: &AppHandle, request: &tauri::http::Request<Vec<u8>>) -> tauri::http::Response<Vec<u8>> {
    let not_found = || tauri::http::Response::builder().status(404).body(Vec::new()).unwrap();
    let path = request.uri().path().trim_start_matches('/');
    let (hero, appid) = match path.strip_prefix("hero-") {
        Some(id) => (true, id),
        None => (false, path),
    };
    if appid.is_empty() || !appid.bytes().all(|b| b.is_ascii_digit()) {
        return not_found();
    }
    let Some(steamapps) = app.state::<ImageSource>().0.lock().unwrap().clone() else {
        return not_found();
    };
    let found = if hero { steam::find_hero_image(&steamapps, appid) } else { steam::find_header_image(&steamapps, appid) };
    match found.and_then(|p| std::fs::read(p).ok()) {
        Some(bytes) => tauri::http::Response::builder()
            .header("Content-Type", "image/jpeg")
            // Lets the page read pixels to pick each game's accent colour.
            .header("Access-Control-Allow-Origin", "*")
            .header("Cache-Control", "max-age=86400")
            .body(bytes)
            .unwrap(),
        None => not_found(),
    }
}

#[tauri::command]
async fn local_libraries() -> Result<Vec<steam::Library>, String> {
    blocking(steam::local_libraries).await
}

/// Detects platforms for several games in parallel (slow-ish over a network share).
#[tauri::command]
async fn detect_platforms(steamapps: String, installdirs: HashMap<String, String>) -> Result<HashMap<String, steam::Platform>, String> {
    blocking(move || {
        let common = PathBuf::from(steamapps).join("common");
        let items: Vec<_> = installdirs.into_iter().collect();
        let chunk = items.len().div_ceil(8).max(1);
        std::thread::scope(|s| {
            let handles: Vec<_> = items
                .chunks(chunk)
                .map(|c| {
                    let common = &common;
                    s.spawn(move || {
                        c.iter()
                            .map(|(appid, dir)| (appid.clone(), steam::detect_platform(&common.join(dir))))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        })
    })
    .await
}

#[tauri::command]
fn host_os() -> &'static str {
    std::env::consts::OS
}

#[tauri::command]
fn steam_running() -> bool {
    steam::is_steam_running()
}

/// Asks Steam to quit (if running) and waits for it to close.
/// Goes through `steam://` links, so it works with any install (native, Flatpak, Windows).
#[tauri::command]
async fn quit_steam(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    if steam::is_steam_running() {
        app.opener().open_url("steam://exit", None::<&str>).map_err(|e| e.to_string())?;
        let closed = blocking(|| {
            for _ in 0..60 {
                if !steam::is_steam_running() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            false
        })
        .await?;
        if !closed {
            return Err("Steam didn't close within 30 seconds".into());
        }
        // Give Steam a moment to release its files.
        blocking(|| std::thread::sleep(std::time::Duration::from_secs(2))).await?;
    }
    Ok(())
}

/// Quits Steam (if running) and starts it again so it picks up newly copied games.
#[tauri::command]
async fn restart_steam(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    quit_steam(app.clone()).await?;
    app.opener().open_url("steam://open/games", None::<&str>).map_err(|e| e.to_string())
}

// Tauri commands take their arguments individually from the front end.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn start_copy(app: AppHandle, steamapps: String, target_library: String, appids: Vec<String>, workers: Option<usize>, unbuffered: Option<bool>, dynamic: Option<bool>, parallel_reads: Option<bool>, mode: Option<String>) -> Result<(), String> {
    let mode = match mode.as_deref() {
        None | Some("copy") => copy::Mode::Copy,
        Some("move") => copy::Mode::Move,
        Some(other) => return Err(format!("Unknown mode '{other}'")),
    };
    if mode == copy::Mode::Move {
        check_move(&steamapps, &target_library)?;
    }
    let kind = if mode == copy::Mode::Move { "move" } else { "copy" };
    let job = Arc::new(copy::Job { log: start_log(&app, kind), ..copy::Job::default() });
    let busy = begin(&app, Busy::Copying(job.clone()))?;
    std::thread::spawn(move || {
        let report = |e: copy::Event| {
            let _ = app.emit("copy-event", e);
        };
        let opts = copy::CopyOptions {
            workers: workers.unwrap_or(copy::DEFAULT_WORKERS),
            unbuffered: unbuffered.unwrap_or(false),
            dynamic: dynamic.unwrap_or(false),
            parallel_reads: parallel_reads.unwrap_or(false),
            mode,
        };
        copy::run(&PathBuf::from(steamapps), &PathBuf::from(target_library), &appids, opts, &job, &report);
        // Before `job`, as dropping that waits for the log to be written.
        drop(busy);
    });
    Ok(())
}

/// Moving deletes the originals, so only allow it between two different Steam libraries on this
/// PC (never off a network share), and only while Steam is closed so it can't rewrite a manifest
/// mid-move.
fn check_move(source_steamapps: &str, target_library: &str) -> Result<(), String> {
    let src = steam::resolve_steamapps(source_steamapps)?;
    let src_lib = steam::local_library_of(&src).ok_or("Games can only be moved between Steam libraries on this PC")?;
    let same = std::fs::canonicalize(&src_lib).ok().is_some_and(|a| std::fs::canonicalize(target_library).ok() == Some(a));
    if same {
        return Err("Pick a different library to move the games to".into());
    }
    if steam::is_steam_running() {
        return Err("Quit Steam before moving games, so it doesn't lose track of them".into());
    }
    Ok(())
}

/// Deletes the local copies of games. Each entry is (appid, library it's installed in).
/// Returns one error message per game that couldn't be removed.
#[tauri::command]
async fn delete_local(app: AppHandle, source: String, games: Vec<(String, String)>) -> Result<Vec<String>, String> {
    let busy = begin(&app, Busy::Deleting)?;
    blocking(move || {
        let _busy = busy;
        games
            .iter()
            .filter_map(|(appid, library)| steam::delete_local(&source, library, appid).err().map(|e| format!("{appid}: {e}")))
            .collect()
    })
    .await
}

#[tauri::command]
fn cancel_copy(state: State<'_, BusyState>) {
    if let Some(job) = state.job() {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

/// Turns "Stop after this game" on or off for the running copy or move.
#[tauri::command]
fn stop_after_game(state: State<'_, BusyState>, on: bool) {
    if let Some(job) = state.job() {
        job.stop_after_game.store(on, Ordering::Relaxed);
    }
}

/// The drive a library is on (e.g. `C:`) if Ferry can TRIM it. Always `None` outside Windows.
#[tauri::command]
async fn trimmable_drive(library: String) -> Result<Option<String>, String> {
    blocking(move || trim::trimmable_drive(&library)).await
}

/// TRIMs the drive one of this PC's libraries is on. Windows asks for admin permission first.
#[tauri::command]
async fn trim_drive(app: AppHandle, window: tauri::WebviewWindow, library: String) -> Result<trim::Outcome, String> {
    #[cfg(windows)]
    let hwnd = window.hwnd().map_or(0, |h| h.0 as isize);
    #[cfg(not(windows))]
    let hwnd = {
        let _ = window;
        0
    };
    let busy = begin(&app, Busy::Trimming)?;
    blocking(move || {
        let _busy = busy;
        if !steam::local_libraries().iter().any(|l| l.path == library) {
            return Err(format!("{library} isn't one of this PC's Steam libraries"));
        }
        let drive = trim::trimmable_drive(&library).ok_or("This drive doesn't support TRIM from Ferry")?;
        let log = start_log(&app, "trim");
        if let Some(log) = &log {
            log.add_start(serde_json::json!({ "drive": drive, "freeBytes": fs4::available_space(&library).ok() }));
        }
        let result = trim::run(&drive, hwnd);
        if let Some(log) = &log {
            log.add("end", match &result {
                Ok(outcome) => serde_json::json!({ "outcome": outcome }),
                Err(e) => serde_json::json!({ "outcome": "failed", "error": e }),
            });
        }
        result
    })
    .await?
}

/// Opens the folder with Ferry's logs in the file manager.
#[tauri::command]
async fn open_logs(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let dir = app.path().app_log_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    app.opener().open_path(dir.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(BusyState::default())
        .manage(ImageSource::default())
        .register_asynchronous_uri_scheme_protocol("ssimg", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            // Reads can be slow over a network share, so keep them off the UI thread.
            tauri::async_runtime::spawn_blocking(move || responder.respond(image_response(&app, &request)));
        })
        .invoke_handler(tauri::generate_handler![
            list_games,
            local_libraries,
            detect_platforms,
            steam_running,
            restart_steam,
            quit_steam,
            host_os,
            start_copy,
            delete_local,
            cancel_copy,
            stop_after_game,
            trimmable_drive,
            trim_drive,
            open_logs
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_thing_runs_at_a_time() {
        let state = BusyState::default();
        let job = Arc::new(copy::Job::default());
        assert!(state.job().is_none());

        state.begin(Busy::Copying(job.clone())).unwrap();
        assert!(Arc::ptr_eq(&state.job().unwrap(), &job));
        assert!(state.begin(Busy::Trimming).is_err());
        assert!(state.begin(Busy::Deleting).is_err());
        assert!(state.begin(Busy::Copying(Arc::default())).is_err());
        assert!(Arc::ptr_eq(&state.job().unwrap(), &job), "a refused start changes nothing");

        for what in [Busy::Trimming, Busy::Deleting] {
            state.set(Busy::No);
            state.begin(what).unwrap();
            assert!(state.begin(Busy::Copying(Arc::default())).is_err());
            assert!(state.job().is_none());
        }
        state.set(Busy::No);
        assert!(state.begin(Busy::Deleting).is_ok());
    }
}
