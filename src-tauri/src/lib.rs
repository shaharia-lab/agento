// The Claude Agent SDK, ported from Go. Public because it is a library in its
// own right — the agent runtime, the integrations' MCP servers and the chat SSE
// all build on it — and because its tests drive it against a scripted CLI from
// outside the crate.
pub mod claude;
// Where the Claude Code CLI is (#503). One resolution behind both the startup
// banner and every spawn, because the two disagreeing is the bug the module
// exists for. Public so an integration test can drive the same walk the app
// does rather than a copy of it.
pub mod claude_cli;
// The embedded LLM gateway (#421). Public for `claude`'s reason and one of its
// own: #422 is the settings model and storage alone, so until the engine (#424)
// lands nothing inside the crate reads it, and a private module of entirely
// unused items is a wall of dead-code warnings under `-D warnings`. Its surface
// is deliberately the whole config API rather than an `allow(dead_code)`, which
// would also silence a genuinely unreachable item added later.
pub mod gateway;
mod guards;
// Reading back the log file the plugin below writes, for Settings → Logs.
// Commands rather than `/api` routes: see the module header.
mod logs;
// The menubar is macOS-only: the app menu (About/Hide/Quit ⌘Q) is what macOS
// users expect, while an in-window GTK/win32 menubar is not the convention
// for this class of app — the titlebar and the ⌘K palette carry the same
// actions there.
#[cfg(target_os = "macos")]
mod macos_window;
#[cfg(target_os = "macos")]
mod menu;
// `native` and `paths` are public so `tests/live_parity.rs` can diff a ported
// endpoint against the running Go server without going through a window.
pub mod native;
pub mod paths;
mod proxy;

// Two recovery paths are destructors and caught panics: `proxy.rs` turns a
// panicking native handler into a clean JSON 500 (via `spawn_blocking`'s join
// error), and `native/scan.rs` clears its in-progress flag from a `Drop`
// guard. `panic = "abort"` runs neither, so setting it would silently delete
// both — and no test could catch it, because the test profile always unwinds.
// Fail the build instead. See `[profile.release]` in Cargo.toml.
#[cfg(panic = "abort")]
compile_error!(
    "agento's desktop shell requires panic=\"unwind\": aborting disables the \
     panicking-handler 500 in proxy.rs and the scan guard in native/scan.rs"
);

use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tauri::Manager;

/// Fixed proxy port in development so `vite.config.ts` can target it without a
/// handshake. Release builds take a free port instead, so two installs (or a
/// leftover process) can never collide.
#[cfg(debug_assertions)]
const DEV_PROXY_PORT: u16 = 8991;

/// Platform facts the frontend needs before its first paint — chiefly where the
/// window controls live, which decides the titlebar layout.
#[derive(Serialize)]
pub struct HostInfo {
    pub os: String,
    pub arch: String,
    pub version: String,
    /// True when the OS draws its own window controls on the left (macOS).
    pub controls_on_left: bool,
    /// Origin the frontend should send API requests to. Empty means "same
    /// origin as this page", which is the case once the proxy serves the UI.
    pub api_base: String,
    /// A bearer token for `/api`, signed by the install's Ed25519 key (#400,
    /// #405).
    ///
    /// Tauri IPC is the whole delivery mechanism: it is the one channel a local
    /// process cannot reach, which is what makes the token worth having.
    ///
    /// **Minted fresh on every invocation**, which is what makes `api.ts`'s
    /// 401-retry able to recover from anything. #400's token was one value for
    /// the life of the process, so re-invoking this command would have handed
    /// back the same dead string; a signed token has two ways to stop working —
    /// its `exp` passing, and the keypair being regenerated from the Security
    /// tab — and re-minting answers both. Signing is a few microseconds and this
    /// is called once per page load, so there is nothing to cache.
    ///
    /// Empty when no signing key is installed, which `setup` treats as fatal —
    /// so in practice the page either gets a working credential or never loads.
    pub api_token: String,
    /// Resolved path to the Claude Code CLI, or null when it could not be
    /// found. **The same resolution a turn spawns** ([`claude_cli`]) — the two
    /// were separate lookups that happened to call one function, and a banner
    /// that disagrees with the spawn is #503. Re-read per call rather than
    /// captured, so a turn that recovered from a CLI self-update (#533) is
    /// reported here too.
    pub claude_cli: Option<String>,
    /// Which rule produced `claude_cli` — `env`, `setting`, `login-shell`,
    /// `path` or `candidate`. Null exactly when `claude_cli` is.
    ///
    /// Shown in Settings → Claude, because "we found a `claude`, here is where"
    /// is the whole diagnostic when the one it found is not the one the user
    /// expected.
    pub claude_cli_source: Option<String>,
    /// Whether this install can replace itself, which decides between offering
    /// an in-app update and merely announcing one.
    pub can_self_update: bool,
    /// How this copy was installed, for the update wording ("appimage",
    /// "package", "dmg", "installer").
    pub install_kind: String,
    /// Absolute path of the file this launch wrote its `/api` port to
    /// ([`write_api_port_file`]), or empty when there is no data dir. A task's
    /// webhook `curl` reads the port from it, so it survives a restart.
    pub api_port_file: String,
}

