//! TV series detail page: season tabs, episode rows, hero, and Slint callbacks.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use crate::metadata::tmdb::{Episode, TVSeasonDetails, TVSeriesDetails};
use slint::{ComponentHandle, Model, VecModel};
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::warn;

use crate::putio::types::{DirectoryNode, UnifiedDirectoryTree};
use crate::storage::file_state::{FileStateEntry, FileStateStore};
use crate::storage::imdb_store::ImdbCache;
use crate::storage::matched_store::{MatchedData, MatchedStore};
use crate::storage::tmdb_store::{CacheEntry, TMDBStore, EPISODE_PEOPLE};
use crate::{AppWindow, TvDetailItem, TvEpisodeCredit, TvEpisodeRow, TvHeroBadge, TvSeasonTab};

use super::media::{
    download_backdrop_hd, load_cached_backdrop, load_cached_poster, poster_cache_path,
};
use super::models::UiModels;
use super::ratings::{episode_imdb_id, imdb_label, show_imdb_id, tmdb_label};
use super::state::UiState;
use super::{Services, VIEW_MEDIA, VIEW_TV_SHOW};

/// TMDB size for posters, season art and episode stills.
const POSTER_SIZE: &str = "w342";
/// TMDB size for the small round guest-star / crew avatars.
const AVATAR_SIZE: &str = "w185";
/// Parallel artwork downloads for the TV show page (shared across batches).
const ARTWORK_CONCURRENCY: usize = 6;
/// Finished artwork is patched into the open show in batches this far apart.
const ARTWORK_PATCH_DELAY: Duration = Duration::from_millis(120);

