//! HTTP routes for the auth substrate: register, login, logout, whoami.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};

use super::extractor::{session_cookie_name, AdminSession, NodeAdminSession, Session};
use super::{
    account_by_username, add_tag, delete_session, has_tag, is_username_taken, login, register,
    remove_tag, tags_for, TAG_NODE_ADMIN,
};
use crate::error::AppError;
use crate::request_context::RequestContext;
use crate::AppState;

/// New accounts allowed per IP per hour (when the caller's IP is visible). Deliberately low.
const REGISTER_LIMIT: u32 = 2;
/// Spare-key recovery attempts per IP per hour. Stricter than register: every attempt is a
/// guess at a 256-bit secret, so honest users need one or two and everyone else is probing.
const RECOVER_LIMIT: u32 = 5;
/// Sign-in attempts per IP per hour. Deliberately not per account as well: that limit would let
/// any stranger keep any account's sign-in shut by spending its attempts (2026-10-21).
const LOGIN_LIMIT: u32 = 20;
const HOUR_MS: i64 = 60 * 60 * 1000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/auth/register", post(register_handler))
        .route("/api/auth/login", post(login_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/whoami", get(whoami_handler))
        .route("/api/auth/keys", get(super::keys::list_handler).post(super::keys::create_handler))
        .route("/api/auth/keys/hour", axum::routing::post(super::keys::hour_handler))
        .route("/api/auth/keys/{id}", axum::routing::delete(super::keys::revoke_handler))
        .route("/api/auth/check-username", get(check_username_handler))
        .route("/api/auth/recover", post(recover_handler))
        // Developer Options' "make me a node_admin" (developer.js): development builds only.
        .route("/api/auth/dev/node-admin", post(dev_node_admin_handler))
        // Tag administration.
        .route("/api/admin/grant", post(grant_handler))
        .route("/api/admin/revoke", post(revoke_handler))
        .route("/api/admin/tags", get(tags_handler))
        // Sample gated endpoints - exist purely to test the extractors: 200 iff authorized.
        .route("/api/admin/ping", get(admin_ping))
        .route("/api/admin/node/ping", get(node_admin_ping))
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
    /// The sign-up password, when the node asks for one (registration.rs). Ignored by login.
    #[serde(default)]
    registration_password: Option<String>,
    /// That the person agreed to the terms of service, the privacy policy and the license
    /// (frontmatter.rs) - required to make an account. Ignored by login.
    #[serde(default)]
    agreed: bool,
    /// The year the person was born, which a store build asks (store.rs, `admit_age`). Looked at
    /// and dropped: nothing keeps it. Ignored by login, and by a build that is not for a store.
    #[serde(default)]
    birth_year: Option<i32>,
}

#[derive(Serialize)]
struct AccountInfo {
    id: String,
    username: String,
    /// The account's tags - `node_admin`, `admin` - so the person can know what they hold
    /// here (Curtis, 2026-09-16: an administrator had no way to know they were one).
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct UsernameQuery {
    username: String,
}

#[derive(Serialize)]
struct UsernameAvailability {
    available: bool,
}

/// Build the session cookie. HttpOnly and SameSite=Lax; Secure when the visitor came over HTTPS
/// (`request_context::arrived_over_https`, a proxy's say-so), and only then, so a node on plain
/// HTTP - localhost, a LAN name - still keeps its sign-ins. Path=/ so it covers the whole API.
///
/// It lives as long as the session it carries (Curtis, 2026-10-01: "every time the desktop
/// application reboots ... it logs me out"). With no Max-Age it was a session cookie, dropped when
/// the browser process ends - which a browser restoring its tabs may forgive, but the desktop app's
/// webview never does, and every update relaunches it. The server's 30 days were never the limit.
/// A session in use renews and is sent again with a fresh Max-Age (extractor.rs `renew_cookie`).
pub(crate) fn session_cookie(token: String, port: u16, secure: bool) -> Cookie<'static> {
    Cookie::build((session_cookie_name(port), token))
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(time::Duration::milliseconds(crate::auth::SESSION_TTL_MS))
        .build()
}

async fn register_handler(
    State(state): State<AppState>,
    ctx: RequestContext,
    Json(creds): Json<Credentials>,
) -> Result<Json<AccountInfo>, AppError> {
    if !creds.agreed {
        return Err(AppError::BadRequest(crate::msg!(
            "auth.routes.agree-to-the-terms-first",
            "agree to the terms of service, the privacy policy and the license first"
        )));
    }
    // A store build's age screen. The refusal names no age: a neutral screen does not say which
    // year would have passed.
    let this_year = time::OffsetDateTime::now_utc().year();
    match crate::store::admit_age(crate::store::STORE, creds.birth_year, this_year) {
        Ok(()) => {}
        Err(crate::store::AgeRefusal::NoYear) => {
            return Err(AppError::BadRequest(crate::msg!(
                "auth.say-the-year-you-were-born",
                "say the year you were born first"
            )));
        }
        Err(crate::store::AgeRefusal::TooYoung) => {
            return Err(AppError::Forbidden(crate::msg!(
                "auth.routes.no-account-here",
                "you can't make an account here"
            )));
        }
    }
    // The refusals that cost nothing and tell nobody anything new come before the limit
    // (POLISH_AUDIT, 2026-12-19): the limit is two sign-ups an hour, and a person who tried two
    // names already taken was locked out for the hour. Whether a name is taken is public anyway
    // (`check-username`). Everything that could be guessed at - the shared registration password
    // - stays behind it.
    let name = crate::auth::normalize_username(&creds.username)?;
    crate::auth::check_password_len(&creds.password, state.config.password_min_len(&ctx))?;
    if is_username_taken(&state.node_db, &name).await? {
        return Err(AppError::BadRequest(crate::msg!(
            "auth.username-username-is-taken",
            "username \"{username}\" is taken",
            username = name
        )));
    }
    state.rate_limiter.check_ctx("register", &ctx, REGISTER_LIMIT, HOUR_MS).await?;
    // Who may sign up here at all (registration.rs): open, a shared password, or nobody new.
    crate::registration::admit(&state, creds.registration_password.as_deref()).await?;

    let account = register(
        &state.node_db,
        &creds.username,
        &creds.password,
        state.config.password_min_len(&ctx),
        state.config.local_test,
        state.config.admin_persona.is_none(),
    )
    .await?;
    crate::frontmatter::agree(&state.node_db, &account.id).await?;
    // A device whose administrator deleted their account (leaving.rs) goes to whoever signs up
    // next. Under the same conditions as the first-account rule above.
    if state.config.tenancy == crate::config::Tenancy::Single
        && !state.config.local_test
        && state.config.admin_persona.is_none()
    {
        crate::auth::inherit_device(&state.node_db, &account.id).await?;
    }
    Ok(Json(AccountInfo {
        id: account.id.to_string(),
        username: account.username,
        tags: crate::auth::tags_for(&state.node_db, &account.id).await?,
    }))
}

/// Fast "is this username available?" check for signup UX. Returns 400 if the username isn't a
/// valid slug (so the client can show the format error), otherwise `{ available: bool }`.
async fn check_username_handler(
    State(state): State<AppState>,
    Query(q): Query<UsernameQuery>,
) -> Result<Json<UsernameAvailability>, AppError> {
    let taken = is_username_taken(&state.node_db, &q.username).await?;
    Ok(Json(UsernameAvailability { available: !taken }))
}

#[derive(Deserialize)]
struct RecoverRequest {
    username: String,
    recovery_secret: String,
    new_password: String,
    /// Required only when the proven persona lives on a multi-persona account: the sign-in
    /// name for the fresh account it re-homes into.
    new_username: Option<String>,
}

#[derive(Serialize)]
struct RecoverResponse {
    ok: bool,
    /// True when the persona moved to a fresh account (log in with the NEW name); false for
    /// an in-place reset (same name, new password).
    rehomed: bool,
}

#[derive(Serialize)]
struct RecoverNeedsName {
    message: String,
    needs_new_username: bool,
}

/// Spare-key password reset (Flow A - see `identity::recover_password` for the rules and the
/// named simplifications). No session is minted here: the caller logs in like anyone else
/// afterwards. A 409 means the key proved out but the account holds siblings - resubmit with
/// `new_username` to re-home the proven persona into a fresh account.
async fn recover_handler(
    State(state): State<AppState>,
    ctx: RequestContext,
    Json(req): Json<RecoverRequest>,
) -> Result<Response, AppError> {
    state.rate_limiter.check_ctx("recover", &ctx, RECOVER_LIMIT, HOUR_MS).await?;

    let outcome = crate::identity::recover_password(
        &state,
        &req.username,
        &req.recovery_secret,
        &req.new_password,
        req.new_username.as_deref(),
        state.config.password_min_len(&ctx),
    )
    .await?;

    use crate::identity::Recovery;
    Ok(match outcome {
        Recovery::Reset => Json(RecoverResponse { ok: true, rehomed: false }).into_response(),
        Recovery::Rehomed => Json(RecoverResponse { ok: true, rehomed: true }).into_response(),
        Recovery::NeedsNewUsername => (
            StatusCode::CONFLICT,
            Json(RecoverNeedsName {
                message: "this spare key is real, but the account holds more than one persona \
                          - pick a new sign-in name and this one will move into a fresh \
                          account of its own"
                    .into(),
                needs_new_username: true,
            }),
        )
            .into_response(),
    })
}

async fn login_handler(
    State(state): State<AppState>,
    ctx: RequestContext,
    jar: CookieJar,
    Json(creds): Json<Credentials>,
) -> Result<(CookieJar, Json<AccountInfo>), AppError> {
    state.rate_limiter.check_ctx("login", &ctx, LOGIN_LIMIT, HOUR_MS).await?;
    let account = super::account_for_sign_in(&state.node_db, &creds.username).await?;
    let token = login(&state.node_db, account, &creds.password).await?;

    // Re-resolve so we return the canonical account info alongside the cookie.
    let account = super::account_for_token(&state.node_db, &token)
        .await?
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("session vanished after creation")))?;

    let jar = jar.add(session_cookie(token, state.config.port, ctx.https));
    Ok((
        jar,
        Json(AccountInfo {
            id: account.id.to_string(),
            username: account.username,
            tags: crate::auth::tags_for(&state.node_db, &account.id).await?,
        }),
    ))
}