#[tauri::command]
fn host_info(state: tauri::State<'_, AppPorts>) -> HostInfo {
    let claude = claude_cli::cached();
    HostInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        controls_on_left: cfg!(target_os = "macos"),
        api_base: format!("http://127.0.0.1:{}", state.proxy),
        // Minted by `native::security`, which owns the key, rather than carried
        // on `AppPorts`: one source of truth for what the guard verifies
        // against. A failure is logged and answered as an empty token — the
        // page then gets one honest 401 from `api.ts` rather than a command
        // that rejects and leaves every view with its own error.
        api_token: native::security::mint_session_token().unwrap_or_else(|e| {
            log::error!("minting the webview session token: {e}");
            String::new()
        }),
        // Read once and split, rather than twice: since #533 this is a lock
        // read and a clone rather than a `OnceLock` peek, and — more to the
        // point — a refresh between the two calls would report one rule's path
        // beside another rule's name.
        claude_cli: claude.as_ref().map(|r| r.path.clone()),
        claude_cli_source: claude.as_ref().map(|r| r.source.as_str().to_string()),
        can_self_update: install_kind() != "package",
        install_kind: install_kind().to_string(),
        api_port_file: paths::data_dir()
            .map(|dir| api_port_path(&dir).display().to_string())
            .unwrap_or_default(),
    }
}

/// Write one session to a file the user picked in the native Save-As dialog
/// (#591). `native::sessions::export` holds the formats and says why this is a
/// command rather than an `/api` route.
///
/// `async` so it is off the main thread, and the work itself on the blocking
/// pool: it reads the database and a transcript that can run to megabytes.
#[tauri::command]
async fn export_session(
    session_id: String,
    dest_path: String,
    options: native::sessions::export::ExportOptions,
) -> Result<native::sessions::export::ExportResult, native::sessions::export::ExportError> {
    use native::sessions::export::ExportError;
    let db = paths::database_path()
        .ok_or_else(|| ExportError::failed("no home directory to find the database in"))?;
    native::db::blocking("session export", move || {
        native::sessions::export::export(
            &db,
            &session_id,
            std::path::Path::new(&dest_path),
            &options,
        )
    })
    .await
    .unwrap_or_else(|| Err(ExportError::failed("the export failed unexpectedly")))
}

/// Write task `task_id` as a recipe file at the path the user picked in the
/// native Save-As dialog (#698). `native::recipes` holds the format and its
/// rules; these are the same bytes `GET /api/tasks/{id}/recipe` answers.
/// Answers the number of bytes written.
#[tauri::command]
async fn export_task_recipe(task_id: String, dest_path: String) -> Result<u64, String> {
    let db = paths::database_path().ok_or("no home directory to find the database in")?;
    native::db::blocking("task recipe export", move || {
        let recipe = native::recipes::export(&db, &task_id)?
            .ok_or_else(|| format!("task {task_id:?} not found"))?;
        let bytes = native::recipes::encode(&recipe)?;
        std::fs::write(&dest_path, &bytes).map_err(|e| format!("writing {dest_path}: {e}"))?;
        Ok(bytes.len() as u64)
    })
    .await
    .unwrap_or_else(|| Err("the export failed unexpectedly".to_string()))
}

/// The largest recipe file [`read_recipe_file`] reads. A version-1 recipe is a
/// few kilobytes; anything near this is not one.
const MAX_RECIPE_BYTES: u64 = 256 * 1024;

/// Read the recipe file the user picked in the native Open dialog (#698), as
/// text for the webview to post to `POST /api/tasks/import` — so the import
/// itself goes through the `/api` write path like every other write.
#[tauri::command]
async fn read_recipe_file(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let size = std::fs::metadata(&path)
            .map_err(|e| format!("reading {path}: {e}"))?
            .len();
        if size > MAX_RECIPE_BYTES {
            return Err(format!(
                "{path} is {size} bytes; a recipe file is at most {MAX_RECIPE_BYTES}"
            ));
        }
        std::fs::read_to_string(&path).map_err(|e| format!("reading {path}: {e}"))
    })
    .await
    .unwrap_or_else(|e| Err(format!("reading the recipe failed unexpectedly: {e}")))
}

