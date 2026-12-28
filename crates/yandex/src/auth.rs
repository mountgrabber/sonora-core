//! Sign-in for Yandex Music: the OAuth device-code flow at `oauth.yandex.ru`, the tokens it
//! leaves behind kept in the provider's own accounts folder, and the refresh that renews them
//! in place.
//!
//! The listener is shown a short code and `ya.ru/device`, confirms the device from any browser,
//! and the app polls the token endpoint until the approval lands. The access token lasts far
//! longer than a listening session, so a stored sign-in is renewed in place rather than asked
//! for again.

use std::fmt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use md5::{Digest as _, Md5};
use music::{PromptSink, SignInFailure, SignInProblem, SignInPrompt, credentials};
use serde::{Deserialize, Serialize};

/// Where Yandex's OAuth endpoints live.
const OAUTH_BASE: &str = "https://oauth.yandex.ru";
/// The OAuth client of Yandex Music's Android app, the one the device flow is open to.
const CLIENT_ID: &str = "23cabbbdc6cd418abb4b39c32c41195d";
const CLIENT_SECRET: &str = "53bc75238f0c4d08a118e51fe9203300";
/// What the token is asked to be allowed to do.
const SCOPE: &str = "music:content music:read music:write";
/// Where a device is approved, as the sign-in screen shows it and as the browser opens it.
const LINK: &str = "ya.ru/device";
const LINK_URL: &str = "https://ya.ru/device";
const DEVICE_GRANT: &str = "device_code";
const REFRESH_GRANT: &str = "refresh_token";
/// How long the device flow waits between polls when Yandex names no interval, and the least it
/// ever waits, so an answer naming no wait at all cannot spin the loop.
const POLL: u64 = 5;
const POLL_FLOOR: u64 = 1;
/// How much longer each poll waits after Yandex says to slow down.
const SLOW_DOWN: Duration = Duration::from_secs(5);
/// How long a code is good for when Yandex names no expiry.
const CODE_LIFETIME: u64 = 300;
/// How long an access token is taken to last when the token answer leaves out `expires_in`.
const TOKEN_LIFETIME: u64 = 3600;
/// How long before it expires an access token is renewed, so a request never leaves with one
/// that runs out on the way.
const MARGIN: u64 = 300;
/// The file the device id is kept in, inside the provider's accounts folder.
const DEVICE_FILE: &str = "device";
const DEVICE_ID_LEN: usize = 32;
/// The device name Yandex is shown when the system names the computer not at all.
const FALLBACK_HOST: &str = "PC";
/// At most this many characters of an answer go into an error message.
const SHORT: usize = 200;

/// The persistent device id, read or made the first time the provider asks. Every launch signs
/// in under the same id, so Yandex's device list holds one entry for this installation.
static DEVICE: OnceLock<String> = OnceLock::new();

/// A signed-in Yandex session as it is kept on disk: the tokens, when the access token stops
/// working, who they belong to and the device they were issued to.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub access: String,
    #[serde(default)]
    pub refresh: Option<String>,
    /// Unix seconds at which `access` stops working.
    pub expires_at: u64,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub device_id: String,
}

/// What the device authorization endpoint answers.
#[derive(Deserialize)]
struct DeviceCode {
    device_code: Option<String>,
    user_code: Option<String>,
    interval: Option<u64>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

/// A token answer, after a device approval or a refresh.
#[derive(Deserialize)]
struct Token {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    error_description: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access", &"<redacted>")
            .field("refresh", &self.refresh.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .field("uid", &self.uid)
            .field("login", &self.login)
            .field("device_id", &self.device_id)
            .finish()
    }
}

/// The stored sign-in, when the accounts folder holds one that can be read.
pub(crate) fn load() -> Option<Credentials> {
    let bytes = std::fs::read(path()).ok()?;
    let credentials: Credentials = serde_json::from_slice(&bytes)
        .inspect_err(|error| log::warn!("yandex: the stored sign-in cannot be read: {error}"))
        .ok()?;
    (!credentials.access.is_empty()).then_some(credentials)
}

/// Stores a sign-in in the provider's accounts folder, readable by the owner alone.
pub(crate) fn store(credentials: &Credentials) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(credentials)
        .context("cannot serialize the yandex credentials")?;
    credentials::write(&path(), &bytes).context("cannot store the yandex credentials")
}

/// Removes the stored sign-in, so the next launch starts without one.
pub(crate) fn forget() {
    credentials::remove(&path());
}

