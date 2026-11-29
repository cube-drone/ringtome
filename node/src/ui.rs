//! Serves the embedded Preact SPA and its versioned static assets.
//!
//! # Architecture (mirroring api_old)
//!
//! * **Compile-time embedding**: `include_str!` bakes the esbuild output (`js/target/js/bundle.js`
//!   and `js/target/css/bundle.css`) plus the HTML shell (`html/index.html`) into the binary.
//!   `include_bytes!` bakes the Marquee font woff2 files in too. The deployed binary is fully
//!   self-contained — no external files to ship.
//!
//! * **Dev-mode hot reload**: When the node is running in `Dev` environment, the JS, CSS, and
//!   font handlers re-read from disk on every request. Run `just ui-watch` and `just ui-csswatch`
//!   in the node directory and esbuild will rebuild on save; refresh the browser to pick it up.
//!
//! * **Versioned URLs + CDN cache-busting**: The HTML template contains `$VERSION$` placeholders
//!   that are replaced at render-time with the app version from `Cargo.toml`. Assets are served at
//!   `/static/{version}/app.js` etc. The handler only serves versions *≤ the running version*, so
//!   a CDN can never accidentally cache a future version's assets under an old URL.

use axum::{
    extract::{Path, State},
    response::{Html, IntoResponse},
};

use crate::{error::AppError, semver, AppState};

// --- HTML / JS / CSS: baked into the binary at compile time ---

const HOME_PAGE: &str = include_str!("../html/index.html");
const JS: &str = include_str!("../js/target/js/bundle.js");
const CSS: &str = include_str!("../js/target/css/bundle.css");

// Dev-mode paths, anchored to the crate root at compile time so they resolve correctly
// regardless of the process's working directory (the justfile runs cargo from the workspace
// root, not from node/).
const JS_DEV_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/js/target/js/bundle.js");
/// The tab icon and the home-screen icon, from `branding/hdt_logo_2.svg` (branding/README.md says how
/// they were made). Served from the root, where browsers and iOS look for them unasked. The SVG is
/// the tab icon wherever a browser takes one - in the logo's blue; the app repaints it in the
/// colourway's accent (colorway.js) - and the `.ico` the fallback where it doesn't.
const FAVICON: &[u8] = include_bytes!("../html/favicon.ico");
const FAVICON_SVG: &[u8] = include_bytes!("../html/favicon.svg");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../html/apple-touch-icon.png");

/// The Web Push service worker (js/sw.js): its own script, never bundled.
const SERVICE_WORKER: &str = include_str!("../js/sw.js");
const SERVICE_WORKER_DEV_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/js/sw.js");
const CSS_DEV_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/js/target/css/bundle.css");

/// The page's own AV1 player (av1play/, built to WebAssembly by `just ui-wasm`): js/av1play.js
/// fetches it only in a browser that can't play the node's videos itself - Safari on an Apple chip
/// without an AV1 decoder (2026-11-28). Versioned beside the bundle, and kept for good the same way.
const AV1PLAY: &[u8] = include_bytes!("../js/target/wasm/av1play.wasm");
const AV1PLAY_DEV_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/js/target/wasm/av1play.wasm");

// --- Marquee fonts: all 31 woff2 faces, baked into the binary ---
//
// In prod the binary is self-contained; in dev we read from the npm package on disk so that
// adding a font during development doesn't require a Rust recompile.

const FONTS_DEV_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/js/node_modules/@cube-drone/marquee-fonts/fonts");

