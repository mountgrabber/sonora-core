//! Yandex Music's links: music.yandex.ru and its other country hosts, for tracks, albums,
//! artists, playlists and users.

use music::link::{self, Linked};

/// The domain every Yandex Music page lives under, after the `www.` or `m.` part
/// [`link::host`] drops.
const DOMAIN: &str = "music.yandex.";

/// Reads a music.yandex.* link into what it points at: track, album, artist or playlist.
pub(crate) fn read(link: &str) -> Option<Linked> {
    let url = link::address(link)?;
    if !link::host(&url)?.starts_with(DOMAIN) {
        return None;
    }
    let segments = link::segments(&url);
    match segments.as_slice() {
        ["track", id] if !id.is_empty() => Some(Linked::Track((*id).to_owned())),
        ["album", _, "track", id] if !id.is_empty() => Some(Linked::Track((*id).to_owned())),
        ["album", id] if !id.is_empty() => Some(Linked::Album((*id).to_owned())),
        ["artist", id, ..] if !id.is_empty() => Some(Linked::Artist((*id).to_owned())),
        ["radio", "station", id] if !id.is_empty() => Some(Linked::Station((*id).to_owned())),
        ["radio"] => link::query(&url, "station").map(Linked::Station),
        ["users", login, "playlists", kind] if !login.is_empty() && !kind.is_empty() => {
            Some(Linked::Playlist(format!("{login}:{kind}")))
        }
        ["users", login] if !login.is_empty() => Some(Linked::User((*login).to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use music::link::Linked;

    use super::read;

    #[test]
    fn a_track_link_reads_as_its_id_from_a_track_page_or_an_albums() {
        assert!(
            matches!(read("https://music.yandex.ru/track/123"), Some(Linked::Track(id)) if id == "123")
        );
        assert!(
            matches!(read("https://music.yandex.by/album/42/track/123"), Some(Linked::Track(id)) if id == "123")
        );
        // the query a share link carries is no part of the id
        assert!(
            matches!(read("https://music.yandex.com/track/123?from=alarm"), Some(Linked::Track(id)) if id == "123")
        );
        assert_eq!(read("https://music.yandex.ru/track"), None, "no id");
    }

    #[test]
    fn an_album_link_reads_as_its_id() {
        assert!(
            matches!(read("https://music.yandex.kz/album/42"), Some(Linked::Album(id)) if id == "42")
        );
    }

    #[test]
    fn an_artist_link_reads_as_its_id_from_any_of_its_tabs() {
        for link in [
            "https://music.yandex.ru/artist/7",
            "https://music.yandex.uz/artist/7/releases",
            "https://music.yandex.ua/artist/7/tracks",
        ] {
            assert!(
                matches!(read(link), Some(Linked::Artist(id)) if id == "7"),
                "{link}"
            );
        }
    }

    #[test]
    fn a_playlist_and_its_owner_read_as_the_ids_the_client_takes() {
        assert!(matches!(
            read("https://music.yandex.ru/users/alice/playlists/3"),
            Some(Linked::Playlist(id)) if id == "alice:3"
        ));
        assert!(
            matches!(read("https://music.yandex.ru/users/alice"), Some(Linked::User(id)) if id == "alice")
        );
    }

    #[test]
    fn a_station_link_reads_as_its_id_from_the_path_or_the_query() {
        assert!(matches!(
            read("https://music.yandex.ru/radio/station/user:onyourwave"),
            Some(Linked::Station(id)) if id == "user:onyourwave"
        ));
        assert!(matches!(
            read("https://music.yandex.ru/radio?station=genre:pop"),
            Some(Linked::Station(id)) if id == "genre:pop"
        ));
        assert_eq!(read("https://music.yandex.ru/radio/station/"), None);
        assert_eq!(read("https://music.yandex.ru/radio"), None);
    }

    #[test]
    fn a_www_or_mobile_host_reads_as_the_same_page() {
        assert!(
            matches!(read("https://www.music.yandex.ru/track/123"), Some(Linked::Track(id)) if id == "123")
        );
        assert!(
            matches!(read("https://m.music.yandex.ru/track/123"), Some(Linked::Track(id)) if id == "123")
        );
    }

    #[test]
    fn a_link_to_another_service_is_no_yandex_link() {
        assert_eq!(read("https://example.com/track/123"), None);
        assert_eq!(read("https://ya.ru/album/42"), None);
        assert_eq!(read("not a link"), None);
    }
}
