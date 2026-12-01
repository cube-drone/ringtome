//! Horse Drawing Tycoon 2 for the desktop - and, since 2026-10-08, for Android: one window, one
//! process, the Ringtome node inside it. A library, because that is how Tauri builds a phone app;
//! the desktop's `main.rs` only calls [`run`].
//!
//! DESKTOP.md's architecture in three steps, and this file is all three: build the node, serve it
//! on a loopback listener on the runtime the shell is already using, open the window at its URL.
//! There is no child process here - no sidecar to orphan, no readiness poll, no second executable
//! to ship or to notarize - because the node is a library (Stage 1) and this links it.
//!
//! What this file must never become is a second composition root. It decides three things that
//! belong to an embedder - where the data lives, which port to ask for, and that the window exists;
//! then it calls `ringtome_node::bind`. Everything else about what a node IS stays in the
//! library, where `just ci` tests it.
//!
//! The environment is left to `RINGTOME_ENVIRONMENT`, which means a plain `just desktop` runs
//! the node in dev mode and serves the UI from disk - edit `node/js`, hit reload, see it -
//! while a packaged build says `prod` and eats the bundle baked into the binary. The tray, the
//! hide-not-close window and start-at-login (Stage 5) are `tray.rs`; updates (Stage 6) are
//! `update.rs`: fetched in the background, installed when nobody is looking.

// The desktop's own furniture - notifications, the shell's requests (a save dialog, a folder
// revealed), the tray and start-at-login, the self-updater - and none of it on a phone, where the
// platform owns every one of those (Android: plans/MOBILE.md). `desktop` and `mobile` are the cfgs
// tauri-build sets.
#[cfg(desktop)]
mod alerts;
#[cfg(target_os = "android")]
mod android_tls;
mod links;
mod port;
#[cfg(desktop)]
mod requests;
#[cfg(desktop)]
mod tray;
#[cfg(target_os = "macos")]
mod cursor_probe;
#[cfg(target_os = "macos")]
mod page_cursor;

/// The page's halves of the Mac's cursor (page_cursor.rs) and of its probe (cursor_probe.rs,
/// with RINGTOME_CURSOR_PROBE set); nothing anywhere else.
fn mac_cursor_scripts() -> String {
    #[cfg(target_os = "macos")]
    return format!("{}\n{}", page_cursor::page_script(), cursor_probe::page_script());
    #[cfg(not(target_os = "macos"))]
    return String::new();
}
#[cfg(desktop)]
mod update;

#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;
use std::path::{Path, PathBuf};

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

