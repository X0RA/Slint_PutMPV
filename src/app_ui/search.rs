//! Global search (⌘K): searches Put.io files/folders by filename and path, and matched
//! movies/TV shows by metadata title (cross-referencing files linked to matching metadata).

use std::collections::HashMap;
use std::rc::Rc;

use slint::ComponentHandle;

use crate::{AppWindow, MediaItem, SearchResultItem};

use super::files::{
    empty_file_item, kind_for, location_text, put_to_file_item, tree_index, TreeIndex,
};
use super::models::UiModels;
use super::state::UiState;
use super::util::format_size;
use super::{Services, VIEW_FILES};

const MAX_MEDIA_RESULTS: usize = 20;
const MAX_FILE_RESULTS: usize = 40;

fn normalize_for_match(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        let mapped = match ch {
            '.' | '_' | '-' | ':' | '/' | '\\' | '\'' | '"' | '(' | ')' | '[' | ']' => ' ',
            other => other,
        };
        if mapped.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in mapped.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn match_rank(text: &str, query_raw: &str, query_norm: &str, tokens: &[&str]) -> Option<u8> {
    if query_norm.is_empty() && query_raw.is_empty() {
        return None;
    }
    let raw = text.to_lowercase();
    let norm = normalize_for_match(text);
    if (!query_raw.is_empty() && raw == query_raw) || (!query_norm.is_empty() && norm == query_norm)
    {
        return Some(0);
    }
    if (!query_raw.is_empty() && raw.starts_with(query_raw))
        || (!query_norm.is_empty() && norm.starts_with(query_norm))
    {
        return Some(1);
    }
    if (!query_raw.is_empty() && raw.contains(query_raw))
        || (!query_norm.is_empty() && norm.contains(query_norm))
    {
        return Some(2);
    }
    if !tokens.is_empty()
        && tokens
            .iter()
            .all(|token| raw.contains(token) || norm.contains(token))
    {
        return Some(3);
    }
    None
}

fn file_icon_name(kind: &str) -> &'static str {
    match kind {
        "folder" => "folder",
        "movie" => "film",
        "music" => "music",
        "image" => "image",
        _ => "document",
    }
}

fn media_subtitle(item: &MediaItem) -> String {
    let mut parts = Vec::new();
    let meta = item.meta.trim();
    if !meta.is_empty() {
        parts.push(meta.to_string());
    } else if !item.year_label.trim().is_empty() {
        parts.push(item.year_label.trim().to_string());
    }
    let res = item.resolution.trim();
    if !res.is_empty() {
        parts.push(res.to_string());
    }
    let genres = item.genre_line.trim();
    if !genres.is_empty() {
        parts.push(genres.to_string());
    }
    parts.join(" · ")
}

