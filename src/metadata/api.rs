#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::metadata::imdb::ImdbRatingsAPI;
use crate::metadata::tmdb::{Season, TMDBAPI};
use crate::metadata::tvmaze::TVMazeAPI;
use crate::storage::matched_store::{MatchedData, MatchedStore};

type SharedResult<T> = std::result::Result<T, String>;
type Flights<T> = Mutex<HashMap<String, watch::Receiver<Option<SharedResult<T>>>>>;

#[derive(Debug)]
pub(super) struct PendingRequests<T>(Arc<Flights<T>>);

impl<T> Default for PendingRequests<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

pub(super) struct RequestOwner<T> {
    pending: Arc<Flights<T>>,
    key: String,
    sender: watch::Sender<Option<SharedResult<T>>>,
}

impl<T> Drop for RequestOwner<T> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.key);
    }
}

impl<T: Clone> RequestOwner<T> {
    pub(super) fn finish(self, result: &Result<T>) {
        self.sender
            .send_replace(Some(result.as_ref().cloned().map_err(|e| e.to_string())));
    }
}

impl<T: Clone> PendingRequests<T> {
    pub(super) fn claim(
        &self,
        key: &str,
    ) -> std::result::Result<RequestOwner<T>, watch::Receiver<Option<SharedResult<T>>>> {
        let mut pending = self.0.lock().unwrap();
        if let Some(receiver) = pending.get(key) {
            return Err(receiver.clone());
        }
        let (sender, receiver) = watch::channel(None);
        pending.insert(key.to_owned(), receiver);
        Ok(RequestOwner {
            pending: self.0.clone(),
            key: key.to_owned(),
            sender,
        })
    }

    pub(super) async fn run(&self, key: &str, fetch: impl Future<Output = Result<T>>) -> Result<T> {
        loop {
            match self.claim(key) {
                Ok(owner) => {
                    let result = fetch.await;
                    owner.finish(&result);
                    return result;
                }
                Err(receiver) => {
                    if let Some(result) = wait_for_request_opt(receiver).await {
                        return result;
                    }
                    // The previous owner was cancelled before finishing; loop to re-claim.
                }
            }
        }
    }
}

pub(super) async fn wait_for_request_opt<T: Clone>(
    mut receiver: watch::Receiver<Option<SharedResult<T>>>,
) -> Option<Result<T>> {
    let result = receiver.wait_for(Option::is_some).await.ok()?;
    Some(result.as_ref().unwrap().clone().map_err(anyhow::Error::msg))
}

// Limit both the number of spawned tasks and concurrent upstream requests.
pub(super) async fn bounded_map<I, F, Fut, T>(
    permits: &Arc<Semaphore>,
    inputs: I,
    mut fetch: F,
) -> Vec<T>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut tasks = JoinSet::new();
    let mut results = Vec::new();
    let mut inputs = inputs.into_iter().enumerate();
    loop {
        while tasks.len() < 6 {
            let Some((index, input)) = inputs.next() else {
                break;
            };
            let future = fetch(input);
            let permits = permits.clone();
            tasks.spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .expect("metadata semaphore open");
                (index, future.await)
            });
        }
        let Some(result) = tasks.join_next().await else {
            break;
        };
        if let Ok(value) = result {
            results.push(value);
        }
    }
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, value)| value).collect()
}

#[derive(Debug, Clone)]
pub struct MetadataAPI {
    permits: Arc<Semaphore>,
    matched: Arc<MatchedStore>,
    tmdb: Arc<TMDBAPI>,
    tvmaze: Arc<TVMazeAPI>,
    imdb: Arc<ImdbRatingsAPI>,
}