/// The app: `main.rs` calls this on a desktop, and Android's activity calls it through the mobile
/// entry point, which is why it is a library at all (Tauri builds a phone app from a `cdylib`).
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // A phone's comings and goings, told to its node (node/src/wake.rs): iOS may take back the
    // node's sockets while the app is suspended, and on its return the node tests its listener
    // and tells iroh the network may have changed. Tauri's `Suspended` is iOS's "will resign
    // active" (Android's onPause) and `Resumed` its "will enter foreground" (onResume) - so a
    // glance at Control Center is a suspension with no return, which is harmless: suspending
    // only says so. Before the node is up there is nothing to tell.
    #[cfg(mobile)]
    let builder = builder.on_window_event(|_window, event| match event {
        tauri::WindowEvent::Suspended => {
            if let Some(waking) = WAKING.get() {
                waking.suspended();
            }
        }
        tauri::WindowEvent::Resumed => {
            if let Some(waking) = WAKING.get().cloned() {
                tauri::async_runtime::spawn(async move { waking.resumed().await });
            }
        }
        _ => {}
    });
    // A store build has no updater at all (update.rs): the store updates the app.
    #[cfg(desktop)]
    let builder = if update::store_updates() {
        builder
    } else {
        builder.plugin(tauri_plugin_updater::Builder::new().build())
    };
    #[cfg(desktop)]
    let builder = builder
        // First, so a second launch is answered before anything else is built.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_window(app);
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![tray::HIDDEN_ARG]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            // Close hides (DESKTOP.md, Stage 5): the node is the point, and it runs on. Unless
            // there is no tray to come back through, in which case close means quit - and the
            // exit hook below still installs a pending update on the way out.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                if tray::present(app) {
                    api.prevent_close();
                    tray::hide_window(app);
                } else {
                    app.exit(0);
                }
            }
        });
    // The page names its cursor and the Mac app puts it up (page_cursor.rs).
    #[cfg(target_os = "macos")]
    let builder = builder.invoke_handler(tauri::generate_handler![page_cursor::page_cursor]);
    builder
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = data_directory(app.handle())?;
            // The key for this launch (DESKTOP.md, Stage 3), minted here and never written
            // down, and handed to the window by an initialization script - which runs before any
            // page script, so the client finds it already there. Since 2026-09-28 it signs
            // nobody in (the window has the ordinary sign-in, like any browser): it only names
            // the window, so the node knows whose alerts to show and that a request to open the
            // system browser came from here. NOT the query string all the same: a URL lands in
            // history, in a log, in a screenshot.
            let token = ringtome_node::auth::mint_launch_token();
            // A node that won't start says why, in a dialog, and the app goes (2026-10-22: 0.5.2
            // opening data a newer build had migrated returned the error from here, Tauri took a
            // failed setup for a panic, and macOS showed a crash report with no reason in it).
            #[cfg(desktop)]
            let (url, attention, requests) = match start_node(&data_dir, token.clone()) {
                Ok(up) => up,
                Err(e) => {
                    tracing::error!(error = format!("{e:#}"), "the node could not start");
                    let handle = app.handle().clone();
                    app.dialog()
                        .message(why_it_wont_start(&e))
                        .title("Horse Drawing Tycoon 2 can't start")
                        .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                        .show(move |_| handle.exit(1));
                    return Ok(());
                }
            };
            // A phone's node boots AFTER its window, off the main thread (below, once the window
            // is built): iOS kills an app whose main thread shows nothing for too long, and the
            // boot - databases, migrations, iroh - is seconds on a phone. A desktop keeps its
            // order, with its dialog for a node that won't start.
            // A phone has no tray, no login items and no hidden launch: the app is its window.
            #[cfg(desktop)]
            let hidden = tray::launched_hidden();
            #[cfg(mobile)]
            let hidden = false;
            // Links that leave the app go to the system browser (links.rs): judged against the
            // node's own origin, for navigations and for new-window requests alike.
            // The node's origin is known here on a desktop; on a phone it is filled in once the
            // node is up, and until then the window is on the shell's starting page (desktop/dist).
            let origin = std::sync::Arc::new(std::sync::OnceLock::<tauri::Url>::new());
            #[cfg(desktop)]
            let first = {
                let node: tauri::Url = url.parse()?;
                let _ = origin.set(node.clone());
                WebviewUrl::External(node)
            };
            #[cfg(mobile)]
            let first = WebviewUrl::App("index.html".into());
            // The node's page, and only it, may name its cursor to the Mac app (page_cursor.rs).
            #[cfg(target_os = "macos")]
            if let Some(node) = origin.get() {
                page_cursor::grant(app, node)?;
            }
            let (nav_app, nav_origin) = (app.handle().clone(), origin.clone());
            let (win_app, win_origin) = (app.handle().clone(), origin.clone());
            let window = WebviewWindowBuilder::new(app, "main", first)
                .on_navigation(move |target| links::navigation(&nav_app, nav_origin.get(), target))
                .on_new_window(move |target, _features| {
                    links::new_window(&win_app, win_origin.get(), target);
                    tauri::webview::NewWindowResponse::Deny
                })
                .title("Horse Drawing Tycoon 2")
                // The page's own drag and drop (Curtis, 2026-10-22: tree drags "simply not
                // working" in the Mac build): Tauri's handler, there to turn files dragged in from
                // the Finder into window events nobody here listens for, answers EVERY drag over
                // the web view itself (tauri-runtime-wry returns `true`, and wry's macOS
                // `draggingUpdated`/`performDragOperation` then never reach WebKit) - so no
                // `dragover`, no `drop`: no tree reorganizing, no note dragged into the editor as
                // a link, no file dropped on a page. The page handles files itself, as a browser.
                .disable_drag_drop_handler()
                // The page stays awake while its window is out of sight (Curtis, 2026-11-21: the
                // Mac window "just goes blank - all black" after a while away, and takes 400ms to
                // a second to draw again): WebKit's default suspends a hidden view after about
                // five minutes, and a suspended page keeps no picture of itself. The node runs in
                // this process regardless, and the page's pollers already rest while it is hidden
                // (`whileVisible`), so staying awake costs little. macOS 14 and later; ignored
                // before that, and on Windows and Linux.
                .background_throttling(tauri::utils::config::BackgroundThrottlingPolicy::Disabled);
            // A size is a desktop window's. A phone's window is its screen, and iOS took the
            // number at its word (2026-11-22, the first simulator screenshots): a web view 1280
            // points wide on a screen of 402, the sign-in page laid out for a desktop and its left
            // third showing. Android ignores it.
            #[cfg(desktop)]
            let window = window.inner_size(1280.0, 860.0);
            let _window = window
                .visible(!hidden)
                .initialization_script(format!(
                    "window.__ringtome_launch_token = {}; window.__ringtome_platform = {};\n{}\n{}\n{}",
                    serde_json::to_string(&token).expect("a hex string is JSON"),
                    serde_json::to_string(std::env::consts::OS).expect("an OS name is JSON"),
                    links::BLANK_CLICKS,
                    test_sign_in(),
                    mac_cursor_scripts(),
                ))
                .build()?;
            // The cursor (Curtis, 2026-11-25: in the Mac app the pixel cursors "stick"). The first
            // theory was tao's cursor rect fighting WebKit's, so cursor rects are off for this
            // window - harmless, but it was not the cause: wry makes its own view the window's
            // content, and tao's isn't in it. The probe (cursor_probe.rs, 2026-11-30) found
            // WebKit failing to put up the pixel cursors the page asked for, so the app puts up
            // the page's cursor itself (page_cursor.rs).
            #[cfg(target_os = "macos")]
            if let Ok(ns_window) = _window.ns_window() {
                // SAFETY: `ns_window` is this live window's NSWindow, and `setup` runs on the
                // main thread, where AppKit wants it called.
                let ns_window = unsafe { &*(ns_window as *const objc2_app_kit::NSWindow) };
                ns_window.disableCursorRects();
                // The cursor proper is the page's, put up by the app (page_cursor.rs); the probe,
                // installed after, wraps it to log what is put up.
                page_cursor::install();
                cursor_probe::start(app.handle().clone(), ns_window as *const _ as usize);
            }
            // The phone's boot (above): on a thread of its own while the main thread draws the
            // starting page, which then becomes the node's page - or, if the node won't start,
            // says why (the page reads it from its fragment). The node may already be up:
            // hrseAmp's media service boots it when the car or a headphone button wakes the app
            // with no window (plans/AUDIO.md, section 10's cold start) - one node per process,
            // whichever came first.
            #[cfg(mobile)]
            {
                let (window, data_dir, token) = (_window.clone(), data_dir.clone(), token.clone());
                std::thread::Builder::new().name("node boot".into()).spawn(move || {
                    let up = boot_once(&data_dir, token).and_then(|url| Ok(url.parse::<tauri::Url>()?));
                    let page = match up {
                        Ok(node) => {
                            let _ = origin.set(node.clone());
                            node
                        }
                        Err(e) => {
                            tracing::error!(error = format!("{e:#}"), "the node could not start");
                            let mut page = starting_page();
                            page.set_fragment(Some(&why_it_wont_start(&e)));
                            page
                        }
                    };
                    if let Err(e) = window.navigate(page) {
                        tracing::error!(error = %e, "could not leave the starting page");
                    }
                })?;
            }
            #[cfg(desktop)]
            {
                update::start(app.handle().clone());
                tray::build(app.handle(), &data_dir, &url);
                alerts::start(app.handle().clone(), attention);
                requests::start(app.handle().clone(), requests, url.clone());
                // A hidden launch with nothing to come back through would be a node nobody can
                // reach; without a tray, the window shows regardless.
                if hidden && tray::present(app.handle()) {
                    tray::hide_window(app.handle());
                } else if hidden {
                    tray::show_window(app.handle());
                }
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("building the Horse Drawing Tycoon 2 desktop shell")
        .run(|_app, _event| {
            // The update-on-quit half of Stage 6: a downloaded update installs as the app goes,
            // so the next launch is the new version and this one never restarted under anybody.
            #[cfg(desktop)]
            if let tauri::RunEvent::Exit = _event {
                update::install_pending(_app);
            }
            // The dock icon clicked (macOS activates the app, and this is how Tauri says so): a
            // hidden window comes back. A notification's own click is followed in alerts.rs.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                tray::show_window(_app);
            }
        });
}

