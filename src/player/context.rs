//! Resolves playback identity (`TrackScope` for track-selection memory and
//! `SearchContext` for external subtitle search) from local metadata stores.
use std::sync::Arc;

use crate::downloads::library::Library;
use crate::metadata::tmdb::TVSeasonDetails;
use crate::metadata::tvmaze::{TVMazeEpisode, TVMazeSeason, TVMazeShow};
use crate::putio::types::DirectoryNode;
use crate::segments::MetadataSource;
use crate::storage::{
    files_store::FilesStore, matched_store::MatchedStore, tmdb_store::TMDBStore,
    track_prefs::TrackScope, tvmaze_store::TVMazeStore,
};
use crate::subtitles::SearchContext;

use super::PlaybackQueueItem;

#[derive(Clone)]
pub struct PlaybackMetadataStores {
    pub files: Arc<FilesStore>,
    pub matched: Arc<MatchedStore>,
    pub tmdb: Arc<TMDBStore>,
    pub tvmaze: Arc<TVMazeStore>,
    /// Downloaded copies to play instead of streaming.
    pub library: Arc<Library>,
}

pub(super) struct ResolvedPlaybackContext {
    pub scope: TrackScope,
    pub search: SearchContext,
}

fn find_parent_id(node: &DirectoryNode, file_id: u64) -> Option<u64> {
    if let Some(file) = node.files.iter().find(|f| f.id == file_id) {
        return file.parent_id.or_else(|| node.file.as_ref().map(|f| f.id));
    }
    node.children
        .iter()
        .find_map(|child| find_parent_id(child, file_id))
}

fn parse_year(date: &str) -> Option<i32> {
    date.get(..4)?.parse::<i32>().ok().filter(|y| *y > 1800)
}

