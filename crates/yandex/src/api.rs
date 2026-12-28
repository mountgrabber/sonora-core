//! The Yandex Music catalogue and library: search, albums, artists, playlists, likes, the saved
//! collection and the wave radio.

use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use music::features::{Radio, Stations};
use music::{
    Album, AlbumDetail, Artist, ArtistProfile, GenreItem, GenreSection, HomeFeed, ItemId,
    MediaKind, MusicApi, Playlist, PlaylistDetail, SavedArtist, Station, Track, UserProfile,
};
use serde_json::{Value, json};

use crate::censor;
use crate::client::YandexClient;
use crate::wire;

/// Splits a playlist id kept as `owner:kind` into its two halves.
fn playlist_parts(id: &str) -> Result<(&str, &str)> {
    match id.split_once(':') {
        Some((owner, kind)) if !owner.is_empty() && !kind.is_empty() => Ok((owner, kind)),
        _ => bail!("the yandex playlist id {id} is not owner:kind"),
    }
}

/// The results array of one search kind: `result.<kind>.results`.
fn search_results(value: &Value, kind: &str) -> Vec<Value> {
    value
        .get(kind)
        .and_then(|part| part.get("results"))
        .and_then(|rows| rows.as_array())
        .cloned()
        .unwrap_or_default()
}