/// Where this app keeps its node: the platform's own application-data directory, named by the
/// bundle identifier - `~/Library/Application Support/net.lassam.ringtome` and its friends.
///
/// Deliberately NOT the node's own `./data` default, which is relative to the working directory:
/// an app launched from the dock has no working directory worth the name, and an operator running
/// the `ringtome` binary must never find that a desktop build moved their data. `RINGTOME_DATA_DIRECTORY`
/// still wins when it is set, because that is how a developer points this at a scratch node.
fn data_directory(app: &tauri::AppHandle) -> anyhow::Result<PathBuf> {
    if let Ok(said) = std::env::var("RINGTOME_DATA_DIRECTORY") {
        return Ok(PathBuf::from(said));
    }
    Ok(app.path().app_data_dir()?)
}

/// The phone's node, booted once per process (plans/AUDIO.md, section 10): by the window's `setup`,
/// or - with no window at all - by hrseAmp's media service, when the car or a headphone button wakes
/// the app ([`Java_net_lassam_ringtome_NodeBoot_boot`]). Whichever comes second finds it up and
/// shares it. Its URL is said in the process's environment too (`RINGTOME_NODE_URL`), for the
/// service to point the car's saved songs at, should the port have moved.
/// The shell's starting page (desktop/dist/index.html) where Tauri serves it - which is the
/// address a phone's window opened on, and where a failed boot sends it back to say why.
#[cfg(mobile)]
fn starting_page() -> tauri::Url {
    let at = if cfg!(target_os = "android") {
        "http://tauri.localhost/index.html"
    } else {
        "tauri://localhost/index.html"
    };
    at.parse().expect("a fixed URL parses")
}

