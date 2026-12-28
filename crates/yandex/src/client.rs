//! Yandex Music data access over `api.music.yandex.net`, the api the official apps use. Every
//! call carries the account's OAuth token, renewed in place when it runs out, and the headers
//! of the Android app. The calls only the desktop app may make, such as a wave session, carry
//! its headers instead. Audio links come from the legacy download info or from the signed
//! `get-file-info`, and both are turned into one direct link per track.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use md5::{Digest as _, Md5};
use music::{Quality, SignInFailure, SignInProblem, escape};
use reqwest::header::{ACCEPT_ENCODING, AUTHORIZATION, USER_AGENT};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::auth::{self, Credentials};
use crate::censor::Overrides;

pub(crate) const API_BASE: &str = "https://api.music.yandex.net";

/// The client the api knows, the Android app's, named on every call the desktop app may make
/// too.
const ANDROID_CLIENT: &str = "YandexMusicAndroid/24023621";
/// The desktop app's client, which the wave session and a few other calls answer only to.
const DESKTOP_CLIENT: &str = "YandexMusicDesktopAppWindows/5.126.1";
/// The user agent the api and the audio hosts expect.
const USER_AGENT_VALUE: &str = "Yandex-Music-API";
/// The api's own address for a user's picture.
const AVATARS: &str = "https://avatars.yandex.net/get-yapic";
/// The size of a profile picture the app shows beside the account name.
const AVATAR_SIZE: &str = "islands-retina-50";
/// How long an api call may take in all, and how long a connection may take to open.
const API_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an audio download may wait between two reads. A track streams for longer than any
/// overall limit, so only a stalled connection ends it.
const MEDIA_STALL: Duration = Duration::from_secs(30);
/// How many tracks one `/tracks` request reads, and how many albums one `/albums` request.
const TRACK_BATCH: usize = 250;
const ALBUM_BATCH: usize = 100;
/// How many rows a page of a listing asks for, and the most pages a listing is read to so an
/// enormous artist or library cannot run away.
const PAGE: usize = 100;
const ARTIST_PAGES: usize = 5;
const LIKED_ARTIST_PAGES: usize = 10;
/// The query values the stream lookups send.
const LOSSLESS_QUALITY: &str = "lossless";
const LOSSLESS_CODECS: &str = "flac-mp4,flac";
const LOSSY_QUALITY: &str = "nq";
const LOSSY_CODECS: &str = "mp3,aac,he-aac";
const TRANSPORTS: &str = "raw";
/// The salt the legacy `get-mp3` link hashes the file path and secret with.
const MP3_SALT: &str = "XGRlBW9FXlekgbPrRHuSiA";
/// The key `get-file-info` signs its requests with.
const SIGN_KEY: &str = "p93jhgh689SBReK6ghtw62";
/// The hosts that may be sent the OAuth token, besides their subdomains. Everything else, and
/// anything not over https, goes without it.
const YANDEX_DOMAINS: [&str; 2] = ["yandex.net", "yandex.ru"];
/// At most this many characters of a refused answer go into an error message.
const ERROR_BODY: usize = 200;

/// A signed-in Yandex Music session. Clones share one session, so a token one clone renews is
/// the token every clone uses next.
#[derive(Clone)]
pub(crate) struct YandexClient {
    inner: Arc<Inner>,
}

struct Inner {
    /// The client api calls go through.
    http: reqwest::Client,
    /// The client audio downloads go through.
    media: reqwest::Client,
    credentials: Mutex<Credentials>,
    /// Held while the token is renewed, so two calls that find it stale spend the refresh token
    /// once and the second one picks up the first one's renewal.
    renewing: tokio::sync::Mutex<()>,
    censor: Arc<Overrides>,
    /// The `X-Yandex-Music-Device` value of this installation's device id.
    device: String,
}