/// One artwork download: TMDB path (or absolute URL) and the TMDB size to fetch.
type ArtJob = (String, &'static str);

/// A season of the open show, deserialized once when the show is opened.
struct CachedSeason {
    number: i32,
    details: Option<TVSeasonDetails>,
    /// Episodes of this season that have a file in the library.
    matched: usize,
    /// TMDB episode id -> IMDb id, for the episodes that have a file.
    episode_imdb: HashMap<i32, String>,
}

/// Artwork paths behind one visible episode row, so finished downloads can be patched in place.
#[derive(Clone)]
struct RowArt {
    file_id: slint::SharedString,
    still: String,
    credit_photos: Vec<String>,
}

/// Everything the season tabs need for the currently open show. Switching seasons only reads
/// file state + IMDb ratings fresh; metadata, tree walk and season decoding are reused.
struct ShowCache {
    order: HashMap<i32, i32>,
    series_id: i32,
    series_episode_ids: HashSet<i32>,
    episode_to_file: HashMap<i32, String>,
    seasons: Vec<CachedSeason>,
    show_imdb: String,
    hero_poster: String,
    season_poster: String,
    rows_art: Vec<RowArt>,
}

thread_local! {
    static SHOW_CACHE: RefCell<Option<ShowCache>> = const { RefCell::new(None) };
    /// Artwork paths currently downloading, so repeated season switches don't re-enqueue them.
    static ART_IN_FLIGHT: RefCell<HashSet<String>> = RefCell::default();
    /// Finished artwork waiting for the next debounced patch.
    static ART_DONE: RefCell<HashSet<String>> = RefCell::default();
    static ART_PATCH_ARMED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn parse_season_cache_key(key: &str) -> Option<i32> {
    let rest = key.strip_prefix("season_")?;
    rest.split('_').next()?.parse().ok()
}

pub(crate) fn load_tv_season_details_from_sub(
    sub: &std::collections::HashMap<String, CacheEntry>,
    season_number: i32,
) -> Option<TVSeasonDetails> {
    for (key, entry) in sub {
        if parse_season_cache_key(key) == Some(season_number) {
            return serde_json::from_value(entry.data.clone()).ok();
        }
    }
    None
}

fn tv_status_badge_label(status: &str) -> Option<String> {
    if status.is_empty() {
        return None;
    }
    Some(
        match status {
            "Ended" => "Ended",
            "Canceled" | "Cancelled" => "Canceled",
            "Returning Series" => "Returning",
            "In Production" => "In production",
            "To Be Determined" => "TBD",
            "Pilot" => "Pilot",
            "Planned" => "Planned",
            other => other,
        }
        .to_string(),
    )
}

fn tv_status_detail_label(status: &str) -> String {
    if status.is_empty() {
        return "—".to_string();
    }
    match status {
        "Ended" => "Ended".to_string(),
        "Canceled" | "Cancelled" => "Canceled".to_string(),
        "Returning Series" => "Returning Series".to_string(),
        "In Production" => "In Production".to_string(),
        _ => status.to_string(),
    }
}

fn format_us_long_date(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    if iso.len() < 10 {
        return iso.to_string();
    }
    let y = &iso[0..4];
    let month_part = &iso[5..7];
    let day_part = &iso[8..10];
    let Ok(mi) = month_part.parse::<usize>() else {
        return iso.to_string();
    };
    let Ok(di) = day_part.parse::<usize>() else {
        return iso.to_string();
    };
    if !(1..=12).contains(&mi) {
        return iso.to_string();
    }
    format!("{} {}, {}", MONTHS[mi - 1], di, y)
}

/// Episode id as `merge_tvmaze` stores it: TVMaze matches use negative ids. Idempotent, so it is
/// safe on both raw and already-merged snapshots.
fn normalized_episode_id(matched: &MatchedData, file_id: &str, episode_id: i32) -> i32 {
    if matched
        .tv_source
        .get(file_id)
        .is_some_and(|s| s == "tvmaze")
    {
        episode_id
            .checked_abs()
            .and_then(i32::checked_neg)
            .unwrap_or(0)
    } else {
        episode_id
    }
}

fn for_each_tree_file(node: &DirectoryNode, f: &mut impl FnMut(u64)) {
    for file in &node.files {
        f(file.id);
    }
    for child in &node.children {
        for_each_tree_file(child, f);
    }
}

/// Episode id -> file id for this show's episodes whose matched file is still in the tree.
/// Deterministic (lowest file id wins) so it can be compared between refreshes.
fn library_episode_map(
    series_episode_ids: &HashSet<i32>,
    matched: &MatchedData,
    root: &DirectoryNode,
) -> HashMap<i32, String> {
    let candidates: HashMap<u64, i32> = matched
        .tv
        .iter()
        .filter_map(|(file_id, &episode_id)| {
            let episode_id = normalized_episode_id(matched, file_id, episode_id);
            if episode_id == 0 || !series_episode_ids.contains(&episode_id) {
                return None;
            }
            Some((file_id.parse::<u64>().ok()?, episode_id))
        })
        .collect();
    let mut best: HashMap<i32, u64> = HashMap::new();
    if !candidates.is_empty() {
        for_each_tree_file(root, &mut |id| {
            if let Some(&episode_id) = candidates.get(&id) {
                best.entry(episode_id)
                    .and_modify(|cur| *cur = (*cur).min(id))
                    .or_insert(id);
            }
        });
    }
    best.into_iter()
        .map(|(episode_id, id)| (episode_id, id.to_string()))
        .collect()
}

/// Load a cached image, or record it as an artwork job when it still needs downloading.
fn cached_or_queue(path: &str, size: &'static str, jobs: &mut Vec<ArtJob>) -> slint::Image {
    if path.is_empty() {
        return Default::default();
    }
    match load_cached_poster(path) {
        Some(img) => img,
        None => {
            jobs.push((path.to_string(), size));
            Default::default()
        }
    }
}

/// Credits for one episode row, plus the profile path behind each credit (empty when none).
fn build_episode_credits(
    ep: &Episode,
    jobs: &mut Vec<ArtJob>,
) -> (Vec<TvEpisodeCredit>, Vec<String>) {
    let mut out: Vec<TvEpisodeCredit> = Vec::new();
    let mut photos: Vec<String> = Vec::new();
    for g in ep.guest_stars.iter().take(EPISODE_PEOPLE) {
        if out.len() >= EPISODE_PEOPLE {
            break;
        }
        let role = if !g.character.trim().is_empty() {
            g.character.trim().to_string()
        } else {
            "Guest Star".to_string()
        };
        out.push(TvEpisodeCredit {
            name: g.name.as_str().into(),
            role: role.as_str().into(),
            photo: cached_or_queue(&g.profile_path, AVATAR_SIZE, jobs),
        });
        photos.push(g.profile_path.clone());
    }
    let mut crew_added = 0usize;
    for c in &ep.crew {
        let job = c.job.trim();
        if job.is_empty() || c.name.trim().is_empty() {
            continue;
        }
        if out.len() >= 2 * EPISODE_PEOPLE || crew_added >= EPISODE_PEOPLE {
            break;
        }
        out.push(TvEpisodeCredit {
            name: c.name.as_str().into(),
            role: job.into(),
            photo: cached_or_queue(&c.profile_path, AVATAR_SIZE, jobs),
        });
        photos.push(c.profile_path.clone());
        crew_added += 1;
    }
    (out, photos)
}

fn tv_spoken_names(details: &TVSeriesDetails, max: usize) -> String {
    let mut names: Vec<String> = details
        .spoken_languages
        .iter()
        .filter_map(|s| {
            let n = s.english_name.trim();
            if !n.is_empty() {
                Some(n.to_string())
            } else {
                let n2 = s.name.trim();
                if !n2.is_empty() {
                    Some(n2.to_string())
                } else {
                    None
                }
            }
        })
        .take(max)
        .collect();
    names.sort();
    names.dedup();
    names.join(", ")
}

fn tv_original_language_display(details: &TVSeriesDetails) -> String {
    let code = details.original_language.trim();
    if code.is_empty() {
        return String::new();
    }
    let lower = code.to_lowercase();
    for sl in &details.spoken_languages {
        if sl.iso_639_1.to_lowercase() == lower {
            let name = sl.english_name.trim();
            if !name.is_empty() {
                return format!("{} ({})", name, code.to_uppercase());
            }
        }
    }
    code.to_uppercase()
}

/// Reset the page when the show (or its details) is missing from the metadata cache.
fn clear_tv_show(
    app: &AppWindow,
    title: &str,
    tv_seasons_model: &Rc<VecModel<TvSeasonTab>>,
    tv_episodes_model: &Rc<VecModel<TvEpisodeRow>>,
    tv_hero_badges_model: &Rc<VecModel<TvHeroBadge>>,
    tv_detail_items_model: &Rc<VecModel<TvDetailItem>>,
) {
    SHOW_CACHE.with(|c| *c.borrow_mut() = None);
    tv_seasons_model.set_vec(vec![]);
    tv_episodes_model.set_vec(vec![]);
    tv_hero_badges_model.set_vec(vec![]);
    tv_detail_items_model.set_vec(vec![]);
    app.set_tv_show_has_hero_badges(false);
    app.set_tv_show_series_details_visible(false);
    app.set_tv_show_stats_line("".into());
    app.set_tv_show_first_file_id("".into());
    app.set_tv_show_title(title.into());
    app.set_tv_show_overview("".into());
}

/// Empty label+value acts as a transparent spacer in the details grid.
fn detail_slot(label: &str, value: String) -> TvDetailItem {
    let v = value.trim().to_string();
    if v.is_empty() || v == "—" {
        TvDetailItem {
            label: "".into(),
            value: "".into(),
        }
    } else {
        TvDetailItem {
            label: label.into(),
            value: v.into(),
        }
    }
}

/// Full rebuild of the TV show page: reads every metadata store, walks the tree, decodes all
/// seasons once, and caches the result so season switches only rebuild the episode list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn refresh_tv_show_ui(
    app: &AppWindow,
    series_id: i32,
    season_idx_override: Option<usize>,
    tree: &Arc<RwLock<UnifiedDirectoryTree>>,
    matched_store: &Arc<MatchedStore>,
    tmdb_store: &Arc<TMDBStore>,
    tvmaze_store: &Arc<crate::storage::tvmaze_store::TVMazeStore>,
    imdb_store: &Arc<crate::storage::imdb_store::ImdbStore>,
    file_state: &Arc<RwLock<FileStateStore>>,
    tv_seasons_model: &Rc<VecModel<TvSeasonTab>>,
    tv_episodes_model: &Rc<VecModel<TvEpisodeRow>>,
    tv_hero_badges_model: &Rc<VecModel<TvHeroBadge>>,
    tv_detail_items_model: &Rc<VecModel<TvDetailItem>>,
    rt: &Arc<Runtime>,
) {
    let mut matched = matched_store.get_matched_snapshot().unwrap_or_default();
    let mut tmdb_cache = tmdb_store.get_cache_snapshot().unwrap_or_default();
    super::media_library::merge_tvmaze(
        &mut tmdb_cache,
        &mut matched,
        &tvmaze_store.get_cache_snapshot().unwrap_or_default(),
    );
    let order =
        super::media_library::library_order(&tmdb_cache, &mut matched, &tree.read().unwrap().root);
    let clear = |title: &str| {
        clear_tv_show(
            app,
            title,
            tv_seasons_model,
            tv_episodes_model,
            tv_hero_badges_model,
            tv_detail_items_model,
        )
    };

    let Some(sub) = tmdb_cache.tv.get(&series_id.to_string()) else {
        clear("Show not in cache");
        return;
    };

    let details: TVSeriesDetails = {
        let preferred = sub.get("details_en-US").or_else(|| {
            sub.keys()
                .find(|k| k.starts_with("details_"))
                .and_then(|k| sub.get(k))
        });
        let Some(entry) = preferred else {
            clear("Details unavailable");
            return;
        };
        match serde_json::from_value::<TVSeriesDetails>(entry.data.clone()) {
            Ok(d) => d,
            Err(_) => {
                clear("Details unavailable");
                return;
            }
        }
    };

    let mut season_numbers: Vec<i32> = sub
        .keys()
        .filter_map(|k| parse_season_cache_key(k))
        .collect();
    season_numbers.sort_unstable();
    season_numbers.dedup();

    // Decode every season exactly once.
    let decoded: Vec<(i32, Option<TVSeasonDetails>)> = season_numbers
        .iter()
        .map(|&sn| (sn, load_tv_season_details_from_sub(sub, sn)))
        .collect();
    let series_episode_ids: HashSet<i32> = decoded
        .iter()
        .filter_map(|(_, sd)| sd.as_ref())
        .flat_map(|sd| sd.episodes.iter().map(|e| e.id))
        .filter(|&id| id != 0)
        .collect();
    let episode_to_file = {
        let tree_guard = tree.read().unwrap();
        library_episode_map(&series_episode_ids, &matched, &tree_guard.root)
    };
    let seasons: Vec<CachedSeason> = decoded
        .into_iter()
        .map(|(number, details)| {
            let mut matched_count = 0usize;
            let mut episode_imdb = HashMap::new();
            if let Some(sd) = &details {
                for e in &sd.episodes {
                    if episode_to_file.contains_key(&e.id) {
                        matched_count += 1;
                        episode_imdb.insert(
                            e.id,
                            episode_imdb_id(sub, sd.season_number, e.episode_number),
                        );
                    }
                }
            }
            CachedSeason {
                number,
                details,
                matched: matched_count,
                episode_imdb,
            }
        })
        .collect();

    let tabs: Vec<TvSeasonTab> = seasons
        .iter()
        .map(|s| {
            let label = if s.number == 0 {
                format!("Specials ({})", s.matched)
            } else {
                format!("Season {} ({})", s.number, s.matched)
            };
            TvSeasonTab {
                season_number: s.number,
                label: label.as_str().into(),
            }
        })
        .collect();
    tv_seasons_model.set_vec(tabs);

    let imdb_cache = imdb_store.get_cache_snapshot().unwrap_or_default();
    let show_imdb = show_imdb_id(sub);
    let y1 = details.first_air_date.get(..4).unwrap_or("");
    let y2 = details.last_air_date.get(..4).unwrap_or("");
    let years_label = if y1.is_empty() {
        String::new()
    } else if y2.is_empty() || y1 == y2 {
        format!("{y1} – Present")
    } else {
        format!("{y1} – {y2}")
    };

    let lib_eps: usize = seasons.iter().map(|s| s.matched).sum();
    let lib_seasons = seasons.iter().filter(|s| s.matched > 0).count();
    let stats_line = if lib_seasons > 0 || lib_eps > 0 {
        format!(
            "{} season{} · {} episode{}",
            lib_seasons,
            if lib_seasons == 1 { "" } else { "s" },
            lib_eps,
            if lib_eps == 1 { "" } else { "s" },
        )
    } else if details.number_of_seasons > 0 || details.number_of_episodes > 0 {
        format!(
            "{} season{} · {} episode{}",
            details.number_of_seasons,
            if details.number_of_seasons == 1 {
                ""
            } else {
                "s"
            },
            details.number_of_episodes,
            if details.number_of_episodes == 1 {
                ""
            } else {
                "s"
            },
        )
    } else {
        String::new()
    };

    let mut hero_badges: Vec<TvHeroBadge> = Vec::new();
    if let Some(l) = tv_status_badge_label(&details.status) {
        hero_badges.push(TvHeroBadge {
            text: l.into(),
            style: 0,
        });
    }
    if details.in_production {
        hero_badges.push(TvHeroBadge {
            text: "In Production".into(),
            style: 1,
        });
    }
    for g in &details.genres {
        if !g.name.is_empty() {
            hero_badges.push(TvHeroBadge {
                text: g.name.as_str().into(),
                style: 2,
            });
        }
    }
    app.set_tv_show_has_hero_badges(!hero_badges.is_empty());
    tv_hero_badges_model.set_vec(hero_badges);

    app.set_tv_show_title(details.name.as_str().into());
    app.set_tv_show_tagline(details.tagline.as_str().into());
    app.set_tv_show_tmdb_rating(
        tmdb_label(details.vote_average, details.vote_count, false)
            .as_str()
            .into(),
    );
    app.set_tv_show_imdb_rating(imdb_label(&imdb_cache, &show_imdb, false).as_str().into());
    app.set_tv_show_years_label(years_label.as_str().into());
    app.set_tv_show_overview(details.overview.as_str().into());
    app.set_tv_show_stats_line(stats_line.as_str().into());

    let mut jobs: Vec<ArtJob> = Vec::new();
    let backdrop = if !details.backdrop_path.is_empty() {
        load_cached_backdrop(&details.backdrop_path).unwrap_or_default()
    } else {
        Default::default()
    };
    // Checked once; a miss is queued with the rest of the page's artwork.
    let hero_poster = cached_or_queue(&details.poster_path, POSTER_SIZE, &mut jobs);
    app.set_tv_show_backdrop(backdrop);
    app.set_tv_show_hero_poster(hero_poster);
    app.set_tv_show_series_id(series_id);

    // Row 1: TMDB rating · Type · Status · Avg. runtime · Seasons · Episodes
    let rating_val = tmdb_label(details.vote_average, details.vote_count, true);

    let type_s = if !details.series_type.trim().is_empty() {
        details.series_type.trim().to_string()
    } else if details.number_of_seasons <= 1
        && details.number_of_episodes <= 20
        && details.number_of_episodes > 0
    {
        "Miniseries".to_string()
    } else {
        "Series".to_string()
    };

    let runtime_val = if !details.episode_run_time.is_empty() {
        let sum: i32 = details.episode_run_time.iter().sum();
        let n = details.episode_run_time.len() as i32;
        let avg = ((f64::from(sum)) / (f64::from(n))).round() as i32;
        format!("{avg}m")
    } else {
        String::new()
    };

    let seasons_val = if details.number_of_seasons > 0 {
        format!("{}", details.number_of_seasons)
    } else {
        String::new()
    };

    let episodes_val = if details.number_of_episodes > 0 {
        format!("{}", details.number_of_episodes)
    } else {
        String::new()
    };

    // Row 2: Spoken · Origin · Original · IMDb rating · Language · Networks
    let locale_spoken = tv_spoken_names(&details, 3);
    let locale_origin = details.origin_country.join(", ");
    let original_title = {
        let on = details.original_name.trim();
        let tn = details.name.trim();
        if !on.is_empty() && on != tn {
            on.to_string()
        } else {
            String::new()
        }
    };
    let imdb_val = imdb_label(&imdb_cache, &show_imdb, true);
    let lang_disp = tv_original_language_display(&details);
    let nets_label: String = details
        .networks
        .iter()
        .filter(|n| !n.name.trim().is_empty())
        .take(3)
        .map(|n| n.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    // Only include populated fields so the details grid never shows blank holes.
    let detail_items: Vec<TvDetailItem> = [
        ("TMDB rating", rating_val),
        ("IMDb rating", imdb_val),
        ("Type", type_s),
        ("Status", tv_status_detail_label(&details.status)),
        ("Avg. runtime", runtime_val),
        ("Seasons", seasons_val),
        ("Episodes", episodes_val),
        ("Spoken", locale_spoken),
        ("Origin", locale_origin),
        ("Original", original_title),
        ("Language", lang_disp),
        ("Networks", nets_label),
    ]
    .into_iter()
    .filter(|(_, val)| !val.trim().is_empty())
    .map(|(label, val)| detail_slot(label, val))
    .collect();

    let show_series_details = !detail_items.is_empty();
    tv_detail_items_model.set_vec(detail_items);
    app.set_tv_show_series_details_visible(show_series_details);

    let mut cache = ShowCache {
        order,
        series_id,
        series_episode_ids,
        episode_to_file,
        seasons,
        show_imdb,
        hero_poster: details.poster_path.clone(),
        season_poster: String::new(),
        rows_art: Vec::new(),
    };
    {
        let fs = file_state.read().unwrap();
        jobs.extend(render_season(
            app,
            &mut cache,
            season_idx_override.unwrap_or(0),
            fs.entries(),
            &imdb_cache,
            tv_episodes_model,
        ));
    }
    SHOW_CACHE.with(|c| *c.borrow_mut() = Some(cache));

    // Backdrop is fetched at w1280; show it as soon as it lands if this show is still open.
    if !details.backdrop_path.is_empty() {
        let bp = details.backdrop_path.clone();
        let weak = app.as_weak();
        rt.spawn(async move {
            download_backdrop_hd(bp.clone()).await;
            let _ = weak.upgrade_in_event_loop(move |app| {
                if app.get_tv_show_series_id() != series_id {
                    return;
                }
                if let Some(img) = load_cached_backdrop(&bp) {
                    app.set_tv_show_backdrop(img);
                }
            });
        });
    }

    enqueue_tv_artwork(app, jobs, rt);
}

/// Rebuild only the season header block and the episode rows from the show cache.
/// Returns artwork that still needs downloading.
fn render_season(
    app: &AppWindow,
    cache: &mut ShowCache,
    idx: usize,
    file_state_entries: &BTreeMap<String, FileStateEntry>,
    imdb_cache: &ImdbCache,
    tv_episodes_model: &Rc<VecModel<TvEpisodeRow>>,
) -> Vec<ArtJob> {
    let mut jobs: Vec<ArtJob> = Vec::new();
    let n_tabs = cache.seasons.len();
    let idx = if n_tabs == 0 {
        0usize
    } else {
        idx.min(n_tabs - 1)
    };
    app.set_tv_show_season_idx(idx as i32);

    let season = cache.seasons.get(idx);
    let sel_sn = season.map(|s| s.number);
    let season_details = season.and_then(|s| s.details.as_ref());

    cache.season_poster = String::new();
    if let (Some(season), Some(sd)) = (season, season_details) {
        let block_title: slint::SharedString = if !sd.name.is_empty() {
            sd.name.as_str().into()
        } else if let Some(sn) = sel_sn {
            format!("Season {sn}").into()
        } else {
            "Season".into()
        };
        app.set_tv_show_season_block_title(block_title);

        let meta = format!(
            "{} matched · {} episodes · {}",
            season.matched,
            sd.episodes.len(),
            sd.air_date
        );
        app.set_tv_show_season_block_meta(meta.as_str().into());
        app.set_tv_show_season_block_overview(sd.overview.as_str().into());
        app.set_tv_show_season_block_poster(cached_or_queue(
            &sd.poster_path,
            POSTER_SIZE,
            &mut jobs,
        ));
        cache.season_poster = sd.poster_path.clone();
    } else {
        app.set_tv_show_season_block_title("".into());
        app.set_tv_show_season_block_meta("".into());
        app.set_tv_show_season_block_overview("".into());
        app.set_tv_show_season_block_poster(Default::default());
    }

    let mut rows: Vec<(TvEpisodeRow, RowArt)> = Vec::new();
    if let (Some(season), Some(sd)) = (season, season_details) {
        for ep in &sd.episodes {
            let Some(file_id) = cache.episode_to_file.get(&ep.id) else {
                continue;
            };
            let still = cached_or_queue(&ep.still_path, POSTER_SIZE, &mut jobs);
            let air_fmt = format_us_long_date(ep.air_date.as_str());
            let duration_label = if ep.runtime > 0 {
                format!("{}m", ep.runtime)
            } else {
                String::new()
            };
            let tmdb_rating_label = tmdb_label(ep.vote_average, ep.vote_count, true);
            let imdb_rating_label = imdb_label(
                imdb_cache,
                season
                    .episode_imdb
                    .get(&ep.id)
                    .map(String::as_str)
                    .unwrap_or(""),
                true,
            );
            let (credits_vec, credit_photos) = build_episode_credits(ep, &mut jobs);
            let entry = file_state_entries.get(file_id);
            let file_id: slint::SharedString = file_id.as_str().into();
            rows.push((
                TvEpisodeRow {
                    ep_num: cache
                        .order
                        .get(&ep.id)
                        .copied()
                        .unwrap_or(ep.episode_number),
                    title: ep.name.as_str().into(),
                    watched: entry.map(|e| e.is_completed()).unwrap_or(false),
                    progress: entry.map(|e| e.progress_ratio()).unwrap_or(0.0),
                    air_date: air_fmt.as_str().into(),
                    duration_label: duration_label.as_str().into(),
                    overview: ep.overview.as_str().into(),
                    tmdb_rating_label: tmdb_rating_label.as_str().into(),
                    imdb_rating_label: imdb_rating_label.as_str().into(),
                    still,
                    file_id: file_id.clone(),
                    credits: slint::ModelRc::new(VecModel::from(credits_vec)),
                },
                RowArt {
                    file_id,
                    still: ep.still_path.clone(),
                    credit_photos,
                },
            ));
        }
    }
    rows.sort_by_key(|(r, _)| r.ep_num);
    let (ep_rows, rows_art): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    let hero_ep = ep_rows
        .iter()
        .find(|r| !r.file_id.is_empty() && !r.watched && r.progress > 0.0 && r.progress < 0.9)
        .or_else(|| ep_rows.iter().find(|r| !r.file_id.is_empty() && !r.watched))
        .or_else(|| ep_rows.iter().find(|r| !r.file_id.is_empty()));
    let (first_file_id, play_label) = match hero_ep {
        Some(ep) => {
            let prefix = if !ep.watched && ep.progress > 0.0 && ep.progress < 0.9 {
                "Resume"
            } else {
                "Play"
            };
            let label = match sel_sn {
                Some(sn) => format!("{prefix} S{sn} · E{}", ep.ep_num),
                None => format!("{prefix} E{}", ep.ep_num),
            };
            (ep.file_id.clone(), slint::SharedString::from(label))
        }
        None => (
            slint::SharedString::default(),
            slint::SharedString::from("Play"),
        ),
    };
    app.set_tv_show_first_file_id(first_file_id);
    app.set_tv_show_play_label(play_label);
    tv_episodes_model.set_vec(ep_rows);
    cache.rows_art = rows_art;
    jobs
}

/// Re-apply the show-level IMDb labels (ratings may have been refreshed since the full build).
fn patch_show_imdb(
    app: &AppWindow,
    cache: &ShowCache,
    imdb_cache: &ImdbCache,
    tv_detail_items_model: &Rc<VecModel<TvDetailItem>>,
) {
    let hero: slint::SharedString = imdb_label(imdb_cache, &cache.show_imdb, false).into();
    if app.get_tv_show_imdb_rating() != hero {
        app.set_tv_show_imdb_rating(hero);
    }
    let imdb_val = imdb_label(imdb_cache, &cache.show_imdb, true);
    let existing_idx = tv_detail_items_model
        .iter()
        .position(|i| i.label.as_str() == "IMDb rating");
    if imdb_val.trim().is_empty() {
        if let Some(idx) = existing_idx {
            tv_detail_items_model.remove(idx);
            app.set_tv_show_series_details_visible(tv_detail_items_model.row_count() > 0);
        }
    } else {
        let item = detail_slot("IMDb rating", imdb_val);
        if let Some(idx) = existing_idx {
            if tv_detail_items_model.row_data(idx).as_ref() != Some(&item) {
                tv_detail_items_model.set_row_data(idx, item);
            }
        } else {
            let insert_at = usize::from(
                tv_detail_items_model
                    .row_data(0)
                    .is_some_and(|first| first.label.as_str() == "TMDB rating"),
            );
            tv_detail_items_model.insert(insert_at, item);
            app.set_tv_show_series_details_visible(true);
        }
    }
}

/// Shared handles for refreshing the open show from callbacks.
#[derive(Clone)]
struct TvShowCtx {
    tree: Arc<RwLock<UnifiedDirectoryTree>>,
    matched_store: Arc<MatchedStore>,
    tmdb_store: Arc<TMDBStore>,
    tvmaze_store: Arc<crate::storage::tvmaze_store::TVMazeStore>,
    imdb_store: Arc<crate::storage::imdb_store::ImdbStore>,
    file_state: Arc<RwLock<FileStateStore>>,
    seasons: Rc<VecModel<TvSeasonTab>>,
    episodes: Rc<VecModel<TvEpisodeRow>>,
    hero_badges: Rc<VecModel<TvHeroBadge>>,
    detail_items: Rc<VecModel<TvDetailItem>>,
    rt: Arc<Runtime>,
}

impl TvShowCtx {
    fn full_refresh(&self, app: &AppWindow, series_id: i32, idx: usize) {
        refresh_tv_show_ui(
            app,
            series_id,
            Some(idx),
            &self.tree,
            &self.matched_store,
            &self.tmdb_store,
            &self.tvmaze_store,
            &self.imdb_store,
            &self.file_state,
            &self.seasons,
            &self.episodes,
            &self.hero_badges,
            &self.detail_items,
            &self.rt,
        );
    }

    /// The cached show is reusable when it is the same show and its episode -> file mapping
    /// (tree + matches) has not changed.
    fn cache_is_fresh(&self, cache: &ShowCache, series_id: i32) -> bool {
        if cache.series_id != series_id {
            return false;
        }
        let Ok(matched) = self.matched_store.get_matched_snapshot() else {
            return false;
        };
        let tree = self.tree.read().unwrap();
        library_episode_map(&cache.series_episode_ids, &matched, &tree.root)
            == cache.episode_to_file
    }

    /// Season switch / watched-state refresh: rebuild only the episode list and season header.
    fn season_refresh(&self, app: &AppWindow, series_id: i32, idx: usize) {
        // Taken out (not borrowed) so nothing re-entrant can observe a held RefCell borrow.
        let cache = SHOW_CACHE.with(|c| c.borrow_mut().take());
        let Some(mut cache) = cache.filter(|c| self.cache_is_fresh(c, series_id)) else {
            self.full_refresh(app, series_id, idx);
            return;
        };
        // Refresh IMDb external IDs from the in-memory TMDB cache so background
        // ratings enrichment populates hero and episode IMDb ratings immediately.
        if let Ok(tmdb_cache) = self.tmdb_store.get_cache_snapshot() {
            if let Some(sub) = tmdb_cache.tv.get(&series_id.to_string()) {
                let fresh_show_imdb = show_imdb_id(sub);
                if !fresh_show_imdb.is_empty() {
                    cache.show_imdb = fresh_show_imdb;
                }
                for season in &mut cache.seasons {
                    if let Some(sd) = &season.details {
                        for ep in &sd.episodes {
                            if cache.episode_to_file.contains_key(&ep.id) {
                                let fresh =
                                    episode_imdb_id(sub, sd.season_number, ep.episode_number);
                                if !fresh.is_empty() {
                                    season.episode_imdb.insert(ep.id, fresh);
                                }
                            }
                        }
                    }
                }
            }
        }
        let imdb_cache = self.imdb_store.get_cache_snapshot().unwrap_or_default();
        patch_show_imdb(app, &cache, &imdb_cache, &self.detail_items);
        let jobs = {
            let fs = self.file_state.read().unwrap();
            render_season(
                app,
                &mut cache,
                idx,
                fs.entries(),
                &imdb_cache,
                &self.episodes,
            )
        };
        SHOW_CACHE.with(|c| *c.borrow_mut() = Some(cache));
        enqueue_tv_artwork(app, jobs, &self.rt);
    }
}

fn artwork_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(ARTWORK_CONCURRENCY)
            .tcp_nodelay(true)
            .user_agent("PutMPV/1.0")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn artwork_semaphore() -> Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(ARTWORK_CONCURRENCY)))
        .clone()
}

