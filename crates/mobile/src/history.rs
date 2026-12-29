//! The plays made on this phone, in the log the desktop app keeps as well. With a Sonora account the log holds the plays of every device and
//! account.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use anyhow::{Context as _, Result};
use archive::history::{Applied, Edit, Logged, Store, now};
use music::{Track, TrackId};
use serde::Deserialize;
use spotify::SpotifyProvider;
use storage::Database;
use tokio::sync::Notify;

use crate::covers::Covers;
use crate::guard::attempt;

/// Whose plays a row holds, as the desktop app writes it: the slug of the account and the profile
/// signed in to it. An account whose profile is not known yet goes by its slug alone, which is how
/// the first versions of the app wrote every row.
pub(crate) fn scope(slug: &str, profile: Option<&str>) -> String {
    profile.map_or_else(|| slug.to_owned(), |profile| format!("{slug}:{profile}"))
}

/// The slug of the account a scope belongs to.
fn slug_of(scope: &str) -> &str {
    scope.split_once(':').map_or(scope, |(slug, _)| slug)
}

/// Takes in the list an earlier version of the app kept in `file`, and deletes it.
fn adopt(store: &Store, file: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Entry {
        provider: String,
        at: i64,
        track: Track,
    }
    let Ok(bytes) = std::fs::read(file) else {
        return Ok(());
    };
    let entries: Vec<Entry> = serde_json::from_slice(&bytes).unwrap_or_default();
    for Entry {
        provider,
        at,
        track,
    } in &entries
    {
        store.save(provider, provider, track, at.saturating_mul(1_000))?;
    }
    std::fs::remove_file(file).context("cannot delete the old history")
}

/// The plays of the scope, with the covers of Spotify that the first versions kept tiny at the size
/// lists show. Two plays of one song within a second are one of the list.
fn plays(store: &Store, scope: &str) -> Result<Vec<Logged>> {
    let mut plays = store.plays(scope)?;
    let mut seen = HashSet::new();
    plays.retain(|Logged { provider, track }| {
        seen.insert((provider.clone(), track.id.clone(), track.added_at))
    });
    for Logged { track, .. } in &mut plays {
        if let Some(listed) = track.cover.as_deref().and_then(SpotifyProvider::listed_at) {
            track.cover = Some(listed.into());
        }
    }
    Ok(plays)
}

/// A play log as a page shows it.
pub(crate) struct Log {
    /// The plays, newest first. `added_at` is when each was made, where that is known.
    pub plays: Vec<Logged>,
    /// Whether these are the plays of every device and account, as a Sonora account keeps them.
    pub everywhere: bool,
}

type Job = Box<dyn FnOnce(&Store) + Send>;

/// The listening history of every profile, by [`scope`]. One thread of its own runs every read and
/// write in the order they were asked for, so a play is never written after the clear that followed
/// it.
pub(crate) struct History {
    jobs: Sender<Job>,
    /// The log itself, for the Sonora account to sync.
    store: Store,
    /// Raised by every change made here.
    edits: Arc<Notify>,
}

impl History {
    /// Opens the history kept beside `file`, the list an earlier version wrote, which is taken
    /// in once.
    pub fn open(file: PathBuf, covers: Arc<Covers>) -> Self {
        let store = Store::new(Database::at(file.with_file_name("state.sqlite")), covers);
        let own = store.clone();
        let (jobs, asked) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("history".into())
            .spawn(move || {
                if let Some(Err(error)) = attempt(|| adopt(&own, &file)) {
                    log::warn!("history: the old list is not taken in: {error:#}");
                }
                for job in asked {
                    attempt(|| job(&own));
                }
            })
            .inspect_err(|error| log::error!("history: cannot start: {error}"))
            .ok();
        Self {
            jobs,
            store,
            edits: Arc::default(),
        }
    }

    /// The log itself. Every call to it blocks.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Returns once something was changed here since it was last called.
    pub async fn edited(&self) {
        self.edits.notified().await;
    }

    /// Queues a write whose failure is only logged.
    pub fn write(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) {
        self.jobs
            .send(Box::new(move |store| {
                if let Err(error) = job(store) {
                    log::warn!("history: cannot {what}: {error:#}");
                }
            }))
            .ok();
    }

    /// Queues a change the Sonora account has to hear of.
    fn change(&self, what: &'static str, job: impl FnOnce(&Store) -> Result<()> + Send + 'static) {
        let edits = self.edits.clone();
        self.write(what, move |store| {
            job(store)?;
            edits.notify_one();
            Ok(())
        });
    }