#[cfg(mobile)]
static BOOTED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The phone's node's lifecycle handle (node/src/wake.rs), set once it is up - by whichever boot
/// came first - and told of suspension and return by the window's events (`run`).
#[cfg(mobile)]
static WAKING: std::sync::OnceLock<ringtome_node::wake::Waking> = std::sync::OnceLock::new();

#[cfg(mobile)]
fn boot_once(data_dir: &Path, token: String) -> anyhow::Result<String> {
    let mut booted = BOOTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(url) = booted.as_ref() {
        return Ok(url.clone());
    }
    // Before the node, whose first HTTPS request would otherwise panic (android_tls.rs). Said once
    // the node's logging is up, below - a failure here is a phone that can sync with peers and reach
    // no web server, not one that can't start.
    #[cfg(target_os = "android")]
    let tls = android_tls::init();
    let (url, _attention, _requests) = start_node(data_dir, token)?;
    #[cfg(target_os = "android")]
    if let Err(e) = tls {
        tracing::error!(error = %e, "could not initialize Android certificate checks: HTTPS will fail");
    }
    std::env::set_var("RINGTOME_NODE_URL", &url);
    *booted = Some(url.clone());
    Ok(url)
}

/// The cold start's door (plans/AUDIO.md, section 10): hrseAmp's media service (PlayerService.kt,
/// through NodeBoot.kt) calls this when it wakes with no window, to have a node to play from. The
/// data directory comes the way the window's does - `RINGTOME_DATA_DIRECTORY`, which NodeBoot sets
/// to the app's own before calling - so both find the same node, the same port and the same
/// sign-ins. Nothing but pointers crosses here, and a byte back: true when the node is up.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_net_lassam_ringtome_NodeBoot_boot(
    _env: *mut std::ffi::c_void,
    _this: *mut std::ffi::c_void,
) -> u8 {
    let Ok(dir) = std::env::var("RINGTOME_DATA_DIRECTORY") else {
        return 0;
    };
    match boot_once(Path::new(&dir), ringtome_node::auth::mint_launch_token()) {
        Ok(_) => 1,
        Err(e) => {
            // Logging may not be up if the boot failed early; the error is the caller's to report.
            eprintln!("ringtome: the cold start's node did not boot: {e:#}");
            0
        }
    }
}

