//! File browser: tree helpers, `FileItem` mapping, and file-related Slint callbacks.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use slint::ComponentHandle;
use tokio::runtime::Runtime;
use tracing::{info, warn};

use crate::player::PlaybackQueueItem;
use crate::putio::types::{DirectoryNode, PutIoFile, UnifiedDirectoryTree};
use crate::putio::{self};
use crate::storage::file_state::{FileStateEntry, WatchState};
use crate::{AppWindow, FileItem, PathSegment};

use super::models::UiModels;
use super::state::UiState;
use super::toast::{self, ToastKind};
use super::util::{format_size, format_updated};
use super::{Services, VIEW_PLAYER};

#[derive(Clone)]
pub(crate) struct DisplayEntry {
    pub file: PutIoFile,
    pub aggregate_size: u64,
    pub folder_item_count: u64,
}

pub(crate) fn empty_file_item() -> FileItem {
    FileItem {
        id: "".into(),
        item_type: "".into(),
        name: "".into(),
        kind: "".into(),
        grid_meta: "".into(),
        list_kind: "".into(),
        list_size: "".into(),
        list_updated: "".into(),
        detail_size: "".into(),
        detail_kind: "".into(),
        detail_extra_a_label: "".into(),
        detail_extra_a_value: "".into(),
        detail_extra_b_label: "".into(),
        detail_extra_b_value: "".into(),
        location: "".into(),
        is_media: false,
        is_watched: false,
        watch_badge_visible: false,
        watch_badge_in_progress: false,
        watch_badge_percent: 0,
    }
}

pub(crate) fn kind_for(file: &PutIoFile) -> (&'static str, &'static str) {
    match file.file_type.as_str() {
        "FOLDER" => ("folder", "FOLDER"),
        "VIDEO" => ("movie", "MOVIE"),
        "AUDIO" => ("music", "MUSIC"),
        "IMAGE" => ("image", "IMAGE"),
        "TEXT" | "PDF" | "ARCHIVE" => ("document", "DOCUMENT"),
        _ => ("file", "FILE"),
    }
}

#[derive(Default)]
pub(crate) struct TreeIndex {
    entries: std::collections::HashMap<u64, (DisplayEntry, u64)>,
    children: std::collections::HashMap<u64, Vec<u64>>,
    search_order: Vec<u64>,
    total_size: u64,
}

impl TreeIndex {
    pub(crate) fn build(tree: &UnifiedDirectoryTree) -> Self {
        let mut index = Self::default();
        index.total_size = index.index_folder(0, &tree.root);
        index
    }

    fn index_folder(&mut self, parent: u64, node: &DirectoryNode) -> u64 {
        let mut children = Vec::with_capacity(node.children.len() + node.files.len());
        let mut total = 0;
        for child in &node.children {
            let Some(file) = &child.file else { continue };
            self.search_order.push(file.id);
            let size = self.index_folder(file.id, child);
            total += size;
            children.push(file.id);
            self.entries.insert(
                file.id,
                (
                    DisplayEntry {
                        file: file.clone(),
                        aggregate_size: size,
                        folder_item_count: (child.children.len() + child.files.len()) as u64,
                    },
                    parent,
                ),
            );
        }
        for file in &node.files {
            self.search_order.push(file.id);
            total += file.size;
            children.push(file.id);
            self.entries
                .insert(file.id, (file_display_entry(file), parent));
        }
        self.children.insert(parent, children);
        total
    }

    pub(crate) fn path(&self, mut folder: u64) -> Vec<(u64, String)> {
        let mut stack = Vec::new();
        while folder != 0 {
            let Some((entry, parent)) = self.entries.get(&folder) else {
                break;
            };
            stack.push((folder, entry.file.name.clone()));
            folder = *parent;
        }
        stack.push((0, "put.io".into()));
        stack.reverse();
        stack
    }

    pub(crate) fn entry(&self, id: u64) -> Option<(DisplayEntry, Vec<(u64, String)>)> {
        self.entries
            .get(&id)
            .map(|(entry, parent)| (entry.clone(), self.path(*parent)))
    }

    pub(crate) fn all_entries(&self) -> impl Iterator<Item = (&DisplayEntry, u64)> {
        self.search_order
            .iter()
            .filter_map(|id| self.entries.get(id).map(|(entry, parent)| (entry, *parent)))
    }

    fn children(&self, folder: u64) -> Vec<DisplayEntry> {
        self.children
            .get(&folder)
            .into_iter()
            .flatten()
            .map(|id| self.entries[id].0.clone())
            .collect()
    }

    fn search(&self, query: &str) -> Vec<(DisplayEntry, Vec<(u64, String)>)> {
        self.search_order
            .iter()
            .map(|id| &self.entries[id])
            .filter(|(entry, _)| entry.file.name.to_lowercase().contains(query))
            .map(|(entry, parent)| (entry.clone(), self.path(*parent)))
            .collect()
    }
}

static TREE_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn invalidate_tree_index() {
    TREE_REVISION.fetch_add(1, Ordering::SeqCst);
    FILE_INDEX.with_borrow_mut(|cached| *cached = None);
}