fn tv_artwork_url(path: &str, size: &str) -> String {
    if path.starts_with("https://") || path.starts_with("http://") {
        path.to_string()
    } else {
        format!("https://image.tmdb.org/t/p/{size}{path}")
    }
}

/// Publish the complete file atomically so a UI refresh never decodes a half-written image.
fn write_artwork_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static NEXT_WRITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!(
        "tv.{}.{}.part",
        std::process::id(),
        NEXT_WRITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Download one artwork file into the shared poster cache. `true` when the file is available.
async fn fetch_tv_artwork(path: &str, size: &str) -> bool {
    let Some(cache_path): Option<PathBuf> = poster_cache_path(path) else {
        return false;
    };
    if tokio::fs::try_exists(&cache_path).await.unwrap_or(false) {
        return true;
    }
    let url = tv_artwork_url(path, size);
    let bytes = match artwork_http_client()
        .get(&url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
    {
        Ok(resp) => match resp.bytes().await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("TV artwork {path}: reading bytes failed: {e}");
                return false;
            }
        },
        Err(e) => {
            warn!("TV artwork {path}: fetch failed: {e}");
            return false;
        }
    };
    match tokio::task::spawn_blocking(move || write_artwork_atomic(&cache_path, &bytes)).await {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            warn!("TV artwork {path}: cache write failed: {e}");
            false
        }
        Err(e) => {
            warn!("TV artwork {path}: cache write task failed: {e}");
            false
        }
    }
}