/// How this copy was installed.
///
/// This has to be decided at runtime, not build time: one `tauri build` on
/// Linux emits the .deb, .rpm and .AppImage from the *same* executable, so a
/// compile-time flag could not tell them apart. The AppImage runtime is the
/// only one that identifies itself, via the APPIMAGE variable it exports.
///
/// It matters because dpkg and rpm own the files they installed. An updater
/// that overwrote them would leave the package database describing a version
/// that is no longer on disk, so those installs are notify-only and update
/// through apt/dnf like everything else on the system.
fn install_kind() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some() {
            "appimage"
        } else {
            "package"
        }
    }
    #[cfg(target_os = "macos")]
    {
        "dmg"
    }
    #[cfg(target_os = "windows")]
    {
        "installer"
    }
}

/// Ports resolved at startup, exposed to the frontend and to diagnostics.
pub struct AppPorts {
    pub proxy: u16,
}

/// Where a debug build leaves this launch's `/api` token (#400).
///
/// **Debug only, and the whole function compiles out of a shipped binary.** The
/// token is otherwise memory-only, and in release it must stay that way.
///
/// It exists because two developer workflows are load-bearing and neither can
/// reach a token held only in this process's memory:
///
/// - `curl -H "Authorization: Bearer $(cat ~/.agento-desktop-dev/api-token)" …`,
///   which is how a backend hop is bisected (`.claude/skills/local-verify/`).
/// - Chrome on `localhost:1420`, where `vite.config.ts`'s proxy reads this file
///   and adds the header server-side. A plain browser tab has no Tauri IPC, so
///   the page itself can never hold a token.
///
/// The alternative was exempting debug builds from the guard entirely, which was
/// rejected: the dev port is *fixed and well-known* (8991), which makes dev the
/// easier target, and a guard never exercised where we develop is a guard whose
/// regressions ship.
///
/// Rewritten on every launch. Since #405 the token is a JWT rather than an
/// opaque string, which changes the *shape* of a stale file's failure and not
/// the rule: the signing key now survives a restart, so a token left over from a
/// previous launch keeps working until its `exp` or the next regenerate — where
/// #400's stopped working the moment the app did. That is a convenience for the
/// `curl` workflow and nothing more; it is still a cache of a live value, never
/// the source of one, and a regenerate is what makes it stale for real.
#[cfg(debug_assertions)]
fn write_dev_token_file(token: &str) {
    let Some(dir) = paths::data_dir() else {
        log::warn!("dev api token: no data dir to write it to");
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log::warn!("dev api token: creating {}: {e}", dir.display());
        return;
    }
    let path = dir.join("api-token");
    if let Err(e) = std::fs::write(&path, token) {
        log::warn!("dev api token: writing {}: {e}", path.display());
        return;
    }
    // 0600 before anyone can read it. On a multi-user machine the default umask
    // would leave it world-readable, which would hand the token to exactly the
    // account this guard exists to keep out.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            log::warn!("dev api token: chmod {}: {e}", path.display());
        }
    }
    log::info!("dev api token written to {}", path.display());
}

/// Where this launch's `/api` port is written: `<data dir>/api-port`.
fn api_port_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("api-port")
}