async fn logout_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
) -> Result<CookieJar, AppError> {
    // The desktop app's window signing out: its account's alerts stop now, not at the window's
    // next request (auth/extractor.rs).
    if crate::auth::window_offered(&headers, &state) {
        state.attention.set_window_account(None);
    }
    let name = session_cookie_name(state.config.port);
    if let Some(cookie) = jar.get(&name) {
        delete_session(&state.node_db, cookie.value()).await.map_err(AppError::Internal)?;
    }
    // Clear the cookie regardless.
    Ok(jar.remove(Cookie::from(name)))
}

async fn whoami_handler(
    session: Session,
    State(state): State<AppState>,
) -> Result<Json<AccountInfo>, AppError> {
    let tags = crate::auth::tags_for(&state.node_db, &session.account.id).await?;
    Ok(Json(AccountInfo {
        id: session.account.id.to_string(),
        username: session.account.username,
        tags,
    }))
}

#[derive(Deserialize)]
struct TagChange {
    /// Username of the account to grant/revoke the tag on.
    username: String,
    tag: String,
}

/// Grant a tag to an account. Requires admin; granting `node_admin` additionally requires the
/// actor to be a node_admin (admins cannot mint node_admins).
async fn grant_handler(
    admin: AdminSession,
    State(state): State<AppState>,
    Json(req): Json<TagChange>,
) -> Result<Json<AccountInfo>, AppError> {
    let db = &state.node_db;
    authorize_tag_change(db, &admin, &req.tag).await?;

    let target = account_by_username(db, &req.username).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "auth.routes.no-account",
            "no account \"{username}\"",
            username = req.username
        ))
    })?;

    add_tag(db, &target.id, &req.tag).await?;
    Ok(Json(AccountInfo {
        id: target.id.to_string(),
        username: target.username,
        tags: crate::auth::tags_for(&state.node_db, &target.id).await?,
    }))
}