/// The persistent id this installation signs in as, 32 lowercase hex digits. It is kept beside
/// the sign-in and made from the clock and the process id the first time the provider asks.
pub(crate) fn device_id() -> String {
    DEVICE.get_or_init(read_device_id).clone()
}

/// Seconds since the epoch.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Whether the access token is close enough to its end to renew before using it.
pub(crate) fn stale(credentials: &Credentials) -> bool {
    now() + MARGIN >= credentials.expires_at
}

/// Runs the device flow: asks Yandex for a code, shows it to the listener, opens the approval
/// page and polls until the listener approves, refuses or lets the code expire. Cancelling is
/// the caller's to watch for, by dropping this future.
pub(crate) async fn device_flow(
    http: &reqwest::Client,
    prompt: &PromptSink,
) -> Result<Credentials> {
    let device = device_id();
    let name = format!("Sonora ({})", hostname());
    let answer = http
        .post(format!("{OAUTH_BASE}/device/code"))
        .form(&[
            ("client_id", CLIENT_ID),
            ("device_id", device.as_str()),
            ("device_name", name.as_str()),
            ("scope", SCOPE),
        ])
        .send()
        .await
        .context("cannot reach yandex to start the sign-in")?;
    let status = answer.status();
    let body = answer
        .text()
        .await
        .context("cannot read the yandex sign-in code")?;
    let code: DeviceCode = serde_json::from_str(&body).with_context(|| {
        format!(
            "yandex answered the sign-in code request with {status}: {}",
            short(&body)
        )
    })?;
    let DeviceCode {
        device_code,
        user_code,
        interval: poll,
        expires_in,
        error,
        error_description,
    } = code;
    let (Some(device_code), Some(user_code)) = (
        device_code.filter(|code| !code.is_empty()),
        user_code.filter(|code| !code.is_empty()),
    ) else {
        bail!(
            "yandex refused to start the sign-in: {}",
            reason(&error, &error_description)
        );
    };
    prompt(SignInPrompt::Code {
        code: user_code,
        url: LINK.to_owned(),
    });
    open::that_in_background(LINK_URL);

    let mut interval = Duration::from_secs(poll.unwrap_or(POLL).max(POLL_FLOOR));
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(expires_in.unwrap_or(CODE_LIFETIME));
    loop {
        tokio::time::sleep(interval).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(SignInFailure(SignInProblem::Cancelled))
                .context("the yandex sign-in code expired");
        }
        let sent = http
            .post(format!("{OAUTH_BASE}/token"))
            .form(&[
                ("grant_type", DEVICE_GRANT),
                ("code", device_code.as_str()),
                ("client_id", CLIENT_ID),
                ("client_secret", CLIENT_SECRET),
            ])
            .send()
            .await;
        // One poll failing says nothing about the approval, so the wait carries on until the
        // code expires.
        let answer = match sent {
            Ok(answer) => answer,
            Err(error) => {
                log::debug!("yandex: cannot poll the sign-in, trying again: {error}");
                continue;
            }
        };
        let status = answer.status();
        let body = match answer.text().await {
            Ok(body) => body,
            Err(error) => {
                log::debug!("yandex: cannot read the sign-in poll, trying again: {error}");
                continue;
            }
        };
        let token: Token = match serde_json::from_str(&body) {
            Ok(token) => token,
            Err(_) => {
                log::debug!(
                    "yandex: the sign-in poll answered {status}: {}",
                    short(&body)
                );
                continue;
            }
        };
        if let Some(access) = token.access_token.filter(|access| !access.is_empty()) {
            return Ok(Credentials {
                access,
                refresh: token.refresh_token,
                expires_at: now() + token.expires_in.unwrap_or(TOKEN_LIFETIME),
                uid: String::new(),
                login: String::new(),
                device_id: device,
            });
        }
        match token.error.as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += SLOW_DOWN,
            _ => {
                return Err(SignInFailure(SignInProblem::Cancelled)).context(format!(
                    "yandex refused the sign-in: {}",
                    reason(&token.error, &token.error_description)
                ));
            }
        }
    }
}