/// (filename, embedded bytes) — the lookup table for prod-mode font serving.
pub(crate) const EMBEDDED_FONTS: &[(&str, &[u8])] = &[
    (
        "radio-canada.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/radio-canada.woff2"),
    ),
    (
        "atkinson-hyperlegible.woff2",
        include_bytes!(
            "../js/node_modules/@cube-drone/marquee-fonts/fonts/atkinson-hyperlegible.woff2"
        ),
    ),
    (
        "lexend.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/lexend.woff2"),
    ),
    (
        "zilla-slab.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/zilla-slab.woff2"),
    ),
    (
        "playfair-display.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/playfair-display.woff2"),
    ),
    (
        "cormorant.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/cormorant.woff2"),
    ),
    (
        "im-fell-english.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/im-fell-english.woff2"),
    ),
    (
        "uncial-antiqua.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/uncial-antiqua.woff2"),
    ),
    (
        "unifraktur.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/unifraktur.woff2"),
    ),
    (
        "jetbrains-mono.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/jetbrains-mono.woff2"),
    ),
    (
        "vt323.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/vt323.woff2"),
    ),
    (
        "press-start.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/press-start.woff2"),
    ),
    (
        "silkscreen.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/silkscreen.woff2"),
    ),
    (
        "major-mono.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/major-mono.woff2"),
    ),
    (
        "orbitron.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/orbitron.woff2"),
    ),
    (
        "bungee.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/bungee.woff2"),
    ),
    (
        "monoton.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/monoton.woff2"),
    ),
    (
        "creepster.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/creepster.woff2"),
    ),
    (
        "special-elite.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/special-elite.woff2"),
    ),
    (
        "fredericka.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/fredericka.woff2"),
    ),
    (
        "lobster.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/lobster.woff2"),
    ),
    (
        "pacifico.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/pacifico.woff2"),
    ),
    (
        "caveat.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/caveat.woff2"),
    ),
    (
        "comic-neue.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/comic-neue.woff2"),
    ),
    (
        "audiowide.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/audiowide.woff2"),
    ),
    (
        "kablammo.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/kablammo.woff2"),
    ),
    (
        "henny-penny.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/henny-penny.woff2"),
    ),
    ("oi.woff2", include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/oi.woff2")),
    ("rye.woff2", include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/rye.woff2")),
    (
        "bitcount.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/bitcount.woff2"),
    ),
    (
        "quicksand.woff2",
        include_bytes!("../js/node_modules/@cube-drone/marquee-fonts/fonts/quicksand.woff2"),
    ),
];

// ---- handlers ----

/// Render the SPA shell, replacing `$VERSION$` with the running app version. The same for every
/// reader, so kept as `/feed` is (`crawl::public_cache`): a CDN five minutes, a browser asking each
/// time (2026-10-18: it said nothing, so BunnyCDN kept it - and told browsers to keep it - thirty
/// days, and a release reached nobody whose shell still named the old bundle).
pub async fn homepage(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, crate::crawl::public_cache(None))],
        Html(app_page(&state, "<title>Horse Drawing Tycoon 2</title>")),
    )
}

/// The app's page with a head of the caller's choosing (PROJECT_PLAN's The node's public face, ruling 8): the title
/// and the OpenGraph meta a crawler or a link unfurler reads, with the app taking the body -
/// one rendering path for signed-in readers and strangers alike.
pub fn app_page(state: &AppState, head: &str) -> String {
    app_page_with(state, head, "")
}