/// The name an artist object goes by, after its FckCensor override when it names one.
fn artist_name(artist: &Value, overrides: Option<&Value>) -> String {
    overrides
        .and_then(|fields| fields.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| artist.get("name").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// The raw cover uri of an artist object, its FckCensor override first.
fn artist_cover_uri(artist: &Value, overrides: Option<&Value>) -> Option<String> {
    let overridden = overrides.and_then(censor::cover_uri).map(str::to_owned);
    let raw = artist
        .pointer("/cover/uri")
        .or_else(|| artist.get("ogImage"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    overridden.or(raw)
}

#[async_trait]
impl MusicApi for YandexClient {
    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        let path = match kind {
            MediaKind::Track => format!("track/{id}"),
            MediaKind::Album => format!("album/{id}"),
            MediaKind::Artist => format!("artist/{id}"),
            MediaKind::Playlist => {
                let (owner, kind) = id.split_once(':')?;
                format!("users/{owner}/playlists/{kind}")
            }
        };
        Some(format!("https://music.yandex.ru/{path}"))
    }

    async fn profile(&self) -> Result<UserProfile> {
        let (name, avatar) = self.about().await?;
        Ok(UserProfile {
            id: self.uid(),
            page: None,
            display_name: match name.is_empty() {
                true => self.login(),
                false => name,
            },
            avatar,
        })
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let info = self.artist_info_raw(artist_id).await?;
        let artist = info
            .get("artist")
            .ok_or_else(|| anyhow!("the yandex artist response names no artist"))?;
        let overrides = self.censor().artist_override(artist_id);
        let cover_uri = artist_cover_uri(artist, overrides.as_ref());
        let tracks = self.artist_tracks_raw(artist_id).await.unwrap_or_default();
        let mut top_tracks: Vec<Track> = tracks
            .iter()
            .filter_map(|track| wire::track(track, self.censor()))
            .take(10)
            .collect();
        // FckCensor adds tracks to an artist page that Yandex does not list there.
        let insertions = self.censor().artist_insertions(artist_id);
        if !insertions.is_empty() {
            let known: HashSet<&str> = top_tracks
                .iter()
                .filter_map(|track| track.id.as_ref()?.provider())
                .collect();
            let missing: Vec<String> = insertions
                .into_iter()
                .filter(|id| !known.contains(id.as_str()))
                .collect();
            if !missing.is_empty()
                && let Ok(raw_tracks) = self.tracks_by_id(&missing).await
            {
                top_tracks.extend(
                    raw_tracks
                        .iter()
                        .filter_map(|track| wire::track(track, self.censor())),
                );
            }
        }
        let albums: Vec<Album> = self
            .artist_albums_raw(artist_id)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|album| wire::album(album, self.censor()))
            .collect();
        Ok(Artist {
            name: artist_name(artist, overrides.as_ref()),
            cover_large: cover_uri.as_deref().map(|uri| wire::pic(uri, 600)),
            banner: cover_uri.as_deref().map(|uri| wire::pic(uri, 1000)),
            biography: artist
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned),
            monthly_listeners: info
                .pointer("/stats/lastMonthListeners")
                .and_then(Value::as_u64),
            followers: None,
            top_tracks,
            albums: music::newest_first(albums),
            upcoming_release: None,
        })
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        let info = self.artist_info_raw(artist_id).await?;
        let artist = info
            .get("artist")
            .ok_or_else(|| anyhow!("the yandex artist response names no artist"))?;
        let overrides = self.censor().artist_override(artist_id);
        let cover_uri = artist_cover_uri(artist, overrides.as_ref());
        Ok(ArtistProfile {
            name: artist_name(artist, overrides.as_ref()),
            cover_large: cover_uri.as_deref().map(|uri| wire::pic(uri, 600)),
            biography: artist
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned),
        })
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        let mut covers = HashMap::new();
        for id in ids {
            let Ok(info) = self.get(&format!("/artists/{id}/brief-info"), &[]).await else {
                continue;
            };
            let Some(uri) = artist_cover_uri(
                info.get("artist").unwrap_or(&Value::Null),
                self.censor().artist_override(&id).as_ref(),
            ) else {
                continue;
            };
            covers.insert(id, wire::pic(&uri, 300));
        }
        Ok(covers)
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let saved = self.saved_track_ids().await?;
        if saved.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = saved.iter().map(|(id, _, _)| id.clone()).collect();
        let raw = self.tracks_by_id(&ids).await?;
        let parsed: HashMap<String, Track> = raw
            .iter()
            .filter_map(|value| wire::track(value, self.censor()))
            .filter_map(|track| {
                let id = track.id.as_ref()?.provider()?.to_owned();
                Some((id, track))
            })
            .collect();
        let mut tracks: Vec<Track> = Vec::with_capacity(saved.len());
        for (id, _, stamp) in saved {
            if let Some(mut track) = parsed.get(&id).cloned() {
                track.added_at = stamp;
                tracks.push(track);
            }
        }
        Ok(tracks)
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        let raw = self.track_raw(track_id).await?;
        let album = raw.pointer("/albums/0/id").and_then(|id| match id {
            Value::Number(number) => Some(number.to_string()),
            Value::String(text) => Some(text.clone()),
            _ => None,
        });
        let full = match album {
            Some(album) => format!("{track_id}:{album}"),
            None => track_id.to_owned(),
        };
        self.like_track(&full, saved).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let raw = self.track_raw(track_id).await?;
        wire::track(&raw, self.censor())
            .ok_or_else(|| anyhow!("the yandex track {track_id} is unknown"))
    }

    async fn credits(&self, _track_id: &str) -> Result<Vec<music::Credit>> {
        Ok(Vec::new())
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let uid = self.uid();
        let mut raw = self.playlists_raw().await?;
        if let Ok(liked) = self.playlist_raw(&uid, "3").await {
            raw.insert(0, liked);
        }
        Ok(raw
            .iter()
            .filter_map(|value| wire::playlist(value, &uid))
            .collect())
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        let created = self.create_playlist(name).await?;
        let uid = self.uid();
        let playlist = wire::playlist(&created, &uid)
            .ok_or_else(|| anyhow!("yandex music returned no new playlist"))?;
        Ok(playlist.id.as_str().to_owned())
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        let (_, kind) = playlist_parts(playlist_id)?;
        self.rename_playlist(kind, name).await
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let (_, kind) = playlist_parts(playlist_id)?;
        self.delete_playlist(kind).await
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        self.like_entity("playlists", playlist_id, false).await
    }

    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        self.like_entity("playlists", playlist_id, true).await
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let (_, kind) = playlist_parts(playlist_id)?;
        let raw = self.track_raw(track_id).await?;
        let album = raw.pointer("/albums/0/id").and_then(|id| match id {
            Value::Number(number) => Some(number.to_string()),
            Value::String(text) => Some(text.clone()),
            _ => None,
        });
        let mut item = json!({ "id": track_id });
        if let Some(album) = album {
            item["albumId"] = json!(album);
        }
        let op = json!({ "op": "insert", "at": 0, "tracks": [item] });
        self.playlist_change(kind, &op).await
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        let (owner, kind) = playlist_parts(playlist_id)?;
        let snapshot = self.playlist_raw(owner, kind).await?;
        let entries = snapshot
            .get("tracks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let at = entries
            .iter()
            .position(|entry| {
                let id = entry
                    .get("id")
                    .or_else(|| entry.pointer("/track/id"))
                    .and_then(|id| match id {
                        Value::String(text) => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    });
                id.as_deref() == Some(track_id)
            })
            .ok_or_else(|| anyhow!("the track {track_id} is not in the yandex playlist"))?;
        let album = entries
            .get(at)
            .and_then(|entry| entry.get("albumId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut item = json!({ "id": track_id });
        if let Some(album) = album {
            item["albumId"] = json!(album);
        }
        let op = json!({ "op": "delete", "from": at, "to": at + 1, "tracks": [item] });
        self.playlist_change(kind, &op).await
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        let ids = self.liked_album_ids().await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let raw = self.album_list_raw(&ids).await?;
        let parsed: HashMap<String, Album> = raw
            .iter()
            .filter_map(|value| wire::album(value, self.censor()))
            .map(|album| (album.id.as_str().to_owned(), album))
            .collect();
        Ok(ids
            .iter()
            .filter_map(|id| parsed.get(id).cloned())
            .collect())
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.like_entity("albums", album_id, saved).await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        let raw = self.liked_artists_raw().await?;
        Ok(raw
            .iter()
            .filter_map(|value| wire::saved_artist(value, self.censor()))
            .collect())
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.like_entity("artists", artist_id, saved).await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let raw = self.album_raw(album_id).await?;
        let album = wire::album(&raw, self.censor())
            .ok_or_else(|| anyhow!("the yandex album {album_id} is unknown"))?;
        let tracks: Vec<Track> = match self.censor().album_volume_ids(album_id) {
            Some(volumes) => {
                let ids: Vec<String> = volumes.into_iter().flatten().collect();
                let raw_tracks = self.tracks_by_id(&ids).await.unwrap_or_default();
                let parsed: HashMap<String, Track> = raw_tracks
                    .iter()
                    .filter_map(|value| wire::track(value, self.censor()))
                    .filter_map(|track| {
                        let id = track.id.as_ref()?.provider()?.to_owned();
                        Some((id, track))
                    })
                    .collect();
                ids.iter()
                    .filter_map(|id| parsed.get(id).cloned())
                    .collect()
            }
            None => wire::album_volumes(&raw)
                .iter()
                .filter_map(|track| wire::track(track, self.censor()))
                .collect(),
        };
        Ok(AlbumDetail {
            album,
            tracks,
            release_at: None,
        })
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        Ok(self.album(album_id).await?.tracks)
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let (owner, kind) = playlist_parts(playlist_id)?;
        let raw = self.playlist_raw(owner, kind).await?;
        let uid = self.uid();
        let playlist = wire::playlist(&raw, &uid)
            .ok_or_else(|| anyhow!("the yandex playlist {playlist_id} is unknown"))?;
        let entries = raw
            .get("tracks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut slots: Vec<Option<Track>> = vec![None; entries.len()];
        let mut missing: Vec<(usize, String)> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            if let Some(track) = entry
                .get("track")
                .filter(|track| !track.is_null())
                .and_then(|track| wire::track(track, self.censor()))
            {
                slots[index] = Some(track);
                continue;
            }
            let id = entry
                .get("id")
                .or_else(|| entry.pointer("/track/id"))
                .and_then(|id| match id {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    _ => None,
                });
            if let Some(id) = id {
                missing.push((index, id));
            }
        }
        if !missing.is_empty() {
            let ids: Vec<String> = missing.iter().map(|(_, id)| id.clone()).collect();
            let raw_tracks = self.tracks_by_id(&ids).await.unwrap_or_default();
            let parsed: HashMap<String, Track> = raw_tracks
                .iter()
                .filter_map(|value| wire::track(value, self.censor()))
                .filter_map(|track| {
                    let id = track.id.as_ref()?.provider()?.to_owned();
                    Some((id, track))
                })
                .collect();
            for (index, id) in missing {
                if let Some(track) = parsed.get(&id) {
                    slots[index] = Some(track.clone());
                }
            }
        }
        Ok(PlaylistDetail {
            playlist,
            tracks: slots.into_iter().flatten().collect(),
            continuation: None,
        })
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        Ok(self.playlist(playlist_id).await?.tracks)
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        let detail = self.playlist(playlist_id).await?;
        let mut covers: Vec<String> = detail.playlist.cover.into_iter().collect();
        covers.extend(
            detail
                .tracks
                .iter()
                .filter_map(|track| track.cover.as_deref().map(str::to_owned)),
        );
        Ok(music::distinct_cover_urls(
            covers.iter().map(String::as_str),
            wanted,
        ))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let found = self
            .search_raw(query, "tracks")
            .await
            .context("cannot search yandex tracks")?;
        Ok(search_results(&found, "tracks")
            .iter()
            .filter_map(|value| wire::track(value, self.censor()))
            .collect())
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let found = self
            .search_raw(query, "albums")
            .await
            .context("cannot search yandex albums")?;
        Ok(search_results(&found, "albums")
            .iter()
            .filter_map(|value| wire::album(value, self.censor()))
            .collect())
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let found = self
            .search_raw(query, "playlists")
            .await
            .context("cannot search yandex playlists")?;
        let uid = self.uid();
        Ok(search_results(&found, "playlists")
            .iter()
            .filter_map(|value| wire::playlist(value, &uid))
            .collect())
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        let found = self
            .search_raw(query, "artists")
            .await
            .context("cannot search yandex artists")?;
        Ok(search_results(&found, "artists")
            .iter()
            .filter_map(|value| wire::saved_artist(value, self.censor()))
            .collect())
    }

    /// The radio tiles Yandex puts on its home page, «Моя волна» first, as station cards for
    /// Sonora's Stations shelf.
    async fn home(&self) -> Result<HomeFeed> {
        let mut stations: Vec<GenreItem> = self
            .rotor_dashboard()
            .await
            .unwrap_or_else(|error| {
                log::warn!("yandex: no radio tiles for the home feed: {error:#}");
                Vec::new()
            })
            .iter()
            .filter_map(|item| wire::station(item).map(GenreItem::Station))
            .collect();
        // «Любимое» sits right after «Моя волна»: the same wave tuned for familiar and liked
        // tracks, as a station of its own.
        if let Some(at) = stations.iter().position(
            |item| matches!(item, GenreItem::Station(station) if station.id.as_str() == WAVE),
        ) && let Some(GenreItem::Station(wave)) = stations.get(at)
        {
            stations.insert(
                at + 1,
                GenreItem::Station(Station {
                    id: ItemId::provider(WAVE_FAVORITE),
                    name: FAVORITE_NAME.to_owned(),
                    cover: wave.cover.clone(),
                }),
            );
        }
        let sections = match stations.is_empty() {
            true => Vec::new(),
            false => vec![GenreSection {
                title: "Radio".to_owned(),
                items: stations,
                more: None,
            }],
        };
        Ok(HomeFeed {
            sections,
            ..HomeFeed::default()
        })
    }
}

/// The Yandex stations: «Моя волна» and the radio's genre tiles, each a rotor session that goes
/// on with its id.
#[async_trait]
impl Stations for YandexClient {
    async fn station(&self, station_id: &str) -> Result<Station> {
        let listed = |items: &[Value]| -> Option<Station> {
            items
                .iter()
                .filter_map(wire::station)
                .find(|station| station.id.as_str() == station_id)
        };
        let dashboard = self.rotor_dashboard().await.unwrap_or_default();
        if station_id == WAVE_FAVORITE {
            let wave = dashboard
                .iter()
                .filter_map(wire::station)
                .find(|station| station.id.as_str() == WAVE)
                .context("yandex describes no wave")?;
            return Ok(Station {
                id: ItemId::provider(WAVE_FAVORITE),
                name: FAVORITE_NAME.to_owned(),
                cover: wave.cover,
            });
        }
        if let Some(station) = listed(&dashboard) {
            return Ok(station);
        }
        let all = self.rotor_stations().await?;
        listed(&all).with_context(|| format!("yandex describes no station {station_id}"))
    }

    fn share_url(&self, station_id: &str) -> Option<String> {
        // Personal waves and ad-hoc playlist or joint stations are nobody else's to open.
        if matches!(
            station_id.split(':').next(),
            Some("user" | "multivibe" | "playlist")
        ) {
            return None;
        }
        Some(format!(
            "https://music.yandex.ru/radio/station/{station_id}"
        ))
    }

    /// A stretch of `station_id`: a fresh rotor session timed to the account's wave settings
    /// for «Моя волна», or one seeded from the station id itself. The continuation token is the
    /// session and the tail of what it already dealt out, joined by `|`, so the session is asked
    /// to go on after those tracks.
    async fn stretch(
        &self,
        station_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (value, session, mut heard) = match from {
            Some(token) => {
                let (session, queue) = token.split_once('|').unwrap_or((token, ""));
                let queue: Vec<String> = queue
                    .split(',')
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect();
                let batch = self
                    .rotor_session_tracks(session, &queue)
                    .await
                    .context("cannot fetch the next station stretch")?;
                (batch, session.to_owned(), queue)
            }
            None => {
                // A station id is its seeds: `user:onyourwave` alone is the plain wave,
                // `user:onyourwave,settingDiversity:favorite` the one tuned for favourites.
                let seeds = station_seeds(station_id);
                let created = self
                    .rotor_session_new(&seeds)
                    .await
                    .context("cannot start the yandex station")?;
                let session = wave_session_id(&created).unwrap_or_default();
                (created, session, Vec::new())
            }
        };
        let tracks = wave_tracks(&value, self.censor());
        if tracks.is_empty() {
            bail!("the yandex station returned no tracks");
        }
        if session.is_empty() {
            return Ok((tracks, None));
        }
        heard.extend(
            tracks
                .iter()
                .filter_map(|track| track.provider_id().map(str::to_owned)),
        );
        let skip = heard.len().saturating_sub(WAVE_QUEUE);
        let queue = heard[skip..].join(",");
        Ok((tracks, Some(format!("{session}|{queue}"))))
    }
}

/// The id Yandex gives «Моя волна», the account's personal radio station.
const WAVE: &str = "user:onyourwave";

/// The wave tuned to familiar and liked tracks: `settingDiversity:favorite`, the app's
/// «Больше знакомых и любимых треков». A station id is its comma-separated seeds, so this is
/// the wave seeded with that setting.
const WAVE_FAVORITE: &str = "user:onyourwave,settingDiversity:favorite";

/// What the «Любимое» card of the wave is called.
const FAVORITE_NAME: &str = "Любимое";

/// The seeds a station id stands for: its comma-separated parts.
fn station_seeds(station_id: &str) -> Vec<String> {
    station_id
        .split(',')
        .filter(|seed| !seed.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How many of the tracks a station already dealt out its continuation token carries back so
/// the next stretch goes on after them.
const WAVE_QUEUE: usize = 25;

/// The session id a wave answer names, whatever type the api gives it.
fn wave_session_id(answer: &Value) -> Option<String> {
    answer
        .get("radioSessionId")
        .or_else(|| answer.get("sessionId"))
        .and_then(|id| match id {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .filter(|id| !id.is_empty())
}

/// The tracks of a wave answer: every `sequence` entry's `track`, through the FckCensor layer.
fn wave_tracks(answer: &Value, censor: &censor::Overrides) -> Vec<Track> {
    answer
        .get("sequence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("track"))
        .filter_map(|track| wire::track(track, censor))
        .collect()
}

/// The wave radio: `track_radio` seeds a rotor session with the track and keeps paging through it.
#[async_trait]
impl Radio for YandexClient {
    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (value, session) = match from {
            Some(session) => {
                let batch = self
                    .rotor_session_tracks(session, &[])
                    .await
                    .context("cannot fetch the next wave stretch")?;
                (batch, session.to_owned())
            }
            None => {
                let seed = format!("track:{track_id}");
                let created = self
                    .rotor_session_new(&[seed])
                    .await
                    .context("cannot start the yandex wave")?;
                let session = wave_session_id(&created).unwrap_or_default();
                (created, session)
            }
        };
        let tracks = wave_tracks(&value, self.censor());
        if tracks.is_empty() {
            bail!("the yandex wave returned no tracks");
        }
        Ok((
            tracks,
            match session.is_empty() {
                true => None,
                false => Some(session),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{WAVE, WAVE_FAVORITE, station_seeds};

    #[test]
    fn a_station_id_splits_into_its_seeds() {
        assert_eq!(station_seeds(WAVE), ["user:onyourwave"]);
        assert_eq!(
            station_seeds(WAVE_FAVORITE),
            ["user:onyourwave", "settingDiversity:favorite"]
        );
        assert_eq!(station_seeds("genre:rap"), ["genre:rap"]);
        assert_eq!(station_seeds(""), Vec::<String>::new());
    }
}