/// Swaps a refresh token for a new access token. What Yandex does not hand out again, the
/// account and the device id, is left empty for the caller to fill in from the session it
/// renews. A refusal from the token endpoint is reported as [`SignInProblem::Credentials`].
pub(crate) async fn refresh(http: &reqwest::Client, refresh_token: &str) -> Result<Credentials> {
    let answer = http
        .post(format!("{OAUTH_BASE}/token"))
        .form(&[
            ("grant_type", REFRESH_GRANT),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
            ("client_secret", CLIENT_SECRET),
        ])
        .send()
        .await
        .context("cannot reach yandex to renew the session")?;
    let status = answer.status();
    let body = answer
        .text()
        .await
        .context("cannot read the renewed yandex session")?;
    let token: Token = serde_json::from_str(&body).with_context(|| {
        format!(
            "yandex answered the renewal with {status}: {}",
            short(&body)
        )
    })?;
    let Some(access) = token.access_token.filter(|access| !access.is_empty()) else {
        return Err(SignInFailure(SignInProblem::Credentials)).context(format!(
            "yandex would not renew the session: {}",
            reason(&token.error, &token.error_description)
        ));
    };
    Ok(Credentials {
        access,
        refresh: token.refresh_token,
        expires_at: now() + token.expires_in.unwrap_or(TOKEN_LIFETIME),
        uid: String::new(),
        login: String::new(),
        device_id: String::new(),
    })
}

/// The path of the stored sign-in.
fn path() -> PathBuf {
    credentials::dir("yandex").join(credentials::FILE)
}

/// The host name Yandex lists the device under, `PC` when the system names none.
fn hostname() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find_map(|host| {
            let host = host.trim();
            (!host.is_empty()).then(|| host.to_owned())
        })
        .unwrap_or_else(|| FALLBACK_HOST.to_owned())
}

/// The stored device id, or a fresh one written beside the sign-in when none is kept there.
fn read_device_id() -> String {
    let folder = credentials::dir("yandex");
    let path = folder.join(DEVICE_FILE);
    if let Ok(stored) = std::fs::read_to_string(&path) {
        let stored = stored.trim().to_ascii_lowercase();
        if stored.len() == DEVICE_ID_LEN && stored.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return stored;
        }
    }
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let seed = format!("{since}{}{}", std::process::id(), folder.display());
    let id: String = Md5::digest(seed.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if let Err(error) = std::fs::create_dir_all(&folder) {
        log::warn!("yandex: cannot create {}: {error}", folder.display());
    }
    if let Err(error) = std::fs::write(&path, &id) {
        log::warn!(
            "yandex: cannot remember the device id in {}: {error}",
            path.display()
        );
    }
    id
}

/// Why Yandex refused, as its answer spells it.
fn reason<'a>(error: &'a Option<String>, description: &'a Option<String>) -> &'a str {
    match description.as_deref().filter(|text| !text.is_empty()) {
        Some(description) => description,
        None => match error.as_deref() {
            Some(error) if !error.is_empty() => error,
            _ => "no reason given",
        },
    }
}

/// At most the first [`SHORT`] characters of `text`, for an error message.
fn short(text: &str) -> String {
    text.chars().take(SHORT).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(expires_at: u64) -> Credentials {
        Credentials {
            access: "access-token".to_owned(),
            refresh: Some("refresh-token".to_owned()),
            expires_at,
            uid: "42".to_owned(),
            login: "listener".to_owned(),
            device_id: "0123456789abcdef0123456789abcdef".to_owned(),
        }
    }

    #[test]
    fn credentials_survive_a_round_trip() {
        let stored = credentials(1_800_000_000);
        let bytes = serde_json::to_vec_pretty(&stored).unwrap();
        let read: Credentials = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read.access, stored.access);
        assert_eq!(read.refresh, stored.refresh);
        assert_eq!(read.expires_at, stored.expires_at);
        assert_eq!(read.uid, stored.uid);
        assert_eq!(read.login, stored.login);
        assert_eq!(read.device_id, stored.device_id);
        // A file from a build that stored fewer fields still opens.
        let older: Credentials = serde_json::from_str(r#"{"access":"a","expires_at":7}"#).unwrap();
        assert_eq!(older.access, "a");
        assert!(
            older.refresh.is_none()
                && older.uid.is_empty()
                && older.login.is_empty()
                && older.device_id.is_empty()
        );
    }

    #[test]
    fn debug_keeps_the_tokens_out() {
        let stored = credentials(7);
        let shown = format!("{stored:?}");
        assert!(!shown.contains("access-token") && !shown.contains("refresh-token"));
        assert!(shown.contains("<redacted>"));
        assert!(shown.contains("listener"));
    }

    #[test]
    fn the_token_is_renewed_before_it_runs_out() {
        let at = now();
        assert!(!stale(&credentials(at + 3600)));
        assert!(!stale(&credentials(at + MARGIN + 60)));
        assert!(stale(&credentials(at + MARGIN)));
        assert!(stale(&credentials(at)));
    }
}