/// Download missing artwork with bounded concurrency; each finished file is reported back to
/// the UI thread and patched into the open show in debounced batches.
fn enqueue_tv_artwork(app: &AppWindow, jobs: Vec<ArtJob>, rt: &Arc<Runtime>) {
    let jobs: Vec<ArtJob> = ART_IN_FLIGHT.with(|in_flight| {
        let mut in_flight = in_flight.borrow_mut();
        jobs.into_iter()
            .filter(|(path, _)| in_flight.insert(path.clone()))
            .collect()
    });
    if jobs.is_empty() {
        return;
    }
    let weak = app.as_weak();
    rt.spawn(async move {
        let sem = artwork_semaphore();
        let mut set = JoinSet::new();
        for (path, size) in jobs {
            let sem = sem.clone();
            set.spawn(async move {
                let ok = match sem.acquire_owned().await {
                    Ok(_permit) => fetch_tv_artwork(&path, size).await,
                    Err(_) => false,
                };
                (path, ok)
            });
        }
        while let Some(res) = set.join_next().await {
            let Ok((path, ok)) = res else {
                continue;
            };
            let _ = weak.upgrade_in_event_loop(move |app| artwork_finished(&app, path, ok));
        }
    });
}

fn artwork_finished(app: &AppWindow, path: String, ok: bool) {
    ART_IN_FLIGHT.with(|in_flight| in_flight.borrow_mut().remove(&path));
    if !ok {
        return;
    }
    ART_DONE.with(|done| done.borrow_mut().insert(path));
    if ART_PATCH_ARMED.with(|armed| armed.replace(true)) {
        return;
    }
    let weak = app.as_weak();
    slint::Timer::single_shot(ARTWORK_PATCH_DELAY, move || {
        ART_PATCH_ARMED.with(|armed| armed.set(false));
        let done = ART_DONE.with(|done| std::mem::take(&mut *done.borrow_mut()));
        if let Some(app) = weak.upgrade() {
            patch_tv_artwork(&app, &done);
        }
    });
}

