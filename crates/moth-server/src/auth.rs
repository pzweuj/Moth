use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use axum::{
    extract::{ConnectInfo, FromRequestParts, Json, State, rejection::JsonRejection},
    http::{StatusCode, header, request::Parts},
    response::IntoResponse,
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use time::{Duration as CookieDuration, OffsetDateTime};

use crate::{error::AppError, state::AppState};

pub const SESSION_COOKIE: &str = "moth_session";
const MIN_PASSWORD_CHARS: usize = 10;
const MAX_PASSWORD_CHARS: usize = 256;
const MAX_USERNAME_CHARS: usize = 64;
/// Minimum gap between `last_used_at` refreshes for one session.
const LAST_USED_REFRESH_SECS: i64 = 60;
const IDLE_RESET_SECS: u64 = 900;
const MAX_TRACKED_IPS: usize = 1024;
const GLOBAL_FAILURE_WINDOW_SECS: u64 = 60;
const GLOBAL_MAX_FAILURES_PER_WINDOW: usize = 10;
const MAX_SESSION_LAST_USED_CACHE: usize = 256;

#[derive(Default)]
struct ThrottleBucket {
    attempts: u32,
    last_attempt: Option<Instant>,
    next_attempt: Option<Instant>,
}

impl ThrottleBucket {
    fn check_cooldown(&self, now: Instant) -> Result<(), AppError> {
        if let Some(next) = self.next_attempt
            && next > now
        {
            return Err(AppError::LoginThrottled(
                next.duration_since(now).as_secs() + 1,
            ));
        }
        Ok(())
    }

    fn admit(&mut self, now: Instant) -> Result<(), AppError> {
        self.check_cooldown(now)?;
        if self
            .last_attempt
            .is_some_and(|last| now.duration_since(last) >= Duration::from_secs(IDLE_RESET_SECS))
        {
            self.attempts = 0;
        }
        self.attempts = self.attempts.saturating_add(1);
        let delay = if self.attempts < 5 {
            1
        } else {
            (2_u64.pow((self.attempts - 4).min(6))).min(60)
        };
        self.last_attempt = Some(now);
        self.next_attempt = Some(now + Duration::from_secs(delay));
        Ok(())
    }

    fn success(&mut self) {
        self.attempts = 0;
        // Keep the minimum interval, even for repeated successful logins.
    }

    fn is_idle(&self, now: Instant) -> bool {
        self.last_attempt
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(IDLE_RESET_SECS))
    }
}

/// Dual-layer login rate limiter: per-source exponential backoff plus a
/// sliding-window global cap for public sources. Loopback and private-network
/// clients keep their own per-IP budget so an internet scanner cannot lock out
/// the sole local user.
#[derive(Default)]
pub struct LoginThrottle {
    fallback: ThrottleBucket,
    per_ip: HashMap<IpAddr, ThrottleBucket>,
    global_public: VecDeque<Instant>,
}

impl LoginThrottle {
    #[cfg(test)]
    fn admit(&mut self, now: Instant) -> Result<(), AppError> {
        self.admit_ip(now, None)
    }

    fn admit_ip(&mut self, now: Instant, client_ip: Option<IpAddr>) -> Result<(), AppError> {
        let Some(ip) = client_ip else {
            return self.fallback.admit(now);
        };

        if let Some(bucket) = self.per_ip.get(&ip) {
            bucket.check_cooldown(now)?;
        }

        let is_local = is_local_ip(ip);
        if !is_local {
            let window = Duration::from_secs(GLOBAL_FAILURE_WINDOW_SECS);
            while let Some(&oldest) = self.global_public.front() {
                if now.duration_since(oldest) >= window {
                    self.global_public.pop_front();
                } else {
                    break;
                }
            }
            if self.global_public.len() >= GLOBAL_MAX_FAILURES_PER_WINDOW {
                let retry_after = self
                    .global_public
                    .front()
                    .map(|oldest| {
                        window
                            .saturating_sub(now.duration_since(*oldest))
                            .as_secs()
                            .saturating_add(1)
                    })
                    .unwrap_or(1);
                return Err(AppError::LoginThrottled(retry_after));
            }
        }

        if !self.per_ip.contains_key(&ip) && self.per_ip.len() >= MAX_TRACKED_IPS {
            self.per_ip.retain(|_, bucket| !bucket.is_idle(now));
            if self.per_ip.len() >= MAX_TRACKED_IPS
                && let Some(oldest_ip) = self
                    .per_ip
                    .iter()
                    .min_by_key(|(_, bucket)| bucket.last_attempt)
                    .map(|(addr, _)| *addr)
            {
                self.per_ip.remove(&oldest_ip);
            }
        }

        self.per_ip.entry(ip).or_default().admit(now)?;
        if !is_local {
            self.global_public.push_back(now);
        }
        Ok(())
    }