/// Write the port the `/api` server bound, so a script can find it (#697).
///
/// A release build binds an OS-chosen port every launch, so a port typed into
/// a task's webhook `curl` would stop working at the next restart. The `curl`
/// reads this file instead. Written on every launch, debug included, and it
/// holds only the port: unlike `api-token` it is not a secret, so it keeps the
/// default mode.
///
/// A failure is a warning, never a failed startup: the app works without it,
/// and only an external `curl` loses its way to the port.
fn write_api_port_file(port: u16) {
    let Some(dir) = paths::data_dir() else {
        log::warn!("api port file: no data dir to write it to");
        return;
    };
    let path = api_port_path(&dir);
    if let Err(e) =
        std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, port.to_string()))
    {
        log::warn!("api port file: writing {}: {e}", path.display());
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        // Registered first, as its docs require. A second launch would be a
        // second scheduler and a second writer on one ~/.agento/agento.db —
        // exactly the collision the dev data-dir split exists to avoid — so
        // it focuses the existing window instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        // OAuth consent must open in the user's real browser: inside the app's
        // own webview there is no address bar to check who is asking, and the
        // provider's session would live in a container we throw away.
        .plugin(tauri_plugin_opener::init())
        // Native open-folder dialogs for every working-directory field; the
        // HTML fallback browser depends on /api/fs, which is Unix-only.
        .plugin(tauri_plugin_dialog::init())
        // Remember size/position/maximized across launches; without it every
        // launch is a centered 1280×820, which no native app does.
        .plugin(tauri_plugin_window_state::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        // Relaunching after an update is the only reason this is here.
        .plugin(tauri_plugin_process::init())
        // The default targets are stdout *and* the app log dir, and the second
        // one is load-bearing since #301: `proxy.rs` writes an access line per
        // /api request, and a packaged .app/.AppImage has no console to read it
        // on. Calling `targets(...)` here would replace both — narrow it only by
        // adding, never by replacing.
        //
        // `Info` is also what decides what that log contains: `proxy.rs` logs
        // failures at warn, writes at info and successful reads at debug, so
        // the file holds the state-changing requests and everything that went
        // wrong, without the UI's polling.
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                // Size and rotation are load-bearing for the same reason the
                // targets are, and their defaults were not survivable once this
                // file became the access log. `DEFAULT_MAX_FILE_SIZE` is 40_000
                // bytes and `DEFAULT_ROTATION_STRATEGY` is `KeepOne` — which
                // does not mean "keep one archive": `rotate()` is
                // `fs::remove_file(&self.path)`, so there is no archive at all.
                // At roughly 90 bytes an access line that is ~440 requests of
                // history and then nothing, reached inside a single ordinary
                // session and fastest in `diff` mode, where every compared
                // request also logs `identical`. It was harmless while the file
                // held a handful of startup lines; since #301 it is the record
                // a user is asked to send when they hit a bug an hour in.
                //
                // 5 MiB × `KeepSome(3)` is three dated archives beside the live
                // file, so ~20 MiB and days of history rather than minutes.
                .max_file_size(5 * 1024 * 1024)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            host_info,
            logs::log_files,
            logs::read_log,
            logs::export_logs,
            export_session,
            export_task_recipe,
            read_recipe_file
        ])
        .setup(|app| {
            let handle = app.handle().clone();

            #[cfg(target_os = "macos")]
            app.set_menu(menu::build(&handle)?)?;

            // Bring up the backend before showing the window. Everything the UI
            // renders comes from this process now (#278), so the database has
            // to exist and be migrated before the first request arrives.
            tauri::async_runtime::block_on(async {
                // What Go's `NewSQLiteDB` did at every startup, in the same
                // order: create the data dir and the database, apply the
                // migrations, seed the pricing catalog. Blocking is right —
                // a window shown before the schema exists would just be an
                // empty shell throwing fetch errors — and on anything but a
                // first run all three are no-ops measured in milliseconds.
                //
                // Failures here are fatal on purpose. A missing HOME or an
                // unappliable migration is not something any later request can
                // recover from, and Go's server refused to start on exactly
                // the same conditions. The one exception is the pricing seed:
                // Go logged and carried on with cost computation degraded, so
                // this does too.
                let db = crate::paths::database_path()
                    .ok_or_else(|| "no home directory to resolve the data dir".to_string())?;
                {
                    let mut conn = crate::native::db::ensure_database(&db)
                        .map_err(|e| format!("opening database: {e}"))?;
                    crate::native::migrate::apply(&mut conn)
                        .map_err(|e| format!("migrating database: {e}"))?;
                    match crate::native::pricing_seed::seed(&conn) {
                        Ok(written) if written > 0 => {
                            log::info!("pricing catalog seeded rows_written={written}");
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log::warn!("pricing seed failed; cost computation degraded: {e}");
                        }
                    }
                }

                // Where the Claude Code CLI is (#503). Resolved once, here,
                // for two reasons that pull in the same direction: the walk
                // asks the user's **login shell** (the only way to see a
                // `~/.claude/local` alias install, and the answer to a GUI
                // process inheriting launchd's four-entry PATH), which is a
                // subprocess nothing on a request path should pay for; and the
                // stored override lives in `user_settings`, so this is the
                // first moment the answer can be complete.
                //
                // It must stay **below the migrations** — the column it reads
                // arrives in migration 38 — and **above the proxy**, so the
                // first `host_info` and the first chat turn both read a primed
                // cache rather than racing to fill it. A failure to read the
                // row is not a reason to fail a launch: detection simply runs
                // without the override.
                {
                    let stored = crate::native::db::open_read_only(&db)
                        .map(|conn| crate::native::settings::load_stored(&conn))
                        .map_err(|e| log::warn!("claude cli: reading the stored path: {e}"))
                        .ok();
                    let resolved = crate::claude_cli::prime(
                        stored.as_ref().map(|s| s.claude_executable_path.as_str()),
                    );
                    match resolved {
                        Some(r) => log::info!(
                            "claude cli resolved path={:?} source={}",
                            r.path,
                            r.source.as_str()
                        ),
                        None => log::warn!("claude cli not found; agents cannot run"),
                    }
                }

                // The login shell's `PATH` for every spawned agent (#588). On a
                // thread of its own, so it adds nothing to the window's wait:
                // unlike the executable there is no stored override for a racing
                // caller to lose, and a turn that arrives first waits on this
                // same probe rather than running a second one.
                std::thread::spawn(|| {
                    crate::claude_cli::spawn_path();
                });

                // The `/api` signing key (#405, replacing #400's per-launch
                // string), loaded **before** the listener is spawned so no
                // request can arrive while there is nothing to verify against —
                // which the guard would fail closed on, but only by luck of
                // ordering rather than by design.
                //
                // Create-if-absent: the first run writes a keypair, every run
                // after it reuses the same one, and only the Security tab's
                // regenerate ever replaces it. That is what makes a token the
                // user issued survive a restart.
                //
                // **Fatal on failure, deliberately.** A corrupt or unreadable
                // private key must not fall back to generating a fresh one
                // (which would silently invalidate every issued token on a
                // transient permission problem) and must not fall back to
                // serving unauthenticated (the hole #400 closed). The data dir
                // is the same directory the database lives in, so a debug build
                // gets its own keypair for free and a development launch can
                // never mint a token the release install would honour.
                let data_dir = crate::paths::data_dir()
                    .ok_or_else(|| "no home directory to resolve the data dir".to_string())?;
                let keypair = crate::native::security::keys::load_or_create(&data_dir)
                    .map_err(|e| format!("loading the api signing key: {e}"))?;
                crate::native::security::keys::install(keypair);

                // Which tokens have been revoked, read once into memory because
                // the guard is on the request path and cannot await a query.
                // See `native::security::tokens` for why that set is
                // authoritative rather than a cache.
                {
                    let conn = crate::native::db::open_read_only(&db)
                        .map_err(|e| format!("opening database: {e}"))?;
                    crate::native::security::tokens::load_revoked(&conn)
                        .map_err(|e| format!("loading revoked api tokens: {e}"))?;
                }

                #[cfg(debug_assertions)]
                match crate::native::security::mint_session_token() {
                    Ok(token) => write_dev_token_file(&token),
                    Err(e) => log::warn!("dev api token: {e}"),
                }

                #[cfg(debug_assertions)]
                let proxy_port = DEV_PROXY_PORT;
                #[cfg(not(debug_assertions))]
                let proxy_port = 0; // let the OS choose

                let proxy = proxy::serve(proxy_port)
                    .await
                    .map_err(|e| format!("starting api server: {e}"))?;
                write_api_port_file(proxy);

                handle.manage(AppPorts { proxy });

                // The scan (#289): replaces the `sessionCache.StartBackgroundScan()`
                // the Go server used to run on boot, and like it, it does not
                // block startup — the window opens while the corpus is still
                // being read, and the sessions list reports progress from
                // `GET /api/claude-sessions/status`.
                {
                    // The integration MCP servers (#311): replaces the
                    // `reg.Start(ctx)` that `buildIntegrationRegistry` used to
                    // run at boot. Spawned rather than awaited — a GitHub row
                    // binds a loopback listener and the window should not wait
                    // on it — and a failure to read the list is logged, since
                    // there is nothing better to do with it here.
                    let integrations_db = db.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) =
                            crate::native::integrations::registry::start_all(&integrations_db).await
                        {
                            log::warn!("some integrations failed to start: {e}");
                        }
                    });

                    // The LLM gateway (#424). Spawned beside the integration
                    // servers and for the same reasons — it binds a listener,
                    // and the window must not wait on it.
                    //
                    // **The placement is load-bearing, not incidental.** This
                    // must stay below `keys::install` and
                    // `tokens::load_revoked` above: the gateway's auth
                    // middleware reads both process-wide statics per request,
                    // and a listener bound before the revoked set is loaded
                    // would *accept a revoked token* for the length of that
                    // window. `gateway::registry::start_if_enabled`'s doc
                    // carries the argument, and
                    // `a_gateway_start_requires_an_installed_keypair` in
                    // `tests/gateway_engine.rs` is what fails if this call ever
                    // moves above them.
                    //
                    // It reads one row and returns when the gateway is
                    // disabled, which is the default — so an install that never
                    // configures one pays a single `SELECT` at boot.
                    let gateway_db = db.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) =
                            crate::gateway::registry::start_if_enabled(&gateway_db).await
                        {
                            log::warn!("the llm gateway failed to start: {e}");
                        }
                    });

                    // The usage log's retention sweep (#428). The gate on the
                    // write path prunes at most once a day, which is enough for
                    // an app that is *running* — but a desktop app that is open
                    // for ten minutes a week would only ever prune if a gateway
                    // request happened to land more than a day after the last
                    // one, so the horizon would quietly stop being enforced.
                    // Both callers claim the same daily slot, so a launch
                    // immediately followed by traffic prunes once, not twice.
                    //
                    // Spawned, never awaited, and it logs its own failure: a
                    // retention sweep must not be able to delay a window, and it
                    // is not a reason to fail a launch.
                    let prune_db = db.clone();
                    tauri::async_runtime::spawn(async move {
                        crate::gateway::usage::prune_at_startup(prune_db).await;
                    });

                    // The task scheduler (#275): replaces the
                    // `initTaskScheduler` the Go server used to run at boot.
                    // Unlike the two above it is not spawned — `start` only
                    // lists the active tasks and installs a timer per row, and
                    // the timers are themselves tasks — but like them a failure
                    // to read the list is logged rather than fatal.
                    crate::native::schedule::runtime::start(db.clone());

                    // The insight worker (#408): `insight_worker.go`, which was
                    // the one part of the insights pipeline never ported, so
                    // nothing had ever written a `session_insights` row in this
                    // build. `start` only spawns a thread; the sweep it runs
                    // first is what populates a fresh install, and it is
                    // deliberately started **before** the scan so the boot
                    // scan's announcements have somewhere to land.
                    crate::native::insights::worker::start(db.clone());

                    // The Credentials Checker's worker (#603), on the same
                    // terms — but only when the user has switched it on: off
                    // means no thread and nothing read. The settings `PUT`
                    // syncs it again after every save.
                    crate::native::security_scan::worker::sync(db.clone());

                    crate::native::scan::ensure_scan(db);
                }

                // Release builds load the UI from the proxy, which makes the
                // page same-origin with the API. Debug builds load Vite, which
                // proxies /api to the same place.
                //
                // **This navigation is why `capabilities/default.json` carries a
                // `remote` block**, and the coupling is invisible from either
                // file. Tauri's ACL asks `Webview::is_local_url` which side of
                // the local/remote split a request came from, and that compares
                // the page's URL against `tauri://localhost` (release) or the
                // configured `devUrl` (debug) — so a release window pointed at
                // `http://127.0.0.1:<port>` is **remote**, while the identical
                // dev window on `http://localhost:1420` is local. A capability
                // with no `remote.urls` is local-only, so every plugin and
                // `core:` command was denied in release builds and allowed in
                // dev: no window dragging (which on macOS is the *only* way to
                // move the window, since `titleBarStyle: Overlay` leaves no OS
                // titlebar to grab), no folder picker, no external links, no
                // updater, no theme sync and no macOS menu events.
                //
                // **The app's own commands are checked exactly the same way**,
                // and believing otherwise is what shipped #401. `on_message`
                // gates app and plugin commands on one condition — see
                // `build.rs`'s `app_manifest` for the excerpt — so a remote
                // origin needs `AppManifest::commands` to generate an
                // `allow-<kebab>` permission and this capability to grant it.
                // Without that, `read_log` answered `Command read_log not
                // allowed by ACL` and `host_info` failed silently, which is why
                // #395 could fix the plugin half and still leave the app
                // looking healthy.
                #[cfg(not(debug_assertions))]
                if let Some(window) = handle.get_webview_window("main") {
                    let url = format!("http://127.0.0.1:{proxy}");
                    let parsed = url
                        .parse()
                        .map_err(|e| format!("invalid proxy url {url}: {e}"))?;
                    window
                        .navigate(parsed)
                        .map_err(|e| format!("navigating to {url}: {e}"))?;
                }

                Ok::<(), String>(())
            })?;

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();

                #[cfg(target_os = "macos")]
                if let Ok(ptr) = window.ns_window() {
                    // SAFETY: a live window's NSWindow pointer, on the main
                    // thread (setup runs inside the event loop).
                    unsafe { macos_window::position_traffic_lights(ptr) };
                }
            }

            Ok(())
        });

    #[cfg(target_os = "macos")]
    let builder = builder
        .on_menu_event(menu::on_event)
        // AppKit re-lays-out the titlebar (and resets the button positions)
        // on resize, fullscreen transitions, theme changes and focus — the
        // same class of resets tauri-plugin-decorum re-applies on.
        .on_window_event(|window, event| {
            if matches!(
                event,
                tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::ThemeChanged(_)
                    | tauri::WindowEvent::Focused(_)
            ) {
                if let Ok(ptr) = window.ns_window() {
                    // SAFETY: a live window's NSWindow pointer, on the main
                    // thread (window events dispatch from the event loop).
                    unsafe { macos_window::position_traffic_lights(ptr) };
                }
            }
        });

    builder
        .build(tauri::generate_context!())
        .expect("error while building Agento")
        .run(|app, event| match event {
            // The quit a user asks for: the window's close, ⌘Q, the menu's Quit.
            // Deferred, not refused — the hook stops every in-flight run and
            // then exits itself, with the same code.
            tauri::RunEvent::ExitRequested { code, api, .. }
                if code != Some(tauri::RESTART_EXIT_CODE)
                    && !EXIT.runs_stopped.load(Ordering::SeqCst) =>
            {
                api.prevent_exit();
                if EXIT.stopping.swap(true, Ordering::SeqCst) {
                    return; // a second ⌘Q while the first is still stopping
                }
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    stop_in_flight_runs().await;
                    EXIT.runs_stopped.store(true, Ordering::SeqCst);
                    app.exit(code.unwrap_or(0));
                });
            }
            // Every path out ends here, including the ones the hook above cannot
            // defer: a restart (`prevent_exit` is ignored for one — it is the
            // updater's), and a quit that skips `ExitRequested`. The stop runs
            // on the async runtime and this thread waits on a channel, bounded
            // — never `block_on`, which panics if this thread is ever inside an
            // async context, and a panic here would take the updater's relaunch
            // down with it.
            tauri::RunEvent::Exit if !EXIT.runs_stopped.swap(true, Ordering::SeqCst) => {
                let (done, stopped) = std::sync::mpsc::channel();
                tauri::async_runtime::spawn(async move {
                    stop_in_flight_runs().await;
                    let _ = done.send(());
                });
                let _ = stopped.recv_timeout(exit_bound());
            }
            _ => {}
        });
}