/// Patch finished artwork into the open show's hero, season block and episode rows in place.
/// Skipped when the user has left the show; the next visit rebuilds rows from the disk cache.
fn patch_tv_artwork(app: &AppWindow, done: &HashSet<String>) {
    if done.is_empty() || app.get_view() != VIEW_TV_SHOW {
        return;
    }
    let series_id = app.get_tv_show_series_id();
    let snapshot = SHOW_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|cache| cache.series_id == series_id)
            .map(|cache| {
                (
                    cache.hero_poster.clone(),
                    cache.season_poster.clone(),
                    cache.rows_art.clone(),
                )
            })
    });
    let Some((hero_poster, season_poster, rows_art)) = snapshot else {
        return;
    };
    let load_done = |path: &str| -> Option<slint::Image> {
        if path.is_empty() || !done.contains(path) {
            return None;
        }
        load_cached_poster(path)
    };
    if let Some(img) = load_done(hero_poster.as_str()) {
        app.set_tv_show_hero_poster(img);
    }
    if let Some(img) = load_done(season_poster.as_str()) {
        app.set_tv_show_season_block_poster(img);
    }
    let rows = app.get_tv_show_episodes();
    if rows.row_count() != rows_art.len() {
        return;
    }
    for (i, art) in rows_art.iter().enumerate() {
        let Some(mut row) = rows.row_data(i) else {
            continue;
        };
        if row.file_id != art.file_id {
            continue;
        }
        for (j, photo) in art.credit_photos.iter().enumerate() {
            if let Some(img) = load_done(photo.as_str()) {
                if let Some(mut credit) = row.credits.row_data(j) {
                    credit.photo = img;
                    row.credits.set_row_data(j, credit);
                }
            }
        }
        if let Some(img) = load_done(art.still.as_str()) {
            row.still = img;
            rows.set_row_data(i, row);
        }
    }
}