/// `app_page`, with a reading copy of the page in its body (plans/CRAWLING.md): the page's content
/// as plain HTML, for a crawler and a reader without JavaScript - the app replaces it on mounting,
/// and a browser that runs scripts never shows it (the template's `html.js`).
pub fn app_page_with(state: &AppState, head: &str, body: &str) -> String {
    let version = &state.config.app_version;
    let environment = if state.config.is_dev() { "dev" } else { "prod" };
    // A dev node names the branch it was run from, which the version label shows in place of a
    // release name (js/version.js; Curtis, 2026-09-25: "0.1.7-cloth-vowel" is right for a release,
    // "main" or "feature-dinglebingle" for a local build). Read per page, so switching branches
    // shows up on the next reload without a rebuild; a prod node - every packaged app - says
    // nothing, and shows its release.
    let branch = if state.config.is_dev() {
        dev_branch()
            .map(|b| format!("\n    <meta name=\"app-branch\" content=\"{}\">", escape_attr(&b)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    // And a store build says which store (store.rs), so the app sends nobody around it.
    let branch = branch + &crate::store::meta();
    let body = if body.is_empty() {
        String::new()
    } else {
        format!("<div class=\"reading-copy\">{body}</div>")
    };
    // On a person's own domain (domainsite.rs), whose site this is: the app reads it as a reading
    // site of theirs, with its paths under them (js/domainsite.js).
    let head = match crate::domainsite::current() {
        Some(site) => {
            format!("{head}\n<meta name=\"ringtome-site\" content=\"{}\">", escape_attr(&site.seg))
        }
        None => head.to_string(),
    };
    // The server's colourway and effects, for a reader with none of their own (frontdoor.rs).
    let head = head + &crate::frontdoor::look_meta(state);
    HOME_PAGE
        .replace("$HEAD$", &head)
        .replace("$VERSION$", version)
        .replace("$BRANCH$", &branch)
        .replace("$ENVIRONMENT$", environment)
        // The upload cap (`RINGTOME_MAX_UPLOAD_BYTES`), so the page can say a file is too large
        // before sending it, rather than watch the connection drop (net.js `xhrUpload`).
        .replace("$MAX_UPLOAD$", &state.config.max_upload_bytes.to_string())
        // Last: the copy is a person's words, and words may say `$VERSION$`.
        .replace("$BODY$", &body)
}

// ---- the serving headers every answer carries (security pass, 2026-10-21) ----

/// The shell's own inline scripts (`html/index.html`'s bare `<script>` blocks - the `js` class and
/// the colourway before first paint). None of `app_page`'s substitutions fall inside one (a test
/// holds that), so their text, and so their hashes, are the template's own.
fn inline_scripts(page: &str) -> Vec<&str> {
    page.split("<script>")
        .skip(1)
        .filter_map(|rest| rest.split_once("</script>"))
        .map(|(s, _)| s)
        .collect()
}

/// The page may run its own scripts - files from this origin, and the shell's inline ones by
/// hash - and nothing else: a link or a body that slipped markup past the renderer can't run a
/// line (the control-character `javascript:` link of 2026-10-21 was that). `'self'` covers
/// `/sw.js` too. `'wasm-unsafe-eval'` lets those scripts compile WebAssembly - the page's own AV1
/// player (js/av1play.js, 2026-11-28) - and nothing more: no `eval`, no `new Function`. No plugins, no `<base>` re-pointing relative URLs, and framed only by itself.
/// Styles, pictures, media, frames (a turbolink's video) and fetches are left as they were: the
/// app shows things from anywhere, and the risk this closes is script.
static CONTENT_SECURITY_POLICY: std::sync::LazyLock<axum::http::HeaderValue> =
    std::sync::LazyLock::new(|| {
        use base64::Engine;
        use sha2::Digest;
        let hashes: String = inline_scripts(HOME_PAGE)
            .iter()
            .map(|script| {
                let digest = sha2::Sha256::digest(script.as_bytes());
                format!(" 'sha256-{}'", base64::engine::general_purpose::STANDARD.encode(digest))
            })
            .collect();
        axum::http::HeaderValue::from_str(&format!(
            "script-src 'self' 'wasm-unsafe-eval'{hashes}; object-src 'none'; base-uri 'none'; frame-ancestors 'self'"
        ))
        .expect("a policy of ASCII is a header value")
    });

/// The serving headers, on every answer that doesn't set its own (the `/id/` face sets stricter
/// ones). The policy above; and the referrer a page's links and pictures send elsewhere as this
/// origin alone, never a path - an upload link's path is its secret. That is today's browser
/// default, said aloud for the web views that predate it; no stricter, since a YouTube frame
/// won't play for a page that sends no referrer at all. No HSTS: whether a node is HTTPS-only is
/// its proxy's business (Curtis, 2026-10-21).
pub async fn security_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::header;
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY.clone());
    }
    if !headers.contains_key(header::REFERRER_POLICY) {
        headers.insert(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("strict-origin-when-cross-origin"),
        );
    }
    response
}