/// Where the app-exit hook (#595) has got to. `stopping` makes a repeated quit
/// wait on the first; `runs_stopped` lets the exit the hook itself requests
/// through, and keeps [`tauri::RunEvent::Exit`] from stopping them twice.
struct ExitState {
    stopping: AtomicBool,
    runs_stopped: AtomicBool,
}

static EXIT: ExitState = ExitState {
    stopping: AtomicBool::new(false),
    runs_stopped: AtomicBool::new(false),
};

/// How long the exit hook waits, after the processes are gone, for the
/// scheduler to finish writing their `job_history` rows. A row still `running`
/// when it runs out is left for the startup reaper (#596).
const EXIT_ROW_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The most [`stop_in_flight_runs`] may take: one second over its two waits,
/// so the bound is the backstop and not the thing that ends an ordinary slow
/// exit.
fn exit_bound() -> std::time::Duration {
    crate::claude::process::SIGKILL_GRACE + EXIT_ROW_GRACE + std::time::Duration::from_secs(1)
}

/// Stops every in-flight agent run before Agento exits (#595).
///
/// A GUI quit runs no destructors, so without this each CLI a run started —
/// scheduled, manual, trigger or chat — outlives the app with nobody reading
/// it: the orphan behind #593. Its process group gets SIGTERM, then SIGKILL
/// after the same grace a turn's own shutdown allows
/// (`claude::process::terminate_all_runs`); the executor, seeing the run fail
/// while the app is quitting, marks its row `failed` with
/// `terminated: app quit`, and this waits a little for that write.
///
/// **Bounded as a whole**, so a child that will not die, or a row write stuck
/// behind a lock, delays quitting by seconds and never wedges it.
async fn stop_in_flight_runs() {
    let bound = exit_bound();
    let stop = async {
        let done = crate::claude::process::terminate_all_runs().await;
        if done.signalled > 0 {
            log::info!(
                "app exit: stopped in-flight agent runs signalled={} killed={}",
                done.signalled,
                done.killed
            );
        }
        let Some(scheduler) = crate::native::schedule::runtime::running() else {
            return;
        };
        let rows_deadline = tokio::time::Instant::now() + EXIT_ROW_GRACE;
        while scheduler.has_runs_in_flight() && tokio::time::Instant::now() < rows_deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if scheduler.has_runs_in_flight() {
            log::warn!(
                "app exit: a scheduled run's row is still being written; the startup reaper will finish it"
            );
        }
    };
    if tokio::time::timeout(bound, stop).await.is_err() {
        log::warn!(
            "app exit: stopping in-flight agent runs took longer than {bound:?}; exiting anyway"
        );
    }
}