/// A screenshot run's sign-in (ios.yml's store screenshots, 2026-11-28): in a debug build, with
/// `RINGTOME_TEST_SIGN_IN=username:password`, the window signs itself in once per launch on the
/// node's page - the ordinary login, as the sign-in form would - then goes to
/// `RINGTOME_TEST_PAGE` (or the front page). The simulator has no keyboard for a runner to type
/// on, and the screenshots the App Store wants are of an account's app, not of its sign-in. A
/// release build never reads either variable.
fn test_sign_in() -> String {
    if !cfg!(debug_assertions) {
        return String::new();
    }
    let Some((user, pass)) = std::env::var("RINGTOME_TEST_SIGN_IN")
        .ok()
        .and_then(|v| v.split_once(':').map(|(u, p)| (u.to_string(), p.to_string())))
    else {
        return String::new();
    };
    let page = std::env::var("RINGTOME_TEST_PAGE").unwrap_or_else(|_| "/".into());
    let json = |s: &str| serde_json::to_string(s).expect("a string is JSON");
    format!(
        r#"(function () {{
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(location.origin)) return;
  var key = 'ringtome-test-sign-in', state;
  try {{ state = sessionStorage.getItem(key); }} catch (e) {{ return; }}
  if (state) return;
  sessionStorage.setItem(key, 'signing-in');
  fetch('/api/auth/login', {{
    method: 'POST',
    credentials: 'same-origin',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ username: {user}, password: {pass} }})
  }}).then(function () {{
    sessionStorage.setItem(key, 'signed-in');
    location.replace({page});
  }});
}})();"#,
        user = json(&user),
        pass = json(&pass),
        page = json(&page),
    )
}

/// Build the node, bind it, and hand back the URL the window should open - having started the
/// server on Tauri's own runtime, which is the tokio runtime this app already has - and the
/// node's two feeds to the shell, its attention (src/alerts.rs) and its requests
/// (src/requests.rs), both subscribed before `serve` consumes the binding.
///
/// The port is the remembered one (see [`port`]); if something else took it since last launch the
/// bind fails, and the answer to that is another port written down rather than a shell that will
/// not start.
fn start_node(
    data_dir: &Path,
    token: String,
) -> anyhow::Result<(
    String,
    tokio::sync::broadcast::Receiver<ringtome_node::attention::Alert>,
    tokio::sync::broadcast::Receiver<ringtome_node::shell::ShellRequest>,
)> {
    // What the node runs on, for its memory budget (plans/CACHE.md, Stage 5): a phone or a
    // computer, never the server it assumes when nobody says - unless whoever launched us did.
    if std::env::var("RINGTOME_DEVICE").is_err() {
        std::env::set_var("RINGTOME_DEVICE", if cfg!(mobile) { "phone" } else { "computer" });
    }
    let mut config = ringtome_node::config::Config::from_env();
    config.data_directory = data_dir.to_path_buf();
    // A PACKAGED app is a prod node (DESKTOP.md, Stage 4), and a `cargo run` is a dev one - which
    // is not a preference but a fact about where the UI comes from: a dev node serves the bundle
    // from `node/js/target` by absolute path, which exists on the machine that compiled it and
    // nowhere else. The build profile is the honest signal, and `RINGTOME_ENVIRONMENT` still wins
    // for anyone who wants to argue with it.
    if std::env::var("RINGTOME_ENVIRONMENT").is_err() && !cfg!(debug_assertions) {
        config.environment = ringtome_node::config::Environment::Prod;
    }
    // ...and a packaged app is on the real network. The node's own default is `off` - right for
    // an operator's binary, which is told where it lives - and the shell took it until
    // 2026-09-25, so every release before then shipped a node that published nothing and
    // resolved nobody: it could reach a friend only through an adoption code's inline address.
    // Mainline (the real DHT, and iroh's relays with it) is what "find the people you follow"
    // means for an app on somebody's laptop. A dev run keeps whatever `just desktop` gives it
    // (the dev network's local directory), and `RINGTOME_DISCOVERY` wins over both.
    if std::env::var("RINGTOME_DISCOVERY").is_err() && !cfg!(debug_assertions) {
        config.discovery = ringtome_node::net::discovery::DiscoveryMode::Mainline;
    }
    // An app, not an operator's server: what makes this node a Device (its backups shown in the
    // file manager, its files saved through the app). Since 2026-09-28 it is multi-user all the
    // same - the ordinary sign-in, and the sign-up choices a server has - and the token below
    // only names the window. Set here rather than read from the environment, because these two
    // are facts about being an app rather than an operator's choice.
    config.tenancy = ringtome_node::config::Tenancy::Single;
    config.launch_token = Some(token);
    // Loopback, always: the desktop node is this machine's, and the one place the password floor
    // relaxes is a node that faces nobody (config.rs::password_min_len).
    config.bind_address = "127.0.0.1".to_string();
    config.port = port::remembered_or_fresh(data_dir)?;
    // The shell's own target, said out loud: the library builds its default filter from its own
    // crate name, so without this the lines below are logged to nobody. It is the crate this code
    // compiles in - since the mobile split (2026-10-08) the shell's LIBRARY, Cargo.toml's [lib],
    // not the binary nor the package - rename it, rename this.
    ringtome_node::init_tracing_with(&config, &["horse_drawing_tycoon_2_lib"]);

    // One retry, and it costs one assembly rather than two: the library binds its listener
    // before it builds anything, so a taken port fails early and leaves nothing running. A taken
    // port only (2026-10-22): every failure used to be called one, a refused migration included,
    // and retried on another port to fail again.
    let bound = match bind_blocking(config.clone()) {
        Ok(bound) => bound,
        Err(first) if port_taken(&first) => {
            tracing::warn!(port = config.port, error = %first, "the remembered port is taken; picking another");
            config.port = port::pick_another(data_dir)?;
            bind_blocking(config.clone())?
        }
        Err(e) => return Err(e),
    };
    let url = format!("http://{}/", bound.addr());
    let attention = bound.attention();
    let requests = bound.shell_requests();
    #[cfg(mobile)]
    let _ = WAKING.set(bound.waking());
    tracing::info!(%url, data_dir = %data_dir.display(), "ringtome desktop: node up");
    tauri::async_runtime::spawn(async move {
        if let Err(e) = ringtome_node::serve(bound).await {
            tracing::error!(error = ?e, "the node stopped serving");
        }
    });
    Ok((url, attention, requests))
}