fn run_search(
    raw_query: &str,
    index: &TreeIndex,
    movies: &[MediaItem],
    shows: &[MediaItem],
    tv_episode_ids: &HashMap<String, Vec<String>>,
) -> (Vec<SearchResultItem>, Vec<SearchResultItem>) {
    let query_raw = raw_query.trim().to_lowercase();
    let query_norm = normalize_for_match(raw_query);
    if query_raw.is_empty() && query_norm.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let tokens: Vec<&str> = query_norm.split_whitespace().collect();

    // Cross-reference Put.io file IDs <-> matched metadata titles & filenames.
    let mut matched_title_by_file_id: HashMap<u64, String> = HashMap::new();
    for movie in movies {
        if let Ok(id) = movie.file_id.parse::<u64>() {
            matched_title_by_file_id
                .entry(id)
                .or_insert_with(|| movie.title.to_string());
        }
    }
    for show in shows {
        if let Some(ep_ids) = tv_episode_ids.get(show.file_id.as_str()) {
            for ep_id in ep_ids {
                if let Ok(id) = ep_id.parse::<u64>() {
                    matched_title_by_file_id
                        .entry(id)
                        .or_insert_with(|| show.title.to_string());
                }
            }
        }
    }

    // 1. Media results (movies + TV shows matching metadata title, genres/year, or linked filenames)
    let mut media_hits: Vec<(u8, String, SearchResultItem)> = Vec::new();
    for item in movies.iter().chain(shows.iter()) {
        let mut best_rank = match_rank(item.title.as_str(), &query_raw, &query_norm, &tokens);

        // Also match against year/genres
        if best_rank.is_none() {
            let extra = format!("{} {}", item.year_label, item.genre_line);
            if let Some(r) = match_rank(&extra, &query_raw, &query_norm, &tokens) {
                best_rank = Some(r.saturating_add(4));
            }
        }

        // Also match if any associated Put.io filename matches the query
        if best_rank.is_none() {
            let linked_match = if item.is_tv {
                tv_episode_ids
                    .get(item.file_id.as_str())
                    .into_iter()
                    .flatten()
                    .filter_map(|id| id.parse::<u64>().ok())
                    .filter_map(|id| index.entry(id))
                    .filter_map(|(entry, _)| {
                        match_rank(&entry.file.name, &query_raw, &query_norm, &tokens)
                    })
                    .min()
            } else {
                item.file_id
                    .parse::<u64>()
                    .ok()
                    .and_then(|id| index.entry(id))
                    .and_then(|(entry, _)| {
                        match_rank(&entry.file.name, &query_raw, &query_norm, &tokens)
                    })
            };
            if let Some(r) = linked_match {
                best_rank = Some(r.saturating_add(4));
            }
        }

        if let Some(rank) = best_rank {
            let has_poster = item.poster.size().width > 0 && item.poster.size().height > 0;
            media_hits.push((
                rank,
                item.title.to_lowercase(),
                SearchResultItem {
                    kind: "media".into(),
                    icon_name: if item.is_tv { "media" } else { "film" }.into(),
                    title: item.title.clone(),
                    subtitle: media_subtitle(item).into(),
                    badge: if item.is_tv { "TV Show" } else { "Movie" }.into(),
                    poster: item.poster.clone(),
                    has_poster,
                    target_id: item.file_id.clone(),
                },
            ));
        }
    }
    media_hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    media_hits.truncate(MAX_MEDIA_RESULTS);
    let media_results = media_hits.into_iter().map(|(_, _, item)| item).collect();

    // 2. Files & folders matching filename, linked metadata title, or folder path
    let mut file_hits: Vec<(u8, bool, String, SearchResultItem)> = Vec::new();
    for (entry, parent_id) in index.all_entries() {
        let name_rank = match_rank(&entry.file.name, &query_raw, &query_norm, &tokens);
        let meta_title = matched_title_by_file_id.get(&entry.file.id);
        let meta_rank = meta_title
            .and_then(|title| match_rank(title, &query_raw, &query_norm, &tokens))
            .map(|r| r.saturating_add(2));

        let mut best_rank = match (name_rank, meta_rank) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let path_stack = index.path(parent_id);
        let location = location_text(&path_stack);
        if best_rank.is_none() {
            let combined = format!("{location} {}", entry.file.name);
            if match_rank(&combined, &query_raw, &query_norm, &tokens).is_some() {
                best_rank = Some(6);
            }
        }

        if let Some(rank) = best_rank {
            let is_folder = entry.file.file_type == "FOLDER";
            let (kind, _) = kind_for(&entry.file);
            let subtitle = match meta_title {
                Some(title) if !title.is_empty() => format!("{location} · {title}"),
                _ => location,
            };
            file_hits.push((
                rank,
                !is_folder,
                entry.file.name.to_lowercase(),
                SearchResultItem {
                    kind: if is_folder { "folder" } else { "file" }.into(),
                    icon_name: file_icon_name(kind).into(),
                    title: entry.file.name.as_str().into(),
                    subtitle: subtitle.into(),
                    badge: format_size(entry.aggregate_size).into(),
                    poster: Default::default(),
                    has_poster: false,
                    target_id: entry.file.id.to_string().into(),
                },
            ));
        }
    }
    file_hits.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    file_hits.truncate(MAX_FILE_RESULTS);
    let file_results = file_hits.into_iter().map(|(_, _, _, item)| item).collect();

    (media_results, file_results)
}