    #[cfg(test)]
    fn success(&mut self) {
        self.success_ip(None);
    }

    fn success_ip(&mut self, client_ip: Option<IpAddr>) {
        match client_ip {
            None => self.fallback.success(),
            Some(ip) => {
                if let Some(bucket) = self.per_ip.get_mut(&ip) {
                    bucket.success();
                }
                if !is_local_ip(ip) {
                    self.global_public.pop_back();
                }
            }
        }
    }
}

fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private() || v4.is_link_local())
        }
    }
}

/// Optional client IP extracted from `ConnectInfo<SocketAddr>`, honoring
/// `X-Forwarded-For` / `X-Real-Ip` only when `MOTH_TRUST_PROXY=true` and the
/// immediate peer is loopback or private.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientIp(pub Option<IpAddr>);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip());
        if state.config.trust_proxy && peer.is_none_or(is_local_ip) {
            if let Some(forwarded) = parts
                .headers
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| {
                    raw.split(',')
                        .rev()
                        .find_map(|segment| segment.trim().parse::<IpAddr>().ok())
                })
            {
                return Ok(Self(Some(forwarded)));
            }
            if let Some(real_ip) = parts
                .headers
                .get("x-real-ip")
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| raw.trim().parse::<IpAddr>().ok())
            {
                return Ok(Self(Some(real_ip)));
            }
        }
        Ok(Self(peer))
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SessionResponse {
    pub authenticated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SetupStatusResponse {
    pub initialized: bool,
}

#[derive(Debug)]
pub struct Authenticated {
    pub username: String,
    pub(crate) session_hash: String,
}

pub async fn setup_status(
    State(state): State<AppState>,
) -> Result<Json<SetupStatusResponse>, AppError> {
    Ok(Json(SetupStatusResponse {
        initialized: user_exists(&state).await?,
    }))
}

pub async fn setup(
    State(state): State<AppState>,
    payload: Result<Json<Credentials>, JsonRejection>,
) -> Result<impl IntoResponse, AppError> {
    if user_exists(&state).await? {
        return Err(AppError::Conflict {
            code: "setup_completed",
            message: "Moth has already been initialized",
        });
    }
    let Json(credentials) =
        payload.map_err(|_| AppError::Validation("Request body must be valid JSON".to_owned()))?;
    let credentials = validate_credentials(credentials)?;
    create_user(&state, &credentials).await?;
    Ok((
        StatusCode::CREATED,
        Json(SetupStatusResponse { initialized: true }),
    ))
}

pub async fn login(
    State(state): State<AppState>,
    ClientIp(client_ip): ClientIp,
    jar: CookieJar,
    payload: Result<Json<Credentials>, JsonRejection>,
) -> Result<impl IntoResponse, AppError> {
    state
        .login_throttle
        .lock()
        .await
        .admit_ip(Instant::now(), client_ip)?;
    let Json(credentials) =
        payload.map_err(|_| AppError::Validation("Request body must be valid JSON".to_owned()))?;
    let credentials = validate_credentials(credentials)?;
    if !verify_user(&state, &credentials).await? {
        return Err(AppError::Unauthorized);
    }

    state.login_throttle.lock().await.success_ip(client_ip);

    let token = create_session(&state).await?;
    let cookie = session_cookie(&state, &token);
    Ok((jar.add(cookie), StatusCode::NO_CONTENT))
}

pub async fn current_session(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<Json<SessionResponse>, AppError> {
    let Some(token) = cookie_token(&jar) else {
        return Ok(Json(SessionResponse {
            authenticated: false,
            username: None,
        }));
    };

    let username = resolve_session(&state, &token).await?;
    let authenticated = username.is_some();
    Ok(Json(SessionResponse {
        authenticated,
        username,
    }))
}

pub async fn logout(
    State(state): State<AppState>,
    jar: CookieJar,
) -> Result<impl IntoResponse, AppError> {
    if let Some(token) = cookie_token(&jar) {
        delete_session(&state, &token).await?;
    }

    Ok((clear_session_cookie(&state, jar), StatusCode::NO_CONTENT))
}

pub fn validate_credentials(credentials: Credentials) -> Result<Credentials, AppError> {
    let username = credentials.username.trim().to_owned();
    let username_chars = username.chars().count();
    if !(1..=MAX_USERNAME_CHARS).contains(&username_chars) {
        return Err(AppError::Validation(
            "Username must contain 1–64 characters".to_owned(),
        ));
    }

    let password_chars = credentials.password.chars().count();
    if !(MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&password_chars) {
        return Err(AppError::Validation(
            "Password must contain 10–256 characters".to_owned(),
        ));
    }

    Ok(Credentials {
        username,
        password: credentials.password,
    })
}

async fn user_exists(state: &AppState) -> Result<bool, AppError> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT EXISTS(SELECT 1 FROM user_account WHERE id = 1)")
            .fetch_one(&state.read_db)
            .await?
            != 0,
    )
}