pub(super) fn resolve_item_context(
    item: &PlaybackQueueItem,
    stores: &PlaybackMetadataStores,
) -> ResolvedPlaybackContext {
    let mut scope = TrackScope {
        file_id: item.file_id,
        ..Default::default()
    };
    let mut search = SearchContext::default();

    // Resolve parent folder ID from the cached directory tree for folder-level fallback.
    if let Ok(tree) = stores.files.read_tree() {
        if let Some(parent_id) = find_parent_id(&tree.root, item.file_id) {
            if parent_id > 0 {
                scope.folder_key = Some(format!("folder:{parent_id}"));
            }
        }
    }

    // Fast path: Media/TV Show playback already attached an EpisodeContext.
    if let Some(ep) = &item.episode {
        let prefix = match ep.source {
            MetadataSource::Tmdb => "tmdb",
            MetadataSource::Tvmaze => "tvmaze",
        };
        scope.series_key = Some(format!("{prefix}:{}", ep.series_id));
        scope.season_key = Some(format!("{prefix}:{}:s{}", ep.series_id, ep.season));
        search.is_series = true;
        search.season = Some(ep.season);
        search.episode = Some(ep.episode);
        search.imdb_id = ep
            .ids
            .imdb_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Populate show title/year hint so Cinemeta fallback has the show name even if imdb_id is missing.
        match ep.source {
            MetadataSource::Tmdb => {
                if let Ok(tmdb) = stores.tmdb.get_cache_snapshot() {
                    if let Some(sub) = tmdb.tv.get(&ep.series_id.to_string()) {
                        if let Some(details) = sub
                            .iter()
                            .find(|(k, _)| k.starts_with("details_"))
                            .map(|(_, e)| &e.data)
                        {
                            search.title_hint = details
                                .get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            search.year_hint = details
                                .get("first_air_date")
                                .and_then(|v| v.as_str())
                                .and_then(parse_year);
                        }
                        if search.imdb_id.is_none() {
                            search.imdb_id = sub
                                .get("external_ids")
                                .and_then(|e| e.data.get("imdb_id"))
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                        }
                    }
                }
            }
            MetadataSource::Tvmaze => {
                if let Ok(maze) = stores.tvmaze.get_cache_snapshot() {
                    if let Some(entry) = maze.data.get(&format!("show_{}_details", ep.series_id)) {
                        if let Ok(show) = serde_json::from_value::<TVMazeShow>(entry.data.clone()) {
                            if !show.name.is_empty() {
                                search.title_hint = Some(show.name);
                            }
                            search.year_hint = parse_year(&show.premiered);
                            if search.imdb_id.is_none() {
                                search.imdb_id =
                                    show.externals.imdb.filter(|s| !s.trim().is_empty());
                            }
                        }
                    }
                }
            }
        }

        return ResolvedPlaybackContext { scope, search };
    }

    // Fallback: look up movie or TV match in MatchedStore (handles Movies and Files-page playback).
    let Ok(matched) = stores.matched.get_matched_snapshot() else {
        return ResolvedPlaybackContext { scope, search };
    };
    let file_key = item.file_id.to_string();

    if let Some(&movie_id) = matched.movies.get(&file_key) {
        // Movies frequently live together in a single `/Movies` folder; keep preferences
        // scoped per-file so one foreign film's tracks do not leak onto other movies.
        scope.folder_key = None;
        if let Ok(tmdb) = stores.tmdb.get_cache_snapshot() {
            if let Some(sub) = tmdb.movies.get(&movie_id.to_string()) {
                if let Some(details) = sub
                    .iter()
                    .find(|(k, _)| k.starts_with("details_"))
                    .map(|(_, e)| &e.data)
                {
                    search.imdb_id = details
                        .get("imdb_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    search.title_hint = details
                        .get("title")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    search.year_hint = details
                        .get("release_date")
                        .and_then(|v| v.as_str())
                        .and_then(parse_year);
                }
            }
        }
        return ResolvedPlaybackContext { scope, search };
    }

    if let Some(&episode_id) = matched.tv.get(&file_key) {
        let is_tvmaze = matched
            .tv_source
            .get(&file_key)
            .is_some_and(|s| s == "tvmaze");
        if is_tvmaze {
            resolve_tvmaze_episode(&mut scope, &mut search, episode_id.abs(), &stores.tvmaze);
        } else {
            resolve_tmdb_episode(&mut scope, &mut search, episode_id.abs(), &stores.tmdb);
        }
    }

    ResolvedPlaybackContext { scope, search }
}

fn resolve_tmdb_episode(
    scope: &mut TrackScope,
    search: &mut SearchContext,
    episode_id: i32,
    tmdb_store: &TMDBStore,
) {
    let Ok(tmdb) = tmdb_store.get_cache_snapshot() else {
        return;
    };
    for (series_id_str, sub) in &tmdb.tv {
        for (key, entry) in sub {
            if !key.starts_with("season_") {
                continue;
            }
            let Ok(season) = serde_json::from_value::<TVSeasonDetails>(entry.data.clone()) else {
                continue;
            };
            if let Some(ep) = season.episodes.iter().find(|e| e.id == episode_id) {
                scope.series_key = Some(format!("tmdb:{series_id_str}"));
                scope.season_key = Some(format!("tmdb:{series_id_str}:s{}", ep.season_number));
                search.is_series = true;
                search.season = Some(ep.season_number);
                search.episode = Some(ep.episode_number);
                search.imdb_id = sub
                    .get("external_ids")
                    .and_then(|e| e.data.get("imdb_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);
                if let Some(details) = sub
                    .iter()
                    .find(|(k, _)| k.starts_with("details_"))
                    .map(|(_, e)| &e.data)
                {
                    search.title_hint = details
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string);
                    search.year_hint = details
                        .get("first_air_date")
                        .and_then(|v| v.as_str())
                        .and_then(parse_year);
                }
                return;
            }
        }
    }
}

fn resolve_tvmaze_episode(
    scope: &mut TrackScope,
    search: &mut SearchContext,
    episode_id: i32,
    tvmaze_store: &TVMazeStore,
) {
    let Ok(maze) = tvmaze_store.get_cache_snapshot() else {
        return;
    };
    for (key, entry) in &maze.data {
        if !key.starts_with("show_") || !key.ends_with("_details") {
            continue;
        }
        let Ok(show) = serde_json::from_value::<TVMazeShow>(entry.data.clone()) else {
            continue;
        };
        if show.id <= 0 {
            continue;
        }
        let seasons: Vec<TVMazeSeason> = maze
            .data
            .get(&format!("show_{}_seasons", show.id))
            .and_then(|e| serde_json::from_value(e.data.clone()).ok())
            .unwrap_or_default();
        for season in seasons {
            let episodes: Vec<TVMazeEpisode> = maze
                .data
                .get(&format!("season_{}_episodes", season.id))
                .and_then(|e| serde_json::from_value(e.data.clone()).ok())
                .unwrap_or_default();
            if let Some(ep) = episodes.iter().find(|e| e.id == episode_id) {
                scope.series_key = Some(format!("tvmaze:{}", show.id));
                scope.season_key = Some(format!("tvmaze:{}:s{}", show.id, ep.season));
                search.is_series = true;
                search.season = Some(ep.season);
                search.episode = Some(ep.number);
                search.imdb_id = show.externals.imdb.filter(|s| !s.trim().is_empty());
                if !show.name.is_empty() {
                    search.title_hint = Some(show.name);
                }
                search.year_hint = parse_year(&show.premiered);
                return;
            }
        }
    }
}
