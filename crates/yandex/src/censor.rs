//! FckCensor's automatic replacement list.
//!
//! The list names metadata overrides for tracks, albums and artists that Yandex censors, the
//! releases to insert into a blocked artist's page and replacement audio for tracks whose own
//! stream is blocked. It is one small JSON document fetched from GitHub and merged from its
//! `sources` the way the addon merges them, and the bytes last fetched are kept in the cache
//! folder so a launch without a network still applies what it read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use music::credentials;
use serde_json::Value;

/// Where the list is published.
const URL: &str = "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/list_v2.json";

/// What the cached copy is called in the provider's folder of the cache root.
const CACHE: &str = "fckcensor.json";

/// The FckCensor overrides every parse reads. It holds no list until [`Overrides::load`] or
/// [`Overrides::from_json`] fills one, and every reader answers nothing until then.
pub(crate) struct Overrides {
    list: RwLock<Option<List>>,
}

/// The merged list of every source, each map keeping the first source that names a key.
#[derive(Clone, Debug, Default)]
struct List {
    tracks: HashMap<String, Value>,
    albums: HashMap<String, Value>,
    artists: HashMap<String, Value>,
    /// The track ids to insert into an artist's page, per artist id, in the listed order.
    insertions: HashMap<String, Vec<String>>,
    /// The replacement storages, the one to ask first at the front.
    storages: Vec<Storage>,
}

/// One storage of replacement audio: a template that takes an id or a track number, the
/// replacements it names by track id and the ids it serves straight from the template.
#[derive(Clone, Debug, Default)]
struct Storage {
    template: Option<String>,
    /// Track id → a URL, a number for the template, or an object holding either.
    tracks: HashMap<String, Value>,
    /// Track id → the length of the replacement stream in milliseconds, when it says one.
    ids: HashMap<String, Option<u64>>,
}

impl Default for Overrides {
    fn default() -> Self {
        Self::new()
    }
}

impl Overrides {
    /// An empty set of overrides, answering nothing until a list is loaded.
    pub(crate) fn new() -> Self {
        Self {
            list: RwLock::new(None),
        }
    }

    /// The overrides of the FckCensor list `text` holds, `None` when it is not that list. Used
    /// by [`Overrides::load`] and by tests that build a list from a literal.
    pub(crate) fn from_json(text: &str) -> Option<Self> {
        List::parse(text).map(|list| Self {
            list: RwLock::new(Some(list)),
        })
    }

    /// Fetches the FckCensor list, falling back to the cached copy when the fetch or its JSON
    /// fails, and keeping the fetched bytes when it reads. A list already loaded stays when
    /// neither answers.
    pub(crate) async fn load(&self, http: &reqwest::Client) {
        let path = cache_path();
        let Some(body) = fetch(http).await else {
            log::warn!("yandex: cannot fetch the FckCensor list, using the cached copy");
            self.read_cache(&path);
            return;
        };
        let text = String::from_utf8_lossy(&body);
        match Self::from_json(&text) {
            Some(parsed) => {
                self.adopt(parsed);
                keep(&path, &body);
            }
            None => {
                log::warn!("yandex: the FckCensor list does not parse, using the cached copy");
                self.read_cache(&path);
            }
        }
    }