async fn create_user(state: &AppState, credentials: &Credentials) -> Result<(), AppError> {
    if user_exists(state).await? {
        return Err(AppError::Conflict {
            code: "setup_completed",
            message: "Moth has already been initialized",
        });
    }
    let permit = state
        .login_verifications
        .clone()
        .try_acquire_owned()
        .map_err(|_| AppError::LoginThrottled(1))?;
    if user_exists(state).await? {
        return Err(AppError::Conflict {
            code: "setup_completed",
            message: "Moth has already been initialized",
        });
    }

    // Argon2 is deliberately slow; hash off the async runtime while holding
    // the shared Argon2 permit so concurrent setup calls cannot exhaust memory
    // or the blocking pool.
    let password = credentials.password.clone();
    let password_hash = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash_password(&password)
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))??;
    let timestamp = now_unix();
    let mut transaction = state.db.begin().await?;

    let result = sqlx::query(
        "INSERT INTO user_account (id, username, password_hash, created_at, updated_at) VALUES (1, ?, ?, ?, ?)",
    )
    .bind(&credentials.username)
    .bind(password_hash)
    .bind(timestamp)
    .bind(timestamp)
    .execute(&mut *transaction)
    .await;

    match result {
        Ok(_) => transaction.commit().await.map_err(AppError::Database),
        Err(error) if is_unique_violation(&error) => Err(AppError::Conflict {
            code: "setup_completed",
            message: "Moth has already been initialized",
        }),
        Err(error) => Err(AppError::Database(error)),
    }
}

async fn verify_user(state: &AppState, credentials: &Credentials) -> Result<bool, AppError> {
    let permit = state
        .login_verifications
        .clone()
        .try_acquire_owned()
        .map_err(|_| AppError::LoginThrottled(1))?;
    let row = sqlx::query("SELECT username, password_hash FROM user_account WHERE id = 1")
        .fetch_optional(&state.read_db)
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };

    let username: String = row.try_get("username")?;
    let password_hash: String = row.try_get("password_hash")?;
    let username_matches = username == credentials.username;

    // Password verification runs off the async runtime; it is deliberately slow.
    let password = credentials.password.clone();
    let verified = tokio::task::spawn_blocking(move || {
        // Own the permit inside the blocking task so a disconnected client
        // cannot free capacity while Argon2 is still running.
        let _permit = permit;
        match PasswordHash::new(&password_hash) {
            Ok(parsed_hash) => Argon2::default()
                .verify_password(password.as_bytes(), &parsed_hash)
                .is_ok(),
            Err(_) => false,
        }
    })
    .await
    .map_err(|error| AppError::Io(std::io::Error::other(error)))?;
    Ok(verified && username_matches)
}