pub(crate) fn install(
    app: &AppWindow,
    state: &UiState,
    models: &UiModels,
    services: &Services,
    request_refresh: Rc<dyn Fn()>,
) {
    let perform_search: Rc<dyn Fn(&AppWindow)> = Rc::new({
        let tree = state.tree.clone();
        let all_movies = state.media_all_movies.clone();
        let all_shows = state.media_all_shows.clone();
        let tv_episode_ids = state.media_tv_episode_ids.clone();
        let media_model = models.global_search_media.clone();
        let files_model = models.global_search_files.clone();
        move |app: &AppWindow| {
            let query = app.get_global_search_query();
            let index = tree_index(&tree.read().unwrap());
            let movies = all_movies.borrow();
            let shows = all_shows.borrow();
            let ep_ids = tv_episode_ids.borrow();
            let (media_results, file_results) =
                run_search(&query, &index, &movies, &shows, &ep_ids);
            media_model.set_vec(media_results);
            files_model.set_vec(file_results);
        }
    });

    app.on_global_search_opened({
        let weak = app.as_weak();
        let all_movies = state.media_all_movies.clone();
        let all_shows = state.media_all_shows.clone();
        let matched_store = services.matched_store.clone();
        let perform_search = perform_search.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            // Ensure media library metadata is loaded if the user hasn't opened Media yet.
            if all_movies.borrow().is_empty() && all_shows.borrow().is_empty() {
                if let Ok(matched) = matched_store.get_matched_snapshot() {
                    if !matched.movies.is_empty() || !matched.tv.is_empty() {
                        app.invoke_media_refresh();
                    }
                }
            }
            perform_search(&app);
        }
    });

    app.on_global_search_query_changed({
        let weak = app.as_weak();
        let perform_search = perform_search.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            perform_search(&app);
        }
    });

    app.on_global_search_select({
        let weak = app.as_weak();
        let tree = state.tree.clone();
        let current_folder = state.current_folder.clone();
        let path_stack = state.path_stack.clone();
        let file_state = services.file_state.clone();
        let request_refresh = request_refresh.clone();
        move |kind, target_id| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            app.set_global_search_open(false);

            match kind.as_str() {
                "media" => {
                    app.invoke_media_item_clicked(target_id);
                }
                "folder" => {
                    let Ok(id) = target_id.parse::<u64>() else {
                        return;
                    };
                    let index = tree_index(&tree.read().unwrap());
                    if index.entry(id).is_none() {
                        return;
                    }
                    let folder_path = index.path(id);
                    app.set_files_trash_open(false);
                    app.set_files_query("".into());
                    *current_folder.borrow_mut() = id;
                    *path_stack.borrow_mut() = folder_path;
                    app.set_detail_open(false);
                    app.set_detail_item(empty_file_item());
                    app.set_view(VIEW_FILES);
                    request_refresh();
                }
                "file" => {
                    let Ok(id) = target_id.parse::<u64>() else {
                        return;
                    };
                    let index = tree_index(&tree.read().unwrap());
                    let Some((entry, parent_stack)) = index.entry(id) else {
                        return;
                    };
                    let parent_id = parent_stack.last().map(|(pid, _)| *pid).unwrap_or(0);
                    let location = location_text(&parent_stack);
                    app.set_files_trash_open(false);
                    app.set_files_query("".into());
                    *current_folder.borrow_mut() = parent_id;
                    *path_stack.borrow_mut() = parent_stack;
                    app.set_view(VIEW_FILES);
                    request_refresh();
                    let entries = file_state.read().unwrap().entries().clone();
                    app.set_detail_item(put_to_file_item(&entry, &location, &entries));
                    app.set_detail_open(true);
                }
                _ => {}
            }
        }
    });

    app.on_global_search_torrents({
        let weak = app.as_weak();
        move |query| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            app.set_global_search_open(false);
            app.set_discover_tab(2);
            app.set_view(9);
            app.set_magnets_query(query);
            app.invoke_magnets_search();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::putio::types::{DirectoryNode, PutIoFile, UnifiedDirectoryTree};

    fn dummy_file(id: u64, name: &str, file_type: &str, size: u64) -> PutIoFile {
        PutIoFile {
            id,
            name: name.to_string(),
            size,
            file_type: file_type.to_string(),
            parent_id: Some(0),
            ..Default::default()
        }
    }

    fn dummy_media(title: &str, file_id: &str, is_tv: bool) -> MediaItem {
        MediaItem {
            title: title.into(),
            meta: if is_tv { "2S · 16E · 2022" } else { "2024" }.into(),
            rating: "".into(),
            imdb_rating: "".into(),
            poster: Default::default(),
            poster_loading: false,
            backdrop: Default::default(),
            overview: "".into(),
            year_label: if is_tv { "2022" } else { "2024" }.into(),
            stats_label: "".into(),
            genre_line: "Sci-Fi".into(),
            resolution: "2160p".into(),
            progress: 0.0,
            is_tv,
            initials: "".into(),
            file_id: file_id.into(),
            added_at: "".into(),
        }
    }

    #[test]
    fn matches_filenames_with_punctuation_and_surfaces_metadata_linked_files() {
        let mut tree = UnifiedDirectoryTree::default();
        tree.root.children.push(DirectoryNode {
            file: Some(dummy_file(10, "Movies", "FOLDER", 0)),
            children: vec![],
            files: vec![
                dummy_file(101, "Dune.Part.Two.2024.2160p.mkv", "VIDEO", 12_000_000_000),
                dummy_file(102, "tt11280740.s02e04.mkv", "VIDEO", 4_000_000_000),
            ],
        });
        let index = TreeIndex::build(&tree);
        let movies = vec![dummy_media("Dune: Part Two", "101", false)];
        let shows = vec![dummy_media("Severance", "tv:95396", true)];
        let mut tv_eps = HashMap::new();
        tv_eps.insert("tv:95396".to_string(), vec!["102".to_string()]);

        // Searching "dune part" matches both media item and dotted filename
        let (media, files) = run_search("dune part", &index, &movies, &shows, &tv_eps);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].title.as_str(), "Dune: Part Two");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].title.as_str(), "Dune.Part.Two.2024.2160p.mkv");

        // Searching "Severance" matches BOTH the TV Show AND the cryptic filename matched to it!
        let (media, files) = run_search("Severance", &index, &movies, &shows, &tv_eps);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].title.as_str(), "Severance");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].title.as_str(), "tt11280740.s02e04.mkv");
        assert!(files[0].subtitle.as_str().contains("Severance"));

        // Searching by cryptic filename also surfaces the linked Media show!
        let (media, files) = run_search("tt11280740", &index, &movies, &shows, &tv_eps);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].title.as_str(), "Severance");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].title.as_str(), "tt11280740.s02e04.mkv");
    }
}