/// Make the caller a node administrator - Developer Options on a development build (Curtis,
/// 2026-10-20), where everyone may try the server settings. Refused on any other build, whoever asks,
/// and from an API key, which never administers (extractor.rs).
async fn dev_node_admin_handler(
    session: Session,
    State(state): State<AppState>,
) -> Result<Json<AccountInfo>, AppError> {
    if !state.config.is_dev() {
        return Err(AppError::Forbidden(crate::msg!(
            "auth.routes.only-on-a-development-build",
            "only a development build makes anyone a node administrator for asking"
        )));
    }
    super::extractor::refuse_key(&session)?;
    add_tag(&state.node_db, &session.account.id, TAG_NODE_ADMIN).await?;
    tracing::info!(account = %session.account.id, "a development build made an account node_admin, as asked");
    Ok(Json(AccountInfo {
        id: session.account.id.to_string(),
        username: session.account.username.clone(),
        tags: tags_for(&state.node_db, &session.account.id).await?,
    }))
}

/// Revoke a tag from an account. Same authorization rule as granting.
async fn revoke_handler(
    admin: AdminSession,
    State(state): State<AppState>,
    Json(req): Json<TagChange>,
) -> Result<Json<AccountInfo>, AppError> {
    let db = &state.node_db;
    authorize_tag_change(db, &admin, &req.tag).await?;

    let target = account_by_username(db, &req.username).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "auth.routes.no-account",
            "no account \"{username}\"",
            username = req.username
        ))
    })?;

    remove_tag(db, &target.id, &req.tag).await?;
    Ok(Json(AccountInfo {
        id: target.id.to_string(),
        username: target.username,
        tags: crate::auth::tags_for(&state.node_db, &target.id).await?,
    }))
}