fn hash_password(password: &str) -> Result<String, AppError> {
    let salt = SaltString::generate(&mut OsRng);
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|_| AppError::PasswordHash)?
        .to_string())
}

async fn create_session(state: &AppState) -> Result<String, AppError> {
    let mut bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let token_hash = hash_token(&token);
    let created_at = now_unix();
    let expires_at = created_at
        .saturating_add((state.config.session_ttl_days as i64).saturating_mul(24 * 60 * 60));

    sqlx::query(
        "INSERT INTO sessions (token_hash, created_at, expires_at, last_used_at) VALUES (?, ?, ?, ?)",
    )
    .bind(token_hash)
    .bind(created_at)
    .bind(expires_at)
    .bind(created_at)
    .execute(&state.db)
    .await?;

    Ok(token)
}

async fn resolve_session(state: &AppState, token: &str) -> Result<Option<String>, AppError> {
    let token_hash = hash_token(token);
    let row = sqlx::query(
        "SELECT a.username, s.expires_at, s.last_used_at FROM sessions s JOIN user_account a ON a.id = 1 WHERE s.token_hash = ?",
    )
    .bind(&token_hash)
    .fetch_optional(&state.read_db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };

    let now = now_unix();
    let expires_at: i64 = row.try_get("expires_at")?;
    if expires_at <= now {
        delete_session(state, token).await?;
        return Ok(None);
    }

    let username: String = row.try_get("username")?;
    let last_used_at: i64 = row.try_get("last_used_at")?;
    // Refresh the marker asynchronously at most once per throttle window so
    // authenticated read-only requests never stall behind the single writer
    // during background library scans.
    if now.saturating_sub(last_used_at) >= LAST_USED_REFRESH_SECS
        && should_schedule_last_used_refresh(state, &token_hash, now)
    {
        let db = state.db.clone();
        tokio::spawn(async move {
            if let Err(error) =
                sqlx::query("UPDATE sessions SET last_used_at = ? WHERE token_hash = ?")
                    .bind(now)
                    .bind(token_hash)
                    .execute(&db)
                    .await
            {
                tracing::debug!(%error, "could not refresh session last_used_at");
            }
        });
    }
    Ok(Some(username))
}

fn should_schedule_last_used_refresh(state: &AppState, token_hash: &str, now: i64) -> bool {
    let mut cache = state
        .session_last_used
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache
        .get(token_hash)
        .is_some_and(|&recorded| now.saturating_sub(recorded) < LAST_USED_REFRESH_SECS)
    {
        return false;
    }
    if cache.len() >= MAX_SESSION_LAST_USED_CACHE {
        cache.retain(|_, &mut recorded| now.saturating_sub(recorded) < LAST_USED_REFRESH_SECS);
        if cache.len() >= MAX_SESSION_LAST_USED_CACHE {
            cache.clear();
        }
    }
    cache.insert(token_hash.to_owned(), now);
    true
}

async fn delete_session(state: &AppState, token: &str) -> Result<(), AppError> {
    let token_hash = hash_token(token);
    state
        .session_last_used
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&token_hash);
    sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
        .bind(token_hash)
        .execute(&state.db)
        .await?;
    Ok(())
}

pub async fn purge_expired_sessions(state: &AppState) -> Result<u64, AppError> {
    let result = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now_unix())
        .execute(&state.db)
        .await?;
    Ok(result.rows_affected())
}

fn session_cookie(state: &AppState, token: &str) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, token.to_owned()))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.cookie_secure)
        .path("/")
        .max_age(CookieDuration::days(state.config.session_ttl_days as i64))
        .build()
}