/// Did the node fail to start because its port is someone else's?
fn port_taken(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// What the dialog says when the node won't start: the one cause a person can act on said plainly
/// - data a newer version has opened - and anything else as the error itself, every cause of it.
///
/// A phone's starting page says the same.
fn why_it_wont_start(e: &anyhow::Error) -> String {
    let all = format!("{e:#}");
    if all.contains("newer Ringtome") {
        return "A newer version of Horse Drawing Tycoon 2 has already opened your data, and this \
                one is too old to read it. Nothing has been lost: install the newest version and \
                open it again."
            .to_string();
    }
    format!("Horse Drawing Tycoon 2 couldn't start: {all}")
}

/// The boot, awaited before the window exists - which is the whole readiness story: by the time
/// there is a URL to open, the listener is bound and the router is assembled.
fn bind_blocking(config: ringtome_node::config::Config) -> anyhow::Result<ringtome_node::Bound> {
    tauri::async_runtime::block_on(ringtome_node::bind(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a taken port is retried on another (2026-10-22: a refused migration was called one).
    #[test]
    fn only_a_taken_port_is_retried() {
        let taken = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::AddrInUse))
            .context("binding the node");
        assert!(port_taken(&taken), "found through the context");
        let migration = anyhow::anyhow!(
            "node database is at migration 107, and this build only knows up to 105; it was \
             written by a newer Ringtome - run that build (nothing here migrates down)"
        )
        .context("running node migrations");
        assert!(!port_taken(&migration));
        let refused = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(!port_taken(&refused));
    }

    /// The dialog says the one thing a person can act on plainly, and anything else as it is.
    #[test]
    fn a_newer_versions_data_is_said_plainly() {
        let migration = anyhow::anyhow!(
            "node database is at migration 107, and this build only knows up to 105; it was \
             written by a newer Ringtome - run that build (nothing here migrates down)"
        )
        .context("running node migrations");
        let said = why_it_wont_start(&migration);
        assert!(said.contains("newest version") && said.contains("Nothing has been lost"), "{said}");
        let other = anyhow::anyhow!("the disk is full").context("opening the node database");
        assert_eq!(
            why_it_wont_start(&other),
            "Horse Drawing Tycoon 2 couldn't start: opening the node database: the disk is full"
        );
    }
}
