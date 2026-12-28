//! Yandex Music's JSON turned into the app's models.
//!
//! Every read is tolerant: a field Yandex leaves out or sets to `null` falls back to the model's
//! default rather than failing the row. Tracks, albums and artists pass through the FckCensor
//! overrides first, so a censored item reads as the replacement names it.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use music::{
    Album, ArtistRef, CoverOrigin, ItemId, Playlist, ReleaseDate, ReleaseType, SavedArtist,
    Station, Track, TrackId, TrackMeta, calendar,
};
use serde_json::Value;

use crate::censor::Overrides;

/// The square sizes Yandex serves for a cover under `get-music-content`.
const SIZES: [u32; 11] = [50, 100, 150, 200, 300, 400, 460, 600, 700, 800, 1000];

/// The square sizes Yandex serves for a picture under `get-music-misc`, which refuses every
/// other size.
const MISC_SIZES: [u32; 16] = [
    30, 40, 50, 75, 80, 100, 150, 160, 200, 300, 400, 460, 600, 700, 800, 1000,
];

/// A Yandex picture address at about `size` pixels square.
///
/// Yandex writes a cover as a host and path ending in `%%`, which is where the size goes, and
/// only serves the sizes its own list holds, so the smallest listed size covering `size` goes
/// in instead. An address that already names its size is returned as it is.
pub(crate) fn pic(uri: &str, size: u32) -> String {
    let uri = uri.trim();
    if uri.is_empty() {
        return String::new();
    }
    if !uri.contains("%%") && uri.contains("://") {
        return uri.to_owned();
    }
    let path = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("http://"))
        .unwrap_or(uri);
    let sizes: &[u32] = match path.contains("/get-music-misc/") {
        true => &MISC_SIZES,
        false => &SIZES,
    };
    let side = sizes
        .iter()
        .copied()
        .find(|side| *side >= size)
        .unwrap_or(1000);
    format!("https://{}", path.replace("%%", &format!("{side}x{side}")))
}

/// A radio station as `/rotor/stations/dashboard` and `/rotor/stations/list` describe it. Each
/// entry wraps its station in a `station` object whose `id` is `{type, tag}`, as in
/// `{"type": "user", "tag": "onyourwave"}`, though a flat `{id, name}` object is read too.
pub(crate) fn station(value: &Value) -> Option<Station> {
    let object = value.get("station").unwrap_or(value);
    let id = match object.get("id")? {
        Value::String(text) => text.clone(),
        id => {
            let kind = id.get("type").and_then(Value::as_str)?;
            let tag = id.get("tag").and_then(Value::as_str)?;
            format!("{kind}:{tag}")
        }
    };
    let name = object.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    let cover = object
        .get("fullImageUrl")
        .and_then(Value::as_str)
        .or_else(|| object.pointer("/icon/imageUrl").and_then(Value::as_str))
        .or_else(|| object.get("icon").and_then(Value::as_str))
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
        .map(|uri| pic(uri, 400));
    Some(Station {
        id: ItemId::provider(id),
        name: name.to_owned(),
        cover,
    })
}