fn clear_session_cookie(state: &AppState, jar: CookieJar) -> CookieJar {
    let cookie = Cookie::build((SESSION_COOKIE, ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.cookie_secure)
        .path("/")
        .max_age(CookieDuration::ZERO)
        .build();
    jar.add(cookie)
}

fn cookie_token(jar: &CookieJar) -> Option<String> {
    jar.get(SESSION_COOKIE)
        .map(|cookie| cookie.value().to_owned())
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
}

fn token_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    headers.get_all(header::COOKIE).iter().find_map(|header| {
        let raw = header.to_str().ok()?;
        raw.split(';').find_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            (name == SESSION_COOKIE).then(|| value.to_owned())
        })
    })
}

impl FromRequestParts<AppState> for Authenticated {
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = token_from_headers(&parts.headers).ok_or(AppError::Unauthorized)?;
        let username = resolve_session(state, &token)
            .await?
            .ok_or(AppError::Unauthorized)?;
        Ok(Self {
            username,
            session_hash: hash_token(&token),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db::connect, state::AppState};
    use axum::http::HeaderMap;

    async fn test_state() -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().expect("temporary directory");
        let config = Config::for_test(temp.path().to_path_buf());
        let db = connect(&config).await.expect("database");
        let state = AppState::new(config, db);
        (temp, state)
    }

    #[test]
    fn throttle_backs_off_without_extending_rejected_requests() {
        let mut throttle = LoginThrottle::default();
        let mut now = Instant::now();
        for delay in [1, 1, 1, 1, 2, 4, 8, 16, 32, 60, 60] {
            throttle.admit(now).expect("admitted after cooldown");
            let next = throttle.fallback.next_attempt;
            assert!(matches!(
                throttle.admit(now),
                Err(AppError::LoginThrottled(_))
            ));
            assert_eq!(throttle.fallback.next_attempt, next);
            assert_eq!(next, Some(now + Duration::from_secs(delay)));
            now += Duration::from_secs(delay);
        }
        throttle.success();
        throttle.admit(now).expect("success resets backoff");
        assert_eq!(
            throttle.fallback.next_attempt,
            Some(now + Duration::from_secs(1))
        );
        throttle.fallback.attempts = 20;
        now += Duration::from_secs(900);
        throttle.admit(now).expect("idle resets backoff");
        assert_eq!(throttle.fallback.attempts, 1);
    }

    #[test]
    fn public_scanner_cannot_lock_out_other_or_local_clients() {
        let mut throttle = LoginThrottle::default();
        let mut now = Instant::now();
        let attacker: IpAddr = "203.0.113.5".parse().unwrap();
        let legitimate: IpAddr = "198.51.100.10".parse().unwrap();
        let local: IpAddr = "127.0.0.1".parse().unwrap();

        // Attacker escalates its own IP backoff to 60s.
        for delay in [1, 1, 1, 1, 2, 4, 8, 16, 32, 60] {
            throttle.admit_ip(now, Some(attacker)).unwrap();
            now += Duration::from_secs(delay);
        }
        throttle.admit_ip(now, Some(attacker)).unwrap();
        assert!(matches!(
            throttle.admit_ip(now, Some(attacker)),
            Err(AppError::LoginThrottled(_))
        ));

        // Legitimate user from another public IP is unaffected by the single scanner.
        throttle
            .admit_ip(now, Some(legitimate))
            .expect("different public IP must not be locked out");
        throttle.success_ip(Some(legitimate));

        // Even if a distributed public botnet hits the global window cap, local/LAN
        // clients retain their own budget.
        now += Duration::from_secs(GLOBAL_FAILURE_WINDOW_SECS);
        for octet in 1..=(GLOBAL_MAX_FAILURES_PER_WINDOW as u8) {
            let bot: IpAddr = format!("203.0.114.{octet}").parse().unwrap();
            throttle.admit_ip(now, Some(bot)).unwrap();
        }
        let extra_bot: IpAddr = "203.0.114.99".parse().unwrap();
        assert!(matches!(
            throttle.admit_ip(now, Some(extra_bot)),
            Err(AppError::LoginThrottled(_))
        ));
        throttle
            .admit_ip(now, Some(local))
            .expect("loopback client keeps independent budget");
    }