    /// Whether a list is in place, for the tests that build one.
    #[cfg(test)]
    pub(crate) fn loaded(&self) -> bool {
        self.list
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// The fields that override the track `id`, as the list writes them.
    pub(crate) fn track_override(&self, id: &str) -> Option<Value> {
        self.read(|list| list.tracks.get(id).cloned()).flatten()
    }

    /// The fields that override the album `id`, as the list writes them.
    pub(crate) fn album_override(&self, id: &str) -> Option<Value> {
        self.read(|list| list.albums.get(id).cloned()).flatten()
    }

    /// The fields that override the artist `id`, as the list writes them.
    pub(crate) fn artist_override(&self, id: &str) -> Option<Value> {
        self.read(|list| list.artists.get(id).cloned()).flatten()
    }

    /// The track ids to insert into the page of `artist_id`, in the listed order.
    pub(crate) fn artist_insertions(&self, artist_id: &str) -> Vec<String> {
        self.read(|list| list.insertions.get(artist_id).cloned())
            .flatten()
            .unwrap_or_default()
    }

    /// The audio address of the replacement stream of `track_id`, `None` when the list replaces
    /// no stream of it.
    pub(crate) fn player_url(&self, track_id: &str) -> Option<String> {
        self.read(|list| list.player_url(track_id)).flatten()
    }

    /// How long the replacement stream of `track_id` is in milliseconds, when the list says.
    pub(crate) fn player_duration_ms(&self, track_id: &str) -> Option<u64> {
        self.read(|list| list.duration_ms(track_id)).flatten()
    }

    /// The volumes of track ids an album override replaces, `None` when the override carries no
    /// volumes and the album is listed as it is.
    pub(crate) fn album_volume_ids(&self, album_id: &str) -> Option<Vec<Vec<String>>> {
        self.read(|list| list.album_volume_ids(album_id)).flatten()
    }

    /// The album override whose `volumes` list `track_id`, when one does. A removed track that
    /// Yandex reuploaded under another name keeps its place in the original album override.
    pub(crate) fn album_of_track(&self, track_id: &str) -> Option<String> {
        self.read(|list| list.album_of_track(track_id)).flatten()
    }

    /// Puts a freshly parsed list in place.
    fn adopt(&self, parsed: Self) {
        let list = parsed
            .list
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        *self.list.write().unwrap_or_else(PoisonError::into_inner) = list;
    }

    /// Reads from the loaded list, `None` while nothing is loaded.
    fn read<R>(&self, read: impl FnOnce(&List) -> R) -> Option<R> {
        let list = self.list.read().unwrap_or_else(PoisonError::into_inner);
        list.as_ref().map(read)
    }

    /// Reads the cached list into place, warning when the file is missing or no longer parses.
    fn read_cache(&self, path: &Path) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                log::warn!(
                    "yandex: no cached FckCensor list at {}: {error}",
                    path.display()
                );
                return;
            }
        };
        match Self::from_json(&text) {
            Some(parsed) => self.adopt(parsed),
            None => log::warn!("yandex: the cached FckCensor list does not parse"),
        }
    }
}

impl List {
    /// The list a document holds, merging every source's maps with the first source winning a
    /// key and putting each later source's storages ahead of the ones before it, as the addon
    /// does. `None` when the document has no `sources` array.
    fn parse(text: &str) -> Option<Self> {
        let document: Value = serde_json::from_str(text).ok()?;
        let sources = document.get("sources")?.as_array()?;
        let mut list = Self::default();
        for source in sources {
            merge_map(&mut list.tracks, source.get("tracks"));
            merge_map(&mut list.albums, source.get("albums"));
            merge_map(&mut list.artists, source.get("artists"));
            merge_insertions(&mut list.insertions, source.get("artistsInsertions"));
            if let Some(storages) = source.get("tracksStorages").and_then(Value::as_array) {
                let parsed = storages.iter().map(Storage::parse);
                // The addon prepends a source's storages, so the last source is asked first.
                list.storages.splice(0..0, parsed);
            }
        }
        list.post_process();
        Some(list)
    }

    /// Applies the post-processing the addon runs over a merged list: an album override's cover
    /// reaches the tracks it lists that have overrides of their own, and a track or album
    /// override that credits artists is inserted into those artists' pages.
    fn post_process(&mut self) {
        self.inherit_album_covers();
        self.collect_auto_insertions();
    }