#[derive(PartialEq)]
struct SnapshotKey {
    revision: u64,
    total_folders: u64,
    total_files: u64,
    refreshed: Option<String>,
}
thread_local! {
    static FILE_INDEX: std::cell::RefCell<Option<(SnapshotKey, Rc<TreeIndex>)>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn tree_index(tree: &UnifiedDirectoryTree) -> Rc<TreeIndex> {
    let key = SnapshotKey {
        revision: TREE_REVISION.load(Ordering::SeqCst),
        total_folders: tree.total_folders,
        total_files: tree.total_files,
        refreshed: tree.last_refresh.clone(),
    };
    FILE_INDEX.with_borrow_mut(|cached| {
        if let Some((previous, index)) = cached {
            if *previous == key {
                return index.clone();
            }
        }
        let index = Rc::new(TreeIndex::build(tree));
        *cached = Some((key, index.clone()));
        index
    })
}

fn rename_entry_in_tree(tree: &mut UnifiedDirectoryTree, file_id: u64, new_name: &str) -> bool {
    fn walk(node: &mut DirectoryNode, file_id: u64, new_name: &str) -> bool {
        for child in &mut node.children {
            if let Some(f) = &mut child.file {
                if f.id == file_id {
                    f.name = new_name.to_string();
                    return true;
                }
            }
            if walk(child, file_id, new_name) {
                return true;
            }
        }
        for f in &mut node.files {
            if f.id == file_id {
                f.name = new_name.to_string();
                return true;
            }
        }
        false
    }
    if file_id == 0 {
        return false;
    }
    invalidate_tree_index();
    walk(&mut tree.root, file_id, new_name)
}

fn delete_entry_from_tree(tree: &mut UnifiedDirectoryTree, file_id: u64) -> bool {
    fn walk(node: &mut DirectoryNode, file_id: u64) -> bool {
        let before = node.children.len();
        node.children
            .retain(|c| c.file.as_ref().is_none_or(|f| f.id != file_id));
        if node.children.len() < before {
            return true;
        }
        for child in &mut node.children {
            if walk(child, file_id) {
                return true;
            }
        }
        let before = node.files.len();
        node.files.retain(|f| f.id != file_id);
        node.files.len() < before
    }
    if file_id == 0 {
        return false;
    }
    invalidate_tree_index();
    walk(&mut tree.root, file_id)
}

fn insert_folder_in_tree(
    tree: &mut UnifiedDirectoryTree,
    parent_id: u64,
    new_folder: PutIoFile,
) -> bool {
    fn walk(node: &mut DirectoryNode, parent_id: u64, new_folder: PutIoFile) -> bool {
        if let Some(f) = &node.file {
            if f.id == parent_id {
                node.children.push(DirectoryNode {
                    file: Some(new_folder),
                    children: vec![],
                    files: vec![],
                });
                return true;
            }
        } else if parent_id == 0 {
            node.children.push(DirectoryNode {
                file: Some(new_folder),
                children: vec![],
                files: vec![],
            });
            return true;
        }
        for child in &mut node.children {
            if walk(child, parent_id, new_folder.clone()) {
                return true;
            }
        }
        false
    }
    invalidate_tree_index();
    walk(&mut tree.root, parent_id, new_folder)
}

fn reconcile_path_stack(index: &TreeIndex, stack: &mut Vec<(u64, String)>) -> bool {
    let folder = stack
        .iter()
        .rev()
        .find(|(id, _)| index.children.contains_key(id))
        .map_or(0, |(id, _)| *id);
    let path = index.path(folder);
    if *stack == path {
        return false;
    }
    *stack = path;
    true
}

fn sort_display_rows(rows: &mut [(DisplayEntry, String)], sort: i32, descending: bool) {
    match sort {
        1 => rows.sort_by(|a, b| {
            a.0.file
                .name
                .to_lowercase()
                .cmp(&b.0.file.name.to_lowercase())
        }),
        2 => rows.sort_by_key(|row| row.0.aggregate_size),
        3 => rows.sort_by(|a, b| {
            a.0.file
                .created_at
                .as_deref()
                .unwrap_or("")
                .cmp(b.0.file.created_at.as_deref().unwrap_or(""))
        }),
        4 => rows.sort_by(|a, b| {
            let kind_key = |entry: &DisplayEntry| {
                if entry.file.file_type == "FOLDER" {
                    "folder"
                } else {
                    match kind_for(&entry.file).0 {
                        "movie" | "tv" => "video",
                        "music" => "audio",
                        "image" => "image",
                        _ => "file",
                    }
                }
            };
            kind_key(&a.0).cmp(kind_key(&b.0)).then_with(|| {
                a.0.file
                    .name
                    .to_lowercase()
                    .cmp(&b.0.file.name.to_lowercase())
            })
        }),
        _ => rows.sort_by(|a, b| {
            a.0.file
                .deleted_at
                .as_deref()
                .or(a.0.file.updated_at.as_deref())
                .unwrap_or("")
                .cmp(
                    b.0.file
                        .deleted_at
                        .as_deref()
                        .or(b.0.file.updated_at.as_deref())
                        .unwrap_or(""),
                )
        }),
    }
    if descending {
        rows.reverse();
    }
}

pub(crate) fn put_to_file_item(
    entry: &DisplayEntry,
    location: &str,
    file_state: &std::collections::BTreeMap<String, FileStateEntry>,
) -> FileItem {
    let file = &entry.file;
    let is_folder = file.file_type == "FOLDER";
    let (kind, detail_kind) = kind_for(file);
    let updated = if location == "Trash" {
        let d = format_updated(&file.deleted_at);
        if d.is_empty() {
            "—".to_string()
        } else {
            d
        }
    } else {
        format_updated(&file.updated_at)
    };
    let (list_size, detail_size) = if is_folder {
        let s = format_size(entry.aggregate_size);
        (s.clone(), s)
    } else {
        let s = format_size(file.size);
        (s.clone(), s)
    };
    let grid_meta = if is_folder {
        if updated.is_empty() {
            format!("{} items · {}", entry.folder_item_count, list_size)
        } else {
            format!(
                "{} items · {} · {}",
                entry.folder_item_count, list_size, updated
            )
        }
    } else if updated.is_empty() {
        list_size.clone()
    } else {
        format!("{} · {}", list_size, updated)
    };
    let list_kind = if is_folder {
        "Folder".to_string()
    } else if kind == "movie" || kind == "tv" {
        "Media".to_string()
    } else {
        kind.to_string()
    };
    let item_type = if is_folder { "folder" } else { "file" };
    let is_media = matches!(kind, "movie" | "tv" | "music");
    let state = file_state.get(&file.id.to_string());
    let is_watched = state.map(|entry| entry.is_completed()).unwrap_or(false);
    let (watch_badge_visible, watch_badge_in_progress, watch_badge_percent) = if is_folder {
        (false, false, 0)
    } else if let Some(entry) = state {
        match entry.watch_state() {
            WatchState::Partial => (
                true,
                true,
                ((entry.progress_ratio() * 100.0).round() as i32).clamp(0, 100),
            ),
            WatchState::Watched => (true, false, 100),
            WatchState::Unwatched => (false, false, 0),
        }
    } else {
        (false, false, 0)
    };
    FileItem {
        id: file.id.to_string().into(),
        item_type: item_type.into(),
        name: file.name.as_str().into(),
        kind: kind.into(),
        grid_meta: grid_meta.into(),
        list_kind: list_kind.into(),
        list_size: list_size.into(),
        list_updated: updated.as_str().into(),
        detail_size: detail_size.into(),
        detail_kind: detail_kind.into(),
        detail_extra_a_label: "".into(),
        detail_extra_a_value: "".into(),
        detail_extra_b_label: "".into(),
        detail_extra_b_value: "".into(),
        location: location.into(),
        is_media,
        is_watched,
        watch_badge_visible,
        watch_badge_in_progress,
        watch_badge_percent,
    }
}

fn queue_item_from_file(file: &PutIoFile) -> PlaybackQueueItem {
    PlaybackQueueItem {
        file_id: file.id,
        title: file.name.clone(),
        meta: format_size(file.size),
        episode: None,
    }
}

fn files_playback_queue(
    app: &AppWindow,
    tree: &TreeIndex,
    current_folder: u64,
    selected_id: u64,
) -> Option<(Vec<PlaybackQueueItem>, u64)> {
    let selected = &tree.entries.get(&selected_id)?.0;

    let mut rows = if app.get_files_query().is_empty() {
        let location = String::new();
        tree.children(current_folder)
            .into_iter()
            .map(|entry| (entry, location.clone()))
            .collect::<Vec<_>>()
    } else {
        let query = app.get_files_query().to_lowercase();
        tree.search(&query)
            .into_iter()
            .map(|(entry, stack)| (entry, location_text(&stack)))
            .collect::<Vec<_>>()
    };
    sort_display_rows(
        &mut rows,
        app.get_files_sort(),
        app.get_files_sort_descending(),
    );

    let mut queue = rows
        .into_iter()
        .filter(|(entry, _)| entry.file.file_type == "VIDEO")
        .map(|(entry, _)| queue_item_from_file(&entry.file))
        .collect::<Vec<_>>();

    if !queue.iter().any(|item| item.file_id == selected.file.id) {
        queue = vec![queue_item_from_file(&selected.file)];
    }

    Some((queue, selected.file.id))
}

pub(crate) fn location_text(stack: &[(u64, String)]) -> String {
    stack
        .iter()
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>()
        .join(" / ")
}

/// What the in-app dialog asks before something is deleted.
struct DeleteQuestion {
    title: &'static str,
    subject: String,
    message: &'static str,
    label: &'static str,
}

/// The deletion waiting for that dialog's answer.
type PendingDelete = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

fn ask_before_deleting(
    app: &AppWindow,
    pending: &PendingDelete,
    question: DeleteQuestion,
    delete: impl FnOnce() + 'static,
) {
    *pending.borrow_mut() = Some(Box::new(delete));
    app.set_delete_confirm_title(question.title.into());
    app.set_delete_confirm_subject(question.subject.into());
    app.set_delete_confirm_message(question.message.into());
    app.set_delete_confirm_label(question.label.into());
    app.set_delete_confirm_open(true);
}

fn file_display_entry(file: &PutIoFile) -> DisplayEntry {
    DisplayEntry {
        file: file.clone(),
        aggregate_size: file.size,
        folder_item_count: 0,
    }
}

fn apply_trash_listing(
    app: &AppWindow,
    visible_model: &slint::VecModel<FileItem>,
    path_model: &slint::VecModel<PathSegment>,
    trash_items: &[PutIoFile],
    file_state: &std::collections::BTreeMap<String, FileStateEntry>,
) {
    let query = app.get_files_query().to_lowercase();
    let mut rows = trash_items
        .iter()
        .filter(|file| query.is_empty() || file.name.to_lowercase().contains(&query))
        .map(|file| (file_display_entry(file), "Trash".to_string()))
        .collect::<Vec<_>>();
    sort_display_rows(
        &mut rows,
        app.get_files_sort(),
        app.get_files_sort_descending(),
    );

    let mut folder_count = 0i32;
    let mut file_count = 0i32;
    for (entry, _) in &rows {
        if entry.file.file_type == "FOLDER" {
            folder_count += 1;
        } else {
            file_count += 1;
        }
    }

    visible_model.set_vec(
        rows.iter()
            .map(|(entry, location)| put_to_file_item(entry, location, file_state))
            .collect::<Vec<_>>(),
    );
    path_model.set_vec(Vec::new());
    app.set_folder_count(folder_count);
    app.set_file_count(file_count);
    app.set_has_parent(false);
    app.set_files_trash_count(trash_items.len() as i32);
    let total_size: u64 = trash_items.iter().map(|file| file.size).sum();
    let size_str = format_size(total_size);
    app.set_files_size_label(size_str.as_str().into());
    app.set_total_label(format!("TRASH · {size_str}").into());
}

fn find_trash_file(items: &[PutIoFile], id: u64) -> Option<PutIoFile> {
    items.iter().find(|file| file.id == id).cloned()
}

pub(crate) fn install(
    app: &AppWindow,
    state: &UiState,
    models: &UiModels,
    services: &Services,
    request_refresh: Rc<dyn Fn()>,
    rt: &Arc<Runtime>,
    embedded_player: &crate::player::EmbeddedPlayer,
) {
    let visible_model = models.visible.clone();
    let path_model = models.path.clone();
    let tree = state.tree.clone();
    let current_folder = state.current_folder.clone();
    let path_stack = state.path_stack.clone();
    let files_refreshing = state.files_refreshing.clone();
    let trash_items = state.trash_items.clone();
    let trash_busy = state.trash_busy.clone();
    let config = services.config.clone();
    let client = services.client.clone();
    let files_store = services.files_store.clone();
    let file_state = services.file_state.clone();
    let watch_sync = services.watch_sync.clone();

    app.on_request_refresh({
        let weak = app.as_weak();
        let tree = tree.clone();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let visible_model = visible_model.clone();
        let path_model = path_model.clone();
        let file_state = file_state.clone();
        let trash_items = trash_items.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            if app.get_files_trash_open() {
                let file_state_entries = file_state.read().unwrap().entries().clone();
                apply_trash_listing(
                    &app,
                    &visible_model,
                    &path_model,
                    &trash_items.read().unwrap(),
                    &file_state_entries,
                );
                return;
            }
            let tree = tree_index(&tree.read().unwrap());
            let path_changed = {
                let mut stack = path_stack.borrow_mut();
                reconcile_path_stack(&tree, &mut stack)
            };
            let folder_id = path_stack.borrow().last().map(|entry| entry.0).unwrap_or(0);
            *current_folder.borrow_mut() = folder_id;
            if path_changed {
                app.set_detail_open(false);
                app.set_detail_item(empty_file_item());
            }
            let query = app.get_files_query().to_lowercase();
            let file_state_entries = file_state.read().unwrap().entries().clone();
            let mut rows = if query.is_empty() {
                let location = location_text(&path_stack.borrow());
                tree.children(folder_id)
                    .into_iter()
                    .map(|entry| (entry, location.clone()))
                    .collect::<Vec<_>>()
            } else {
                tree.search(&query)
                    .into_iter()
                    .map(|(entry, stack)| (entry, location_text(&stack)))
                    .collect::<Vec<_>>()
            };
            sort_display_rows(
                &mut rows,
                app.get_files_sort(),
                app.get_files_sort_descending(),
            );

            let mut folder_count = 0i32;
            let mut file_count = 0i32;
            for (entry, _) in &rows {
                if entry.file.file_type == "FOLDER" {
                    folder_count += 1;
                } else {
                    file_count += 1;
                }
            }

            visible_model.set_vec(
                rows.iter()
                    .map(|(entry, location)| put_to_file_item(entry, location, &file_state_entries))
                    .collect::<Vec<_>>(),
            );
            if app.get_detail_open() {
                let detail_id = app.get_detail_item().id;
                if let Some((entry, location_stack)) =
                    detail_id.parse().ok().and_then(|id| tree.entry(id))
                {
                    app.set_detail_item(put_to_file_item(
                        &entry,
                        &location_text(&location_stack),
                        &file_state_entries,
                    ));
                }
            }
            path_model.set_vec(
                path_stack
                    .borrow()
                    .iter()
                    .skip(1)
                    .map(|(id, name)| PathSegment {
                        id: id.to_string().into(),
                        name: name.as_str().into(),
                    })
                    .collect::<Vec<_>>(),
            );

            app.set_folder_count(folder_count);
            app.set_file_count(file_count);
            app.set_has_parent(path_stack.borrow().len() > 1);

            let size_str = format_size(tree.total_size);
            app.set_files_size_label(size_str.as_str().into());
            app.set_total_label(format!("TOTAL · {size_str}").into());
        }
    });

    let r = request_refresh.clone();
    app.on_files_sort_changed({
        let weak = app.as_weak();
        let cfg = config.clone();
        let r = r.clone();
        move |index| {
            if let Some(app) = weak.upgrade() {
                app.set_files_sort(index);
            }
            if let Err(e) = cfg.set_files_sort(index) {
                warn!("save files sort preference: {e}");
            }
            r();
        }
    });
    app.on_files_mode_changed({
        let weak = app.as_weak();
        let cfg = config.clone();
        move |index| {
            if let Some(app) = weak.upgrade() {
                app.set_files_mode(index);
            }
            if let Err(e) = cfg.set_files_mode(index) {
                warn!("save files mode preference: {e}");
            }
        }
    });
    app.on_files_sort_direction_toggled({
        let weak = app.as_weak();
        let cfg = config.clone();
        let r = request_refresh.clone();
        move || {
            let mut descending = true;
            if let Some(app) = weak.upgrade() {
                descending = !app.get_files_sort_descending();
                app.set_files_sort_descending(descending);
            }
            if let Err(e) = cfg.set_files_sort_descending(descending) {
                warn!("save files sort direction preference: {e}");
            }
            r();
        }
    });
    app.on_files_query_changed({
        let r = request_refresh.clone();
        let timer = slint::Timer::default();
        move || {
            let refresh = r.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(140),
                move || refresh(),
            );
        }
    });

    let refresh_tree: Rc<dyn Fn()> = Rc::new({
        let weak = app.as_weak();
        let client = client.clone();
        let config = config.clone();
        let files_store = files_store.clone();
        let tree = tree.clone();
        let rt = rt.clone();
        let files_refreshing = files_refreshing.clone();
        move || {
            if files_refreshing.swap(true, Ordering::Relaxed) {
                return;
            }

            let (token, generation) = super::auth::current_token_and_generation(&config);
            if token.is_empty() {
                files_refreshing.store(false, Ordering::Relaxed);
                return;
            }

            let weak = weak.clone();
            let client = client.clone();
            let files_store = files_store.clone();
            let tree = tree.clone();
            let files_refreshing = files_refreshing.clone();
            super::auth::spawn_storage_refresh(
                weak.clone(),
                client.clone(),
                token.clone(),
                generation,
                &rt,
            );
            rt.spawn(async move {
                match putio::files::build_tree(client, token).await {
                    Ok(new_tree) => {
                        info!(
                            "manual tree refresh done: {} folders, {} files",
                            new_tree.total_folders, new_tree.total_files
                        );
                        let committed = super::auth::commit_if_current(generation, || {
                            if let Err(e) = files_store.write_tree(&new_tree) {
                                tracing::error!("write tree: {e}");
                            }
                            *tree.write().unwrap() = new_tree;
                            invalidate_tree_index();
                        });
                        if committed {
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                if super::auth::session_generation() == generation {
                                    app.invoke_request_refresh();
                                    app.invoke_metadata_criteria_changed();
                                    app.invoke_auto_metadata_fetch_after_refresh();
                                }
                            });
                        }
                    }
                    Err(e) => warn!("manual tree refresh failed: {e}"),
                }
                files_refreshing.store(false, Ordering::Relaxed);
            });
        }
    });

    let fetch_trash: Rc<dyn Fn()> = Rc::new({
        let weak = app.as_weak();
        let client = client.clone();
        let config = config.clone();
        let trash_items = trash_items.clone();
        let trash_busy = trash_busy.clone();
        let rt = rt.clone();
        move || {
            if trash_busy.swap(true, Ordering::Relaxed) {
                return;
            }
            let (token, generation) = super::auth::current_token_and_generation(&config);
            if token.is_empty() {
                trash_busy.store(false, Ordering::Relaxed);
                return;
            }
            let weak = weak.clone();
            let client = client.clone();
            let trash_items = trash_items.clone();
            let trash_busy = trash_busy.clone();
            super::auth::spawn_storage_refresh(
                weak.clone(),
                client.clone(),
                token.clone(),
                generation,
                &rt,
            );
            rt.spawn(async move {
                match putio::folders::list_trash(&client, &token).await {
                    Ok(files) => {
                        let committed = super::auth::commit_if_current(generation, || {
                            *trash_items.write().unwrap() = files;
                        });
                        if committed {
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                if super::auth::session_generation() == generation {
                                    app.invoke_request_refresh();
                                }
                            });
                        }
                    }
                    Err(e) => {
                        warn!("trash list failed: {e}");
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            if super::auth::session_generation() == generation {
                                toast::show(&app, ToastKind::Error, "Trash", e.to_string());
                            }
                        });
                    }
                }
                trash_busy.store(false, Ordering::Relaxed);
            });
        }
    });

    app.on_files_refresh({
        let fetch_trash = fetch_trash.clone();
        let refresh_tree = refresh_tree.clone();
        let weak = app.as_weak();
        move || {
            if weak.upgrade().is_some_and(|app| app.get_files_trash_open()) {
                fetch_trash();
            } else {
                refresh_tree();
            }
        }
    });

    app.on_files_trash_toggled({
        let weak = app.as_weak();
        let fetch_trash = fetch_trash.clone();
        let r = request_refresh.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let opening = !app.get_files_trash_open();
            app.set_files_trash_open(opening);
            app.set_detail_open(false);
            app.set_detail_item(empty_file_item());
            r();
            if opening {
                fetch_trash();
            }
        }
    });

    let pending_delete = PendingDelete::default();
    app.on_delete_confirmed({
        let pending = pending_delete.clone();
        move || {
            let delete = pending.borrow_mut().take();
            if let Some(delete) = delete {
                delete();
            }
        }
    });

    app.on_files_trash_action({
        let weak = app.as_weak();
        let pending_delete = pending_delete.clone();
        let trash_items = trash_items.clone();
        let client = client.clone();
        let config = config.clone();
        let files_store = files_store.clone();
        let tree = tree.clone();
        let files_refreshing = files_refreshing.clone();
        let rt = rt.clone();
        move |action, id| {
            let Ok(id) = id.parse::<u64>() else { return };
            let Some(app) = weak.upgrade() else {
                return;
            };
            let Some(file) = find_trash_file(&trash_items.read().unwrap(), id) else {
                return;
            };
            let file_id = file.id;
            let file_name = file.name.clone();
            let (token, generation) = super::auth::current_token_and_generation(&config);
            if token.is_empty() {
                return;
            }

            match action.as_str() {
                "restore" => {
                    let weak = weak.clone();
                    let client = client.clone();
                    let trash_items = trash_items.clone();
                    let files_store = files_store.clone();
                    let tree = tree.clone();
                    let files_refreshing = files_refreshing.clone();
                    rt.spawn(async move {
                        match putio::folders::restore_trash_files(&client, &token, &[file_id]).await
                        {
                            Ok(()) => {
                                let still_current =
                                    super::auth::commit_if_current(generation, || {
                                        trash_items
                                            .write()
                                            .unwrap()
                                            .retain(|item| item.id != file_id);
                                    });
                                if !still_current {
                                    return;
                                }
                                if !files_refreshing.swap(true, Ordering::Relaxed) {
                                    match putio::files::build_tree(client.clone(), token.clone())
                                        .await
                                    {
                                        Ok(new_tree) => {
                                            super::auth::commit_if_current(generation, || {
                                                if let Err(e) = files_store.write_tree(&new_tree) {
                                                    tracing::error!("write tree: {e}");
                                                }
                                                *tree.write().unwrap() = new_tree;
                                                invalidate_tree_index();
                                            });
                                        }
                                        Err(e) => warn!("tree refresh after restore failed: {e}"),
                                    }
                                    files_refreshing.store(false, Ordering::Relaxed);
                                }
                                let storage = putio::oauth::fetch_account_storage(&client, &token)
                                    .await
                                    .ok()
                                    .flatten();
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    if super::auth::session_generation() != generation {
                                        return;
                                    }
                                    if let Some(s) = storage {
                                        super::auth::apply_account_storage(&app, &s);
                                    }
                                    app.invoke_request_refresh();
                                    app.invoke_metadata_criteria_changed();
                                    app.invoke_auto_metadata_fetch_after_refresh();
                                    toast::show(
                                        &app,
                                        ToastKind::Success,
                                        "Restored",
                                        format!("Restored \"{file_name}\""),
                                    );
                                });
                            }
                            Err(e) => {
                                warn!("trash restore failed: {e}");
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    toast::show(
                                        &app,
                                        ToastKind::Error,
                                        "Restore failed",
                                        e.to_string(),
                                    );
                                });
                            }
                        }
                    });
                }
                "delete" => {
                    let question = DeleteQuestion {
                        title: "Delete permanently?",
                        subject: file_name.clone(),
                        message: "This cannot be undone.",
                        label: "Delete",
                    };
                    let weak = weak.clone();
                    let client = client.clone();
                    let trash_items = trash_items.clone();
                    let rt = rt.clone();
                    let delete = async move {
                        match putio::folders::delete_trash_files(&client, &token, &[file_id]).await
                        {
                            Ok(()) => {
                                trash_items
                                    .write()
                                    .unwrap()
                                    .retain(|item| item.id != file_id);
                                let storage = putio::oauth::fetch_account_storage(&client, &token)
                                    .await
                                    .ok()
                                    .flatten();
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    if let Some(s) = storage {
                                        super::auth::apply_account_storage(&app, &s);
                                    }
                                    app.invoke_request_refresh();
                                    toast::show(
                                        &app,
                                        ToastKind::Success,
                                        "Deleted",
                                        format!("Permanently deleted \"{file_name}\""),
                                    );
                                });
                            }
                            Err(e) => {
                                warn!("trash delete failed: {e}");
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    toast::show(
                                        &app,
                                        ToastKind::Error,
                                        "Delete failed",
                                        e.to_string(),
                                    );
                                });
                            }
                        }
                    };
                    ask_before_deleting(&app, &pending_delete, question, move || {
                        rt.spawn(delete);
                    });
                }
                _ => {}
            }
        }
    });

    app.on_files_trash_restore_all({
        let weak = app.as_weak();
        let trash_items = trash_items.clone();
        let client = client.clone();
        let config = config.clone();
        let files_store = files_store.clone();
        let tree = tree.clone();
        let files_refreshing = files_refreshing.clone();
        let rt = rt.clone();
        move || {
            let ids = trash_items
                .read()
                .unwrap()
                .iter()
                .map(|file| file.id)
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return;
            }
            let (token, generation) = super::auth::current_token_and_generation(&config);
            if token.is_empty() {
                return;
            }
            let count = ids.len();
            let weak = weak.clone();
            let client = client.clone();
            let trash_items = trash_items.clone();
            let files_store = files_store.clone();
            let tree = tree.clone();
            let files_refreshing = files_refreshing.clone();
            rt.spawn(async move {
                match putio::folders::restore_trash_files(&client, &token, &ids).await {
                    Ok(()) => {
                        let restored: std::collections::HashSet<u64> = ids.into_iter().collect();
                        let still_current = super::auth::commit_if_current(generation, || {
                            trash_items
                                .write()
                                .unwrap()
                                .retain(|item| !restored.contains(&item.id));
                        });
                        if !still_current {
                            return;
                        }
                        if !files_refreshing.swap(true, Ordering::Relaxed) {
                            match putio::files::build_tree(client.clone(), token.clone()).await {
                                Ok(new_tree) => {
                                    super::auth::commit_if_current(generation, || {
                                        if let Err(e) = files_store.write_tree(&new_tree) {
                                            tracing::error!("write tree: {e}");
                                        }
                                        *tree.write().unwrap() = new_tree;
                                        invalidate_tree_index();
                                    });
                                }
                                Err(e) => warn!("tree refresh after restore-all failed: {e}"),
                            }
                            files_refreshing.store(false, Ordering::Relaxed);
                        }
                        let storage = putio::oauth::fetch_account_storage(&client, &token)
                            .await
                            .ok()
                            .flatten();
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            if super::auth::session_generation() != generation {
                                return;
                            }
                            if let Some(s) = storage {
                                super::auth::apply_account_storage(&app, &s);
                            }
                            app.invoke_request_refresh();
                            app.invoke_metadata_criteria_changed();
                            app.invoke_auto_metadata_fetch_after_refresh();
                            toast::show(
                                &app,
                                ToastKind::Success,
                                "Restored all",
                                format!(
                                    "Restored {count} item{}",
                                    if count == 1 { "" } else { "s" }
                                ),
                            );
                        });
                    }
                    Err(e) => {
                        warn!("trash restore-all failed: {e}");
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            toast::show(&app, ToastKind::Error, "Restore failed", e.to_string());
                        });
                    }
                }
            });
        }
    });

    app.on_files_trash_empty({
        let weak = app.as_weak();
        let pending_delete = pending_delete.clone();
        let trash_items = trash_items.clone();
        let client = client.clone();
        let config = config.clone();
        let rt = rt.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let ids = trash_items
                .read()
                .unwrap()
                .iter()
                .map(|file| file.id)
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return;
            }
            let token = config.oauth_token();
            if token.is_empty() {
                return;
            }
            let question = DeleteQuestion {
                title: "Empty trash?",
                subject: String::new(),
                message: "Everything in it is deleted permanently. This cannot be undone.",
                label: "Empty trash",
            };
            let weak = weak.clone();
            let client = client.clone();
            let trash_items = trash_items.clone();
            let rt = rt.clone();
            let delete = async move {
                match putio::folders::delete_trash_files(&client, &token, &ids).await {
                    Ok(()) => {
                        // Only drop what was actually deleted; the list may have grown
                        // while the confirmation dialog was open.
                        let deleted: std::collections::HashSet<u64> = ids.into_iter().collect();
                        trash_items
                            .write()
                            .unwrap()
                            .retain(|item| !deleted.contains(&item.id));
                        let storage = putio::oauth::fetch_account_storage(&client, &token)
                            .await
                            .ok()
                            .flatten();
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            if let Some(s) = storage {
                                super::auth::apply_account_storage(&app, &s);
                            }
                            app.invoke_request_refresh();
                            toast::show(
                                &app,
                                ToastKind::Success,
                                "Trash emptied",
                                "Permanently deleted all trash items.",
                            );
                        });
                    }
                    Err(e) => {
                        warn!("empty trash failed: {e}");
                        let _ = weak.upgrade_in_event_loop(move |app| {
                            toast::show(
                                &app,
                                ToastKind::Error,
                                "Empty trash failed",
                                e.to_string(),
                            );
                        });
                    }
                }
            };
            ask_before_deleting(&app, &pending_delete, question, move || {
                rt.spawn(delete);
            });
        }
    });

    app.on_files_open_item({
        let weak = app.as_weak();
        let tree = tree.clone();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let r = request_refresh.clone();
        let file_state = file_state.clone();
        move |id, item_type| {
            let Ok(id) = id.parse::<u64>() else { return };
            let Some(app) = weak.upgrade() else {
                return;
            };
            if app.get_files_trash_open() {
                return;
            }
            let index = tree_index(&tree.read().unwrap());
            let found = index.entry(id);
            let Some((entry, location_stack)) = found else {
                return;
            };
            if item_type.as_str() == "folder" {
                let real_id = entry.file.id;
                let folder_path = index.path(real_id);
                *current_folder.borrow_mut() = real_id;
                *path_stack.borrow_mut() = folder_path;
                app.set_files_query("".into());
                app.set_detail_open(false);
                app.set_detail_item(empty_file_item());
                r();
            } else {
                let location = location_text(&location_stack);
                let file_state_entries = file_state.read().unwrap().entries().clone();
                app.set_detail_item(put_to_file_item(&entry, &location, &file_state_entries));
                app.set_detail_open(true);
            }
        }
    });

    app.on_files_go_up({
        let weak = app.as_weak();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let r = request_refresh.clone();
        move || {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let mut s = path_stack.borrow_mut();
            if s.len() > 1 {
                s.pop();
            }
            *current_folder.borrow_mut() = s.last().map(|e| e.0).unwrap_or(0);
            drop(s);
            app.set_detail_open(false);
            app.set_detail_item(empty_file_item());
            r();
        }
    });

    app.on_files_go_root({
        let weak = app.as_weak();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let r = request_refresh.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                if app.get_files_trash_open() {
                    app.set_files_trash_open(false);
                }
                path_stack.borrow_mut().truncate(1);
                *current_folder.borrow_mut() = 0;
                app.set_detail_open(false);
                app.set_detail_item(empty_file_item());
                r();
            }
        }
    });

    app.on_files_go_to_path({
        let weak = app.as_weak();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let r = request_refresh.clone();
        move |index| {
            let Some(app) = weak.upgrade() else {
                return;
            };
            let mut s = path_stack.borrow_mut();
            let keep = (index as usize + 2).min(s.len());
            s.truncate(keep);
            *current_folder.borrow_mut() = s.last().map(|e| e.0).unwrap_or(0);
            drop(s);
            app.set_detail_open(false);
            app.set_detail_item(empty_file_item());
            r();
        }
    });

    app.on_files_close_detail({
        let weak = app.as_weak();
        move || {
            if let Some(app) = weak.upgrade() {
                app.set_detail_open(false);
                app.set_detail_item(empty_file_item());
            }
        }
    });

    let embedded_player = embedded_player.clone();
    app.on_files_menu_action({
        let weak = app.as_weak();
        let pending_delete = pending_delete.clone();
        let tree = tree.clone();
        let current_folder = current_folder.clone();
        let path_stack = path_stack.clone();
        let embedded_player = embedded_player.clone();
        let watch_sync = watch_sync.clone();
        let request_refresh = request_refresh.clone();
        let file_state = file_state.clone();
        let client = client.clone();
        let config = config.clone();
        let rt = rt.clone();
        move |action, id| {
            let Ok(id) = id.parse::<u64>() else { return };
            info!("menu action: {action} on {id}");
            let Some(app) = weak.upgrade() else {
                return;
            };

            let index = tree_index(&tree.read().unwrap());
            match action.as_str() {
                "open-folder" => {
                    let Some((entry, _)) = index.entry(id) else {
                        return;
                    };
                    if entry.file.file_type != "FOLDER" {
                        return;
                    }
                    let real_id = entry.file.id;
                    let folder_path = index.path(real_id);
                    *current_folder.borrow_mut() = real_id;
                    *path_stack.borrow_mut() = folder_path;
                    app.set_files_query("".into());
                    app.set_detail_open(false);
                    app.set_detail_item(empty_file_item());
                    request_refresh();
                }
                "watched" => {
                    let Some((entry, location_stack)) = index.entry(id) else {
                        return;
                    };
                    let file_id = entry.file.id;
                    let current = {
                        let file_state_entries = file_state.read().unwrap();
                        file_state_entries
                            .entries()
                            .get(&file_id.to_string())
                            .map(|entry| entry.is_completed())
                            .unwrap_or(false)
                    };
                    watch_sync.mark_watched(file_id, !current);
                    request_refresh();
                    if app.get_detail_open() {
                        let entries = file_state.read().unwrap().entries().clone();
                        app.set_detail_item(put_to_file_item(
                            &entry,
                            &location_text(&location_stack),
                            &entries,
                        ));
                    }
                    app.invoke_media_refresh();
                    app.invoke_settings_refresh();
                }
                "play" => {
                    let Some((queue, file_id)) =
                        files_playback_queue(&app, &index, *current_folder.borrow(), id)
                    else {
                        app.set_player_title("Could not find the selected media file.".into());
                        app.set_view(VIEW_PLAYER);
                        return;
                    };
                    embedded_player.play_queue(&app, queue, file_id);
                }
                "rename" => {
                    let Some((entry, _)) = index.entry(id) else {
                        return;
                    };
                    app.set_files_input_id(id.to_string().into());
                    app.set_files_input_name(entry.file.name.into());
                    app.set_files_input_action("rename".into());
                }
                "delete" => {
                    let Some((entry, _)) = index.entry(id) else {
                        return;
                    };
                    let file_id = entry.file.id;
                    let file_name = entry.file.name.clone();

                    let question = DeleteQuestion {
                        title: if entry.file.file_type == "FOLDER" {
                            "Delete folder?"
                        } else {
                            "Delete file?"
                        },
                        subject: file_name,
                        message: "",
                        label: "Delete",
                    };

                    let weak = weak.clone();
                    let client = client.clone();
                    let config = config.clone();
                    let tree = tree.clone();
                    let rt = rt.clone();
                    let delete = async move {
                        let token = config.oauth_token();
                        if token.is_empty() {
                            return;
                        }
                        match putio::folders::delete_files(&client, &token, &[file_id]).await {
                            Ok(()) => {
                                let tree = tree.clone();
                                let storage = putio::oauth::fetch_account_storage(&client, &token)
                                    .await
                                    .ok()
                                    .flatten();
                                let _ = weak.upgrade_in_event_loop(move |app| {
                                    if let Some(s) = storage {
                                        super::auth::apply_account_storage(&app, &s);
                                    }
                                    delete_entry_from_tree(&mut tree.write().unwrap(), file_id);
                                    app.set_detail_open(false);
                                    app.set_detail_item(empty_file_item());
                                    app.invoke_request_refresh();
                                });
                            }
                            Err(e) => warn!("delete failed: {e}"),
                        }
                    };
                    ask_before_deleting(&app, &pending_delete, question, move || {
                        rt.spawn(delete);
                    });
                }
                "download" => app
                    .global::<crate::Downloads>()
                    .invoke_download(id.to_string().into()),
                "remove-local" => app
                    .global::<crate::Downloads>()
                    .invoke_remove_local(format!("f:{id}").into()),
                _ => {}
            }
        }
    });

    app.on_files_context_menu_action({
        let weak = app.as_weak();
        let current_folder = current_folder.clone();
        move |action| {
            let Some(app) = weak.upgrade() else { return };
            if !app.get_files_trash_open() && action == "new-folder" {
                app.set_files_input_id(current_folder.borrow().to_string().into());
                app.set_files_input_name("".into());
                app.set_files_input_action(action);
            }
        }
    });

    app.on_files_input_submit({
        let weak = app.as_weak();
        let rt = rt.clone();
        move |action, id, name| {
            let Some(app) = weak.upgrade() else { return };
            let Ok(id) = id.parse::<u64>() else { return };
            let name = name.trim().to_owned();
            if name.is_empty() {
                return;
            }
            app.set_files_input_action("".into());
            let token = config.oauth_token();
            if token.is_empty() {
                return;
            }
            let weak = weak.clone();
            let client = client.clone();
            let tree = tree.clone();
            if action == "rename" {
                let file_id = id;
                let new_name = name;
                rt.spawn(async move {
                    match putio::folders::rename_file(&client, &token, file_id, &new_name).await {
                        Ok(()) => {
                            let tree = tree.clone();
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                rename_entry_in_tree(
                                    &mut tree.write().unwrap(),
                                    file_id,
                                    &new_name,
                                );
                                app.invoke_request_refresh();
                                toast::show(
                                    &app,
                                    ToastKind::Success,
                                    "Renamed",
                                    format!("Renamed to \"{new_name}\""),
                                );
                            });
                        }
                        Err(e) => {
                            warn!("rename failed: {e}");
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                toast::show(&app, ToastKind::Error, "Rename failed", e.to_string());
                            });
                        }
                    }
                });
            } else if action == "new-folder" {
                let parent_id = id;
                rt.spawn(async move {
                    match putio::folders::create_folder(&client, &token, &name, parent_id).await {
                        Ok(new_folder) => {
                            let tree = tree.clone();
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                insert_folder_in_tree(
                                    &mut tree.write().unwrap(),
                                    parent_id,
                                    new_folder,
                                );
                                app.invoke_request_refresh();
                                toast::show(
                                    &app,
                                    ToastKind::Success,
                                    "Folder created",
                                    format!("Created \"{name}\""),
                                );
                            });
                        }
                        Err(e) => {
                            warn!("create folder failed: {e}");
                            let _ = weak.upgrade_in_event_loop(move |app| {
                                toast::show(
                                    &app,
                                    ToastKind::Error,
                                    "Create folder failed",
                                    e.to_string(),
                                );
                            });
                        }
                    }
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_index_updates_after_nested_mutations() {
        let mut tree = UnifiedDirectoryTree::default();
        let folder = PutIoFile {
            id: 7,
            file_type: "FOLDER".into(),
            ..Default::default()
        };
        tree.root.children.push(DirectoryNode {
            file: Some(folder),
            files: vec![PutIoFile {
                id: 8,
                size: 123,
                ..Default::default()
            }],
            ..Default::default()
        });
        let first = tree_index(&tree);
        assert!(Rc::ptr_eq(&first, &tree_index(&tree)));
        assert_eq!(first.total_size, 123);
        assert_eq!(first.entries[&7].0.aggregate_size, 123);
        assert!(rename_entry_in_tree(&mut tree, 7, "Renamed"));
        assert_eq!(tree_index(&tree).path(7).last().unwrap().1, "Renamed");
        assert!(delete_entry_from_tree(&mut tree, 8));
        assert_eq!(tree_index(&tree).total_size, 0);
        let new_folder = PutIoFile {
            id: 9,
            file_type: "FOLDER".into(),
            ..Default::default()
        };
        assert!(insert_folder_in_tree(&mut tree, 7, new_folder));
        assert_eq!(tree_index(&tree).children(7)[0].file.id, 9);
    }

    #[test]
    fn colliding_low_bits_resolve_to_distinct_files_and_trash_items() {
        let mut tree = UnifiedDirectoryTree::default();
        let low = 17;
        let high = low + (1u64 << 31);
        tree.root.files = [low, high]
            .map(|id| PutIoFile {
                id,
                name: id.to_string(),
                ..Default::default()
            })
            .to_vec();
        let index = TreeIndex::build(&tree);
        for id in [low, high] {
            let item = put_to_file_item(&index.entry(id).unwrap().0, "", &Default::default());
            let parsed = item.id.parse::<u64>().unwrap();
            assert_eq!(parsed, id);
            assert_eq!(index.entry(parsed).unwrap().0.file.id, id);
            assert_eq!(find_trash_file(&tree.root.files, parsed).unwrap().id, id);
        }
    }
}