    /// Runs `job` after everything asked for before it and answers with what it found.
    pub async fn ask<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Box::new(move |store| {
                answer.send(job(store)).ok();
            }))
            .ok();
        answered.await.context("the history has stopped")?
    }

    /// Gives `profile` the plays an earlier version kept for the account `slug` without saying
    /// whose they were. There are none left once a profile has them.
    pub fn claim(&self, slug: &str, profile: &str) {
        let (slug, own) = (slug.to_owned(), scope(slug, Some(profile)));
        self.write("hand the plays over", move |store| store.claim(&slug, &own));
    }

    /// Writes down that `track` plays now, and answers with the time the log knows the play by. That is
    /// `began` for a play that goes on here from another device.
    pub fn note(&self, scope: &str, track: Track, began: Option<i64>) -> i64 {
        let (scope, at) = (scope.to_owned(), began.unwrap_or_else(now));
        self.change("save a play", move |store| {
            store.save(&scope, slug_of(&scope), &track, at)
        });
        at
    }

    /// Writes down how long the play of a song of the account `slug` that was noted `at` was heard so
    /// far, and whether that makes it a listen.
    pub fn heard(&self, slug: &str, id: &TrackId, at: i64, listened: Duration, counted: bool) {
        let (slug, id) = (slug.to_owned(), id.clone());
        self.change("save how long a play was heard", move |store| {
            store.heard(&slug, &id, at, listened, counted)
        });
    }

    /// Drops every play of one song.
    pub fn remove(&self, scope: &str, id: &str) {
        let (scope, id) = (scope.to_owned(), id.to_owned());
        self.change("remove a song", move |store| {
            store.remove(&scope, slug_of(&scope), &id, None).map(drop)
        });
    }

    /// The songs of a profile's plays, newest first.
    #[cfg(test)]
    pub fn names(&self, scope: &str) -> Vec<String> {
        let (scope, (answer, answered)) = (scope.to_owned(), mpsc::channel());
        self.jobs
            .send(Box::new(move |store| {
                answer.send(plays(store, &scope)).unwrap_or_default()
            }))
            .ok();
        answered
            .recv()
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|play| play.track.name)
            .collect()
    }

    #[cfg(test)]
    pub fn settle(&self) {
        let (done, waited) = mpsc::channel();
        self.jobs
            .send(Box::new(move |_| done.send(()).unwrap_or_default()))
            .ok();
        waited.recv().ok();
    }

    /// The plays the log shows to a profile, newest first.
    pub async fn logged(&self, scope: &str) -> Result<Log> {
        let scope = scope.to_owned();
        self.ask(move |store| {
            Ok(Log {
                plays: plays(store, &scope)?,
                everywhere: store.follows()?,
            })
        })
        .await
    }

    /// How often a profile played a song and in which second last, as far as the log goes.
    pub async fn plays_of(&self, scope: &str, track_id: &str) -> Result<(u32, Option<i64>)> {
        let (scope, track_id) = (scope.to_owned(), track_id.to_owned());
        self.ask(move |store| store.plays_of(&scope, slug_of(&scope), &track_id))
            .await
    }

    /// Removes the play of a track of the account `slug` made in the second `at`.
    pub async fn remove_play(
        &self,
        scope: &str,
        slug: &str,
        track_id: &str,
        at: i64,
    ) -> Result<()> {
        let (scope, slug) = (scope.to_owned(), slug.to_owned());
        let (track_id, edits) = (track_id.to_owned(), self.edits.clone());
        self.ask(move |store| {
            store.remove(&scope, &slug, &track_id, Some(at))?;
            edits.notify_one();
            Ok(())
        })
        .await
    }

    /// Removes every play of a profile from this device, or with a Sonora account everything that was
    /// played on any of them.
    pub async fn clear(&self, scope: &str) -> Result<()> {
        let (scope, edits) = (scope.to_owned(), self.edits.clone());
        self.ask(move |store| {
            if let Applied::Wiped(wiped) = store.apply(Edit::Wipe(scope)) {
                wiped?;
            }
            edits.notify_one();
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, at: Option<i64>) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: id.to_owned(),
            playable: true,
            added_at: at,
            ..Default::default()
        }
    }

    fn ids(log: &Log) -> Vec<String> {
        log.plays
            .iter()
            .filter_map(|play| play.track.id.as_ref().map(TrackId::to_string))
            .collect()
    }

    /// A history in a folder of its own.
    fn fresh(name: &str) -> (History, PathBuf) {
        let folder =
            std::env::temp_dir().join(format!("sonora-history-{name}-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("history.json");
        (
            History::open(file.clone(), Arc::new(Covers::in_memory())),
            file,
        )
    }

    #[tokio::test]
    async fn a_songs_plays_are_counted_with_the_last_of_them() {
        let (history, _) = fresh("counts");
        for at in [5_000_000, 9_000_000] {
            history.note("youtube", song("a", None), Some(at));
        }
        history.note("youtube", song("b", None), None);
        history.note("apple", song("a", None), None);
        let plays = history.plays_of("youtube", "a").await.unwrap();
        assert_eq!(plays, (2, Some(9_000)));
        assert_eq!(history.plays_of("youtube", "c").await.unwrap(), (0, None));
    }

    #[tokio::test]
    async fn every_play_is_listed_once() {
        let (history, _) = fresh("lists");
        for (id, at) in [("a", 1_000), ("b", 2_000), ("a", 3_000), ("a", 3_001)] {
            history.note("youtube", song(id, None), Some(at));
        }
        history.note("apple", song("other", None), None);
        let log = history.logged("youtube").await.unwrap();
        // The two plays of one song within a second are one line of the list.
        assert_eq!(ids(&log), ["a", "b", "a"]);
    }

    #[tokio::test]
    async fn with_a_sonora_account_the_plays_of_every_account_stand_in_one_list() {
        let (history, _) = fresh("everywhere");
        history.note("deezer:ada", song("1", None), Some(1_000_000));
        history.note("tidal:ada", song("1", None), Some(2_000_000));
        history.note("deezer:ada", song("2", None), Some(3_000_000));
        let log = history.logged("deezer:ada").await.unwrap();
        assert_eq!(
            (ids(&log), log.everywhere),
            (vec!["2".into(), "1".into()], false)
        );

        history.ask(|store| store.join()).await.unwrap();
        let log = history.logged("deezer:ada").await.unwrap();
        let of: Vec<_> = log
            .plays
            .iter()
            .map(|play| (play.provider.as_str(), play.track.name.as_str()))
            .collect();
        assert!(log.everywhere);
        assert_eq!(of, [("deezer", "2"), ("tidal", "1"), ("deezer", "1")]);
        // One provider's song has the id of another one's.
        assert_eq!(
            history.plays_of("deezer:ada", "1").await.unwrap(),
            (1, Some(1_000))
        );
        history
            .remove_play("deezer:ada", "tidal", "1", 2_000)
            .await
            .unwrap();
        assert_eq!(history.names("deezer:ada"), ["2", "1"]);
    }

    #[tokio::test]
    async fn the_old_list_is_taken_in_once_and_covers_are_stored_bare() {
        let (_, file) = fresh("adopt");
        let folder = file.with_file_name("old");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("history.json");
        let cover = "https://a.example/rest/getCoverArt?u=ada&t=tok&s=salt&id=1";
        let track = Track {
            cover: Some(cover.into()),
            ..song("a", None)
        };
        let entry = serde_json::json!([{ "provider": "subsonic", "at": 5, "track": track }]);
        std::fs::write(&file, entry.to_string()).unwrap();
        let history = History::open(file.clone(), Arc::new(Covers::in_memory()));
        let log = history.logged("subsonic").await.unwrap();
        assert_eq!(log.plays[0].track.added_at, Some(5));
        assert_eq!(log.plays[0].track.cover.as_deref(), Some(cover));
        assert!(!file.exists());
        let stored = std::fs::read(folder.join("state.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&stored).contains("salt&"));
    }

    #[tokio::test]
    async fn plays_that_name_no_profile_go_to_the_first_one_signed_in() {
        let (history, _) = fresh("claim");
        history.note("deezer", song("old", None), None);
        history.note("deezer", song("gone", None), None);
        history.remove("deezer", "gone");
        history.note("deezer-2", song("beside", None), None);
        history.claim("deezer", "ada");
        history.claim("deezer", "bob");
        assert_eq!(history.names("deezer:ada"), ["old"]);
        assert!(history.names("deezer:bob").is_empty() && history.names("deezer").is_empty());
        assert_eq!(
            history.names("deezer-2"),
            ["beside"],
            "another account of the service keeps its own"
        );
    }
}