    /// Gives every track override inside an album override's `volumes` that names no cover of
    /// its own the album override's cover, as the addon's `inheritAlbumCovers` does. Tracks the
    /// list does not override keep their own covers.
    fn inherit_album_covers(&mut self) {
        let mut inherited: Vec<(String, String)> = Vec::new();
        for album in self.albums.values() {
            let Some(cover) = cover_uri(album) else {
                continue;
            };
            let Some(volumes) = album.get("volumes").and_then(Value::as_array) else {
                continue;
            };
            for id in volumes
                .iter()
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(entry_id)
            {
                let owes_cover =
                    self.tracks
                        .get(&id)
                        .and_then(Value::as_object)
                        .is_some_and(|fields| {
                            !fields.is_empty()
                                && !fields.contains_key("coverUri")
                                && !fields
                                    .get("cover")
                                    .and_then(|cover| cover.get("uri"))
                                    .and_then(Value::as_str)
                                    .is_some_and(|uri| !uri.trim().is_empty())
                        });
                if owes_cover {
                    inherited.push((id, cover.to_owned()));
                }
            }
        }
        for (id, cover) in inherited {
            if let Some(Value::Object(fields)) = self.tracks.get_mut(&id) {
                fields.insert("coverUri".to_owned(), Value::String(cover));
            }
        }
    }

    /// Inserts every track or album override that credits artists into those artists' pages, as
    /// the addon's `collectAutoInsertions` does. An override opts out with an explicit `null`
    /// `__fckCensor.insertionIndex`; one that says nothing about its index is inserted.
    fn collect_auto_insertions(&mut self) {
        let mut additions: Vec<(String, String)> = Vec::new();
        for map in [&self.tracks, &self.albums] {
            for (release, fields) in map {
                let Some(artists) = fields.get("artists").and_then(Value::as_array) else {
                    continue;
                };
                if artists.is_empty()
                    || fields
                        .pointer("/__fckCensor/insertionIndex")
                        .is_some_and(Value::is_null)
                {
                    continue;
                }
                for artist in artists {
                    if let Some(id) = artist.get("id").and_then(text_of) {
                        additions.push((id, release.clone()));
                    }
                }
            }
        }
        for (artist, release) in additions {
            let list = self.insertions.entry(artist).or_default();
            if !list.contains(&release) {
                list.push(release);
            }
        }
    }

    /// The replacement stream of `track_id`, from the first storage that names one.
    fn player_url(&self, track_id: &str) -> Option<String> {
        self.storages
            .iter()
            .find_map(|storage| storage.player_url(track_id))
    }

    /// The length of the replacement stream of `track_id`, from the first storage that says.
    fn duration_ms(&self, track_id: &str) -> Option<u64> {
        self.storages
            .iter()
            .find_map(|storage| storage.duration_ms(track_id))
    }

    /// The volumes of track ids the override of `album_id` lists, `None` when it has none.
    fn album_volume_ids(&self, album_id: &str) -> Option<Vec<Vec<String>>> {
        let volumes = self.albums.get(album_id)?.get("volumes")?.as_array()?;
        Some(
            volumes
                .iter()
                .filter_map(Value::as_array)
                .map(|volume| volume.iter().filter_map(entry_id).collect())
                .collect(),
        )
    }

    /// The album override whose `volumes` list `track_id`, when one does.
    fn album_of_track(&self, track_id: &str) -> Option<String> {
        self.albums.iter().find_map(|(album_id, fields)| {
            let listed = fields
                .get("volumes")?
                .as_array()?
                .iter()
                .filter_map(Value::as_array)
                .flatten()
                .filter_map(entry_id)
                .any(|id| id == track_id);
            listed.then(|| album_id.clone())
        })
    }
}

