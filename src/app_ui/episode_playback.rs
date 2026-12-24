//! Build eligible Media queues from existing matches and cached metadata only.
use std::collections::{BTreeMap, HashMap};

use crate::metadata::tmdb::{Episode, TVSeasonDetails, TVSeriesDetails};
use crate::player::PlaybackQueueItem;
use crate::putio::types::{DirectoryNode, PutIoFile, UnifiedDirectoryTree};
use crate::segments::{EpisodeContext, ExternalIds, MetadataSource};
use crate::storage::{
    matched_store::MatchedData, tmdb_store::TMDBCache, tvmaze_store::TVMazeCache,
};

pub fn build_queue(
    tree: &UnifiedDirectoryTree,
    mut matched: MatchedData,
    mut tmdb: TMDBCache,
    maze: &TVMazeCache,
    series_id: i32,
    selected_id: u64,
) -> Option<Vec<PlaybackQueueItem>> {
    super::media_library::merge_tvmaze(&mut tmdb, &mut matched, maze);
    let order = super::media_library::library_order(&tmdb, &mut matched, &tree.root);
    let sub = tmdb.tv.get(&series_id.to_string())?;
    let details: TVSeriesDetails = sub
        .iter()
        .filter(|(key, _)| key.starts_with("details_"))
        .find_map(|(_, entry)| serde_json::from_value(entry.data.clone()).ok())?;
    let mut episodes = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for (key, entry) in sub {
        if !key.starts_with("season_") {
            continue;
        }
        let Ok(season) = serde_json::from_value::<TVSeasonDetails>(entry.data.clone()) else {
            continue;
        };
        let expected = details
            .seasons
            .iter()
            .find(|s| s.season_number == season.season_number)
            .map(|s| s.episode_count)
            .filter(|c| *c > 0)
            .unwrap_or(season.episode_count);
        counts.insert(season.season_number, expected);
        // Release-ordered episodes claim their slots first.
        let (ordered, unordered): (Vec<_>, Vec<_>) = season
            .episodes
            .into_iter()
            .filter(|ep| ep.id != 0 && ep.episode_number > 0)
            .partition(|ep| order.contains_key(&ep.id));
        let reordered = !ordered.is_empty();
        for ep in ordered {
            episodes.insert((ep.season_number, order[&ep.id]), ep);
        }
        let mut displaced = Vec::new();
        for ep in unordered {
            let slot = (ep.season_number, ep.episode_number);
            if reordered && episodes.get(&slot).is_some_and(|other| other.id != ep.id) {
                displaced.push(ep);
            } else {
                episodes.insert(slot, ep);
            }
        }
        // Episodes pushed out of their number still count towards a complete season, which
        // is what lets autoplay continue into the next one.
        for ep in displaced {
            let season_number = ep.season_number;
            if let Some(free) = (1..).find(|n| !episodes.contains_key(&(season_number, *n))) {
                episodes.insert((season_number, free), ep);
            }
        }
    }
    let mut files = HashMap::new();
    collect_files(&tree.root, &mut files);
    let selected_episode = matched.tv.get(&selected_id.to_string())?;
    let current = episodes
        .iter()
        .find(|(_, ep)| ep.id == *selected_episode)
        .map(|(key, _)| *key)?;
    let source = if series_id > 0 {
        MetadataSource::Tmdb
    } else {
        MetadataSource::Tvmaze
    };
    let external = if source == MetadataSource::Tmdb {
        sub.get("external_ids").map(|e| &e.data)
    } else {
        maze.data
            .get(&format!("show_{}_details", series_id.abs()))
            .and_then(|e| e.data.get("externals"))
    };
    let ids = ExternalIds {
        tvdb_id: external
            .and_then(|v| v.get("tvdb_id").or_else(|| v.get("thetvdb")))
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .filter(|v| *v > 0),
        imdb_id: external
            .and_then(|v| v.get("imdb_id").or_else(|| v.get("imdb")))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };
    let anime = details
        .genres
        .iter()
        .any(|g| g.id == 16 || g.name == "Animation" || g.name == "Anime");
    let mut by_episode: HashMap<i32, Vec<&PutIoFile>> = HashMap::new();
    for (file_id, episode_id) in &matched.tv {
        if let Some(file) = file_id.parse::<u64>().ok().and_then(|id| files.get(&id)) {
            by_episode.entry(*episode_id).or_default().push(file);
        }
    }
    for candidates in by_episode.values_mut() {
        candidates.sort_by_key(|f| f.id);
    }
    let mut queue = Vec::new();
    let mut key = current;
    while let Some(ep) = episodes.get(&key) {
        let file = if key == current {
            files.get(&selected_id).copied()
        } else {
            by_episode.get(&ep.id).and_then(|v| v.first().copied())
        };
        let Some(file) = file else {
            break;
        }; // Never silently jump over a missing episode.
        let mut meta = format!("S{:02} E{:02}", key.0, key.1);
        if ep.runtime > 0 {
            meta.push_str(&format!(" · {}m", ep.runtime));
        }
        queue.push(PlaybackQueueItem {
            file_id: file.id,
            title: ep.name.clone(),
            meta,
            episode: Some(EpisodeContext {
                source,
                series_id: series_id.abs(),
                episode_id: ep.id.abs(),
                season: key.0,
                episode: ep.episode_number,
                title: ep.name.clone(),
                anime,
                ids: ids.clone(),
                file_version: format!(
                    "{}:{}",
                    file.size,
                    file.updated_at.as_deref().unwrap_or_default()
                ),
            }),
        });
        let Some(next) = next_key(key, &episodes, &counts) else {
            break;
        };
        key = next;
    }
    (!queue.is_empty()).then_some(queue)
}