    #[tokio::test]
    async fn login_throttle_is_shared_and_returns_retry_after() {
        let (_temp, state) = test_state().await;
        let cloned = state.clone();
        state
            .login_throttle
            .lock()
            .await
            .admit(Instant::now())
            .unwrap();
        let result = login(
            State(cloned),
            ClientIp(None),
            CookieJar::new(),
            Ok(Json(Credentials {
                username: "another-user".to_owned(),
                password: "another password".to_owned(),
            })),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("must throttle"),
        };
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }

    #[tokio::test]
    async fn verification_rejects_wrong_username_and_bounds_concurrency() {
        let (_temp, state) = test_state().await;
        let credentials = Credentials {
            username: "moth".to_owned(),
            password: "a secure password".to_owned(),
        };
        create_user(&state, &credentials).await.unwrap();
        let wrong_user = Credentials {
            username: "unknown".to_owned(),
            ..credentials.clone()
        };
        assert!(!verify_user(&state, &wrong_user).await.unwrap());
        let permit = state
            .login_verifications
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        assert!(matches!(
            verify_user(&state, &credentials).await,
            Err(AppError::LoginThrottled(1))
        ));
        drop(permit);
        assert!(verify_user(&state, &credentials).await.unwrap());
        let response = login(
            State(state.clone()),
            ClientIp(None),
            CookieJar::new(),
            Ok(Json(credentials)),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.headers().contains_key(header::SET_COOKIE));
        assert_eq!(state.login_throttle.lock().await.fallback.attempts, 0);
    }

    #[test]
    fn validates_credentials_without_trimming_password() {
        let credentials = validate_credentials(Credentials {
            username: "  moth  ".to_owned(),
            password: "          ".to_owned(),
        })
        .expect("valid credentials");
        assert_eq!(credentials.username, "moth");
        assert_eq!(credentials.password, "          ");
    }

    #[test]
    fn rejects_short_and_oversized_credentials() {
        assert!(matches!(
            validate_credentials(Credentials {
                username: String::new(),
                password: "short".to_owned(),
            }),
            Err(AppError::Validation(_))
        ));
        assert!(matches!(
            validate_credentials(Credentials {
                username: "moth".to_owned(),
                password: "a".repeat(MAX_PASSWORD_CHARS + 1),
            }),
            Err(AppError::Validation(_))
        ));
        assert!(
            validate_credentials(Credentials {
                username: "moth".to_owned(),
                password: "a".repeat(MAX_PASSWORD_CHARS),
            })
            .is_ok()
        );
    }