/// The three places an app command has to be named, and the assertion that they
/// have not drifted apart.
///
/// A command missing from any one of them is refused at runtime with
/// `Command <name> not allowed by ACL`, and **nothing at build time says so** —
/// which is the whole of #401. Before the app manifest existed the drift was
/// also invisible in dev, because a `devUrl` origin is local and the ACL was
/// only consulted for plugin commands; it is enforced in both now, so this test
/// is a second net rather than the only one. It is still worth having: it names
/// the missing entry and the file it belongs in, where the runtime failure is a
/// dead pane in an installer somebody has to build first.
///
/// Source text rather than values, because `generate_handler!` takes literal
/// idents — it cannot read a const, so there is no shared list to compare
/// against and the macro invocation itself is the only honest source of truth.
#[cfg(test)]
mod acl_manifest_tests {
    use std::collections::BTreeSet;

    const LIB_RS: &str = include_str!("lib.rs");
    const BUILD_RS: &str = include_str!("../build.rs");
    const CAPABILITY: &str = include_str!("../capabilities/default.json");

    /// The contents of the first `[…]` that follows `marker`, split on commas.
    ///
    /// Both lists are flat and hold no brackets or strings of their own, so the
    /// first `]` is the closing one and no bracket matching is needed.
    ///
    /// **`LIB_RS` contains this module, so it holds the `generate_handler!`
    /// marker twice** — once as the real invocation and once as the argument
    /// literal below. The real one is earlier in the file, so `split_once` finds
    /// it. That ordering is not something to rely on silently: if a future edit
    /// ever put a mention ahead of the macro, the parse would run on the wrong
    /// text and the assertions below would fail loudly with a garbled left-hand
    /// set rather than passing on a stale one.
    fn items_after(source: &str, marker: &str) -> Vec<String> {
        let rest = source
            .split_once(marker)
            .unwrap_or_else(|| panic!("{marker} not found"))
            .1;
        let list = rest
            .split_once(']')
            .unwrap_or_else(|| panic!("unterminated list after {marker}"))
            .0;
        list.split(',')
            .map(|item| item.trim().trim_matches('"'))
            .filter(|item| !item.is_empty())
            // `logs::read_log` and `host_info` both name one command.
            .map(|item| item.rsplit("::").next().unwrap_or(item).to_string())
            .collect()
    }