pub(crate) fn install(
    app: &AppWindow,
    services: &Services,
    state: &UiState,
    models: &UiModels,
    rt: &Arc<Runtime>,
    embedded_player: &crate::player::EmbeddedPlayer,
) {
    let weak = app.as_weak();
    let tree = state.tree.clone();
    let matched_store = services.matched_store.clone();
    let tmdb_store = services.tmdb_store.clone();
    let tvmaze_store = services.tvmaze_store.clone();
    let file_state = services.file_state.clone();
    let watch_sync = services.watch_sync.clone();
    let embedded_player = embedded_player.clone();
    let ctx = TvShowCtx {
        tree: tree.clone(),
        matched_store: matched_store.clone(),
        tmdb_store: tmdb_store.clone(),
        tvmaze_store: tvmaze_store.clone(),
        imdb_store: services.imdb_store.clone(),
        file_state: file_state.clone(),
        seasons: models.tv_seasons.clone(),
        episodes: models.tv_episodes.clone(),
        hero_badges: models.tv_hero_badges.clone(),
        detail_items: models.tv_detail_items.clone(),
        rt: rt.clone(),
    };

    app.on_tv_show_back({
        let weak = weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_view(VIEW_MEDIA);
            }
        }
    });

    app.on_tv_show_season_changed({
        let weak = weak.clone();
        let ctx = ctx.clone();
        move |idx| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let sid = app.get_tv_show_series_id();
            if sid == 0 {
                return;
            }
            ctx.season_refresh(&app, sid, idx.max(0) as usize);
        }
    });

    app.on_tv_show_play_episode({
        let weak = weak.clone();
        let tree = tree.clone();
        let matched_store = matched_store.clone();
        let tmdb_store = tmdb_store.clone();
        let tvmaze_store = tvmaze_store.clone();
        let rows = models.tv_episodes.clone();
        let embedded_player = embedded_player.clone();
        move |file_id| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let Ok(id) = file_id.as_str().parse::<u64>() else {
                return;
            };
            let queue = (|| {
                super::episode_playback::build_queue(
                    &tree.read().unwrap(),
                    matched_store.get_matched_snapshot().ok()?,
                    tmdb_store.get_cache_snapshot().ok()?,
                    &tvmaze_store.get_cache_snapshot().ok()?,
                    app.get_tv_show_series_id(),
                    id,
                )
            })()
            .unwrap_or_else(|| {
                let title = (0..rows.row_count())
                    .filter_map(|i| rows.row_data(i))
                    .find(|row| row.file_id == file_id)
                    .map(|row| row.title.to_string())
                    .unwrap_or_else(|| "Episode".into());
                vec![crate::player::PlaybackQueueItem {
                    file_id: id,
                    title,
                    meta: String::new(),
                    episode: None,
                }]
            });
            embedded_player.play_queue(&app, queue, id);
        }
    });

    app.on_tv_show_episode_subtitles({
        let weak = weak.clone();
        move |file_id| {
            let s = file_id.to_string();
            if s.is_empty() {
                return;
            }
            if let Ok(id) = s.parse::<u64>() {
                if let Some(app) = weak.upgrade() {
                    app.invoke_files_menu_action("play".into(), id.to_string().into());
                }
            }
        }
    });

    app.on_tv_show_episode_watch_toggle({
        let weak = weak.clone();
        let file_state = file_state.clone();
        let watch_sync = watch_sync.clone();
        let ctx = ctx.clone();
        move |file_id| {
            let Ok(id) = file_id.as_str().parse::<u64>() else {
                return;
            };
            let currently_watched = file_state
                .read()
                .unwrap()
                .entries()
                .get(&id.to_string())
                .map(|entry| entry.is_completed())
                .unwrap_or(false);
            watch_sync.mark_watched(id, !currently_watched);
            let Some(app) = weak.upgrade() else {
                return;
            };
            let sid = app.get_tv_show_series_id();
            if sid == 0 {
                return;
            }
            // Watched state only affects the episode rows; reuse the cached show.
            ctx.season_refresh(&app, sid, app.get_tv_show_season_idx().max(0) as usize);
            app.invoke_media_refresh();
            app.invoke_request_refresh();
            app.invoke_settings_refresh();
        }
    });
}
