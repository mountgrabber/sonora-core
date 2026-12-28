//! Playback for Yandex Music: what [`engine`] needs that is Yandex's own.
//!
//! A track streams through [`sound::stream`] as the plain file Yandex serves it in, FLAC or MP3,
//! and rodio decodes it. A track FckCensor replaces for a censored or blocked one plays the
//! replacement audio instead of what the account's stream gives, and reports the length the
//! replacement runs. The threads, the queue, the preload and the gapless join are the engine's.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use engine::{self, Fetch};
use music::vault::Recording;
use music::{Ask, Encoding, Offer, PlaybackFactory, Quality, TrackId};
use sound::decode::{self, Decoded, Media};
use sound::ranged;
use sound::stream::{Plain, Stream};

use crate::client::YandexClient;

/// What Yandex Music serves: lossless FLAC and MP3.
pub(crate) const QUALITIES: &[Offer] = &[
    Offer {
        quality: Quality::Lossless,
        encoding: Encoding::Flac {
            depth: 16,
            rate: 44100,
        },
        up_to: true,
    },
    Offer {
        quality: Quality::High,
        encoding: Encoding::Mp3 { kbps: 320 },
        up_to: true,
    },
    Offer {
        quality: Quality::Normal,
        encoding: Encoding::Mp3 { kbps: 192 },
        up_to: true,
    },
    Offer {
        quality: Quality::Low,
        encoding: Encoding::Mp3 { kbps: 128 },
        up_to: true,
    },
];

/// A track downloading, and what is known of its length and encoding. A track Yandex serves
/// tells its length only through the decoder; a FckCensor replacement comes with one.
#[derive(Clone)]
pub(crate) struct Loaded {
    stream: Stream<Plain>,
    duration: Option<Duration>,
    encoding: Option<Encoding>,
}

/// Starts the playback engine for a signed-in session.
pub(crate) fn factory(client: YandexClient) -> Arc<dyn PlaybackFactory> {
    engine::factory(move |_config| Yandex {
        client: client.clone(),
    })
}

struct Yandex {
    client: YandexClient,
}

#[async_trait]
impl Fetch for Yandex {
    type Loaded = Loaded;

    fn name(&self) -> &'static str {
        "yandex"
    }

    /// Plays the FckCensor replacement of a censored or blocked track when there is one, and
    /// otherwise asks Yandex for the stream at the level asked for, stepping down by itself when
    /// the account or the track does not reach that far.
    async fn load(&self, track: &TrackId, ask: Ask) -> Result<Loaded> {
        let id = track.require_provider()?;
        if let Some(url) = self.client.censor().player_url(id) {
            let response = self
                .client
                .open_audio(&url)
                .await
                .context(format!("cannot open the replacement audio of {id}"))?;
            let total = response.content_length();
            let stream = Stream::pulling(Recording::through(response), total, Plain)
                .primed()
                .await
                .context(format!("cannot start the replacement audio of {id}"))?;
            log::debug!("playback: {id} plays the fckcensor replacement");
            return Ok(Loaded {
                stream,
                duration: self
                    .client
                    .censor()
                    .player_duration_ms(id)
                    .map(Duration::from_millis),
                encoding: None,
            });
        }
        let (url, format) = self.client.stream_url(id, ask.quality).await?;
        let response = self.client.open_audio(&url).await?;
        let total = response.content_length();
        let stream = Stream::pulling(Recording::through(response), total, Plain)
            .primed()
            .await
            .context(format!("cannot start the yandex track {id}"))?;
        let encoding = encoding(&format, &stream);
        log::debug!("playback: {id} streams as {format}");
        Ok(Loaded {
            stream,
            duration: None,
            encoding,
        })
    }

    fn length(&self, loaded: &Loaded) -> Option<Duration> {
        loaded.duration
    }

    fn encoding(&self, loaded: &Loaded) -> Option<Encoding> {
        loaded.encoding
    }

    async fn downloaded(&self, loaded: &Loaded) {
        loaded.stream.finished().await;
    }

    fn progress(&self, loaded: &Loaded) -> Option<f32> {
        let total = loaded.stream.total().filter(|total| *total > 0)?;
        Some(loaded.stream.arrived() as f32 / total as f32)
    }

    /// Every seek opens a second decoder over the same download, since the bytes already
    /// arriving let it start at the target without a second fetch.
    fn reopen_to_seek(&self) -> bool {
        true
    }

    /// Builds a decoder over the stream and places it at `at`. The bytes past the preroll are
    /// still arriving, so this only reads the header, and the decoder waits for the rest as it
    /// plays.
    fn open(&self, track: &TrackId, loaded: &Loaded, at: Duration) -> Option<Decoded> {
        let id = track.provider()?;
        let mut builder = decode::builder()
            .with_data(Media::new(loaded.stream.reader()))
            .with_seekable(true);
        if let Some(total) = loaded.stream.total() {
            builder = builder.with_byte_len(total);
        }
        let mut decoder = builder
            .build()
            .inspect_err(|error| {
                log::warn!("playback: cannot decode the yandex track {id}: {error}")
            })
            .ok()?;
        if !at.is_zero()
            && let Err(error) = rodio::Source::try_seek(&mut decoder, at)
        {
            log::warn!(
                "playback: cannot start the yandex track {id} at {}s: {error}",
                at.as_secs()
            );
        }
        Some(Decoded::new(decoder))
    }
}

/// How a stream Yandex serves as `format` is encoded. A FLAC stream's bit depth and rate are read
/// from its own header, since a lossless one may come at any depth and rate its level offers.
fn encoding(format: &str, stream: &Stream) -> Option<Encoding> {
    if format.starts_with("FLAC") {
        let (depth, rate) = stream
            .with(|_, spool| ranged::flac_format(spool))
            .flatten()?;
        return Some(Encoding::Flac { depth, rate });
    }
    mp3_kbps(format).map(|kbps| Encoding::Mp3 { kbps })
}

/// The bit rate of an MP3 stream from the format label Yandex names it by, such as `320` in
/// `MP3 320`. `None` for a label of another format or one that names no bit rate.
fn mp3_kbps(format: &str) -> Option<u32> {
    let kbps = format.strip_prefix("MP3")?.trim().parse().ok()?;
    (kbps > 0).then_some(kbps)
}

#[cfg(test)]
mod tests {
    use music::{Encoding, Quality};

    use super::{QUALITIES, mp3_kbps};

    #[test]
    fn an_mp3_label_names_its_bit_rate() {
        assert_eq!(mp3_kbps("MP3 320"), Some(320));
        assert_eq!(mp3_kbps("MP3 128"), Some(128));
        assert_eq!(mp3_kbps("MP3"), None, "no bit rate named");
        assert_eq!(mp3_kbps("MP3 0"), None, "a bit rate of nothing");
        assert_eq!(mp3_kbps("MP3 high"), None, "not a number");
        assert_eq!(mp3_kbps("FLAC"), None, "another format");
    }

    #[test]
    fn every_offer_reads_back_from_the_label_yandex_names_it_by() {
        for offer in QUALITIES {
            match offer.encoding {
                Encoding::Flac { depth, rate } => {
                    assert_eq!(
                        (offer.quality, depth, rate),
                        (Quality::Lossless, 16, 44_100)
                    );
                }
                Encoding::Mp3 { kbps } => {
                    let label = format!("MP3 {kbps}");
                    assert_eq!(mp3_kbps(&label), Some(kbps), "{label}");
                }
                other => panic!("yandex serves no {other:?}"),
            }
        }
    }
}