/// What a call sends in its body.
#[derive(Clone, Copy)]
enum Payload<'a> {
    None,
    Form(&'a [(&'a str, &'a str)]),
    Json(&'a Value),
}

impl YandexClient {
    /// A session over stored or freshly approved credentials, not yet checked with Yandex Music.
    pub(crate) fn new(mut credentials: Credentials, censor: Arc<Overrides>) -> Self {
        if credentials.device_id.is_empty() {
            credentials.device_id = auth::device_id();
        }
        let device = device_header(&credentials.device_id);
        Self {
            inner: Arc::new(Inner {
                http: api_client(),
                media: media_client(),
                credentials: Mutex::new(credentials),
                renewing: tokio::sync::Mutex::const_new(()),
                censor,
                device,
            }),
        }
    }

    /// What this session may not hear or show here, shared with the code that plays it.
    pub(crate) fn censor(&self) -> &Arc<Overrides> {
        &self.inner.censor
    }

    /// The credentials the session holds now, renewals included.
    pub(crate) fn credentials(&self) -> Credentials {
        lock(&self.inner.credentials).clone()
    }

    /// The id of the signed-in account.
    pub(crate) fn uid(&self) -> String {
        lock(&self.inner.credentials).uid.clone()
    }

    /// The login of the signed-in account.
    pub(crate) fn login(&self) -> String {
        lock(&self.inner.credentials).login.clone()
    }

    /// Names the account behind the session, as its account call answered, and stores it with
    /// the sign-in so the next launch knows who it is without asking.
    pub(crate) fn set_account(&self, uid: &str, login: &str) {
        let credentials = {
            let mut held = lock(&self.inner.credentials);
            held.uid = uid.to_owned();
            held.login = login.to_owned();
            held.clone()
        };
        if let Err(error) = auth::store(&credentials) {
            log::warn!("yandex: cannot store the account name: {error:#}");
        }
    }

    /// The access token in use, renewed first when it has run out or when it is `rejected`, the
    /// token the api just refused. A token another call already renewed is used as it is.
    async fn token(&self, rejected: Option<&str>) -> Result<String> {
        let usable = |credentials: &Credentials| {
            !auth::stale(credentials) && rejected != Some(credentials.access.as_str())
        };
        let current = self.credentials();
        if usable(&current) {
            return Ok(current.access);
        }
        let _renewing = self.inner.renewing.lock().await;
        let current = self.credentials();
        if usable(&current) {
            return Ok(current.access);
        }
        let Some(refresh) = current.refresh.clone() else {
            return Err(SignInFailure(SignInProblem::Credentials))
                .context("the yandex session has no refresh token to renew it with");
        };
        let mut renewed = auth::refresh(&self.inner.http, &refresh)
            .await
            .map_err(|error| match signed_out(&error) {
                true => error,
                false => error.context(SignInFailure(SignInProblem::Credentials)),
            })
            .context("cannot renew the yandex session")?;
        if renewed.uid.is_empty() {
            renewed.uid.clone_from(&current.uid);
        }
        if renewed.login.is_empty() {
            renewed.login.clone_from(&current.login);
        }
        if renewed.device_id.is_empty() {
            renewed.device_id.clone_from(&current.device_id);
        }
        if renewed.device_id.is_empty() {
            renewed.device_id = auth::device_id();
        }
        if renewed.refresh.is_none() {
            renewed.refresh = Some(refresh);
        }
        if let Err(error) = auth::store(&renewed) {
            log::warn!("yandex: cannot store the renewed session: {error:#}");
        }
        let token = renewed.access.clone();
        *lock(&self.inner.credentials) = renewed;
        Ok(token)
    }

    /// One api call, answered with its body text once it succeeds. A `401`, or a `403` whose
    /// body is about the token, renews the token and asks once more; a token still refused
    /// after that is the sign-in being gone.
    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        payload: Payload<'_>,
        desktop: bool,
    ) -> Result<String> {
        let url = match path.starts_with("https://") || path.starts_with("http://") {
            true => path.to_owned(),
            false => format!("{API_BASE}{path}"),
        };
        let mut rejected: Option<String> = None;
        loop {
            let token = self.token(rejected.as_deref()).await?;
            let mut request = self.inner.http.request(method.clone(), url.as_str());
            request = match desktop {
                true => request
                    .header("X-Yandex-Music-Client", DESKTOP_CLIENT)
                    .header("X-Yandex-Music-Device", self.inner.device.as_str())
                    .header("X-Yandex-Music-Without-Invocation-Info", "1"),
                false => request.header("X-Yandex-Music-Client", ANDROID_CLIENT),
            };
            request = request.header("Accept-Language", "ru");
            if !token.is_empty()
                && reqwest::Url::parse(url.as_str()).is_ok_and(|parsed| token_allowed(&parsed))
            {
                request = request.header(AUTHORIZATION, format!("OAuth {token}"));
            }
            let request = match payload {
                Payload::None => request,
                Payload::Form(form) => request.form(form),
                Payload::Json(body) => request.json(body),
            }
            .query(query);
            let response = request
                .send()
                .await
                .with_context(|| format!("cannot reach yandex music for {path}"))?;
            let status = response.status();
            let body = response
                .text()
                .await
                .with_context(|| format!("cannot read the yandex music answer for {path}"))?;
            if status.is_success() {
                return Ok(body);
            }
            if token_refused(status, &body) {
                if rejected.is_none() {
                    log::debug!(
                        "yandex: the api refused the token for {path} with {status}, renewing"
                    );
                    rejected = Some(token);
                    continue;
                }
                // The token was renewed and the api still refuses it, so the sign-in is gone.
                return Err(refusal(status, path, &body))
                    .context(SignInFailure(SignInProblem::Credentials));
            }
            return Err(refusal(status, path, &body));
        }
    }

    /// One api call, answered with the `result` field of its JSON body, or the whole body when
    /// it has none. Some endpoints answer bare objects: `/artists/{id}/info` keeps the artist at
    /// the top level, and the wave session puts its tracks there too.
    async fn result(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        payload: Payload<'_>,
        desktop: bool,
    ) -> Result<Value> {
        let body = self.call(method, path, query, payload, desktop).await?;
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        let answer: Value = serde_json::from_str(&body)
            .with_context(|| format!("cannot read the yandex music answer for {path}"))?;
        Ok(answer
            .get("result")
            .cloned()
            .unwrap_or_else(|| answer.clone()))
    }

    /// A GET answered with its `result`.
    pub(crate) async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.result(Method::GET, path, query, Payload::None, false)
            .await
    }

    /// A form POST answered with its `result`.
    pub(crate) async fn post_form(&self, path: &str, form: &[(&str, &str)]) -> Result<Value> {
        self.result(Method::POST, path, &[], Payload::Form(form), false)
            .await
    }

    /// A JSON POST as the desktop app sends it, with its client and device headers. Only the
    /// calls the desktop app alone may make, such as the wave session, need this.
    pub(crate) async fn desktop_post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.result(Method::POST, path, &[], Payload::Json(body), true)
            .await
    }

    /// The signed-in account: its uid, its login and whether its plan includes Yandex Plus.
    pub(crate) async fn account(&self) -> Result<(String, String, bool)> {
        let answer = self
            .get("/account/status", &[])
            .await
            .context("cannot read the yandex account")?;
        let account = answer
            .get("account")
            .context("the yandex account answer names no account")?;
        let uid = scalar(account.get("uid")).context("the yandex account answer names no uid")?;
        let login = scalar(account.get("login")).unwrap_or_default();
        let has_plus = answer
            .pointer("/plus/hasPlus")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok((uid, login, has_plus))
    }

    /// The name the account's profile shows and its avatar url, when it has one.
    pub(crate) async fn about(&self) -> Result<(String, Option<String>)> {
        let answer = self
            .get("/account/about", &[])
            .await
            .context("cannot read the yandex account details")?;
        let public = answer
            .get("publicName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let name = match public {
            Some(name) => name.to_owned(),
            None => answer
                .get("login")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        };
        let avatar = answer
            .get("avatarId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| format!("{AVATARS}/{id}/{AVATAR_SIZE}"));
        Ok((name, avatar))
    }

    /// The raw tracks Yandex Music holds for `ids`, in chunks the api accepts, leaving out any
    /// it no longer has.
    pub(crate) async fn tracks_by_id(&self, ids: &[String]) -> Result<Vec<Value>> {
        let mut tracks = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(TRACK_BATCH) {
            let joined = chunk.join(",");
            let answer = self
                .post_form("/tracks", &[("track-ids", joined.as_str())])
                .await
                .context("cannot load the yandex tracks")?;
            tracks.extend(answer.as_array().cloned().unwrap_or_default());
        }
        Ok(tracks)
    }

    /// The raw answer for one track.
    pub(crate) async fn track_raw(&self, id: &str) -> Result<Value> {
        let ids = [id.to_owned()];
        self.tracks_by_id(&ids)
            .await?
            .into_iter()
            .next()
            .with_context(|| format!("yandex music has no track {id}"))
    }

    /// The raw album with its tracks, as `/albums/{id}/with-tracks` answers it.
    pub(crate) async fn album_raw(&self, id: &str) -> Result<Value> {
        self.get(
            &format!("/albums/{}/with-tracks", escape::component(id)),
            &[],
        )
        .await
        .with_context(|| format!("cannot load the yandex album {id}"))
    }

    /// The raw albums for `ids`, in chunks the api accepts.
    pub(crate) async fn album_list_raw(&self, ids: &[String]) -> Result<Vec<Value>> {
        let mut albums = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(ALBUM_BATCH) {
            let joined = chunk.join(",");
            let answer = self
                .get("/albums", &[("album-ids", joined.as_str())])
                .await
                .context("cannot load the yandex albums")?;
            albums.extend(answer.as_array().cloned().unwrap_or_default());
        }
        Ok(albums)
    }

    /// The raw page about an artist.
    pub(crate) async fn artist_info_raw(&self, id: &str) -> Result<Value> {
        self.get(&format!("/artists/{}/info", escape::component(id)), &[])
            .await
            .with_context(|| format!("cannot load the yandex artist {id}"))
    }

    /// The raw popular tracks of an artist, a page at a time for at most [`ARTIST_PAGES`]
    /// pages.
    pub(crate) async fn artist_tracks_raw(&self, id: &str) -> Result<Vec<Value>> {
        let path = format!("/artists/{}/tracks", escape::component(id));
        let size = PAGE.to_string();
        let mut tracks = Vec::new();
        for page in 0..ARTIST_PAGES {
            let number = page.to_string();
            let answer = self
                .get(
                    &path,
                    &[("page", number.as_str()), ("page-size", size.as_str())],
                )
                .await
                .with_context(|| format!("cannot load the tracks of the yandex artist {id}"))?;
            let batch: Vec<Value> = answer
                .get("tracks")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let done = batch.len() < PAGE;
            tracks.extend(batch);
            if done {
                break;
            }
        }
        Ok(tracks)
    }

    /// The raw albums an artist released directly, as the artist page's discography lists them.
    pub(crate) async fn artist_albums_raw(&self, id: &str) -> Result<Vec<Value>> {
        let size = PAGE.to_string();
        let answer = self
            .get(
                &format!("/artists/{}/direct-albums", escape::component(id)),
                &[("page", "0"), ("page-size", size.as_str())],
            )
            .await
            .with_context(|| format!("cannot load the albums of the yandex artist {id}"))?;
        Ok(answer
            .get("albums")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// One kind of search result, raw. `kind` is what the api calls the type: `all`, `track`,
    /// `album`, `artist` or `playlist`. A kind spelled in the plural is read as its singular,
    /// since the answer groups its results under the plural either way.
    pub(crate) async fn search_raw(&self, text: &str, kind: &str) -> Result<Value> {
        self.get(
            "/search",
            &[
                ("text", text),
                ("type", search_type(kind)),
                ("page", "0"),
                ("nocorrect", "false"),
            ],
        )
        .await
        .with_context(|| format!("cannot search yandex music for {kind}"))
    }

    /// The liked tracks as `(id, album id, added at)` in the account's order. The time is in
    /// unix seconds, when Yandex names one.
    pub(crate) async fn saved_track_ids(
        &self,
    ) -> Result<Vec<(String, Option<String>, Option<i64>)>> {
        let uid = self.uid();
        let answer = self
            .get(
                &format!("/users/{}/likes/tracks", escape::component(&uid)),
                &[],
            )
            .await
            .context("cannot load the liked tracks of the yandex account")?;
        let items = answer
            .pointer("/library/tracks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|item| {
                let id = scalar(item.get("id"))?;
                let album = scalar(item.get("albumId"));
                let at = item.get("timestamp").and_then(|stamp| match stamp {
                    Value::String(stamp) => music::calendar::seconds(stamp),
                    Value::Number(number) => number.as_i64(),
                    _ => None,
                });
                Some((id, album, at))
            })
            .collect())
    }

    /// The ids of the albums the account liked. Yandex lists each as a bare id or as an object
    /// holding one.
    pub(crate) async fn liked_album_ids(&self) -> Result<Vec<String>> {
        let uid = self.uid();
        let answer = self
            .get(
                &format!("/users/{}/likes/albums", escape::component(&uid)),
                &[],
            )
            .await
            .context("cannot load the liked albums of the yandex account")?;
        let items = answer.as_array().map(Vec::as_slice).unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|item| match item {
                Value::String(id) => Some(id.clone()),
                other => scalar(other.get("id")),
            })
            .collect())
    }

    /// The raw artists the account liked, a page at a time for at most [`LIKED_ARTIST_PAGES`]
    /// pages.
    pub(crate) async fn liked_artists_raw(&self) -> Result<Vec<Value>> {
        let uid = self.uid();
        let path = format!("/users/{}/likes/artists/page", escape::component(&uid));
        let size = PAGE.to_string();
        let mut artists = Vec::new();
        for page in 0..LIKED_ARTIST_PAGES {
            let number = page.to_string();
            let answer = self
                .get(
                    &path,
                    &[("page", number.as_str()), ("pageSize", size.as_str())],
                )
                .await
                .context("cannot load the liked artists of the yandex account")?;
            let batch: Vec<Value> = answer
                .get("artists")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let done = batch.len() < PAGE;
            artists.extend(batch);
            if done {
                break;
            }
        }
        Ok(artists)
    }

    /// The raw playlists the account made.
    pub(crate) async fn playlists_raw(&self) -> Result<Vec<Value>> {
        let uid = self.uid();
        let answer = self
            .get(
                &format!("/users/{}/playlists/list", escape::component(&uid)),
                &[],
            )
            .await
            .context("cannot load the yandex playlists")?;
        Ok(answer.as_array().cloned().unwrap_or_default())
    }

    /// One raw playlist with its tracks and its revision.
    pub(crate) async fn playlist_raw(&self, owner: &str, kind: &str) -> Result<Value> {
        self.get(
            &format!(
                "/users/{}/playlists/{}",
                escape::component(owner),
                escape::component(kind)
            ),
            &[],
        )
        .await
        .with_context(|| format!("cannot load the yandex playlist {owner}:{kind}"))
    }

    /// Puts a track in the account's liked tracks, or takes it out. `full_id` is what the api
    /// calls a track with its album: `trackId:albumId`.
    pub(crate) async fn like_track(&self, full_id: &str, saved: bool) -> Result<()> {
        let action = like_action(saved);
        self.post_form(
            &format!(
                "/users/{}/likes/tracks/{action}",
                escape::component(&self.uid())
            ),
            &[("track-ids", full_id)],
        )
        .await
        .with_context(|| format!("cannot change the yandex like of {full_id}"))?;
        Ok(())
    }

    /// Puts an album, artist or playlist in the account's likes, or takes it out. `kind` is
    /// `albums`, `artists` or `playlists`.
    pub(crate) async fn like_entity(&self, kind: &str, id: &str, saved: bool) -> Result<()> {
        let field = match kind {
            "albums" => "album-ids",
            "artists" => "artist-ids",
            "playlists" => "playlist-ids",
            other => bail!("yandex music cannot like a {other}"),
        };
        let action = like_action(saved);
        self.post_form(
            &format!(
                "/users/{}/likes/{kind}/{action}",
                escape::component(&self.uid())
            ),
            &[(field, id)],
        )
        .await
        .with_context(|| format!("cannot change the yandex like of {id}"))?;
        Ok(())
    }

    /// Makes a private playlist in the account and answers its raw playlist object.
    pub(crate) async fn create_playlist(&self, title: &str) -> Result<Value> {
        self.post_form(
            &format!("/users/{}/playlists/create", escape::component(&self.uid())),
            &[("title", title), ("visibility", "private")],
        )
        .await
        .context("cannot create the yandex playlist")
    }

    /// Renames the account's playlist `kind`.
    pub(crate) async fn rename_playlist(&self, kind: &str, name: &str) -> Result<()> {
        self.post_form(
            &format!(
                "/users/{}/playlists/{}/name",
                escape::component(&self.uid()),
                escape::component(kind)
            ),
            &[("value", name)],
        )
        .await
        .context("cannot rename the yandex playlist")?;
        Ok(())
    }

    /// Deletes the account's playlist `kind`.
    pub(crate) async fn delete_playlist(&self, kind: &str) -> Result<()> {
        self.post_form(
            &format!(
                "/users/{}/playlists/{}/delete",
                escape::component(&self.uid()),
                escape::component(kind)
            ),
            &[],
        )
        .await
        .context("cannot delete the yandex playlist")?;
        Ok(())
    }

    /// Applies one relative change to the account's playlist `kind`. The playlist is read first
    /// for the revision the change has to name; an insert goes in at the end, at the playlist's
    /// track count.
    pub(crate) async fn playlist_change(&self, kind: &str, op: &Value) -> Result<()> {
        let uid = self.uid();
        let playlist = self
            .playlist_raw(&uid, kind)
            .await
            .context("cannot read the yandex playlist before changing it")?;
        let revision = playlist
            .get("revision")
            .and_then(Value::as_u64)
            .context("the yandex playlist names no revision")?
            .to_string();
        let mut op = op.clone();
        if op.get("op").and_then(Value::as_str) == Some("insert")
            && let Some(object) = op.as_object_mut()
        {
            let count = playlist
                .get("trackCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            object.insert("at".to_owned(), json!(count));
        }
        let diff = json!([op]).to_string();
        self.post_form(
            &format!(
                "/users/{}/playlists/{}/change-relative",
                escape::component(&uid),
                escape::component(kind)
            ),
            &[
                ("kind", kind),
                ("revision", revision.as_str()),
                ("diff", diff.as_str()),
            ],
        )
        .await
        .context("cannot change the yandex playlist")?;
        Ok(())
    }

    /// Starts a wave session from `seeds` and answers its raw first batch.
    pub(crate) async fn rotor_session_new(&self, seeds: &[String]) -> Result<Value> {
        let body = json!({
            "seeds": seeds,
            "includeTracksInResponse": true,
            "includeWaveModel": true,
            "interactive": true,
        });
        self.desktop_post_json("/rotor/session/new", &body)
            .await
            .context("cannot start the yandex wave")
    }

    /// Asks the wave session `session` for its next tracks after `queue`, answering the raw
    /// batch.
    pub(crate) async fn rotor_session_tracks(
        &self,
        session: &str,
        queue: &[String],
    ) -> Result<Value> {
        let body = json!({ "queue": queue });
        self.desktop_post_json(
            &format!("/rotor/session/{}/tracks", escape::component(session)),
            &body,
        )
        .await
        .context("cannot read the yandex wave")
    }

    /// The stations the Yandex radio puts on its page, «Моя волна» first, as the raw
    /// `/rotor/stations/dashboard` items.
    pub(crate) async fn rotor_dashboard(&self) -> Result<Vec<Value>> {
        let answer = self
            .get("/rotor/stations/dashboard", &[("language", "ru")])
            .await
            .context("cannot read the yandex radio stations")?;
        Ok(answer
            .get("stations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Every station the Yandex radio knows: genres and their children, moods, activities.
    pub(crate) async fn rotor_stations(&self) -> Result<Vec<Value>> {
        let answer = self
            .get("/rotor/stations/list", &[("language", "ru")])
            .await
            .context("cannot read the yandex radio stations")?;
        Ok(match answer {
            Value::Array(list) => list,
            other => other
                .get("stations")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        })
    }

    /// Where a track streams from at `quality`, and the label of the format it comes in, such
    /// as `FLAC` or `MP3 320`. Lossless and hi-res qualities are served FLAC when the track has
    /// one and fall back to the best mp3 the account may play otherwise; a track the legacy
    /// download info no longer covers comes from `get-file-info` instead.
    pub(crate) async fn stream_url(
        &self,
        track_id: &str,
        quality: Quality,
    ) -> Result<(String, String)> {
        let mut earlier: Vec<String> = Vec::new();
        if matches!(quality, Quality::Lossless | Quality::HiRes) {
            match self
                .file_info(track_id, LOSSLESS_QUALITY, LOSSLESS_CODECS)
                .await
            {
                Ok((codec, url)) if codec.starts_with("flac") => {
                    return Ok((url, "FLAC".to_owned()));
                }
                Ok((codec, _)) => earlier.push(format!("lossless answered {codec}")),
                Err(error) => earlier.push(format!("lossless: {error:#}")),
            }
        }
        match self.legacy_mp3(track_id, quality).await {
            Ok(found) => return Ok(found),
            Err(error) => earlier.push(format!("download-info: {error:#}")),
        }
        match self.file_info(track_id, LOSSY_QUALITY, LOSSY_CODECS).await {
            Ok((codec, url)) => Ok((url, codec.to_uppercase())),
            Err(error) => Err(error.context(format!(
                "cannot resolve the yandex stream of {track_id}: {}",
                earlier.join("; ")
            ))),
        }
    }

    /// Opens `url` for streaming. The audio hosts answer only to the api's user agent.
    pub(crate) async fn open_audio(&self, url: &str) -> Result<reqwest::Response> {
        let response = self
            .inner
            .media
            .get(url)
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
            .context("cannot reach the yandex audio host")?;
        response
            .error_for_status()
            .context("the yandex audio host refused the stream")
    }

    /// The direct link and the label of the best download variant of a track, from the legacy
    /// `download-info` and the XML of the variant picked.
    async fn legacy_mp3(&self, track_id: &str, quality: Quality) -> Result<(String, String)> {
        let answer = self
            .get(
                &format!("/tracks/{}/download-info", escape::component(track_id)),
                &[],
            )
            .await
            .with_context(|| {
                format!("cannot read the download info of the yandex track {track_id}")
            })?;
        let variants = answer
            .as_array()
            .context("yandex music listed no download variants")?;
        let variant = pick_variant(variants, bitrate_cap(quality))
            .context("yandex music offered no playable download variant")?;
        let info = variant
            .get("downloadInfoUrl")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .context("the yandex download variant names no info url")?;
        let bitrate = variant_bitrate(variant);
        let xml = self.download_info(info).await?;
        let url = direct_mp3(&xml)
            .with_context(|| format!("cannot build the mp3 link of the yandex track {track_id}"))?;
        let label = match bitrate {
            0 => "MP3".to_owned(),
            kbps => format!("MP3 {kbps}"),
        };
        Ok((url, label))
    }

    /// The `download-info` XML of one variant. Only a Yandex host over https is sent with the
    /// token, so a url elsewhere is refused unasked.
    async fn download_info(&self, url: &str) -> Result<String> {
        let parsed =
            reqwest::Url::parse(url).context("the yandex download info url is not an url")?;
        if !token_allowed(&parsed) {
            bail!("the yandex download info url points outside yandex music");
        }
        self.call(Method::GET, parsed.as_str(), &[], Payload::None, false)
            .await
            .context("cannot read the yandex download info")
    }

    /// The codec and the direct link `get-file-info` hands out for `codecs` at `quality`. The
    /// request is signed with [`SIGN_KEY`] over the time, the track, the quality, the codecs
    /// and the transports, without the commas between codecs.
    async fn file_info(
        &self,
        track_id: &str,
        quality: &str,
        codecs: &str,
    ) -> Result<(String, String)> {
        let ts = auth::now().to_string();
        let message = format!("{ts}{track_id}{quality}{codecs}{TRANSPORTS}").replace(',', "");
        let mut sign = STANDARD.encode(hmac_sha256(SIGN_KEY.as_bytes(), message.as_bytes()));
        // The api reads the signature without its padding.
        sign.pop();
        let answer = self
            .get(
                "/get-file-info",
                &[
                    ("ts", ts.as_str()),
                    ("trackId", track_id),
                    ("quality", quality),
                    ("codecs", codecs),
                    ("transports", TRANSPORTS),
                    ("sign", sign.as_str()),
                ],
            )
            .await
            .with_context(|| format!("cannot ask yandex music for the file of {track_id}"))?;
        let info = answer
            .get("downloadInfo")
            .context("yandex music named no download info")?;
        let codec = info
            .get("codec")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let url = info
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| {
                info.get("urls")
                    .and_then(Value::as_array)
                    .and_then(|urls| urls.first())
                    .and_then(|first| {
                        first
                            .as_str()
                            .or_else(|| first.get("url").and_then(Value::as_str))
                    })
            })
            .context("yandex music named no audio url")?;
        Ok((codec, url.to_owned()))
    }
}

/// The client api calls go through: one call ends after [`API_TIMEOUT`] in all.
fn api_client() -> reqwest::Client {
    build(
        reqwest::Client::builder()
            .timeout(API_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT),
    )
}

/// The client audio downloads go through: no overall limit, since a track streams for longer
/// than any fixed one, but a read that stalls for [`MEDIA_STALL`] fails the download so it can
/// be asked for again.
fn media_client() -> reqwest::Client {
    build(
        reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(MEDIA_STALL),
    )
}

/// Gives `builder` the process's shared tls setup and the api's user agent, and falls back to
/// the plain client when it cannot be built.
fn build(builder: reqwest::ClientBuilder) -> reqwest::Client {
    music::tls::preconfigure(builder.user_agent(USER_AGENT_VALUE))
        .build()
        .unwrap_or_else(|error| {
            log::warn!("yandex: cannot build an http client: {error}");
            music::tls::client()
        })
}

/// The `X-Yandex-Music-Device` value the desktop app sends: the device id split as a uuid, and
/// the hash Yandex knows the device by.
fn device_header(device_id: &str) -> String {
    let uuid = uuid_of(device_id);
    let device: String = Sha256::digest(device_id.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("manufacturer=; model=; uuid={uuid}; os=win32; os_version=; device_id={device}; clid=0")
}

/// A 32-hex device id split into the 8-4-4-4-12 form of a uuid. A shorter id leaves the
/// segments past its end empty rather than cutting a character.
fn uuid_of(id: &str) -> String {
    let part = |from: usize, to: usize| id.get(from..to).unwrap_or_default();
    format!(
        "{}-{}-{}-{}-{}",
        part(0, 8),
        part(8, 12),
        part(12, 16),
        part(16, 20),
        part(20, 32)
    )
}

/// Whether `url` may be sent the OAuth token: https, and a host of Yandex's own.
fn token_allowed(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    YANDEX_DOMAINS.into_iter().any(|domain| {
        host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Whether a refusal is about the access token rather than the resource asked for. A `403`
/// counts only when its body names the token or the session, since the api uses it for
/// resources the account may not reach too.
fn token_refused(status: StatusCode, body: &str) -> bool {
    match status {
        StatusCode::UNAUTHORIZED => true,
        StatusCode::FORBIDDEN => {
            let body = body.to_lowercase();
            ["token", "oauth", "unauthorized", "session"]
                .into_iter()
                .any(|word| body.contains(word))
        }
        _ => false,
    }
}

/// Why Yandex Music refused a call, as an error naming the call, the status and the start of
/// the body. A busy service says so in words a listener's retry can look for.
fn refusal(status: StatusCode, path: &str, body: &str) -> anyhow::Error {
    let reason = match status {
        StatusCode::TOO_MANY_REQUESTS => "too many requests".to_owned(),
        StatusCode::SERVICE_UNAVAILABLE => "service unavailable".to_owned(),
        _ => status
            .canonical_reason()
            .unwrap_or("an error")
            .to_ascii_lowercase(),
    };
    anyhow!(
        "yandex music refused {path} with {} {reason}: {}",
        status.as_u16(),
        short(body)
    )
}

/// Whether a failure is Yandex refusing the session rather than the network or the service
/// failing.
fn signed_out(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<SignInFailure>()
            .is_some_and(|failure| failure.0 == SignInProblem::Credentials)
    })
}

/// The action suffix of a like call.
fn like_action(saved: bool) -> &'static str {
    match saved {
        true => "add-multiple",
        false => "remove",
    }
}

/// The type name `/search` knows a kind by: the singular, while its answer groups results
/// under the plural.
fn search_type(kind: &str) -> &str {
    match kind {
        "tracks" => "track",
        "albums" => "album",
        "artists" => "artist",
        "playlists" => "playlist",
        "podcasts" => "podcast",
        "podcast_episodes" | "podcast-episodes" => "podcast_episode",
        "videos" => "video",
        other => other,
    }
}

/// The highest mp3 bitrate a quality asks for.
fn bitrate_cap(quality: Quality) -> u64 {
    match quality {
        Quality::HiRes | Quality::Lossless | Quality::High => 320,
        Quality::Normal => 192,
        Quality::Low => 128,
    }
}

fn variant_codec(variant: &Value) -> &str {
    variant
        .get("codec")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn variant_bitrate(variant: &Value) -> u64 {
    variant
        .get("bitrateInKbps")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn variant_preview(variant: &Value) -> bool {
    variant
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The download variant to play under `cap` kbps: the fullest mp3 at or under the cap, else
/// the best mp3 there is, else the best variant of any codec. A preview is never picked while
/// some full track is on offer.
fn pick_variant(variants: &[Value], cap: u64) -> Option<&Value> {
    variants
        .iter()
        .filter(|variant| {
            variant_codec(variant) == "mp3"
                && !variant_preview(variant)
                && variant_bitrate(variant) <= cap
        })
        .max_by_key(|variant| variant_bitrate(variant))
        .or_else(|| {
            variants
                .iter()
                .filter(|variant| variant_codec(variant) == "mp3" && !variant_preview(variant))
                .max_by_key(|variant| variant_bitrate(variant))
        })
        .or_else(|| {
            variants
                .iter()
                .filter(|variant| !variant_preview(variant))
                .max_by_key(|variant| variant_bitrate(variant))
        })
}

/// The trimmed text between `<name>` and `</name>` in `xml`.
fn xml_tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim())
}

/// The direct `get-mp3` link of one download-info answer, hashed with the fixed salt.
fn direct_mp3(xml: &str) -> Result<String> {
    let host = xml_tag(xml, "host").context("the yandex download info names no host")?;
    let path = xml_tag(xml, "path").context("the yandex download info names no path")?;
    let ts = xml_tag(xml, "ts").context("the yandex download info names no timestamp")?;
    let salt = xml_tag(xml, "s").context("the yandex download info names no salt")?;
    let relative = path.strip_prefix('/').unwrap_or(path);
    let hash: String = Md5::digest(format!("{MP3_SALT}{relative}{salt}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("https://{host}/get-mp3/{hash}/{ts}{path}"))
}

/// The HMAC-SHA256 of `message` under `key`, as RFC 2104 lays it out around SHA-256.
fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    match key.len() > BLOCK {
        true => {
            let digest: Vec<u8> = Sha256::digest(key).iter().copied().collect();
            block[..digest.len()].copy_from_slice(&digest);
        }
        false => block[..key.len()].copy_from_slice(key),
    }
    let mut inner = Sha256::new();
    inner.update(padded(&block, 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(padded(&block, 0x5c));
    outer.update(&inner[..]);
    outer.finalize().iter().copied().collect()
}

/// The key block of HMAC XORed with one pad.
fn padded(block: &[u8; 64], pad: u8) -> [u8; 64] {
    let mut out = *block;
    for byte in &mut out {
        *byte ^= pad;
    }
    out
}

/// A string or number field as text, since Yandex writes ids both ways.
fn scalar(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// At most the first [`ERROR_BODY`] characters of `body`.
fn short(body: &str) -> String {
    body.chars().take(ERROR_BODY).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231() {
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let shown: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            shown,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            STANDARD.encode(&mac),
            "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM="
        );
        // A key longer than the hash block is hashed before it pads.
        let key = [0xaa; 131];
        let mac = hmac_sha256(
            &key,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        let shown: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(
            shown,
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn download_info_builds_the_direct_mp3_link() {
        let xml = "<download-info>\n <host>strm-spb0-2.strm.yandex.net</host>\n <path>/mediadata/1234/5678/abc.mp3</path>\n <ts>1700000000</ts>\n <s>deadbeef</s>\n</download-info>";
        assert_eq!(xml_tag(xml, "host"), Some("strm-spb0-2.strm.yandex.net"));
        assert_eq!(xml_tag(xml, "path"), Some("/mediadata/1234/5678/abc.mp3"));
        assert_eq!(xml_tag(xml, "missing"), None);
        assert_eq!(
            direct_mp3(xml).unwrap(),
            "https://strm-spb0-2.strm.yandex.net/get-mp3/9047b5d24fe2a2be813f67170b625931/1700000000/mediadata/1234/5678/abc.mp3"
        );
        assert!(direct_mp3("<download-info><host>h</host></download-info>").is_err());
    }

    #[test]
    fn the_variant_under_the_quality_cap_is_picked() {
        let variants = vec![
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": true, "downloadInfoUrl": "preview"}),
            json!({"codec": "mp3", "bitrateInKbps": 64, "preview": false, "downloadInfoUrl": "low"}),
            json!({"codec": "mp3", "bitrateInKbps": 192, "preview": false, "downloadInfoUrl": "mid"}),
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "high"}),
            json!({"codec": "aac", "bitrateInKbps": 320, "preview": false, "downloadInfoUrl": "aac"}),
        ];
        let picked = |cap| {
            pick_variant(&variants, cap)
                .and_then(|variant| variant["downloadInfoUrl"].as_str())
                .map(str::to_owned)
        };
        assert_eq!(picked(bitrate_cap(Quality::HiRes)).as_deref(), Some("high"));
        assert_eq!(picked(bitrate_cap(Quality::Normal)).as_deref(), Some("mid"));
        assert_eq!(picked(bitrate_cap(Quality::Low)).as_deref(), Some("low"));
        // A cap under every mp3 still takes the fullest mp3 rather than nothing.
        assert_eq!(picked(32).as_deref(), Some("high"));

        // Only previews offer no mp3, so the fullest other codec is taken; with nothing else
        // there is no variant at all.
        let sparse = vec![
            json!({"codec": "mp3", "bitrateInKbps": 320, "preview": true, "downloadInfoUrl": "preview"}),
            json!({"codec": "aac", "bitrateInKbps": 192, "preview": false, "downloadInfoUrl": "aac"}),
        ];
        assert_eq!(
            pick_variant(&sparse, 320).and_then(|variant| variant["downloadInfoUrl"].as_str()),
            Some("aac")
        );
        assert!(pick_variant(&sparse[..1], 320).is_none());
        assert!(pick_variant(&[], 320).is_none());
    }

    #[test]
    fn a_search_kind_reaches_the_api_in_the_singular() {
        assert_eq!(search_type("tracks"), "track");
        assert_eq!(search_type("album"), "album");
        assert_eq!(search_type("playlists"), "playlist");
        assert_eq!(search_type("all"), "all");
    }

    #[test]
    fn the_token_goes_only_to_yandex_over_https() {
        let allowed =
            |url: &str| reqwest::Url::parse(url).is_ok_and(|parsed| token_allowed(&parsed));
        assert!(allowed("https://api.music.yandex.net/account/status"));
        assert!(allowed("https://storage.mds.yandex.net/download-info/1"));
        assert!(allowed("https://yandex.ru/"));
        assert!(!allowed("http://api.music.yandex.net/"));
        assert!(!allowed("https://yandex.net.evil.com/"));
        assert!(!allowed("https://notyandex.ru/"));
    }

    #[test]
    fn the_device_header_splits_the_id_into_a_uuid() {
        assert_eq!(
            uuid_of("0123456789abcdef0123456789abcdef"),
            "01234567-89ab-cdef-0123-456789abcdef"
        );
        // A short device id leaves the segments past its end empty instead of cutting a
        // character.
        assert_eq!(uuid_of("abc"), "----");
        let header = device_header("0123456789abcdef0123456789abcdef");
        assert!(header.contains("uuid=01234567-89ab-cdef-0123-456789abcdef;"));
        assert!(header.contains(
            "device_id=3eb1bd439947eb762998e566ccc2e099c791118b2f40579cc4f7da2b5061b7f9;"
        ));
        assert!(header.starts_with("manufacturer=; model=; "));
        assert!(header.ends_with("os=win32; os_version=; device_id=3eb1bd439947eb762998e566ccc2e099c791118b2f40579cc4f7da2b5061b7f9; clid=0"));
    }
}