/// The checkout this dev node was built from - the repository above the node crate.
const REPO_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

/// The branch the checkout is on: `.git/HEAD`, read directly (no `git` process per page). A
/// worktree's `.git` is a FILE naming its real git directory, which is followed; a detached HEAD
/// names its commit, shortened. None when there is no checkout to read.
fn dev_branch() -> Option<String> {
    let dot_git = std::path::Path::new(REPO_DIR).join(".git");
    let git_dir = if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let target = pointer.trim().strip_prefix("gitdir:")?.trim().to_string();
        let target = std::path::PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            std::path::Path::new(REPO_DIR).join(target)
        }
    } else {
        dot_git
    };
    branch_from_head(&std::fs::read_to_string(git_dir.join("HEAD")).ok()?)
}

/// `HEAD`'s contents to a name: `ref: refs/heads/<branch>` is the branch, a bare hash is a
/// detached checkout and shows its first seven characters.
fn branch_from_head(head: &str) -> Option<String> {
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref:") {
        let r = r.trim();
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string())
            .filter(|b| !b.is_empty());
    }
    (head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit())).then(|| head[..7].to_string())
}

/// Enough escaping for an attribute value: a branch name is the developer's own, but `&`, `<`
/// and quotes are all legal in one.
fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Serve the JS bundle. Only versions ≤ current are served (see module doc).
pub async fn app_js(
    Path(version): Path<String>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, AppError> {
    let cache =
        bundle_cache(check_version(&version, &state.config.app_version)?, state.config.is_dev());

    if state.config.is_dev() {
        tracing::info!("dev mode: reloading JS from disk");
        let contents = std::fs::read_to_string(JS_DEV_PATH).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "failed to read JS bundle from {}: {}",
                JS_DEV_PATH,
                e
            ))
        })?;
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "application/javascript"),
                (axum::http::header::CACHE_CONTROL, cache),
            ],
            contents,
        ))
    } else {
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "application/javascript"),
                (axum::http::header::CACHE_CONTROL, cache),
            ],
            JS.to_string(),
        ))
    }
}

/// Serve the AV1 player's WebAssembly. Only versions ≤ current, as the bundle.
pub async fn av1play_wasm(
    Path(version): Path<String>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, AppError> {
    let cache =
        bundle_cache(check_version(&version, &state.config.app_version)?, state.config.is_dev());
    let contents = if state.config.is_dev() {
        std::fs::read(AV1PLAY_DEV_PATH).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "failed to read the AV1 player from {AV1PLAY_DEV_PATH}: {e}"
            ))
        })?
    } else {
        AV1PLAY.to_vec()
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/wasm"),
            (axum::http::header::CACHE_CONTROL, cache),
        ],
        contents,
    ))
}

/// Serve the service worker at `/sw.js` - the origin's root, which is what lets its scope cover
/// the whole app - unversioned and `no-cache`: the browser compares it byte for byte on every
/// navigation and installs a changed one, so a stale cached copy would pin old behaviour.
pub async fn service_worker(State(state): State<AppState>) -> Result<impl IntoResponse, AppError> {
    let contents = if state.config.is_dev() {
        std::fs::read_to_string(SERVICE_WORKER_DEV_PATH).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "failed to read the service worker from {}: {}",
                SERVICE_WORKER_DEV_PATH,
                e
            ))
        })?
    } else {
        SERVICE_WORKER.to_string()
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/javascript"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        contents,
    ))
}

/// `/favicon.ico`, `/favicon.svg` and `/apple-touch-icon.png`: embedded, unversioned, and cached for a day - an icon
/// changes about once a logo, and a day-stale tab icon costs nobody anything.
pub async fn favicon() -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/x-icon"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        FAVICON,
    )
}