    fn registered_commands() -> BTreeSet<String> {
        items_after(LIB_RS, "tauri::generate_handler![")
            .into_iter()
            .collect()
    }

    fn manifest_commands() -> BTreeSet<String> {
        items_after(BUILD_RS, "const APP_COMMANDS: &[&str] = &[")
            .into_iter()
            .collect()
    }

    /// The capability's app-scoped grants — the ones with no `plugin:`/`core:`
    /// prefix, which is how `tauri-build` spells a permission it resolved under
    /// `APP_ACL_KEY`.
    fn granted_commands() -> BTreeSet<String> {
        let capability: serde_json::Value =
            serde_json::from_str(CAPABILITY).expect("capabilities/default.json is not valid JSON");
        capability["permissions"]
            .as_array()
            .expect("permissions is not an array")
            .iter()
            .filter_map(|permission| permission.as_str())
            .filter(|permission| !permission.contains(':'))
            .map(|permission| {
                let command = permission
                    .strip_prefix("allow-")
                    .unwrap_or_else(|| panic!("unexpected app permission {permission:?}"));
                // `autogenerate_command_permissions` slugifies `_` to `-`.
                command.replace('-', "_")
            })
            .collect()
    }

    #[test]
    fn app_commands_capability_and_handler_agree() {
        let registered = registered_commands();
        assert!(
            !registered.is_empty(),
            "no commands parsed out of generate_handler! — the parser has drifted from the source"
        );
        assert_eq!(
            registered,
            manifest_commands(),
            "generate_handler! in src/lib.rs and APP_COMMANDS in build.rs disagree: \
             a command with no generated permission can never be granted"
        );
        assert_eq!(
            registered,
            granted_commands(),
            "generate_handler! in src/lib.rs and the app permissions in \
             capabilities/default.json disagree: an ungranted command is refused \
             with `Command <name> not allowed by ACL` in every release build"
        );
    }
}