/// The tag rule: an `AdminSession` may act on any tag *except* `node_admin`, which requires the
/// actor to actually hold `node_admin`.
async fn authorize_tag_change(
    db: &crate::db::Db,
    admin: &AdminSession,
    tag: &str,
) -> Result<(), AppError> {
    if tag == TAG_NODE_ADMIN && !has_tag(db, &admin.account.id, TAG_NODE_ADMIN).await? {
        return Err(AppError::Forbidden(crate::msg!(
            "auth.routes.only-a-nodeadmin-may-grant",
            "only a node_admin may grant or revoke node_admin"
        )));
    }
    Ok(())
}

#[derive(Serialize)]
struct TagsResponse {
    username: String,
    tags: Vec<String>,
}

/// List the tags on an account. Admin-gated (tags are node-management metadata).
async fn tags_handler(
    _admin: AdminSession,
    State(state): State<AppState>,
    Query(q): Query<UsernameQuery>,
) -> Result<Json<TagsResponse>, AppError> {
    let db = &state.node_db;
    let target = account_by_username(db, &q.username).await?.ok_or_else(|| {
        AppError::NotFound(crate::msg!(
            "auth.routes.no-account",
            "no account \"{username}\"",
            username = q.username
        ))
    })?;
    let tags = tags_for(db, &target.id).await?;
    Ok(Json(TagsResponse { username: target.username, tags }))
}

/// Sample endpoints for testing the extractors: return 200 iff the caller is authorized.
async fn admin_ping(_admin: AdminSession) -> &'static str {
    "ok"
}

async fn node_admin_ping(_admin: NodeAdminSession) -> &'static str {
    "ok"
}