pub async fn favicon_svg() -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/svg+xml"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        FAVICON_SVG,
    )
}

pub async fn apple_touch_icon() -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, "image/png"),
            (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        APPLE_TOUCH_ICON,
    )
}

/// Serve the CSS bundle. Same versioning rules as JS.
pub async fn app_css(
    Path(version): Path<String>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, AppError> {
    let cache =
        bundle_cache(check_version(&version, &state.config.app_version)?, state.config.is_dev());

    if state.config.is_dev() {
        tracing::info!("dev mode: reloading CSS from disk");
        let contents = std::fs::read_to_string(CSS_DEV_PATH).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "failed to read CSS bundle from {}: {}",
                CSS_DEV_PATH,
                e
            ))
        })?;
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "text/css"),
                (axum::http::header::CACHE_CONTROL, cache),
            ],
            contents,
        ))
    } else {
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "text/css"),
                (axum::http::header::CACHE_CONTROL, cache),
            ],
            CSS.to_string(),
        ))
    }
}

/// How a bundle may be kept (2026-10-18: they said nothing, so BunnyCDN kept them its default
/// thirty days). Its URL names a version and every release bumps it, so the running version's
/// address is that build's alone: anyone may keep it for good. An older version's URL is answered
/// with what runs now, which is not what it names, and a dev node rereads the bundle from disk at
/// every request: those are asked about each time.
fn bundle_cache(current: bool, dev: bool) -> &'static str {
    if current && !dev {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

/// Serve a Marquee font file. In prod, served from the binary's embedded data; in dev, read
/// from the npm package on disk.
pub async fn font(
    Path(filename): Path<String>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, AppError> {
    // Only serve .woff2 files — reject anything else before touching the filesystem.
    if !filename.ends_with(".woff2") {
        return Err(AppError::NotFound(crate::msg!(
            "ui.not-a-font-file-filename",
            "not a font file: {filename}",
            filename = filename
        )));
    }

    if state.config.is_dev() {
        let path = format!("{}/{}", FONTS_DEV_DIR, filename);
        let bytes = std::fs::read(&path).map_err(|e| {
            AppError::NotFound(crate::msg!(
                "ui.font-not-found-at",
                "font not found at {path}: {error}",
                path = path,
                error = e
            ))
        })?;
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "font/woff2"),
                (axum::http::header::CACHE_CONTROL, FONT_CACHE),
            ],
            bytes,
        ))
    } else {
        let bytes = EMBEDDED_FONTS
            .iter()
            .find(|(name, _)| *name == filename.as_str())
            .map(|(_, data)| *data)
            .ok_or_else(|| {
                AppError::NotFound(crate::msg!(
                    "ui.unknown-font-filename",
                    "unknown font: {filename}",
                    filename = filename
                ))
            })?;
        Ok((
            [
                (axum::http::header::CONTENT_TYPE, "font/woff2"),
                (axum::http::header::CACHE_CONTROL, FONT_CACHE),
            ],
            bytes.to_vec(),
        ))
    }
}

// --- Sounds: the app's sound effects, baked into the binary ---
//
// Each is kept twice: the Ogg Vorbis file as it came, and an MP3 made from it for the web views
// that cannot decode Ogg (Safari before 18.4, and so the desktop and iOS apps on an older system).
// `js/sound.js` asks for the Ogg and falls back. `node/sounds/README.md` says where they came from
// and how to add one.

macro_rules! sound {
    ($name:literal) => {
        ($name, include_bytes!(concat!("../sounds/", $name)) as &[u8])
    };
}

