//! The Yandex Music provider: sign-in with the OAuth device flow, the catalog and library over
//! the Music API, playback through the shared engine, and the FckCensor replacements for censored
//! and blocked tracks.

mod api;
mod auth;
mod censor;
mod client;
mod links;
mod playback;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use music::features::{Qualities, Radio, Stations};
use music::{
    Features, InputSource, MusicProvider, PromptSink, ProviderSession, Shape, SignIn, UserProfile,
};

use crate::censor::Overrides;
use crate::client::YandexClient;

pub struct YandexProvider;

impl YandexProvider {
    pub fn new() -> Self {
        Self
    }

    /// The plain client used before a signed-in session exists, for the OAuth calls and the
    /// override list.
    fn http() -> reqwest::Client {
        music::tls::preconfigure(
            reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .connect_timeout(Duration::from_secs(10))
                .user_agent(agent::named()),
        )
        .build()
        .unwrap_or_default()
    }

    /// Builds the session for `credentials`: loads the censorship replacements, names the
    /// account and hands back the client the provider works through.
    async fn connect(credentials: auth::Credentials) -> Result<ProviderSession> {
        let http = Self::http();
        let censor = Arc::new(Overrides::new());
        censor.load(&http).await;
        let client = YandexClient::new(credentials, censor);
        let (uid, login, _plus) = client
            .account()
            .await
            .context("cannot reach yandex music with that session")?;
        if uid.is_empty() {
            bail!("yandex music did not name the account");
        }
        client.set_account(&uid, &login);
        auth::store(&client.credentials()).context("cannot store the yandex credentials")?;
        let profile = client_profile(&client, &uid, &login).await;
        Ok(session(client, profile))
    }

    async fn restore_stored() -> Result<Option<ProviderSession>> {
        let Some(mut credentials) = auth::load() else {
            return Ok(None);
        };
        let http = Self::http();
        if auth::stale(&credentials)
            && let Some(refresh) = &credentials.refresh
        {
            match auth::refresh(&http, refresh).await {
                Ok(fresh) => {
                    let mut renewed = fresh;
                    renewed.uid = credentials.uid.clone();
                    renewed.login = credentials.login.clone();
                    renewed.device_id = credentials.device_id.clone();
                    auth::store(&renewed).context("cannot store the renewed yandex credentials")?;
                    credentials = renewed;
                }
                Err(error) => {
                    log::warn!("yandex: cannot renew the stored session: {error:#}");
                }
            }
        }
        match Self::connect(credentials).await {
            Ok(session) => Ok(Some(session)),
            Err(error) if music::trouble::offline(&format!("{error:#}")) => Err(error),
            Err(error) => {
                log::warn!("yandex: the stored session is no longer usable: {error:#}");
                Ok(None)
            }
        }
    }
}

impl Default for YandexProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// What the profile says about the account, fetched from its own about page.
async fn client_profile(client: &YandexClient, uid: &str, login: &str) -> UserProfile {
    let (name, avatar) = client.about().await.unwrap_or_default();
    UserProfile {
        id: uid.to_owned(),
        page: None,
        display_name: match name.is_empty() {
            true => login.to_owned(),
            false => name,
        },
        avatar,
    }
}

fn session(client: YandexClient, profile: UserProfile) -> ProviderSession {
    let api = Arc::new(client.clone());
    ProviderSession {
        profile,
        playback: playback::factory(client),
        shape: Shape::Saved,
        authenticated: true,
        features: Features::default()
            .with::<dyn Stations>(api.clone())
            .with::<dyn Radio>(api.clone())
            .fact(Qualities(playback::QUALITIES)),
        api,
    }
}

#[async_trait]
impl MusicProvider for YandexProvider {
    fn name(&self) -> &'static str {
        "Yandex Music"
    }

    fn slug(&self) -> &'static str {
        "yandex"
    }

    fn reach(&self) -> Option<String> {
        Some("api.music.yandex.net".to_owned())
    }

    fn link(&self, link: &str) -> Option<music::link::Linked> {
        links::read(link)
    }

    fn sign_in_options(&self) -> Vec<SignIn> {
        vec![SignIn::Default]
    }

    fn stored(&self) -> bool {
        auth::load().is_some()
    }

    fn public_art(&self) -> bool {
        // covers and avatars live on avatars.yandex.net, open to anyone with the url
        true
    }

    async fn restore(&self) -> Result<Option<ProviderSession>> {
        Self::restore_stored().await
    }

    async fn sign_in(
        &self,
        method: SignIn,
        prompt: PromptSink,
        _input: InputSource,
    ) -> Result<ProviderSession> {
        match method {
            SignIn::Default => {
                let http = Self::http();
                let credentials = auth::device_flow(&http, &prompt).await?;
                let censor = Arc::new(Overrides::new());
                censor.load(&http).await;
                let client = YandexClient::new(credentials, censor);
                let (uid, login, _plus) = client
                    .account()
                    .await
                    .context("cannot sign in to yandex music")?;
                if uid.is_empty() {
                    bail!("yandex music did not name the account");
                }
                client.set_account(&uid, &login);
                auth::store(&client.credentials())
                    .context("cannot store the yandex credentials")?;
                let profile = client_profile(&client, &uid, &login).await;
                Ok(session(client, profile))
            }
            SignIn::Anonymous => bail!("yandex music has no anonymous sign-in"),
            SignIn::Secret => bail!("yandex music signs in with a device code only"),
            SignIn::Path(_) => bail!("yandex music does not sign in with a folder path"),
            SignIn::Credentials { .. } => {
                bail!("yandex music does not sign in with a server address")
            }
        }
    }

    fn sign_out(&self) {
        auth::forget();
    }
}