impl MetadataAPI {
    pub fn new(
        matched: Arc<MatchedStore>,
        tmdb: Arc<TMDBAPI>,
        tvmaze: Arc<TVMazeAPI>,
        imdb: Arc<ImdbRatingsAPI>,
    ) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(6)),
            matched,
            tmdb,
            tvmaze,
            imdb,
        }
    }

    /// Optional IMDb ratings for movies. Failures are logged and otherwise ignored.
    /// Returns true when a stored rating changed.
    pub async fn refresh_imdb_movie_ratings(&self, movie_ids: &[i32]) -> bool {
        let ids = self
            .movie_details(movie_ids)
            .await
            .into_iter()
            .map(|m| m.imdb_id)
            .collect::<Vec<_>>();
        self.refresh_imdb_ratings(&ids).await
    }

    /// Optional IMDb ratings for a show and every episode in `seasons`.
    /// Failures are logged and otherwise ignored. Returns true when a stored rating changed.
    pub async fn refresh_imdb_tv_ratings(&self, series_id: i32, seasons: &[i32]) -> bool {
        if series_id <= 0 {
            return false;
        }
        let mut ids = Vec::new();
        if let Ok(show) = self.tmdb.get_tv_external_ids(series_id).await {
            ids.extend(show.imdb_id);
        }
        let uniq = seasons
            .iter()
            .copied()
            .filter(|s| *s >= 0)
            .collect::<BTreeSet<_>>();
        let episodes = self
            .season_details(series_id, uniq)
            .await
            .into_iter()
            .flat_map(|(season, details)| {
                details
                    .episodes
                    .into_iter()
                    .map(move |ep| (season, ep.episode_number))
            });
        let external_ids = bounded_map(&self.permits, episodes, |(season, episode)| {
            let tmdb = self.tmdb.clone();
            async move {
                tmdb.get_tv_episode_external_ids(series_id, season, episode)
                    .await
                    .ok()
                    .and_then(|ext| ext.imdb_id)
            }
        })
        .await;
        ids.extend(external_ids.into_iter().flatten());
        self.refresh_imdb_ratings(&ids).await
    }

    /// Optional IMDb ratings for known IMDb IDs. Returns true when a stored rating changed.
    pub async fn refresh_imdb_ratings(&self, ids: &[String]) -> bool {
        match self.imdb.refresh(ids).await {
            Ok(changed) => changed,
            Err(e) => {
                tracing::debug!("IMDb ratings unavailable: {e}");
                false
            }
        }
    }

    async fn movie_details(&self, ids: &[i32]) -> Vec<super::tmdb::MovieDetails> {
        bounded_map(
            &self.permits,
            ids.iter().copied().filter(|id| *id > 0),
            |id| {
                let tmdb = self.tmdb.clone();
                async move { tmdb.get_movie_details(id).await }
            },
        )
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    async fn season_details(
        &self,
        series_id: i32,
        seasons: BTreeSet<i32>,
    ) -> Vec<(i32, super::tmdb::TVSeasonDetails)> {
        bounded_map(&self.permits, seasons, |season| {
            let tmdb = self.tmdb.clone();
            async move {
                tmdb.get_tv_season_details(series_id, season)
                    .await
                    .map(|details| (season, details))
            }
        })
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    pub async fn seed_movies(&self, movie_ids: &[i32]) -> Result<usize> {
        Ok(self.movie_details(movie_ids).await.len())
    }

    pub async fn seed_tv(&self, series_id: i32, seasons: &[i32]) -> Result<usize> {
        if series_id <= 0 {
            return Err(anyhow!("invalid series id"));
        }
        let _ = self.tmdb.get_tv_series_details(series_id).await?;
        let uniq = seasons
            .iter()
            .copied()
            .filter(|s| *s >= 0)
            .collect::<BTreeSet<_>>();
        Ok(self.season_details(series_id, uniq).await.len())
    }

    pub async fn seed_tvmaze(&self, show_id: i32, seasons: &[i32]) -> Result<usize> {
        self.tvmaze.seed_tv(show_id, seasons).await
    }

    pub async fn resolve_tv_episodes_by_file_id(
        &self,
        series_id: i32,
        items: &[EpisodeRefByFileID],
    ) -> Result<HashMap<String, i32>> {
        if series_id <= 0 {
            return Err(anyhow!("invalid series id"));
        }
        if items.is_empty() {
            return Ok(HashMap::new());
        }
        let needed = items
            .iter()
            .filter_map(|it| (it.season >= 0).then_some(it.season))
            .collect::<BTreeSet<_>>();
        let mut season_lookup = HashMap::<i32, HashMap<i32, i32>>::new();
        for (season, details) in self.season_details(series_id, needed).await {
            season_lookup.insert(
                season,
                details
                    .episodes
                    .into_iter()
                    .map(|ep| (ep.episode_number, ep.id))
                    .collect(),
            );
        }
        let mut result = HashMap::new();
        for item in items {
            if item.file_id.is_empty() || item.season < 0 || item.episode <= 0 {
                continue;
            }
            if let Some(id) = season_lookup
                .get(&item.season)
                .and_then(|eps| eps.get(&item.episode))
            {
                result.insert(item.file_id.clone(), *id);
            }
        }
        Ok(result)
    }

    pub async fn resolve_tvmaze_episodes_by_file_id(
        &self,
        show_id: i32,
        items: &[EpisodeRefByFileID],
    ) -> Result<HashMap<String, i32>> {
        self.tvmaze
            .resolve_tv_episodes_by_file_id(show_id, items)
            .await
    }

    pub async fn resolve_absolute_episodes(
        &self,
        series_id: i32,
        items: &[EpisodeRefByFileID],
    ) -> Result<AbsoluteEpisodeResult> {
        if series_id <= 0 {
            return Err(anyhow!("invalid series id"));
        }
        if items.is_empty() {
            return Ok(AbsoluteEpisodeResult::default());
        }
        let series = self.tmdb.get_tv_series_details(series_id).await?;
        let mut seasons = series
            .seasons
            .into_iter()
            .filter(|s| s.season_number > 0 && s.episode_count > 0)
            .collect::<Vec<_>>();
        seasons.sort_by_key(|s| s.season_number);

        let ranges = build_tmdb_absolute_ranges(&seasons);
        let mut pending = Vec::new();
        let mut needed = BTreeSet::new();
        for item in items {
            if item.file_id.is_empty() || item.episode <= 0 {
                continue;
            }
            let Some((season, relative_ep)) =
                map_absolute_episode_to_tmdb_season(&ranges, item.episode)
            else {
                continue;
            };
            pending.push((item.file_id.clone(), season, item.episode, relative_ep));
            needed.insert(season);
        }
        let mut lookup = HashMap::<i32, HashMap<i32, i32>>::new();
        for (season, details) in self.season_details(series_id, needed.clone()).await {
            lookup.insert(
                season,
                details
                    .episodes
                    .into_iter()
                    .map(|ep| (ep.episode_number, ep.id))
                    .collect(),
            );
        }
        let mut resolved = HashMap::new();
        for (file_id, season, abs_ep, rel_ep) in pending {
            if let Some(eps) = lookup.get(&season) {
                if let Some(id) = lookup_absolute_or_relative_episode(eps, abs_ep, rel_ep) {
                    resolved.insert(file_id, id);
                }
            }
        }
        Ok(AbsoluteEpisodeResult {
            resolved,
            seasons: needed.into_iter().collect(),
        })
    }

    pub async fn resolve_tvmaze_absolute_episodes(
        &self,
        show_id: i32,
        items: &[EpisodeRefByFileID],
    ) -> Result<AbsoluteEpisodeResult> {
        self.tvmaze.resolve_absolute_episodes(show_id, items).await
    }

    pub fn bulk_store_matches_by_file_id(&self, matches: &[MatchItemByFileID]) -> Result<()> {
        for item in matches {
            let source = if item.source.is_empty() {
                "tmdb"
            } else {
                item.source.as_str()
            };
            match item.kind.as_str() {
                "movie" => self.matched.insert_movie(&item.file_id, item.tmdb_id)?,
                "episode" => {
                    self.matched
                        .insert_tv_with_source(&item.file_id, item.tmdb_id, source)?;
                }
                _ => return Err(anyhow!("unknown match kind: {}", item.kind)),
            }
        }
        Ok(())
    }

    pub fn get_all_matches(&self) -> Result<MatchedData> {
        self.matched.get_matched_snapshot()
    }

    pub fn delete_match(&self, file_id: &str) -> Result<()> {
        self.matched.delete_movie(file_id)?;
        self.matched.delete_tv(file_id)?;
        Ok(())
    }

    pub fn clear_all_matches(&self) -> Result<()> {
        self.matched.clear()
    }
}

fn build_tmdb_absolute_ranges(seasons: &[Season]) -> Vec<TMDBAbsoluteRange> {
    let mut cumulative = 0;
    seasons
        .iter()
        .map(|season| {
            let start = cumulative + 1;
            let end = cumulative + season.episode_count;
            cumulative = end;
            TMDBAbsoluteRange {
                season_number: season.season_number,
                start_abs: start,
                end_abs: end,
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
struct TMDBAbsoluteRange {
    season_number: i32,
    start_abs: i32,
    end_abs: i32,
}

fn map_absolute_episode_to_tmdb_season(
    ranges: &[TMDBAbsoluteRange],
    episode: i32,
) -> Option<(i32, i32)> {
    let range = ranges
        .iter()
        .find(|r| episode >= r.start_abs && episode <= r.end_abs)?;
    Some((range.season_number, episode - range.start_abs + 1))
}

fn lookup_absolute_or_relative_episode(
    episodes: &HashMap<i32, i32>,
    absolute_episode: i32,
    relative_episode: i32,
) -> Option<i32> {
    episodes
        .get(&absolute_episode)
        .or_else(|| episodes.get(&relative_episode))
        .copied()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct EpisodeRefByFileID {
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub allow_absolute: bool,
    pub file_id: String,
    pub season: i32,
    pub episode: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct MatchItemByFileID {
    pub file_id: String,
    pub kind: String,
    pub tmdb_id: i32,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct AbsoluteEpisodeResult {
    #[serde(default)]
    pub resolved: HashMap<String, i32>,
    #[serde(default)]
    pub seasons: Vec<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_calls_share_one_fetch_and_can_retry_after_failure() {
        use std::cell::Cell;
        let pending = PendingRequests::default();
        let calls = Cell::new(0);
        let fetch = || async {
            calls.set(calls.get() + 1);
            tokio::task::yield_now().await;
            Err::<i32, _>(anyhow!("upstream unavailable"))
        };
        let (first, second) =
            tokio::join!(pending.run("movie", fetch()), pending.run("movie", fetch()));
        assert_eq!(first.unwrap_err().to_string(), "upstream unavailable");
        assert_eq!(second.unwrap_err().to_string(), "upstream unavailable");
        assert_eq!(calls.get(), 1);
        assert_eq!(pending.run("movie", async { Ok(1) }).await.unwrap(), 1);
    }

    #[test]
    fn tmdb_absolute_ranges_are_cumulative() {
        let ranges = build_tmdb_absolute_ranges(&[
            Season {
                season_number: 1,
                episode_count: 2,
                ..Season::default()
            },
            Season {
                season_number: 2,
                episode_count: 3,
                ..Season::default()
            },
        ]);
        assert_eq!(ranges[0].start_abs, 1);
        assert_eq!(ranges[0].end_abs, 2);
        assert_eq!(ranges[1].start_abs, 3);
        assert_eq!(ranges[1].end_abs, 5);
    }

    #[test]
    fn tmdb_absolute_episode_maps_to_relative_season_episode() {
        let ranges = build_tmdb_absolute_ranges(&[
            Season {
                season_number: 1,
                episode_count: 50,
                ..Season::default()
            },
            Season {
                season_number: 2,
                episode_count: 56,
                ..Season::default()
            },
            Season {
                season_number: 3,
                episode_count: 54,
                ..Season::default()
            },
        ]);

        assert_eq!(
            map_absolute_episode_to_tmdb_season(&ranges, 120),
            Some((3, 14))
        );
    }

    #[test]
    fn tmdb_absolute_lookup_prefers_absolute_episode_number() {
        let episodes = HashMap::from([(1, 1001), (142, 3142)]);

        assert_eq!(
            lookup_absolute_or_relative_episode(&episodes, 142, 1),
            Some(3142)
        );
    }
}