/// (filename, embedded bytes) - every sound the app can ask for.
pub(crate) const EMBEDDED_SOUNDS: &[(&str, &[u8])] = &[
    sound!("dice-throw-1.ogg"),
    sound!("dice-throw-1.mp3"),
    sound!("dice-throw-2.ogg"),
    sound!("dice-throw-2.mp3"),
    sound!("dice-throw-3.ogg"),
    sound!("dice-throw-3.mp3"),
    sound!("die-throw-1.ogg"),
    sound!("die-throw-1.mp3"),
    sound!("die-throw-2.ogg"),
    sound!("die-throw-2.mp3"),
    sound!("die-throw-3.ogg"),
    sound!("die-throw-3.mp3"),
    sound!("die-throw-4.ogg"),
    sound!("die-throw-4.mp3"),
    sound!("dice-grab-1.ogg"),
    sound!("dice-grab-1.mp3"),
    sound!("dice-grab-2.ogg"),
    sound!("dice-grab-2.mp3"),
    sound!("card-place-1.ogg"),
    sound!("card-place-1.mp3"),
    sound!("card-place-2.ogg"),
    sound!("card-place-2.mp3"),
    sound!("card-place-3.ogg"),
    sound!("card-place-3.mp3"),
    sound!("card-place-4.ogg"),
    sound!("card-place-4.mp3"),
    sound!("chips-handle-1.ogg"),
    sound!("chips-handle-1.mp3"),
    sound!("chips-handle-2.ogg"),
    sound!("chips-handle-2.mp3"),
    sound!("chips-handle-3.ogg"),
    sound!("chips-handle-3.mp3"),
    sound!("chips-handle-4.ogg"),
    sound!("chips-handle-4.mp3"),
    sound!("chips-handle-5.ogg"),
    sound!("chips-handle-5.mp3"),
    sound!("chips-handle-6.ogg"),
    sound!("chips-handle-6.mp3"),
    sound!("confirmation_001.ogg"),
    sound!("confirmation_001.mp3"),
    sound!("confirmation_002.ogg"),
    sound!("confirmation_002.mp3"),
    sound!("confirmation_003.ogg"),
    sound!("confirmation_003.mp3"),
    sound!("confirmation_004.ogg"),
    sound!("confirmation_004.mp3"),
    sound!("question_001.ogg"),
    sound!("question_001.mp3"),
    sound!("question_002.ogg"),
    sound!("question_002.mp3"),
];

/// A sound's bytes and its media type, by filename. Pure.
fn embedded_sound(filename: &str) -> Option<(&'static [u8], &'static str)> {
    let kind = match filename.rsplit_once('.')?.1 {
        "ogg" => "audio/ogg",
        "mp3" => "audio/mpeg",
        _ => return None,
    };
    EMBEDDED_SOUNDS.iter().find(|(name, _)| *name == filename).map(|(_, data)| (*data, kind))
}

/// Serve a sound effect from the binary's embedded data - in dev too: a sound is a few kilobytes
/// that changes about never, and a new one is a new line above either way. Kept a day, as a font
/// is, since its address names no version.
pub async fn sound(Path(filename): Path<String>) -> Result<impl IntoResponse, AppError> {
    let (bytes, kind) = embedded_sound(&filename).ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "ui.unknown-sound-filename",
            "unknown sound: {filename}",
            filename = filename
        ))
    })?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, kind), (axum::http::header::CACHE_CONTROL, FONT_CACHE)],
        bytes,
    ))
}

/// A font's address names no version - the face changes when the fonts package does, about never -
/// so it is kept a day, as the icons are.
const FONT_CACHE: &str = "public, max-age=86400";