impl Storage {
    /// The storage as the list writes it, empty for an entry that names nothing.
    fn parse(value: &Value) -> Self {
        let template = value
            .get("urlTemplate")
            .and_then(Value::as_str)
            .filter(|template| !template.is_empty())
            .map(str::to_owned);
        let tracks = value
            .get("tracks")
            .and_then(Value::as_object)
            .map(|fields| {
                fields
                    .iter()
                    .map(|(id, replacement)| (id.clone(), replacement.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut ids = HashMap::new();
        for entry in value
            .get("trackIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (id, duration) = match entry {
                Value::Object(fields) => {
                    let Some(id) = fields.get("id").and_then(text_of) else {
                        continue;
                    };
                    (id, fields.get("durationMs").and_then(Value::as_u64))
                }
                other => {
                    let Some(id) = text_of(other) else {
                        continue;
                    };
                    (id, None)
                }
            };
            ids.insert(id, duration);
        }
        Self {
            template,
            tracks,
            ids,
        }
    }

    /// The replacement stream of `track_id` in this storage, `None` when it names none. A
    /// replacement that is a number, or a text without a scheme, takes the storage's template
    /// in place of its `%%`.
    fn player_url(&self, track_id: &str) -> Option<String> {
        let template = self.template.as_deref();
        if let Some(value) = self.tracks.get(track_id) {
            let raw = match value {
                Value::Object(fields) => fields.get("url")?,
                other => other,
            };
            let url = match raw {
                Value::Number(number) => template?.replace("%%", &number.to_string()),
                Value::String(url) if url.contains("://") => url.clone(),
                Value::String(url) => match template {
                    Some(template) => template.replace("%%", url),
                    None => url.clone(),
                },
                _ => return None,
            };
            return (!url.trim().is_empty()).then(|| httpsified(&url));
        }
        let template = template?;
        self.ids
            .contains_key(track_id)
            .then(|| httpsified(&template.replace("%%", track_id)))
    }

    /// How long the replacement stream of `track_id` is, when this storage says.
    fn duration_ms(&self, track_id: &str) -> Option<u64> {
        if let Some(duration) = self
            .tracks
            .get(track_id)
            .and_then(|value| value.get("durationMs"))
            .and_then(Value::as_u64)
        {
            return Some(duration);
        }
        self.ids.get(track_id).copied().flatten()
    }
}

/// Where the fetched list is kept between launches, under the cache root.
fn cache_path() -> PathBuf {
    credentials::root().join("yandex").join(CACHE)
}

/// Fetches the published list, `None` when the request fails or answers anything but success.
async fn fetch(http: &reqwest::Client) -> Option<Vec<u8>> {
    let response = match http.get(URL).send().await {
        Ok(response) => response,
        Err(error) => {
            log::warn!("yandex: cannot fetch the FckCensor list: {error}");
            return None;
        }
    };
    if !response.status().is_success() {
        log::warn!("yandex: the FckCensor list answered {}", response.status());
        return None;
    }
    match response.bytes().await {
        Ok(body) => Some(body.to_vec()),
        Err(error) => {
            log::warn!("yandex: cannot read the FckCensor list: {error}");
            None
        }
    }
}

/// Writes the fetched list to `path`, creating its folder first. A file the system refuses to
/// write costs the offline fallback and never the loaded list, so a failure is only logged.
fn keep(path: &Path, body: &[u8]) {
    let stored = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, body));
    if let Err(error) = stored {
        log::warn!("yandex: cannot keep the FckCensor list: {error}");
    }
}

/// Merges one source's map into `target` without replacing a key an earlier source named.
fn merge_map(target: &mut HashMap<String, Value>, source: Option<&Value>) {
    let Some(fields) = source.and_then(Value::as_object) else {
        return;
    };
    for (key, value) in fields {
        target.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

/// Merges one source's artist insertions into `target`, keeping the earlier source's artist.
fn merge_insertions(target: &mut HashMap<String, Vec<String>>, source: Option<&Value>) {
    let Some(fields) = source.and_then(Value::as_object) else {
        return;
    };
    for (artist, insertions) in fields {
        if target.contains_key(artist) {
            continue;
        }
        let releases = insertions
            .get("tracks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|track| track.get("releaseId").and_then(text_of))
            .collect();
        target.insert(artist.clone(), releases);
    }
}

/// The id of a `{id}` entry, or of a bare id, as text.
fn entry_id(value: &Value) -> Option<String> {
    value.get("id").and_then(text_of).or_else(|| text_of(value))
}

/// The cover uri an override names, from its `coverUri` or `cover.uri`, when it has one.
pub(crate) fn cover_uri(fields: &Value) -> Option<&str> {
    fields
        .get("coverUri")
        .and_then(Value::as_str)
        .or_else(|| fields.pointer("/cover/uri").and_then(Value::as_str))
        .map(str::trim)
        .filter(|uri| !uri.is_empty())
}

/// A string or number as text, as the list writes ids both ways.
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// An address over https: storage templates carry no scheme, and plain `http` links are raised
/// since the player only fetches secure streams.
fn httpsified(url: &str) -> String {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else if url.contains("://") {
        url.to_owned()
    } else {
        format!("https://{url}")
    }
}

#[cfg(test)]
mod tests {
    use super::Overrides;

    /// A list with two sources: the second repeats a track of the first and holds a storage of
    /// its own, so merging and storage order both show.
    const LIST: &str = r#"{
        "sources": [
            {
                "tracks": {
                    "1": { "title": "first" },
                    "2": { "title": "second" }
                },
                "albums": {
                    "10": { "title": "Album", "volumes": [[{ "id": 100 }, { "id": "101" }], [{ "id": 102 }]] },
                    "11": { "title": "Plain" }
                },
                "artists": { "20": { "name": "Artist", "cover": { "uri": "avatars.yandex.net/a/%%" } } },
                "artistsInsertions": { "20": { "tracks": [{ "releaseId": "1", "index": 0 }, { "releaseId": "2", "index": -1 }] } },
                "tracksStorages": [
                    {
                        "urlTemplate": "raw.githubusercontent.com/first/%%",
                        "tracks": {
                            "1": 100,
                            "2": "https://cdn.example/two",
                            "3": { "url": "https://cdn.example/three", "durationMs": 1234 },
                            "4": { "url": 400 },
                            "5": "cdn.example/five",
                            "6": 600
                        },
                        "trackIds": [{ "id": 7, "durationMs": 7000 }, 8]
                    }
                ]
            },
            {
                "tracks": {
                    "1": { "title": "repeated" },
                    "9": { "title": "late" }
                },
                "tracksStorages": [
                    {
                        "urlTemplate": "raw.githubusercontent.com/second/%%",
                        "tracks": { "1": 200 }
                    }
                ]
            }
        ]
    }"#;

    fn fixture() -> Overrides {
        Overrides::from_json(LIST).expect("the list reads")
    }

    #[test]
    fn a_list_loads_and_merges_each_source_in_order() {
        let empty = Overrides::new();
        assert!(!empty.loaded());
        let overrides = fixture();
        assert!(overrides.loaded());
        assert_eq!(
            overrides.track_override("1").unwrap()["title"],
            "first",
            "an earlier source keeps its key"
        );
        assert_eq!(overrides.track_override("9").unwrap()["title"], "late");
        assert_eq!(overrides.album_override("10").unwrap()["title"], "Album");
        assert_eq!(overrides.artist_override("20").unwrap()["name"], "Artist");
        assert!(Overrides::from_json("{}").is_none());
        assert!(Overrides::from_json("not json").is_none());
    }

    #[test]
    fn insertions_keep_the_listed_order() {
        let overrides = fixture();
        assert_eq!(overrides.artist_insertions("20"), ["1", "2"]);
        assert!(overrides.artist_insertions("21").is_empty());
    }

    #[test]
    fn replacement_urls_resolve_in_every_storage_form() {
        let overrides = fixture();
        // the last source's storage is asked first, so its template names track 1
        assert_eq!(
            overrides.player_url("1").as_deref(),
            Some("https://raw.githubusercontent.com/second/200")
        );
        assert_eq!(
            overrides.player_url("2").as_deref(),
            Some("https://cdn.example/two")
        );
        assert_eq!(
            overrides.player_url("3").as_deref(),
            Some("https://cdn.example/three")
        );
        assert_eq!(
            overrides.player_url("4").as_deref(),
            Some("https://raw.githubusercontent.com/first/400")
        );
        // a text without a scheme takes the template, not the https prefix
        assert_eq!(
            overrides.player_url("5").as_deref(),
            Some("https://raw.githubusercontent.com/first/cdn.example/five")
        );
        assert_eq!(
            overrides.player_url("6").as_deref(),
            Some("https://raw.githubusercontent.com/first/600")
        );
        // track ids listed straight serve the template with the id itself
        assert_eq!(
            overrides.player_url("7").as_deref(),
            Some("https://raw.githubusercontent.com/first/7")
        );
        assert_eq!(
            overrides.player_url("8").as_deref(),
            Some("https://raw.githubusercontent.com/first/8")
        );
        assert_eq!(overrides.player_url("99"), None);
    }

    #[test]
    fn replacement_durations_come_from_either_list() {
        let overrides = fixture();
        assert_eq!(overrides.player_duration_ms("7"), Some(7000));
        assert_eq!(overrides.player_duration_ms("3"), Some(1234));
        assert_eq!(overrides.player_duration_ms("8"), None);
        assert_eq!(overrides.player_duration_ms("1"), None);
    }

    #[test]
    fn album_volumes_flatten_to_ids() {
        let overrides = fixture();
        assert_eq!(
            overrides.album_volume_ids("10"),
            Some(vec![
                vec!["100".to_owned(), "101".to_owned()],
                vec!["102".to_owned()]
            ])
        );
        assert_eq!(overrides.album_volume_ids("11"), None);
        assert_eq!(overrides.album_volume_ids("12"), None);
    }

    #[test]
    fn an_album_cover_reaches_the_tracks_it_lists() {
        let overrides = Overrides::from_json(
            r#"{"sources":[{
                "tracks": {
                    "2": { "title": "Clean" },
                    "3": { "title": "Own", "coverUri": "avatars.yandex.net/own/%%" }
                },
                "albums": {
                    "10": {
                        "coverUri": "avatars.yandex.net/album/%%",
                        "volumes": [[{ "id": 2 }, { "id": 3 }, { "id": 5 }]]
                    }
                }
            }]}"#,
        )
        .unwrap();
        assert_eq!(
            overrides.track_override("2").unwrap()["coverUri"],
            "avatars.yandex.net/album/%%"
        );
        assert_eq!(overrides.track_override("2").unwrap()["title"], "Clean");
        assert_eq!(
            overrides.track_override("3").unwrap()["coverUri"],
            "avatars.yandex.net/own/%%",
            "a track override with a cover of its own keeps it"
        );
        assert_eq!(
            overrides.track_override("5"),
            None,
            "a track without an override gets none"
        );
    }