/// One track, with the FckCensor override of its id merged over the raw object first. An
/// override of the track's album reaches it too: its cover fills in for a track that names no
/// cover of its own, and its artists replace the track's when flagged.
///
/// Yandex marks a removed track it reuploaded under another name and artists with a
/// `substituted` block holding the original title, artists and warning. The track reads through
/// that block, keeping the reupload's id and availability because its stream is what plays,
/// while the original album is the FckCensor album override whose `volumes` list it.
pub(crate) fn track(value: &Value, censor: &Overrides) -> Option<Track> {
    let id = value.get("id").and_then(text_of)?;
    let substituted = value.get("substituted").filter(|block| block.is_object());
    let base = match substituted {
        Some(block) => {
            let mut merged = block.clone();
            if let Some(target) = merged.as_object_mut() {
                if let Some(raw_id) = value.get("id") {
                    target.insert("id".to_owned(), raw_id.clone());
                }
                if let Some(available) = value.get("available") {
                    target.insert("available".to_owned(), available.clone());
                }
                if target.get("coverUri").is_none_or(Value::is_null)
                    && let Some(cover) = value.get("coverUri")
                {
                    target.insert("coverUri".to_owned(), cover.clone());
                }
                if target
                    .get("albums")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
                    && let Some(albums) = value.get("albums")
                {
                    target.insert("albums".to_owned(), albums.clone());
                }
            }
            Cow::Owned(merged)
        }
        None => Cow::Borrowed(value),
    };
    let track_override = censor.track_override(&id);
    let override_artists = track_override
        .as_ref()
        .and_then(|fields| fields.get("artists"))
        .and_then(Value::as_array)
        .is_some_and(|artists| !artists.is_empty());
    let override_cover = track_override
        .as_ref()
        .and_then(crate::censor::cover_uri)
        .map(str::to_owned);
    let merged = overlaid(
        &base,
        track_override,
        &["version", "available", "ogImage", "error", "artists"],
    );
    let substituted_album = match substituted {
        Some(_) => censor.album_of_track(&id),
        None => None,
    };
    let raw_album_id = merged.pointer("/albums/0/id").and_then(text_of);
    let album_override = substituted_album
        .as_deref()
        .or(raw_album_id.as_deref())
        .and_then(|album_id| censor.album_override(album_id));
    // FckCensor's spoofTrack: an album flagged `replaceArtistsInAlbumVolumes` lends its artists
    // to its tracks whose own override names none, and its cover fills in below.
    let merged = match &album_override {
        Some(album)
            if !override_artists
                && album
                    .pointer("/__fckCensor/replaceArtistsInAlbumVolumes")
                    .and_then(Value::as_bool)
                    == Some(true)
                && album
                    .get("artists")
                    .and_then(Value::as_array)
                    .is_some_and(|artists| !artists.is_empty()) =>
        {
            let mut replaced = merged.into_owned();
            if let Some(target) = replaced.as_object_mut() {
                target.insert(
                    "artists".to_owned(),
                    album.get("artists").cloned().unwrap_or_default(),
                );
            }
            Cow::Owned(replaced)
        }
        _ => merged,
    };
    let title = merged.get("title").and_then(Value::as_str)?;
    let version = merged
        .get("version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|version| !version.is_empty());
    let (artists, artist_refs) = artists_of(&merged, censor);
    let artists: Arc<str> = artists.into();
    let listed_album = merged
        .get("albums")
        .and_then(Value::as_array)
        .and_then(|albums| albums.first());
    let album = match substituted_album {
        Some(_) => None,
        None => listed_album,
    };
    let cover = override_cover
        .as_deref()
        .or_else(|| album_override.as_ref().and_then(crate::censor::cover_uri))
        .or_else(|| merged.get("coverUri").and_then(Value::as_str))
        .or_else(|| merged.pointer("/cover/uri").and_then(Value::as_str))
        .or_else(|| album_cover(album))
        .filter(|uri| !uri.trim().is_empty());
    let playable = merged.get("available").and_then(Value::as_bool) != Some(false)
        || censor.player_url(&id).is_some();
    let explicit = merged.get("contentWarning").and_then(Value::as_str) == Some("explicit")
        || merged.get("explicit").and_then(Value::as_bool) == Some(true);
    let (album_name, album_id) = match substituted_album {
        Some(album_id) => (
            album_override
                .as_ref()
                .and_then(|fields| fields.get("title"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Some(ItemId::provider(album_id)),
        ),
        None => (
            listed_album
                .and_then(|album| album.get("title"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            raw_album_id.map(ItemId::provider),
        ),
    };
    let mut track = Track {
        id: Some(TrackId::Provider(id)),
        name: match version {
            Some(version) => format!("{title} ({version})"),
            None => title.to_owned(),
        },
        playable,
        artists: Arc::clone(&artists),
        artist_refs: artist_refs.into(),
        album: album_name.into(),
        album_artist: artists,
        album_id,
        cover: cover.map(|uri| pic(uri, 600).into()),
        duration: music::length(Duration::from_millis(
            merged
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )),
        release_date: album.and_then(|album| {
            released(
                album.get("releaseDate"),
                album.get("year").and_then(year_of),
            )
        }),
        explicit,
        track_number: album
            .and_then(|album| album.pointer("/trackPosition/index"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        disc_number: album
            .and_then(|album| album.pointer("/trackPosition/volume"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        genres: album
            .and_then(|album| album.get("genre"))
            .and_then(Value::as_str)
            .filter(|genre| !genre.is_empty())
            .map(|genre| vec![genre.to_owned()])
            .unwrap_or_default(),
        meta: TrackMeta::default().into(),
        ..Track::default()
    };
    if let Some(version) = version {
        track.mark_subtitle(&format!("({version})"));
    }
    Some(track)
}

/// One album, with the FckCensor override of its id merged over the raw object first.
pub(crate) fn album(value: &Value, censor: &Overrides) -> Option<Album> {
    let id = value.get("id").and_then(text_of)?;
    let merged = overlaid(
        value,
        censor.album_override(&id),
        &["year", "genre", "releaseDate", "type", "artists"],
    );
    let title = merged.get("title").and_then(Value::as_str)?;
    let (artists, artist_refs) = artists_of(&merged, censor);
    let override_fields = censor.album_override(&id);
    let single_cover = merged
        .pointer("/volumes/0")
        .and_then(Value::as_array)
        .filter(|volume| volume.len() == 1)
        .and_then(|volume| volume.first())
        .and_then(text_of_volume)
        .and_then(|track_id| censor.track_override(&track_id))
        .and_then(|fields| crate::censor::cover_uri(&fields).map(str::to_owned));
    let raw_cover = value
        .get("coverUri")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/cover/uri").and_then(Value::as_str));
    let cover = override_fields
        .as_ref()
        .and_then(crate::censor::cover_uri)
        .or(single_cover.as_deref())
        .or(raw_cover)
        .filter(|uri| !uri.trim().is_empty());
    let year = merged
        .get("year")
        .and_then(year_of)
        .or_else(|| {
            merged
                .get("releaseDate")
                .and_then(Value::as_str)
                .and_then(stated_year)
        })
        .unwrap_or(0);
    Some(Album {
        id: ItemId::provider(id),
        name: title.to_owned(),
        artists,
        artist_refs,
        cover: cover.map(|uri| pic(uri, 600)),
        cover_large: cover.map(|uri| pic(uri, 1000)),
        release_type: release_type(&merged),
        year,
        track_count: merged
            .get("trackCount")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        explicit: merged.get("contentWarning").and_then(Value::as_str) == Some("explicit"),
        release_date: released(
            merged.get("releaseDate"),
            Some(year).filter(|year| *year > 0),
        ),
        label: label_of(&merged),
        copyrights: Vec::new(),
        added_at: None,
    })
}

/// One saved artist, from an artist object or the `{artist: {…}}` wrapper a listing puts around
/// it, with the FckCensor override of its id merged over it first.
pub(crate) fn saved_artist(value: &Value, censor: &Overrides) -> Option<SavedArtist> {
    let artist = value
        .get("artist")
        .filter(|inner| inner.is_object())
        .unwrap_or(value);
    let id = artist.get("id").and_then(text_of)?;
    let merged = overlaid(artist, censor.artist_override(&id), &[]);
    let cover = merged
        .get("coverUri")
        .and_then(Value::as_str)
        .or_else(|| merged.pointer("/cover/uri").and_then(Value::as_str))
        .or_else(|| merged.get("ogImage").and_then(Value::as_str))
        .filter(|uri| !uri.trim().is_empty());
    Some(SavedArtist {
        id: ItemId::provider(id),
        name: merged
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        cover: cover.map(|uri| pic(uri, 400)),
        added_at: None,
    })
}

/// One playlist, owned when `owner_uid` is the signed-in account.
pub(crate) fn playlist(value: &Value, owner_uid: &str) -> Option<Playlist> {
    let owner = value.get("owner");
    let uid = value
        .get("uid")
        .and_then(text_of)
        .or_else(|| owner.and_then(|owner| owner.get("uid")).and_then(text_of))?;
    let kind = value.get("kind").and_then(text_of)?;
    let login = owner
        .and_then(|owner| owner.get("login"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let owner_name = owner
        .and_then(|owner| owner.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| login.trim().to_owned());
    let cover = value
        .pointer("/cover/itemsUri/0")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/cover/uri").and_then(Value::as_str))
        .or_else(|| value.get("ogImage").and_then(Value::as_str))
        .filter(|uri| !uri.trim().is_empty());
    // Yandex makes playlists for the listener under a service login, or marks them generated.
    let generated = value
        .get("generatedPlaylistType")
        .is_some_and(|kind| !kind.is_null())
        || login.starts_with("yamusic-");
    Some(Playlist {
        id: ItemId::provider(format!("{uid}:{kind}")),
        name: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        owner: owner_name,
        owner_id: owner
            .and_then(|owner| owner.get("uid"))
            .and_then(text_of)
            .unwrap_or_default(),
        owned: uid == owner_uid,
        public: value.get("visibility").and_then(Value::as_str) != Some("private"),
        cover: cover.map(|uri| pic(uri, 600)),
        cover_origin: match generated {
            true => CoverOrigin::Provider,
            false => CoverOrigin::Unknown,
        },
        track_count: value.get("trackCount").and_then(Value::as_u64).unwrap_or(0) as u32,
        modified_at: value
            .get("modified")
            .and_then(Value::as_str)
            .and_then(calendar::seconds),
        collaborative: false,
        blend: false,
        read_only: false,
        ..Playlist::default()
    })
}

/// Every track of an album's `volumes`, flattened from the volumes in their listed order. An
/// entry that is no volume and an entry that is no track are left out.
pub(crate) fn album_volumes(value: &Value) -> Vec<Value> {
    value
        .get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|track| track.is_object())
        .cloned()
        .collect()
}

/// `value` with the fields of its FckCensor override copied over it: `keys` as they are, the
/// title from the override's `title` or `name`, and the cover from its `coverUri` or
/// `cover.uri` stored as `coverUri`, which is where both parsers read a cover. `value` is
/// returned as it is when the item has no override.
fn overlaid<'a>(value: &'a Value, overrides: Option<Value>, keys: &[&str]) -> Cow<'a, Value> {
    let Some(fields) = overrides.as_ref().and_then(Value::as_object) else {
        return Cow::Borrowed(value);
    };
    let mut merged = value.clone();
    let Some(target) = merged.as_object_mut() else {
        return Cow::Borrowed(value);
    };
    for key in ["title", "name", "coverUri"] {
        if let Some(field) = fields.get(key).filter(|field| field.is_string()) {
            target.insert(key.to_owned(), field.clone());
        }
    }
    // An override that names a title `name`, as artists and albums do, titles the item too.
    if !fields.contains_key("title")
        && let Some(name) = fields.get("name").filter(|name| name.is_string())
    {
        target.insert("title".to_owned(), name.clone());
    }
    for key in keys {
        if let Some(field) = fields.get(*key) {
            target.insert((*key).to_owned(), field.clone());
        }
    }
    if !fields.contains_key("coverUri")
        && let Some(cover) = fields
            .get("cover")
            .and_then(|cover| cover.get("uri"))
            .and_then(Value::as_str)
            .filter(|cover| !cover.trim().is_empty())
    {
        target.insert("coverUri".to_owned(), Value::String(cover.to_owned()));
    }
    Cow::Owned(merged)
}

/// The artists an object credits, joined for display and as refs with their ids. An artist
/// whose own FckCensor override names a new name is credited by that name.
fn artists_of(value: &Value, censor: &Overrides) -> (String, Vec<ArtistRef>) {
    let refs: Vec<ArtistRef> = value
        .get("artists")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|artist| {
            let id = artist.get("id").and_then(text_of);
            let overridden = id.as_deref().and_then(|id| censor.artist_override(id));
            let name = overridden
                .as_ref()
                .and_then(|fields| fields.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    artist
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })?;
            Some(ArtistRef {
                name,
                id: id.map(ItemId::provider),
                channel: false,
            })
        })
        .collect();
    let names: Vec<&str> = refs.iter().map(|artist| artist.name.as_str()).collect();
    (names.join(", "), refs)
}

/// The track id of an album volume entry: `{id}` or a bare id.
fn text_of_volume(entry: &Value) -> Option<String> {
    entry.get("id").and_then(text_of).or_else(|| text_of(entry))
}

/// The cover of the first album of a track, when the track names none of its own.
fn album_cover(album: Option<&Value>) -> Option<&str> {
    let album = album?;
    album
        .get("coverUri")
        .and_then(Value::as_str)
        .or_else(|| album.pointer("/cover/uri").and_then(Value::as_str))
}

/// The release type Yandex names, an album for one it does not or does not know.
fn release_type(value: &Value) -> ReleaseType {
    let kind = value
        .get("type")
        .or_else(|| value.get("albumType"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    match kind.as_str() {
        "single" => ReleaseType::Single,
        "compilation" => ReleaseType::Compilation,
        "ep" => ReleaseType::Ep,
        "podcast" => ReleaseType::Podcast,
        "audiobook" => ReleaseType::Audiobook,
        _ => ReleaseType::Album,
    }
}

/// The name of the first label an album names, empty when it names none.
fn label_of(value: &Value) -> String {
    let Some(first) = value
        .get("labels")
        .and_then(Value::as_array)
        .and_then(|labels| labels.first())
    else {
        return String::new();
    };
    match first {
        Value::String(name) => name.clone(),
        other => other
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

/// The release date an object states as an ISO stamp, else its bare year.
fn released(stamp: Option<&Value>, year: Option<i32>) -> Option<ReleaseDate> {
    stamp
        .and_then(Value::as_str)
        .and_then(ReleaseDate::parse)
        .or_else(|| year.and_then(|year| ReleaseDate::from_parts(year, 0, 0)))
}

/// The four-digit year an ISO stamp starts with.
fn stated_year(stamp: &str) -> Option<i32> {
    stamp.get(..4)?.parse().ok()
}

/// An integer field, written as a number or as digits in a string.
fn year_of(value: &Value) -> Option<i32> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|year| year as i64))
            .and_then(|year| i32::try_from(year).ok()),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A string or number as text, as Yandex writes ids both ways.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use music::{CoverOrigin, ItemId, ReleaseDate, ReleaseType, TrackId};
    use serde_json::{Value, json};

    use super::{album, album_volumes, pic, playlist, saved_artist, station, track};
    use crate::censor::Overrides;

    fn none() -> Overrides {
        Overrides::new()
    }

    #[test]
    fn a_picture_takes_the_nearest_size_it_serves() {
        assert_eq!(
            pic("avatars.yandex.net/get-music-content/1/a/%%", 300),
            "https://avatars.yandex.net/get-music-content/1/a/300x300"
        );
        assert_eq!(
            pic("https://avatars.yandex.net/get-music-content/1/a/%%", 600),
            "https://avatars.yandex.net/get-music-content/1/a/600x600"
        );
        assert_eq!(
            pic("http://avatars.yandex.net/get-music-content/1/a/%%", 250),
            "https://avatars.yandex.net/get-music-content/1/a/300x300"
        );
        assert_eq!(
            pic("avatars.yandex.net/get-music-content/1/a/%%", 60),
            "https://avatars.yandex.net/get-music-content/1/a/100x100"
        );
        assert_eq!(
            pic("avatars.yandex.net/get-music-content/1/a/%%", 2000),
            "https://avatars.yandex.net/get-music-content/1/a/1000x1000"
        );
        // the misc pictures come in sizes the covers do not
        assert_eq!(
            pic("avatars.yandex.net/get-music-misc/1/a/%%", 70),
            "https://avatars.yandex.net/get-music-misc/1/a/75x75"
        );
        assert_eq!(
            pic("avatars.yandex.net/get-music-content/2/a/%%", 70),
            "https://avatars.yandex.net/get-music-content/2/a/100x100"
        );
        // an address that already names its size stays as it is
        assert_eq!(
            pic("https://avatars.yandex.net/get-yapic/1/2/orig", 100),
            "https://avatars.yandex.net/get-yapic/1/2/orig"
        );
    }

    #[test]
    fn a_track_reads_its_version_album_and_credits() {
        let raw = json!({
            "id": 5,
            "title": "Song",
            "version": "Remix",
            "durationMs": 200_000,
            "contentWarning": "explicit",
            "coverUri": "avatars.yandex.net/get-music-content/1/a/%%",
            "artists": [
                { "id": 1, "name": "Alpha" },
                { "id": "2", "name": "Beta" }
            ],
            "albums": [{
                "id": 9,
                "title": "Album",
                "coverUri": "avatars.yandex.net/get-music-content/2/b/%%",
                "genre": "rock",
                "releaseDate": "2020-04-10T00:00:00+03:00",
                "trackPosition": { "index": 3, "volume": 2 }
            }]
        });
        let read = track(&raw, &none()).unwrap();

        assert_eq!(read.id, Some(TrackId::Provider("5".to_owned())));
        assert_eq!(read.name, "Song (Remix)");
        assert_eq!(read.title_parts(), ("Song ", "(Remix)"));
        assert!(read.playable);
        assert_eq!(&*read.artists, "Alpha, Beta");
        assert_eq!(read.artist_refs.len(), 2);
        assert_eq!(read.artist_refs[0].id, Some(ItemId::provider("1")));
        assert_eq!(read.artist_refs[1].id, Some(ItemId::provider("2")));
        assert!(!read.artist_refs[0].channel);
        assert_eq!(&*read.album, "Album");
        assert_eq!(&*read.album_artist, "Alpha, Beta");
        assert_eq!(read.album_id, Some(ItemId::provider("9")));
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/1/a/600x600")
        );
        assert_eq!(read.duration, Duration::from_secs(200));
        assert!(read.explicit);
        assert_eq!(read.track_number, 3);
        assert_eq!(read.disc_number, 2);
        assert_eq!(read.release_date, ReleaseDate::from_parts(2020, 4, 10));
        assert_eq!(read.genres, ["rock"]);
        assert!(read.meta.is_empty());

        // a track that names no cover wears its album's, and one without a version has no subtitle
        let mut plain = raw;
        plain["version"] = Value::Null;
        let _ = plain.as_object_mut().unwrap().remove("coverUri");
        let plain = track(&plain, &none()).unwrap();
        assert_eq!(plain.name, "Song");
        assert_eq!(plain.subtitle_len, 0);
        assert_eq!(
            plain.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/2/b/600x600")
        );
        assert_eq!(
            track(
                &json!({ "id": 1, "title": "A", "albums": [{ "id": 2, "year": 1999 }] }),
                &none()
            )
            .unwrap()
            .release_date,
            ReleaseDate::from_parts(1999, 0, 0)
        );
    }

    #[test]
    fn a_track_without_an_id_or_title_is_left_out() {
        assert!(track(&json!({ "title": "No id" }), &none()).is_none());
        assert!(track(&json!({ "id": 1 }), &none()).is_none());
        assert!(
            !track(
                &json!({ "id": 1, "title": "A", "available": false }),
                &none()
            )
            .unwrap()
            .playable
        );
    }

    #[test]
    fn overrides_rewrite_a_track_and_its_replacement_makes_it_playable() {
        let censor = Overrides::from_json(
            r#"{
                "sources": [{
                    "tracks": {
                        "5": {
                            "title": "Replaced",
                            "artists": [{ "id": 7, "name": "New" }],
                            "coverUri": "avatars.yandex.net/new/%%",
                            "available": false
                        }
                    },
                    "tracksStorages": [{
                        "urlTemplate": "raw.githubusercontent.com/tracks/%%",
                        "trackIds": [5]
                    }]
                }]
            }"#,
        )
        .expect("the list reads");
        let raw = json!({
            "id": 5,
            "title": "Blocked",
            "available": false,
            "coverUri": "avatars.yandex.net/old/%%",
            "artists": [{ "id": 1, "name": "Old" }],
            "albums": [{ "id": 9, "title": "Album" }]
        });
        let read = track(&raw, &censor).unwrap();

        assert_eq!(read.name, "Replaced");
        assert_eq!(&*read.artists, "New");
        assert_eq!(read.artist_refs[0].id, Some(ItemId::provider("7")));
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/new/600x600")
        );
        assert!(read.playable, "an unavailable track with a stream plays");
        assert!(!track(&raw, &none()).unwrap().playable);
    }

    #[test]
    fn an_album_reads_its_type_year_and_label() {
        let raw = |kind: &str| {
            json!({
                "id": 9,
                "title": "Album",
                "artists": [{ "id": 1, "name": "Alpha" }],
                "coverUri": "avatars.yandex.net/a/%%",
                "type": kind,
                "year": 2019,
                "trackCount": 12,
                "contentWarning": "explicit",
                "labels": [{ "id": 4, "name": "Label" }],
                "releaseDate": "2019-03-01T00:00:00+03:00"
            })
        };
        let read = album(&raw("single"), &none()).unwrap();

        assert_eq!(read.id, ItemId::provider("9"));
        assert_eq!(read.name, "Album");
        assert_eq!(read.artists, "Alpha");
        assert_eq!(read.artist_refs[0].id, Some(ItemId::provider("1")));
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/a/600x600")
        );
        assert_eq!(
            read.cover_large.as_deref(),
            Some("https://avatars.yandex.net/a/1000x1000")
        );
        assert_eq!(read.release_type, ReleaseType::Single);
        assert_eq!(read.year, 2019);
        assert_eq!(read.track_count, 12);
        assert!(read.explicit);
        assert_eq!(read.release_date, ReleaseDate::from_parts(2019, 3, 1));
        assert_eq!(read.label, "Label");
        assert!(read.copyrights.is_empty());
        assert_eq!(read.added_at, None);

        for (kind, expected) in [
            ("ep", ReleaseType::Ep),
            ("compilation", ReleaseType::Compilation),
            ("podcast", ReleaseType::Podcast),
            ("audiobook", ReleaseType::Audiobook),
            ("album", ReleaseType::Album),
            ("unknown", ReleaseType::Album),
        ] {
            assert_eq!(
                album(&raw(kind), &none()).unwrap().release_type,
                expected,
                "{kind}"
            );
        }

        let dated = album(
            &json!({ "id": 1, "title": "T", "releaseDate": "2021-07-02" }),
            &none(),
        )
        .unwrap();
        assert_eq!(dated.year, 2021);
        assert_eq!(dated.release_date, ReleaseDate::from_parts(2021, 7, 2));
        let year_only = album(&json!({ "id": 1, "title": "T", "year": 1999 }), &none()).unwrap();
        assert_eq!(year_only.year, 1999);
        assert_eq!(year_only.release_date, ReleaseDate::from_parts(1999, 0, 0));
        let typed = album(
            &json!({ "id": 1, "title": "T", "albumType": "EP" }),
            &none(),
        )
        .unwrap();
        assert_eq!(typed.release_type, ReleaseType::Ep);
        assert!(album(&json!({ "title": "No id" }), &none()).is_none());
    }

    #[test]
    fn overrides_rewrite_an_album_and_an_artist() {
        let censor = Overrides::from_json(
            r#"{
                "sources": [{
                    "albums": {
                        "9": {
                            "title": "Новое",
                            "genre": "rap",
                            "year": 2021,
                            "releaseDate": "2021-05-01T00:00:00+03:00",
                            "type": "single",
                            "cover": { "uri": "avatars.yandex.net/new/%%" },
                            "artists": [{ "id": 2, "name": "Other" }]
                        }
                    },
                    "artists": {
                        "20": { "name": "Renamed", "cover": { "uri": "avatars.yandex.net/artist/%%" } }
                    }
                }]
            }"#,
        )
        .expect("the list reads");
        let read = album(
            &json!({
                "id": 9,
                "title": "Старое",
                "type": "album",
                "year": 2000,
                "releaseDate": "2000-01-01",
                "coverUri": "avatars.yandex.net/old/%%",
                "artists": [{ "id": 1, "name": "Old" }]
            }),
            &censor,
        )
        .unwrap();

        assert_eq!(read.name, "Новое");
        assert_eq!(read.artists, "Other");
        assert_eq!(read.release_type, ReleaseType::Single);
        assert_eq!(read.year, 2021);
        assert_eq!(read.release_date, ReleaseDate::from_parts(2021, 5, 1));
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/new/600x600")
        );

        let artist = saved_artist(
            &json!({
                "id": 20,
                "name": "Old",
                "cover": { "uri": "avatars.yandex.net/old-artist/%%" }
            }),
            &censor,
        )
        .unwrap();
        assert_eq!(artist.id, ItemId::provider("20"));
        assert_eq!(artist.name, "Renamed");
        assert_eq!(
            artist.cover.as_deref(),
            Some("https://avatars.yandex.net/artist/400x400")
        );
    }

    #[test]
    fn a_saved_artist_reads_wrapped_or_plain() {
        let plain = saved_artist(
            &json!({
                "id": 3,
                "name": "Plain",
                "cover": { "uri": "avatars.yandex.net/a/%%" }
            }),
            &none(),
        )
        .unwrap();
        let wrapped = saved_artist(
            &json!({
                "artist": {
                    "id": 3,
                    "name": "Plain",
                    "cover": { "uri": "avatars.yandex.net/a/%%" }
                }
            }),
            &none(),
        )
        .unwrap();

        assert_eq!(plain, wrapped);
        assert_eq!(
            plain.cover.as_deref(),
            Some("https://avatars.yandex.net/a/400x400")
        );
        assert_eq!(plain.added_at, None);
        assert!(saved_artist(&json!({ "name": "No id" }), &none()).is_none());
    }

    #[test]
    fn a_playlist_id_and_ownership_follow_the_account() {
        let raw = json!({
            "uid": 10,
            "kind": 3,
            "title": "Mix",
            "owner": { "uid": "10", "name": "Me", "login": "me" },
            "visibility": "public",
            "cover": { "itemsUri": ["https://avatars.yandex.net/get-music-content/1/a/400x400"] },
            "trackCount": 42,
            "modified": "2026-10-11T09:24:09+00:00"
        });
        let read = playlist(&raw, "10").unwrap();

        assert_eq!(read.id, ItemId::provider("10:3"));
        assert_eq!(read.name, "Mix");
        assert_eq!(read.owner, "Me");
        assert_eq!(read.owner_id, "10");
        assert!(read.owned);
        assert!(read.public);
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/1/a/400x400")
        );
        assert_eq!(read.track_count, 42);
        assert_eq!(read.modified_at, Some(1_791_710_649));
        assert_eq!(read.cover_origin, CoverOrigin::Unknown);
        assert!(!read.collaborative && !read.blend && !read.read_only);
        assert!(!playlist(&raw, "11").unwrap().owned);
        assert!(playlist(&json!({ "title": "No uid", "kind": 1 }), "10").is_none());
    }

    #[test]
    fn a_playlist_yandex_makes_is_provider_covered_and_hidden_when_private() {
        let yamusic = playlist(
            &json!({
                "uid": "1",
                "kind": "2",
                "title": "Премьера",
                "owner": { "uid": "1", "name": "", "login": "yamusic-promo" },
                "visibility": "private",
                "cover": { "uri": "avatars.yandex.net/get-music-content/2/b/%%" }
            }),
            "10",
        )
        .unwrap();

        assert_eq!(yamusic.owner, "yamusic-promo");
        assert!(!yamusic.public);
        assert_eq!(
            yamusic.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/2/b/600x600")
        );
        assert_eq!(yamusic.cover_origin, CoverOrigin::Provider);

        let typed = playlist(
            &json!({ "uid": 5, "kind": 6, "title": "Wave", "generatedPlaylistType": "wave" }),
            "5",
        )
        .unwrap();
        assert_eq!(typed.cover_origin, CoverOrigin::Provider);
        assert_eq!(typed.owner, "");
        assert_eq!(typed.track_count, 0);

        let pictured = playlist(
            &json!({
                "uid": 5,
                "kind": 6,
                "title": "Mix",
                "ogImage": "avatars.yandex.net/og/%%"
            }),
            "5",
        )
        .unwrap();
        assert_eq!(
            pictured.cover.as_deref(),
            Some("https://avatars.yandex.net/og/600x600")
        );
    }

    #[test]
    fn album_volumes_flatten_to_tracks_and_skip_noise() {
        let volumes = album_volumes(&json!({
            "volumes": [
                [{ "id": 1, "title": "A" }, { "id": 2, "title": "B" }],
                "not a volume",
                [{ "id": 3, "title": "C" }, 4, null],
                []
            ]
        }));
        let titles: Vec<&str> = volumes
            .iter()
            .filter_map(|track| track["title"].as_str())
            .collect();

        assert_eq!(titles, ["A", "B", "C"]);
        assert_eq!(volumes.len(), 3);
        assert!(album_volumes(&json!({})).is_empty());
        assert!(album_volumes(&json!({ "volumes": "none" })).is_empty());
    }

    #[test]
    fn an_album_override_lends_its_cover_and_artists_to_its_tracks() {
        let censor = Overrides::from_json(
            r#"{"sources":[{
                "tracks": { "21": { "title": "Clean Ball" } },
                "albums": { "31": {
                    "title": "Kaidan",
                    "coverUri": "avatars.yandex.net/get-music-content/9/new/%%",
                    "artists": [{ "id": 77, "name": "zavet" }],
                    "__fckCensor": { "replaceArtistsInAlbumVolumes": true }
                } }
            }]}"#,
        )
        .unwrap();
        let renamed = track(
            &json!({
                "id": "21",
                "title": "Бал",
                "coverUri": "avatars.yandex.net/get-music-content/1/old/%%",
                "artists": [{ "id": 5, "name": "Censored" }],
                "albums": [{ "id": "31", "title": "Kaidan", "coverUri": "avatars.yandex.net/get-music-content/1/old/%%" }]
            }),
            &censor,
        )
        .unwrap();
        assert_eq!(renamed.name, "Clean Ball");
        assert_eq!(renamed.artists.as_ref(), "zavet");
        assert_eq!(
            renamed.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/9/new/600x600")
        );

        // A track of that album without an override of its own takes the album's cover and
        // artists too, as the addon's spoofTrack does.
        let plain = track(
            &json!({
                "id": "22",
                "title": "Track",
                "coverUri": "avatars.yandex.net/get-music-content/1/old/%%",
                "artists": [{ "id": 5, "name": "Censored" }],
                "albums": [{ "id": "31", "title": "Kaidan" }]
            }),
            &censor,
        )
        .unwrap();
        assert_eq!(plain.artists.as_ref(), "zavet");
        assert_eq!(
            plain.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/9/new/600x600")
        );
    }

    #[test]
    #[ignore = "throughput probe; run with `cargo test -p yandex --release -- --ignored --nocapture`"]
    fn wire_parsing_throughput_probe() {
        let censor = Overrides::from_json(
            r#"{"sources":[{
                "tracks": { "1": { "title": "Clean", "coverUri": "avatars.yandex.net/get-music-content/9/new/%%" } },
                "albums": { "5": { "coverUri": "avatars.yandex.net/get-music-content/9/album/%%", "volumes": [[{ "id": 7 }]] } }
            }]}"#,
        )
        .unwrap();
        let track_json = json!({
            "id": 1,
            "title": "Song",
            "artists": [{ "id": 5, "name": "Artist" }],
            "coverUri": "avatars.yandex.net/get-music-content/1/old/%%",
            "albums": [{ "id": 5, "title": "Album", "coverUri": "avatars.yandex.net/get-music-content/1/old/%%" }],
            "durationMs": 180000,
            "available": true
        });
        let album_json = json!({
            "id": 5,
            "title": "Album",
            "artists": [{ "id": 5, "name": "Artist" }],
            "coverUri": "avatars.yandex.net/get-music-content/1/old/%%",
            "year": 2024,
            "trackCount": 12
        });
        let rounds = 20_000;
        let started = std::time::Instant::now();
        let mut parsed = 0usize;
        for _ in 0..rounds {
            parsed += usize::from(track(&track_json, &censor).is_some());
            parsed += usize::from(album(&album_json, &censor).is_some());
            parsed += usize::from(censor.track_override("1").is_some());
            parsed += usize::from(censor.track_override("2").is_none());
        }
        let elapsed = started.elapsed();
        println!(
            "wire: {rounds} × (track + album + 2 override lookups) in {elapsed:?} = {:.2} µs/iter, {parsed} parsed",
            elapsed.as_secs_f64() * 1e6 / rounds as f64
        );
    }

    #[test]
    fn a_station_reads_from_its_nested_station_object() {
        let item = json!({
            "station": {
                "id": { "type": "user", "tag": "onyourwave" },
                "name": "Моя волна",
                "icon": {
                    "imageUrl": "avatars.yandex.net/get-music-misc/70850/rotor-personal-station-icon/%%"
                }
            }
        });
        let read = station(&item).unwrap();
        assert_eq!(read.id.as_str(), "user:onyourwave");
        assert_eq!(read.name, "Моя волна");
        assert_eq!(
            read.cover.as_deref(),
            Some(
                "https://avatars.yandex.net/get-music-misc/70850/rotor-personal-station-icon/400x400"
            )
        );
        assert!(
            station(&json!({ "station": { "id": { "type": "genre" }, "name": "x" } })).is_none()
        );
        assert!(station(&json!({ "name": "no id" })).is_none());
    }

    #[test]
    fn a_substituted_track_reads_as_the_original_one() {
        let censor = Overrides::from_json(
            r#"{"sources":[{
                "albums": { "31": {
                    "coverUri": "avatars.yandex.net/get-music-content/9/old-album/%%",
                    "volumes": [[{ "id": 21 }]]
                } }
            }]}"#,
        )
        .unwrap();
        let raw = json!({
            "id": "21",
            "title": "ты любишь",
            "available": true,
            "artists": [{ "id": 5, "name": "tkzwsize" }],
            "coverUri": "avatars.yandex.net/get-music-content/1/fake/%%",
            "albums": [{ "id": "40", "title": "Люби меня малышка", "coverUri": "avatars.yandex.net/get-music-content/1/fake/%%" }],
            "substituted": {
                "id": "21",
                "title": "Ты любишь травку",
                "contentWarning": "explicit",
                "available": false,
                "durationMs": 132840,
                "artists": [{ "id": 10946087, "name": "CUPSIZE" }],
                "albums": []
            }
        });
        let read = track(&raw, &censor).unwrap();
        assert_eq!(read.name, "Ты любишь травку");
        assert_eq!(read.artists.as_ref(), "CUPSIZE");
        assert!(read.playable, "the reupload's stream still plays");
        assert!(read.explicit);
        assert_eq!(read.id.as_ref().and_then(|id| id.provider()), Some("21"));
        assert_eq!(
            read.album_id.as_ref().map(|id| id.as_str()),
            Some("31"),
            "the original album is the override whose volumes list the track"
        );
        assert_eq!(
            read.cover.as_deref(),
            Some("https://avatars.yandex.net/get-music-content/9/old-album/600x600"),
            "the album override's cover beats the reupload's fake one"
        );
    }

    #[test]
    fn an_artist_override_renames_the_credit_of_a_track_and_an_album() {
        let censor =
            Overrides::from_json(r#"{"sources":[{"artists":{"5":{"name":"Real Artist"}}}]}"#)
                .unwrap();
        let read = track(
            &json!({
                "id": 1,
                "title": "Song",
                "artists": [{ "id": 5, "name": "Censored" }],
                "albums": [{ "id": 3, "title": "Album" }]
            }),
            &censor,
        )
        .unwrap();
        assert_eq!(read.artists.as_ref(), "Real Artist");
        let read = album(
            &json!({
                "id": 3,
                "title": "Album",
                "artists": [{ "id": 5, "name": "Censored" }]
            }),
            &censor,
        )
        .unwrap();
        assert_eq!(read.artists, "Real Artist");
    }
}