    #[tokio::test]
    async fn setup_is_singleton_bounded_and_skips_hashing_after_initialization() {
        let (_temp, state) = test_state().await;
        let credentials = Credentials {
            username: "moth".to_owned(),
            password: "a secure password".to_owned(),
        };

        // Holding the shared Argon2 permit throttles concurrent uninitialized setup calls.
        let permit = state
            .login_verifications
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        assert!(matches!(
            create_user(&state, &credentials).await,
            Err(AppError::LoginThrottled(1))
        ));
        drop(permit);

        create_user(&state, &credentials).await.expect("setup");
        assert!(verify_user(&state, &credentials).await.expect("verify"));

        // Once initialized, setup returns Conflict immediately without acquiring the
        // Argon2 permit or hashing.
        let permit = state
            .login_verifications
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let second = create_user(&state, &credentials).await;
        drop(permit);
        assert!(matches!(
            second,
            Err(AppError::Conflict {
                code: "setup_completed",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn expired_session_is_deleted_when_resolved() {
        let (_temp, state) = test_state().await;
        let credentials = Credentials {
            username: "moth".to_owned(),
            password: "a secure password".to_owned(),
        };
        create_user(&state, &credentials).await.expect("setup");
        let token = "expired-token";
        sqlx::query(
            "INSERT INTO sessions (token_hash, created_at, expires_at, last_used_at) VALUES (?, ?, ?, ?)",
        )
        .bind(hash_token(token))
        .bind(0_i64)
        .bind(0_i64)
        .bind(0_i64)
        .execute(&state.db)
        .await
        .expect("expired session");

        assert_eq!(resolve_session(&state, token).await.expect("resolve"), None);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&state.db)
            .await
            .expect("count");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn last_used_at_refresh_is_throttled_and_non_blocking_under_write_lock() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let config = Config::for_test(temp.path().to_path_buf());
        let pools = crate::db::connect_pools(&config).await.expect("pools");
        let state = AppState::with_pools(config, pools);
        let credentials = Credentials {
            username: "moth".to_owned(),
            password: "a secure password".to_owned(),
        };
        create_user(&state, &credentials).await.expect("setup");
        let token = create_session(&state).await.expect("session");

        // A fresh session was just touched: resolving again must not move it.
        let before: i64 = sqlx::query_scalar("SELECT last_used_at FROM sessions")
            .fetch_one(&state.read_db)
            .await
            .expect("timestamp");
        assert_eq!(
            resolve_session(&state, &token)
                .await
                .expect("resolve")
                .as_deref(),
            Some("moth")
        );
        let after: i64 = sqlx::query_scalar("SELECT last_used_at FROM sessions")
            .fetch_one(&state.read_db)
            .await
            .expect("timestamp");
        assert_eq!(before, after);

        // Once the throttle window has passed, resolving must not block even when
        // the single write connection is held by an open transaction.
        let stale = now_unix() - LAST_USED_REFRESH_SECS - 1;
        sqlx::query("UPDATE sessions SET last_used_at = ?")
            .bind(stale)
            .execute(&state.db)
            .await
            .expect("backdate");

        let write_tx = state.db.begin().await.expect("hold writer");
        let resolved =
            tokio::time::timeout(Duration::from_millis(500), resolve_session(&state, &token))
                .await
                .expect("resolve_session must not block on write lock")
                .expect("resolve");
        assert_eq!(resolved.as_deref(), Some("moth"));
        drop(write_tx);

        // Background refresh completes once the writer is released.
        for _ in 0..20 {
            let refreshed: i64 = sqlx::query_scalar("SELECT last_used_at FROM sessions")
                .fetch_one(&state.read_db)
                .await
                .expect("timestamp");
            if refreshed > stale {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("expected background last_used_at refresh to persist");
    }

    #[tokio::test]
    async fn purge_expired_sessions_removes_only_expired_rows() {
        let (_temp, state) = test_state().await;
        sqlx::query(
            "INSERT INTO sessions (token_hash, created_at, expires_at, last_used_at) VALUES (?, 0, 0, 0)",
        )
        .bind(hash_token("expired"))
        .execute(&state.db)
        .await
        .expect("expired row");
        sqlx::query(
            "INSERT INTO sessions (token_hash, created_at, expires_at, last_used_at) VALUES (?, ?, ?, ?)",
        )
        .bind(hash_token("live"))
        .bind(now_unix())
        .bind(now_unix() + 3600)
        .bind(now_unix())
        .execute(&state.db)
        .await
        .expect("live row");

        let purged = purge_expired_sessions(&state).await.expect("purge");
        assert_eq!(purged, 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions")
            .fetch_one(&state.db)
            .await
            .expect("count");
        assert_eq!(count, 1);
    }

    #[test]
    fn extracts_token_from_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "other=value; moth_session=abc123".parse().expect("cookie"),
        );
        assert_eq!(token_from_headers(&headers).as_deref(), Some("abc123"));
    }

    #[test]
    fn extracts_token_across_multiple_cookie_headers() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, "other=value".parse().expect("first cookie"));
        headers.append(
            header::COOKIE,
            "moth_session=split-h2-token"
                .parse()
                .expect("second cookie"),
        );
        assert_eq!(
            token_from_headers(&headers).as_deref(),
            Some("split-h2-token")
        );
    }
}