fn next_key(
    key: (i32, i32),
    episodes: &BTreeMap<(i32, i32), Episode>,
    counts: &BTreeMap<i32, i32>,
) -> Option<(i32, i32)> {
    if key.0 == 0 {
        return None;
    } // Specials require an explicit selection.
    let within = (key.0, key.1 + 1);
    if episodes.contains_key(&within) {
        return Some(within);
    }
    let expected = *counts.get(&key.0)?;
    if expected != key.1 || !(1..=expected).all(|ep| episodes.contains_key(&(key.0, ep))) {
        return None;
    }
    let next = (key.0 + 1, 1);
    episodes.contains_key(&next).then_some(next)
}

fn collect_files<'a>(node: &'a DirectoryNode, out: &mut HashMap<u64, &'a PutIoFile>) {
    for file in &node.files {
        out.insert(file.id, file);
    }
    for child in &node.children {
        collect_files(child, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_provider_release_uses_complete_season_in_filename_order() {
        let (mut tree, mut matched, mut cache) = fixtures();
        tree.root.files.truncate(2);
        tree.root.files[0].name =
            "Show (2002) - S01E01 - Three (1080p BluRay x265 Silence).mkv".into();
        tree.root.files[1].name =
            "Show (2002) - S01E02 - One (1080p BluRay x265 Silence).mkv".into();
        matched.tv.insert("101".into(), 8);
        matched.tv_source.insert("101".into(), "tvmaze".into());
        let mut maze = TVMazeCache::default();
        use crate::storage::tmdb_store::CacheEntry;
        use serde_json::json;
        cache.tv.get_mut("42").unwrap().insert(
            "external_ids".into(),
            CacheEntry {
                data: json!({"imdb_id":"tt1234567"}),
            },
        );
        for (key, data) in [
            (
                "show_9_details",
                json!({"id":9,"name":"Show","externals":{"imdb":"tt1234567"}}),
            ),
            ("show_9_seasons", json!([{"id":1,"number":1}])),
            (
                "season_1_episodes",
                json!([
                    {"id":7,"number":1,"season":1,"name":"One"},
                    {"id":8,"number":2,"season":1,"name":"Two"},
                    {"id":9,"number":3,"season":1,"name":"Three"}
                ]),
            ),
        ] {
            maze.data.insert(key.into(), CacheEntry { data });
        }
        let queue = build_queue(&tree, matched.clone(), cache.clone(), &maze, -9, 100).unwrap();
        assert_eq!(
            queue
                .iter()
                .map(|q| (q.file_id, q.title.as_str()))
                .collect::<Vec<_>>(),
            vec![(100, "Three"), (101, "One")]
        );
        assert!(queue[0].meta.starts_with("S01 E01"));
        assert_eq!(queue[0].episode.as_ref().unwrap().episode_id, 9);
        // The same titles in an unrelated show must never attract a file.
        cache.tv.get_mut("42").unwrap().remove("external_ids");
        assert!(build_queue(&tree, matched, cache, &maze, -9, 100).is_none());
    }

    #[test]
    #[ignore = "requires a saved library fixture and expected queue"]
    fn verify_saved_release_queue() {
        let dir = std::path::PathBuf::from(std::env::var("PUTMPV_TEST_LIBRARY").unwrap());
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
        let files: crate::storage::files_store::FilesFile =
            serde_json::from_slice(&read("files.json")).unwrap();
        let matched = serde_json::from_slice(&read("matched.json")).unwrap();
        let cache = serde_json::from_slice(&read("tmdb.json")).unwrap();
        let maze = serde_json::from_slice(&read("tvmaze.json")).unwrap();
        let expected: Vec<(u64, String)> =
            serde_json::from_str(&std::env::var("PUTMPV_TEST_QUEUE").unwrap()).unwrap();
        let series = std::env::var("PUTMPV_TEST_SERIES")
            .unwrap()
            .parse()
            .unwrap();
        let queue = build_queue(&files.tree, matched, cache, &maze, series, expected[0].0).unwrap();
        assert_eq!(
            queue
                .into_iter()
                .map(|q| (q.file_id, q.title))
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn titled_partial_season_still_continues_into_the_next() {
        let (mut tree, matched, cache) = fixtures();
        // The first episode of season 1 is not in the library.
        tree.root.files.retain(|f| f.id != 100);
        for f in &mut tree.root.files {
            f.name = match f.id {
                200 => "Show - S02E01 - Three.mkv".into(),
                _ => "Show - S01E02 - Two.mkv".into(),
            };
        }
        let queue = build_queue(&tree, matched, cache, &TVMazeCache::default(), 42, 101).unwrap();
        assert_eq!(
            queue.iter().map(|q| q.file_id).collect::<Vec<_>>(),
            vec![101, 200]
        );
    }

    fn fixtures() -> (UnifiedDirectoryTree, MatchedData, TMDBCache) {
        use crate::storage::tmdb_store::CacheEntry;
        use serde_json::json;
        let mut cache = TMDBCache::default();
        let sub = cache.tv.entry("42".into()).or_default();
        for (key, data) in [
            (
                "details_en-US",
                json!({"id":42,"name":"Show","seasons":[{"season_number":1,"episode_count":2},{"season_number":2,"episode_count":1}]}),
            ),
            (
                "season_1_en-US",
                json!({"season_number":1,"episode_count":2,"episodes":[
                {"id":11,"name":"One","season_number":1,"episode_number":1},
                {"id":12,"name":"Two","season_number":1,"episode_number":2}]}),
            ),
            (
                "season_2_en-US",
                json!({"season_number":2,"episode_count":1,"episodes":[
                {"id":21,"name":"Three","season_number":2,"episode_number":1}]}),
            ),
        ] {
            sub.insert(key.into(), CacheEntry { data });
        }
        let tree = UnifiedDirectoryTree {
            root: DirectoryNode {
                files: [100, 101, 102, 200]
                    .into_iter()
                    .map(|id| PutIoFile {
                        id,
                        size: 1000,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        let matches = MatchedData {
            tv: HashMap::from([
                ("100".into(), 11),
                ("101".into(), 12),
                ("102".into(), 12),
                ("200".into(), 21),
            ]),
            ..Default::default()
        };
        (tree, matches, cache)
    }
    #[test]
    fn queues_require_scraped_matches_and_preserve_selected_release() {
        let (mut tree, mut matches, cache) = fixtures();
        let maze = TVMazeCache::default();
        let queue = build_queue(&tree, matches.clone(), cache.clone(), &maze, 42, 100).unwrap();
        assert_eq!(
            queue.iter().map(|q| q.file_id).collect::<Vec<_>>(),
            vec![100, 101, 200]
        );
        assert!(queue.iter().all(|q| q.episode.is_some()));
        let queue = build_queue(&tree, matches.clone(), cache.clone(), &maze, 42, 102).unwrap();
        assert_eq!(queue[0].file_id, 102);
        matches.tv.remove("100");
        assert!(build_queue(&tree, matches.clone(), cache.clone(), &maze, 42, 100).is_none());
        matches.tv.insert("100".into(), 11);
        tree.root.files.retain(|f| f.id != 101 && f.id != 102);
        let queue = build_queue(&tree, matches.clone(), cache.clone(), &maze, 42, 100).unwrap();
        assert_eq!(queue.len(), 1); // Don't jump from S01E01 to S02E01.
        matches.tv_source.insert("100".into(), "tvmaze".into());
        assert!(build_queue(&tree, matches, cache, &maze, 42, 100).is_none());
    }
    #[test]
    fn progression_requires_consecutive_metadata_and_complete_season() {
        let mut eps = BTreeMap::new();
        for key in [(1, 1), (1, 2), (1, 4), (2, 1), (0, 1)] {
            eps.insert(key, Episode::default());
        }
        let counts = BTreeMap::from([(1, 4), (2, 1)]);
        assert_eq!(next_key((1, 1), &eps, &counts), Some((1, 2)));
        assert_eq!(next_key((1, 2), &eps, &counts), None);
        assert_eq!(next_key((1, 4), &eps, &counts), None);
        eps.insert((1, 3), Episode::default());
        assert_eq!(next_key((1, 4), &eps, &counts), Some((2, 1)));
        assert_eq!(next_key((0, 1), &eps, &counts), None);
    }
}