    #[test]
    fn overrides_that_credit_artists_insert_themselves_into_their_pages() {
        let overrides = Overrides::from_json(
            r#"{"sources":[{
                "tracks": {
                    "5": { "title": "Clean", "artists": [{ "id": 77, "name": "A" }], "__fckCensor": { "insertionIndex": 2 } },
                    "6": { "title": "Unlisted", "artists": [{ "id": 77, "name": "A" }], "__fckCensor": { "insertionIndex": null } },
                    "7": { "title": "Plain", "artists": [{ "id": 77, "name": "A" }] }
                },
                "albums": {
                    "8": { "title": "Comp", "artists": [{ "id": 88, "name": "B" }] }
                },
                "artistsInsertions": { "77": { "tracks": [{ "releaseId": "9" }] } }
            }]}"#,
        )
        .unwrap();
        let mut listed = overrides.artist_insertions("77");
        listed.sort();
        assert_eq!(listed, ["5", "7", "9"], "an explicit null index opts out");
        assert_eq!(overrides.artist_insertions("88"), ["8"]);
    }

    #[test]
    fn an_album_override_is_found_by_a_track_of_its_volumes() {
        let overrides = fixture();
        assert_eq!(overrides.album_of_track("101").as_deref(), Some("10"));
        assert_eq!(overrides.album_of_track("102").as_deref(), Some("10"));
        assert_eq!(overrides.album_of_track("999"), None);
    }
}