#[cfg(all(test, debug_assertions))]
mod port_file_tests {
    use super::*;

    /// The port file holds the port and nothing else, and a second launch
    /// replaces the first one's port (#697).
    #[test]
    fn the_api_port_file_holds_only_this_launchs_port() {
        let _lock = crate::paths::tests::env_lock();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = crate::paths::tests::EnvVar::set("HOME", home.path());

        write_api_port_file(41234);
        write_api_port_file(8991);

        let path = api_port_path(&crate::paths::data_dir().expect("data dir"));
        assert_eq!(std::fs::read_to_string(&path).expect("port file"), "8991");
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    /// The dev hatch is only worth having if it is actually written, actually
    /// holds the live token, and is actually unreadable by other accounts.
    ///
    /// This is a unit test rather than a manual `npm run app` check on purpose:
    /// the mode is the part that fails silently. A default umask would leave the
    /// file world-readable, handing this launch's token to precisely the other
    /// local account #400 exists to keep out — and nothing about the app's
    /// behaviour would look different.
    #[test]
    fn the_dev_token_file_is_written_private_to_this_user() {
        let _lock = crate::paths::tests::env_lock();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = crate::paths::tests::EnvVar::set("HOME", home.path());

        write_dev_token_file("a-token");

        let path = crate::paths::data_dir()
            .expect("data dir")
            .join("api-token");
        assert_eq!(
            std::fs::read_to_string(&path).expect("token file"),
            "a-token"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "the token must not be group/world readable"
            );
        }
    }

    /// Every launch mints a new token, so the file is a cache of a live value
    /// and must be replaced rather than appended to or left stale.
    #[test]
    fn a_second_launch_overwrites_the_previous_launchs_token() {
        let _lock = crate::paths::tests::env_lock();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = crate::paths::tests::EnvVar::set("HOME", home.path());

        write_dev_token_file("first-launch");
        write_dev_token_file("second-launch");

        let path = crate::paths::data_dir()
            .expect("data dir")
            .join("api-token");
        assert_eq!(
            std::fs::read_to_string(&path).expect("token file"),
            "second-launch"
        );
    }
}