/// Reject requests for versions newer than the running binary. Older-or-equal is fine: a CDN
/// might still be serving a stale HTML shell that references the old version, and that's
/// harmless. A *future* version, though, could let a malicious request poison the cache.
/// Answers whether it names the running version itself (`bundle_cache`).
fn check_version(requested: &str, current: &str) -> Result<bool, AppError> {
    let req = semver::semver_to_comparable_integer(requested).map_err(|_| {
        AppError::BadRequest(crate::msg!(
            "ui.invalid-version-requested",
            "invalid version: {requested}",
            requested = requested
        ))
    })?;
    let cur = semver::semver_to_comparable_integer(current).map_err(AppError::Internal)?;

    if req > cur {
        return Err(AppError::BadRequest(crate::msg!(
            "ui.requested-version-requested-is-newer",
            "requested version {requested} is newer than running version {current}",
            requested = requested,
            current = current
        )));
    }
    Ok(req == cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shells_scripts_are_the_ones_the_policy_allows() {
        // Two today; a third added to the template is hashed with no one remembering to.
        let scripts = inline_scripts(HOME_PAGE);
        assert_eq!(scripts.len(), 2, "the js class and the colourway");
        let policy = CONTENT_SECURITY_POLICY.to_str().unwrap();
        assert_eq!(policy.matches("'sha256-").count(), scripts.len(), "{policy}");
        // The AV1 player compiles WebAssembly; nothing else is loosened.
        assert!(policy.contains("'wasm-unsafe-eval'") && !policy.contains("'unsafe-eval'"));
        // A substitution inside one would change its text per page, and the hash would refuse
        // it: every `$NAME$` stays outside the scripts.
        for script in scripts {
            assert!(!script.contains("$HEAD$") && !script.contains("$VERSION$"), "{script}");
            assert!(!script.contains("$BRANCH$") && !script.contains("$ENVIRONMENT$"));
            assert!(!script.contains("$MAX_UPLOAD$") && !script.contains("$BODY$"));
        }
        assert!(
            HOME_PAGE.split("<script ").skip(1).all(|tag| tag.starts_with("src=")),
            "a script with attributes is a file, from this origin - not an inline one to hash"
        );
    }

    #[test]
    fn head_names_the_branch_or_the_commit() {
        assert_eq!(branch_from_head("ref: refs/heads/main\n").as_deref(), Some("main"));
        assert_eq!(
            branch_from_head("ref: refs/heads/feature/dinglebingle").as_deref(),
            Some("feature/dinglebingle"),
            "a slashed branch keeps its slashes"
        );
        assert_eq!(
            branch_from_head("03310cd4f2a1b9e8c7d6e5f4a3b2c1d0e9f8a7b6\n").as_deref(),
            Some("03310cd"),
            "a detached checkout shows its commit"
        );
        assert_eq!(branch_from_head("ref: "), None);
        assert_eq!(branch_from_head("not a head"), None);
    }

    #[test]
    fn every_sound_is_kept_as_ogg_and_as_mp3() {
        for (name, bytes) in EMBEDDED_SOUNDS {
            let (stem, _) = name.rsplit_once('.').unwrap();
            assert!(!bytes.is_empty(), "{name}");
            assert_eq!(embedded_sound(&format!("{stem}.ogg")).unwrap().1, "audio/ogg");
            assert_eq!(embedded_sound(&format!("{stem}.mp3")).unwrap().1, "audio/mpeg");
        }
        assert!(embedded_sound("dice-throw-1.wav").is_none());
        assert!(embedded_sound("../Cargo.toml").is_none());
    }

    #[test]
    fn only_the_running_versions_bundle_is_kept_for_good() {
        assert!(check_version("0.4.6", "0.4.6").unwrap(), "the running version names itself");
        assert!(!check_version("0.4.5", "0.4.6").unwrap(), "an older one is served, not named");
        assert!(check_version("0.4.7", "0.4.6").is_err(), "a newer one is refused");
        assert_eq!(bundle_cache(true, false), "public, max-age=31536000, immutable");
        assert_eq!(bundle_cache(false, false), "no-cache", "an old URL holds today's bundle");
        assert_eq!(bundle_cache(true, true), "no-cache", "dev rereads the bundle from disk");
    }

    #[test]
    fn a_branch_name_cannot_break_out_of_its_attribute() {
        assert_eq!(escape_attr(r#"a"b<c>&d"#), "a&quot;b&lt;c&gt;&amp;d");
    }
}
