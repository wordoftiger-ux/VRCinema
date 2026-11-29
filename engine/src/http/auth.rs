//! Admin sessions: a random cookie token looked up in a store kept in memory (a logout, a new
//! password or a restart of the program ends it), and the remote panel's password.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

pub const SESSION_COOKIE: &str = "vrcinema_session";
/// A remote session ends after this long without a request...
pub const REMOTE_IDLE_MS: u64 = 12 * 3600 * 1000;
/// ...and this long after its login in any case.
pub const REMOTE_MAX_MS: u64 = 7 * 24 * 3600 * 1000;
/// The cookie's own lifetime (the store decides; a window session ends with the program).
pub const COOKIE_MAX_AGE_S: u64 = REMOTE_MAX_MS / 1000;
/// Sessions kept at once; the least recently used goes first above this.
pub const MAX_SESSIONS: usize = 256;

fn sign(payload: &str, secret: &str) -> String {
    // HMAC accepts keys of any length, so this cannot fail; an empty MAC just never verifies.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(payload.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Equality that does not leak the position of the first difference: both sides are hashed to
/// 32 bytes first, then compared without early exit.
pub(crate) fn safe_equal(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter()
        .zip(hb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// The kind of a session: the remote panel (password) or the program's window (its key).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Remote,
    Desktop,
}

/// Jak admin może się zalogować.
#[derive(Debug, Clone)]
pub enum AdminAuth {
    /// Tryb `.env` (etap 1): jedno hasło w postaci jawnej.
    PlainPassword(String),
    /// Aplikacja z oknem: panel zdalny z hasłem Argon2id (PHC) albo wyłączony.
    App {
        remote_enabled: bool,
        password_hash: Option<String>,
        /// Raised whenever the remote panel is switched on again; part of the key remote
        /// sessions are bound to (see [`remote_session_secret`]).
        session_epoch: u64,
    },
}

/// The key a remote session is bound to in the app: derived from the session secret, the
/// current password hash and the epoch, so a new password or switching the panel on again ends
/// every remote session issued before.
pub fn remote_session_secret(
    session_secret: &str,
    password_hash: Option<&str>,
    epoch: u64,
) -> String {
    let hash = password_hash.map_or_else(|| "-".to_string(), |h| format!("+{h}"));
    sign(&format!("remote-session.{epoch}.{hash}"), session_secret)
}

struct Session {
    kind: SessionKind,
    created_ms: u64,
    last_ms: u64,
    /// Remote: a hash of the key in effect at the login ([`remote_session_secret`]); the
    /// session counts only while that key is still the one in effect.
    bound: String,
}

impl Session {
    fn alive(&self, now_ms: u64) -> bool {
        match self.kind {
            // Ends with the program (the store is never saved); the window gets a new key at
            // every opening.
            SessionKind::Desktop => true,
            SessionKind::Remote => {
                now_ms.saturating_sub(self.last_ms) < REMOTE_IDLE_MS
                    && now_ms.saturating_sub(self.created_ms) < REMOTE_MAX_MS
            }
        }
    }
}

/// The sessions of this run, by a hash of their token (the token itself is not kept).
#[derive(Default)]
pub struct SessionStore {
    sessions: Mutex<HashMap<String, Session>>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore").finish_non_exhaustive()
    }
}

fn token_id(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn bound_id(key: &str) -> String {
    token_id(&format!("bound.{key}"))
}

impl SessionStore {
    /// A new session of `kind`; `remote_key`: the key in effect (only a remote session is bound
    /// to it). Returns the cookie's token.
    pub fn issue(&self, kind: SessionKind, remote_key: &str, now_ms: u64) -> String {
        let token = random_key();
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|_, s| s.alive(now_ms));
        while sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.last_ms)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            sessions.remove(&oldest);
        }
        let bound = match kind {
            SessionKind::Remote => bound_id(remote_key),
            SessionKind::Desktop => String::new(),
        };
        sessions.insert(
            token_id(&token),
            Session {
                kind,
                created_ms: now_ms,
                last_ms: now_ms,
                bound,
            },
        );
        token
    }

    /// The kind of the live session of `token`; a remote one only while `remote_key` is still
    /// the key it was issued under. The request counts as activity.
    pub fn check(&self, token: Option<&str>, remote_key: &str, now_ms: u64) -> Option<SessionKind> {
        let token = token.filter(|t| !t.is_empty())?;
        let id = token_id(token);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let session = sessions.get_mut(&id)?;
        let valid = session.alive(now_ms)
            && (session.kind == SessionKind::Desktop
                || safe_equal(&session.bound, &bound_id(remote_key)));
        if !valid {
            sessions.remove(&id);
            return None;
        }
        session.last_ms = now_ms;
        Some(session.kind)
    }

    /// Ends the session of `token` (logout).
    pub fn revoke(&self, token: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&token_id(token));
    }

    /// Ends every remote session (the window's stay).
    pub fn revoke_remote(&self) {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, s| s.kind == SessionKind::Desktop);
    }

    /// Sessions kept now (tests).
    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Jednorazowy klucz otwierający sesję okna.
#[derive(Debug)]
pub struct DesktopKey {
    current: Mutex<Option<String>>,
}

fn random_key() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system random number generator");
    URL_SAFE_NO_PAD.encode(bytes)
}

impl DesktopKey {
    pub fn generate() -> (Self, String) {
        let key = random_key();
        (
            Self {
                current: Mutex::new(Some(key.clone())),
            },
            key,
        )
    }

    /// Nowy klucz; poprzedni przestaje działać.
    pub fn rotate(&self) -> String {
        let key = random_key();
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Some(key.clone());
        key
    }

    /// Prawda najwyżej raz na klucz: udane użycie unieważnia go, błędne nie.
    pub fn redeem(&self, presented: &str) -> bool {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let ok = current
            .as_deref()
            .is_some_and(|expected| safe_equal(presented, expected));
        if ok {
            *current = None;
        }
        ok
    }
}

/// Argon2id with the default parameters, random salt; PHC string.
pub fn hash_password(p: &str) -> String {
    Argon2::default()
        .hash_password(p.as_bytes())
        .expect("argon2 hashing with default parameters")
        .to_string()
}

/// False for a wrong password and for anything that is not a valid PHC string.
pub fn verify_password(p: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(p.as_bytes(), &parsed)
            .is_ok()
    })
}

pub fn check_password(input: Option<&str>, expected: &str) -> bool {
    !expected.is_empty() && input.is_some_and(|i| safe_equal(i, expected))
}

/// Like JS `decodeURIComponent`: `None` on malformed escapes or invalid UTF-8.
fn decode_uri_component(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

pub fn parse_cookies(header: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(header) = header else {
        return out;
    };
    for part in header.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = value.trim();
        out.insert(
            key.trim().to_string(),
            decode_uri_component(value).unwrap_or_else(|| value.to_string()),
        );
    }
    out
}

pub fn session_cookie(token: &str, secure: bool, max_age_s: u64) -> String {
    let mut parts = vec![
        format!("{SESSION_COOKIE}={token}"),
        "Path=/".to_string(),
        "HttpOnly".to_string(),
        "SameSite=Lax".to_string(),
        format!("Max-Age={max_age_s}"),
    ];
    if secure {
        parts.push("Secure".to_string());
    }
    parts.join("; ")
}
