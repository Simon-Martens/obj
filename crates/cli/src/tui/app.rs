//! Interactive TUI state machine, LiveBuild coordination, async query execution, and paging.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use obj_core::diagnostics::{AccessRoute, Explanation, SortRoute};
use obj_core::ingestion::{
    BuildProgress, BuildState, FileEntry, FileStatus, FileVersion, RecordHandle,
};
use obj_core::{
    CompactPolicy, CompactSummary, FileCollection, FileDelivery, IndexInfo, IndexTarget, Query,
    RefreshSummary, SortDirection, Value,
};
use obj_loader_json::{JsonIndex, JsonLoader};
use ratatui::layout::Rect;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::export::{
    ExportJob, ExportModalState, ExportOutcome, ExportRunError, ExportScope, run_export_job,
};
use crate::config::{CollectionSpec, WorkspaceConfig};
use crate::output::format_ms;
use crate::runner::{
    AggregatedIo, ExecutedQuery, OpenedWorkspace, OwnedHit, OwnedRawHit, StartupMode, build_query,
    execute_on_index_with_options,
};
use crate::tui::input::Input;
use crate::tui::record::{RecordDetailState, decode_hit_value, format_bytes};

/// Maximum file size read synchronously when inspecting a raw file from `View::Files`.
pub const MAX_FILE_DETAIL_BYTES: u64 = 8 * 1024 * 1024;
const _: () = {
    assert!(MAX_FILE_DETAIL_BYTES > 0);
};

/// Hits fetched per virtual page when scrolling results.
pub const PAGE_SIZE: usize = 100;
/// Input debounce window before launching an async query while typing.
pub const DEBOUNCE: Duration = Duration::from_millis(120);
/// Minimum interval between automatic provisional query refreshes during a live build.
const PROVISIONAL_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
/// Coalescing interval for `LiveBuild` progress snapshots sent to the UI thread.
const BUILD_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Primary screen currently displayed by the TUI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum View {
    Records,
    Files,
    Detail,
}

/// Active keyboard focus target inside `View::Records`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Focus {
    Search,
    Filter,
    Results,
}

/// Active modal overlay rendered above the main screen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Overlay {
    Export,
    Collections,
    Sort,
    Diagnostics,
    Actions,
    Help,
}

/// Collection scope: either all configured collections or one specific index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    All,
    Single(usize),
}

/// One selectable row in the `Ctrl+O` Collections & Tags overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopePickerItem {
    AllCollections,
    Collection(usize),
    AllTags,
    Tag { name: String, count: u64 },
}

/// Commands exposed in the `Ctrl+K` Command Palette.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaletteAction {
    SwitchCollection,
    ToggleFilesView,
    ToggleCaseSensitivity,
    ToggleDeliveryMode,
    SortPicker,
    Diagnostics,
    TogglePreview,
    ToggleTheme,
    RefreshFromDisk,
    RebuildIndex,
    SaveCache,
    ExportJson,
    CompactSegments,
    Help,
}

impl PaletteAction {
    pub const ALL: [Self; 14] = [
        Self::SwitchCollection,
        Self::ToggleFilesView,
        Self::ToggleCaseSensitivity,
        Self::ToggleDeliveryMode,
        Self::SortPicker,
        Self::Diagnostics,
        Self::TogglePreview,
        Self::ToggleTheme,
        Self::RefreshFromDisk,
        Self::RebuildIndex,
        Self::SaveCache,
        Self::ExportJson,
        Self::CompactSegments,
        Self::Help,
    ];

    pub fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::SwitchCollection => ("Switch collection / tags", "Ctrl+O"),
            Self::ToggleFilesView => ("Toggle Files / Records view", "Ctrl+I"),
            Self::ToggleCaseSensitivity => ("Toggle FTS case sensitivity", "Alt+C"),
            Self::ToggleDeliveryMode => ("Cycle Record / Bytes / Locator delivery", "Alt+D"),
            Self::SortPicker => ("Sort results (ASC / DESC)", "Alt+S"),
            Self::Diagnostics => ("Query & Index Diagnostics", "Alt+I"),
            Self::TogglePreview => ("Toggle side Preview pane", "Ctrl+P"),
            Self::ToggleTheme => ("Switch Dark / Light theme", "Alt+T"),
            Self::RefreshFromDisk => ("Refresh index from disk", "F5 / Ctrl+R"),
            Self::RebuildIndex => ("Rebuild index from scratch", "Alt+B"),
            Self::ExportJson => ("Export results to JSON", "Ctrl+E"),
            Self::SaveCache => ("Save index to disk", "Ctrl+S"),
            Self::CompactSegments => ("Compact index segments", "Alt+X"),
            Self::Help => ("Keyboard shortcuts help", "F1"),
        }
    }
}

/// One candidate choice in the `Alt+S` Sort overlay.
#[derive(Clone, Debug)]
pub struct SortChoice {
    pub label: String,
    pub path: Option<String>,
    pub indexed: bool,
}

/// Snapshot of a single collection's live or completed state inside the TUI.
pub struct CollectionSlot {
    pub spec: CollectionSpec,
    pub collection: Option<FileCollection<JsonLoader>>,
    pub progress: BuildProgress,
    pub file_count: usize,
    pub build_elapsed_ms: Option<u128>,
}

impl CollectionSlot {
    fn new(spec: CollectionSpec) -> Self {
        Self {
            spec,
            collection: None,
            progress: BuildProgress {
                revision: 0,
                state: BuildState::Building,
                visible_files: 0,
                failed_files: 0,
                segments: 0,
                records: 0,
            },
            file_count: 0,
            build_elapsed_ms: None,
        }
    }

    pub fn is_building(&self) -> bool {
        self.progress.state == BuildState::Building
    }

    pub fn records(&self) -> usize {
        self.collection
            .as_ref()
            .map_or(self.progress.records, |c| c.catalog().len())
    }

    pub fn segments(&self) -> usize {
        self.collection
            .as_ref()
            .map_or(self.progress.segments, col_segments)
    }

    pub fn deleted_records(&self) -> u64 {
        self.collection.as_ref().map_or(0, |c| c.deleted_records())
    }

    pub fn index_infos(&self) -> Vec<IndexInfo> {
        self.collection
            .as_ref()
            .map(|c| c.indexes().cloned().collect())
            .unwrap_or_default()
    }
}

/// One display row in the Files catalogue view.
#[derive(Clone, Debug)]
pub struct FileListRow {
    pub collection: String,
    pub handle: usize,
    pub relative_path: String,
    pub full_path: PathBuf,
    pub version: Option<FileVersion>,
    pub status: FileRowStatus,
}

/// Compact file status rendered in `View::Files`.
#[derive(Clone, Debug)]
pub enum FileRowStatus {
    Parsing,
    Indexed(usize),
    Failed(String),
}

/// Performance and planner metadata from the most recent completed query.
#[derive(Clone, Debug)]
pub struct QueryTelemetry {
    pub elapsed_ns: u128,
    pub first_hit_ns: Option<u128>,
    pub io: AggregatedIo,
    pub explanations: Vec<(String, Explanation)>,
    pub delivery: FileDelivery,
}

impl QueryTelemetry {
    /// Classify the query's dominant access route (`Exact`, `Candidates`, or `Scan`) for the HUD.
    pub fn worst_access(&self) -> RouteSeverity {
        let mut worst = RouteSeverity::Exact;
        for (_, exp) in &self.explanations {
            for term in &exp.terms {
                let sev = match term.route {
                    AccessRoute::Metadata
                    | AccessRoute::Exact { .. }
                    | AccessRoute::RelationExact { .. } => RouteSeverity::Exact,
                    AccessRoute::Candidates { .. } | AccessRoute::RelationCandidates { .. } => {
                        RouteSeverity::Candidates
                    }
                    AccessRoute::Scan(_) | AccessRoute::RelationScan => RouteSeverity::Scan,
                };
                if sev > worst {
                    worst = sev;
                }
            }
        }
        worst
    }

    /// Classify the query's sort route (`InputOrder`, `Indexed`, or `Computed`).
    pub fn sort_route(&self) -> SortRoute {
        for (_, exp) in &self.explanations {
            if exp.sort == SortRoute::Computed {
                return SortRoute::Computed;
            }
        }
        for (_, exp) in &self.explanations {
            if matches!(
                exp.sort,
                SortRoute::IndexedPrefix { .. } | SortRoute::MetadataPrefix | SortRoute::Metadata
            ) {
                return exp.sort;
            }
        }
        for (_, exp) in &self.explanations {
            if let SortRoute::Indexed { index } = exp.sort {
                return SortRoute::Indexed { index };
            }
        }
        SortRoute::InputOrder
    }

    /// Concise badge string summarizing access + sort routes for the HUD strip.
    pub fn route_badge(&self) -> String {
        let access = match self.worst_access() {
            RouteSeverity::Exact => {
                let has_terms = self.explanations.iter().any(|(_, e)| !e.terms.is_empty());
                if has_terms { "Exact" } else { "All" }
            }
            RouteSeverity::Candidates => "Cand",
            RouteSeverity::Scan => "Scan",
        };
        match self.sort_route() {
            SortRoute::Metadata => format!("{access} · MetadataSort"),
            SortRoute::MetadataPrefix => format!("{access} · MetadataPrefixSort"),
            SortRoute::InputOrder => access.to_owned(),
            SortRoute::IndexedPrefix { .. } => format!("{access} · IdxPrefixSort"),
            SortRoute::Indexed { .. } => format!("{access} · IdxSort"),
            SortRoute::Computed => format!("{access} · CompSort"),
        }
    }
}

/// Ordered severity of query access plans for color-coding the perf HUD.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RouteSeverity {
    Exact = 0,
    Candidates = 1,
    Scan = 2,
}

type RefreshBatch = (
    Vec<(usize, FileCollection<JsonLoader>, RefreshSummary)>,
    u128,
);
type CompactBatch = (
    Vec<(usize, FileCollection<JsonLoader>, CompactSummary)>,
    u128,
);

/// Background events streamed from Tokio tasks into the TUI event loop.
pub enum AppEvent {
    ExportDone {
        generation: u64,
        result: Result<ExportOutcome, ExportRunError>,
    },
    CacheOpened {
        index: JsonIndex,
        elapsed_ns: u128,
    },
    CacheMissStartLive,
    BuildProgress {
        epoch: u64,
        col_idx: usize,
        progress: BuildProgress,
        snapshot: Option<FileCollection<JsonLoader>>,
        elapsed_ms: u128,
    },
    BuildFinished {
        epoch: u64,
        col_idx: usize,
        result: Result<FileCollection<JsonLoader>, String>,
        elapsed_ms: u128,
    },
    QueryFinished {
        generation: u64,
        append: bool,
        delivery: FileDelivery,
        result: Result<ExecutedQuery, String>,
    },
    RefreshDone {
        result: Result<RefreshBatch, String>,
    },
    SaveDone {
        result: Result<(u64, u128), String>,
    },
    CompactDone {
        result: Result<CompactBatch, String>,
    },
}

/// Complete interactive TUI state shared by the event loop and view renderer.
pub struct App {
    pub config: WorkspaceConfig,
    rt: Handle,
    pub slots: Vec<CollectionSlot>,
    pub startup_mode: Option<StartupMode>,
    pub startup_ns: Option<u128>,
    pub opening_cache: bool,
    pub started_at: Instant,

    pub scope: Scope,
    pub view: View,
    pub focus: Focus,
    pub overlay: Option<Overlay>,
    pub light_theme: bool,
    pub show_preview: bool,
    pub done: bool,

    pub search: Input,
    pub filter: Input,
    pub(super) autocomplete: super::autocomplete::AutocompleteState,
    pub case_sensitive: bool,
    pub regex_search: bool,
    pub delivery: FileDelivery,

    pub hits: Vec<OwnedHit>,
    pub raw_hits: Vec<OwnedRawHit>,
    pub raw_total: u64,
    pub parsed_cache: HashMap<(String, String, u64), Value>,
    pub total: u64,
    pub selected: usize,
    pub scroll: usize,
    pub column_offset: usize,
    pub viewport_rows: usize,
    pub results_area: Rect,

    pub searching: bool,
    pub provisional: bool,
    pub query_error: Option<String>,
    pub telemetry: Option<QueryTelemetry>,
    pub bg_op: Option<String>,
    pub toast: Option<(String, Instant)>,

    // Files view state
    pub file_selected: usize,
    pub file_scroll: usize,
    pub files_failed_only: bool,
    pub file_filter: Input,
    pub file_filter_active: bool,
    cached_file_rows: Vec<FileListRow>,
    cached_file_key: (Scope, bool, String, u64),

    // Detail view state
    pub detail: RecordDetailState,
    pub detail_find_input: Option<Input>,
    pub detail_return_view: View,
    pub detail_standalone_hit: Option<OwnedHit>,

    // Overlay picker cursors
    pub selected_tags: Vec<String>,
    pub collection_picker: usize,
    pub sort_picker: usize,
    pub sort_descending: bool,
    pub action_picker: usize,
    pub diag_scroll: usize,

    // Async execution plumbing
    generation: u64,
    build_epoch: u64,
    auto_refresh_on_open: bool,
    auto_save_on_build: bool,
    debounce_until: Option<Instant>,
    last_provisional_query: Option<Instant>,
    loading_more: bool,
    query_cancel: Option<obj_core::CancelSource>,
    pub export_modal: Option<ExportModalState>,
    export_cancel: Option<obj_core::CancelSource>,
    export_task: Option<JoinHandle<()>>,
    export_generation: u64,
    query_task: Option<JoinHandle<()>>,
    tx: mpsc::UnboundedSender<AppEvent>,
    rx: mpsc::UnboundedReceiver<AppEvent>,
}

impl Drop for App {
    fn drop(&mut self) {
        self.cancel_active_export();
        self.cancel_active_query();
    }
}

impl App {
    /// Launch a live TUI session: tries cache open in the background if configured
    /// (unless `force_rebuild`), otherwise immediately begins non-blocking `LiveBuild` indexing.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        config: WorkspaceConfig,
        rt: Handle,
        initial_search: String,
        regex_search: bool,
        initial_filter: String,
        case_sensitive: bool,
        delivery: FileDelivery,
        light_theme: bool,
        auto_refresh: bool,
        force_rebuild: bool,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let scope = if config.collections.len() == 1 {
            Scope::Single(0)
        } else {
            Scope::All
        };
        let slots = config
            .collections
            .iter()
            .cloned()
            .map(CollectionSlot::new)
            .collect();
        let has_cache = config.cache_dir.is_some();
        let opening_cache = has_cache && !force_rebuild;
        let mut app = Self {
            config,
            rt,
            slots,
            startup_mode: None,
            startup_ns: None,
            opening_cache,
            started_at: Instant::now(),
            scope,
            view: View::Records,
            focus: Focus::Search,
            overlay: None,
            light_theme,
            show_preview: true,
            done: false,
            search: Input::with_text(initial_search),
            filter: Input::with_text(initial_filter),
            autocomplete: Default::default(),
            case_sensitive,
            regex_search,
            delivery,
            hits: Vec::new(),
            raw_hits: Vec::new(),
            raw_total: 0,
            parsed_cache: HashMap::new(),
            total: 0,
            selected: 0,
            scroll: 0,
            column_offset: 0,
            viewport_rows: 20,
            results_area: Rect::default(),
            searching: false,
            provisional: false,
            query_error: None,
            telemetry: None,
            bg_op: None,
            toast: None,
            file_selected: 0,
            file_scroll: 0,
            files_failed_only: false,
            file_filter: Input::default(),
            file_filter_active: false,
            cached_file_rows: Vec::new(),
            cached_file_key: (scope, false, String::new(), u64::MAX),
            detail: RecordDetailState::default(),
            detail_find_input: None,
            detail_return_view: View::Records,
            detail_standalone_hit: None,
            selected_tags: Vec::new(),
            collection_picker: 0,
            sort_picker: 0,
            sort_descending: false,
            action_picker: 0,
            diag_scroll: 0,
            generation: 0,
            build_epoch: 1,
            auto_refresh_on_open: auto_refresh,
            auto_save_on_build: has_cache,
            debounce_until: None,
            last_provisional_query: None,
            loading_more: false,
            export_modal: None,
            export_task: None,
            export_cancel: None,
            export_generation: 0,
            query_task: None,
            query_cancel: None,
            tx,
            rx,
        };
        if opening_cache {
            app.spawn_cache_open();
        } else {
            app.spawn_live_builds();
        }
        app
    }

    /// Construct an already-ready `App` from an [`OpenedWorkspace`] (for tests & visual previews).
    pub fn from_opened(ws: OpenedWorkspace, rt: Handle, light_theme: bool) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let scope = if ws.config.collections.len() == 1 {
            Scope::Single(0)
        } else {
            Scope::All
        };
        let mut slots = Vec::with_capacity(ws.config.collections.len());
        for spec in &ws.config.collections {
            let mut slot = CollectionSlot::new(spec.clone());
            if let Some(col) = ws.index.collection(&spec.name).cloned() {
                let records = col.catalog().len();
                let segments = col_segments(&col);
                let failed = col.failed_files().len();
                let file_count = col.files().count();
                slot.progress = BuildProgress {
                    revision: col.revision(),
                    state: BuildState::Complete,
                    visible_files: file_count,
                    failed_files: failed,
                    segments,
                    records,
                };
                slot.file_count = file_count;
                slot.collection = Some(col);
            }
            slots.push(slot);
        }
        Self {
            config: ws.config,
            rt,
            slots,
            startup_mode: Some(ws.startup_mode),
            startup_ns: Some(ws.startup_ns),
            opening_cache: false,
            started_at: Instant::now(),
            scope,
            view: View::Records,
            focus: Focus::Search,
            overlay: None,
            light_theme,
            show_preview: true,
            done: false,
            search: Input::default(),
            filter: Input::default(),
            autocomplete: Default::default(),
            case_sensitive: false,
            regex_search: false,
            delivery: FileDelivery::Record,
            hits: Vec::new(),
            raw_hits: Vec::new(),
            raw_total: 0,
            parsed_cache: HashMap::new(),
            total: 0,
            selected: 0,
            scroll: 0,
            column_offset: 0,
            viewport_rows: 20,
            results_area: Rect::default(),
            searching: false,
            provisional: false,
            query_error: None,
            telemetry: None,
            bg_op: None,
            toast: None,
            file_selected: 0,
            file_scroll: 0,
            files_failed_only: false,
            file_filter: Input::default(),
            file_filter_active: false,
            cached_file_rows: Vec::new(),
            cached_file_key: (scope, false, String::new(), u64::MAX),
            detail: RecordDetailState::default(),
            detail_find_input: None,
            detail_return_view: View::Records,
            detail_standalone_hit: None,
            selected_tags: Vec::new(),
            collection_picker: 0,
            sort_picker: 0,
            sort_descending: false,
            action_picker: 0,
            diag_scroll: 0,
            generation: 0,
            build_epoch: 1,
            auto_refresh_on_open: false,
            auto_save_on_build: false,
            debounce_until: None,
            last_provisional_query: None,
            loading_more: false,
            export_modal: None,
            export_task: None,
            export_cancel: None,
            export_generation: 0,
            query_task: None,
            query_cancel: None,
            tx,
            rx,
        }
    }

    /// Synchronously run the current Search + Filter query (used by headless tests & previews).
    pub fn execute_query_blocking(&mut self) {
        let query = match self.current_query(0, Some(PAGE_SIZE as u64)) {
            Ok(q) => q,
            Err(err) => {
                self.query_error = Some(err);
                return;
            }
        };
        let (workspace, names) = self.workspace_index_and_scope();
        if names.is_empty() {
            return;
        }
        let delivery = self.delivery;
        let res = self.rt.block_on(async {
            let refs = names.iter().map(String::as_str).collect::<Vec<_>>();
            execute_on_index_with_options(
                &workspace,
                &refs,
                &query,
                delivery,
                (!query.terms.is_empty())
                    .then(obj_core::EvidenceOptions::default)
                    .into(),
                &obj_core::CancelToken::none(),
            )
            .await
            .map_err(|e| e.to_string())
        });
        self.apply_query_result(false, delivery, res);
    }

    fn spawn_cache_open(&self) {
        let cfg = self.config.clone();
        let tx = self.tx.clone();
        self.rt.spawn_blocking(move || {
            let Some(cache_dir) = &cfg.cache_dir else {
                let _ = tx.send(AppEvent::CacheMissStartLive);
                return;
            };
            let started = Instant::now();
            match crate::runner::try_open_matching_cache(&cfg, cache_dir) {
                Ok(Some(mut opened)) => {
                    cfg.set_metadata_roots(&mut opened);
                    let _ = tx.send(AppEvent::CacheOpened {
                        index: opened,
                        elapsed_ns: started.elapsed().as_nanos(),
                    });
                }
                Ok(None) | Err(_) => {
                    let _ = tx.send(AppEvent::CacheMissStartLive);
                }
            }
        });
    }

    fn spawn_live_builds(&mut self) {
        self.opening_cache = false;
        self.started_at = Instant::now();
        let epoch = self.build_epoch;
        for (col_idx, slot) in self.slots.iter().enumerate() {
            let spec = slot.spec.clone();
            let root = self
                .config
                .config_file
                .as_deref()
                .and_then(std::path::Path::parent)
                .unwrap_or(&spec.path)
                .to_owned();
            let build_options = self.config.build_options;
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let started = Instant::now();
                let loader = match spec.make_loader() {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = tx.send(AppEvent::BuildFinished {
                            epoch,
                            col_idx,
                            result: Err(err),
                            elapsed_ms: started.elapsed().as_millis(),
                        });
                        return;
                    }
                };
                let live = match loader.start(spec.settings, build_options) {
                    Ok(live) => live,
                    Err(err) => {
                        let _ = tx.send(AppEvent::BuildFinished {
                            epoch,
                            col_idx,
                            result: Err(err.to_string()),
                            elapsed_ms: started.elapsed().as_millis(),
                        });
                        return;
                    }
                };
                let mut rx = live.subscribe();
                let mut last_sent = Instant::now() - BUILD_POLL_INTERVAL;
                loop {
                    let progress = live.progress();
                    if progress.state != BuildState::Building {
                        break;
                    }
                    if last_sent.elapsed() >= BUILD_POLL_INTERVAL {
                        let snapshot = (progress.records > 0).then(|| {
                            live.snapshot()
                                .with_name(spec.name.as_str())
                                .with_path_root(&root)
                        });
                        let _ = tx.send(AppEvent::BuildProgress {
                            epoch,
                            col_idx,
                            progress,
                            snapshot,
                            elapsed_ms: started.elapsed().as_millis(),
                        });
                        last_sent = Instant::now();
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                let result = live
                    .finish()
                    .await
                    .map(|c| c.with_name(spec.name.as_str()).with_path_root(&root))
                    .map_err(|err| err.to_string());
                let _ = tx.send(AppEvent::BuildFinished {
                    epoch,
                    col_idx,
                    result,
                    elapsed_ms: started.elapsed().as_millis(),
                });
            });
        }
    }

    /// True if any background build, cache open, query, or maintenance op is in flight.
    pub fn is_busy(&self) -> bool {
        self.opening_cache
            || self.is_indexing()
            || self.searching
            || self.bg_op.is_some()
            || self.debounce_until.is_some()
    }

    /// True while any collection is still in `BuildState::Building`.
    pub fn is_indexing(&self) -> bool {
        self.slots.iter().any(CollectionSlot::is_building)
    }

    /// Summed live indexing counters across all collections.
    pub fn total_progress(&self) -> (usize, usize, usize, usize) {
        let mut files = 0usize;
        let mut records = 0usize;
        let mut segments = 0usize;
        let mut failed = 0usize;
        for slot in &self.slots {
            files += slot.progress.visible_files.max(slot.file_count);
            records += slot.records();
            segments += slot.segments();
            failed += slot.progress.failed_files;
        }
        (files, records, segments, failed)
    }

    /// Process pending async events and fire debounced queries.
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, expires)) = &self.toast
            && now >= *expires
        {
            self.toast = None;
        }
        let mut progress_advanced = false;
        let mut build_just_completed = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::ExportDone { generation, result } => {
                    if self.is_exporting() && generation == self.export_generation {
                        self.export_done(result);
                    }
                }
                AppEvent::CacheOpened { index, elapsed_ns } => {
                    self.opening_cache = false;
                    self.startup_mode = Some(StartupMode::OpenedCache);
                    self.startup_ns = Some(elapsed_ns);
                    for slot in &mut self.slots {
                        if let Some(col) = index.collection(&slot.spec.name).cloned() {
                            let file_count = col.files().count();
                            slot.progress = BuildProgress {
                                revision: col.revision(),
                                state: BuildState::Complete,
                                visible_files: file_count,
                                failed_files: col.failed_files().len(),
                                segments: col_segments(&col),
                                records: col.catalog().len(),
                            };
                            slot.file_count = file_count;
                            slot.collection = Some(col);
                        }
                    }
                    self.set_toast(format!("Opened index in {} ms", format_ms(elapsed_ns)));
                    self.launch_query(false);
                    if self.auto_refresh_on_open {
                        self.auto_refresh_on_open = false;
                        self.trigger_refresh();
                    }
                }
                AppEvent::CacheMissStartLive => {
                    self.auto_save_on_build = self.config.cache_dir.is_some();
                    self.spawn_live_builds();
                }
                AppEvent::BuildProgress {
                    epoch,
                    col_idx,
                    progress,
                    snapshot,
                    elapsed_ms,
                } => {
                    if epoch != self.build_epoch {
                        continue;
                    }
                    if let Some(slot) = self.slots.get_mut(col_idx) {
                        slot.progress = progress;
                        slot.build_elapsed_ms = Some(elapsed_ms);
                        if let Some(snap) = snapshot {
                            slot.collection = Some(snap);
                            progress_advanced = true;
                        }
                    }
                }
                AppEvent::BuildFinished {
                    epoch,
                    col_idx,
                    result,
                    elapsed_ms,
                } => {
                    if epoch != self.build_epoch {
                        continue;
                    }
                    let mut build_err_toast = None;
                    if let Some(slot) = self.slots.get_mut(col_idx) {
                        slot.build_elapsed_ms = Some(elapsed_ms);
                        match result {
                            Ok(col) => {
                                let file_count = col.files().count();
                                slot.progress = BuildProgress {
                                    revision: col.revision(),
                                    state: BuildState::Complete,
                                    visible_files: file_count,
                                    failed_files: col.failed_files().len(),
                                    segments: col_segments(&col),
                                    records: col.catalog().len(),
                                };
                                slot.file_count = file_count;
                                slot.collection = Some(col);
                            }
                            Err(err) => {
                                slot.progress.state =
                                    BuildState::Failed(obj_core::Error::Storage(err.clone()));
                                build_err_toast =
                                    Some(format!("Build `{}` failed: {err}", slot.spec.name));
                            }
                        }
                    }
                    if let Some(msg) = build_err_toast {
                        self.set_toast(msg);
                    }
                    if !self.is_indexing() {
                        build_just_completed = true;
                        let any_failed = self
                            .slots
                            .iter()
                            .any(|s| matches!(s.progress.state, BuildState::Failed(_)));
                        self.startup_mode = Some(if self.auto_save_on_build {
                            StartupMode::RebuiltCache
                        } else {
                            StartupMode::BuiltInMemory
                        });
                        self.startup_ns = Some(self.started_at.elapsed().as_nanos());
                        if self.auto_save_on_build && !any_failed {
                            self.auto_save_on_build = false;
                            self.trigger_save();
                        }
                    }
                }
                AppEvent::QueryFinished {
                    generation,
                    append,
                    delivery,
                    result,
                } => {
                    if generation == self.generation {
                        self.searching = false;
                        self.loading_more = false;
                        self.apply_query_result(append, delivery, result);
                    }
                }
                AppEvent::RefreshDone { result } => {
                    self.bg_op = None;
                    match result {
                        Ok((updates, elapsed_ns)) => {
                            let (mut unch, mut meta, mut upd, mut add, mut rem) = (0, 0, 0, 0, 0);
                            for (idx, col, s) in updates {
                                unch += s.files_unchanged;
                                meta += s.files_metadata_only;
                                upd += s.files_updated;
                                add += s.files_added;
                                rem += s.files_removed;
                                if let Some(slot) = self.slots.get_mut(idx) {
                                    slot.file_count = col.files().count();
                                    slot.progress.revision = col.revision();
                                    slot.progress.records = col.catalog().len();
                                    slot.progress.segments = col_segments(&col);
                                    slot.progress.failed_files = col.failed_files().len();
                                    slot.collection = Some(col);
                                }
                            }
                            self.set_toast(format!(
                                "Refresh {} ms · {} unch · {} meta · {} upd · +{} −{}",
                                format_ms(elapsed_ns),
                                unch,
                                meta,
                                upd,
                                add,
                                rem
                            ));
                            self.launch_query(false);
                        }
                        Err(err) => self.set_toast(format!("Refresh error: {err}")),
                    }
                }
                AppEvent::SaveDone { result } => {
                    self.bg_op = None;
                    match result {
                        Ok((bytes, elapsed_ns)) => {
                            self.set_toast(format!(
                                "Saved index ({}) in {} ms",
                                format_bytes(bytes),
                                format_ms(elapsed_ns)
                            ));
                        }
                        Err(err) => self.set_toast(format!("Save error: {err}")),
                    }
                }
                AppEvent::CompactDone { result } => {
                    self.bg_op = None;
                    match result {
                        Ok((updates, elapsed_ns)) => {
                            let (mut before, mut after, mut reclaimed) = (0u32, 0u32, 0u64);
                            for (idx, col, s) in updates {
                                before += s.segments_before;
                                after += s.segments_after;
                                reclaimed += s.tombstones_reclaimed;
                                if let Some(slot) = self.slots.get_mut(idx) {
                                    slot.progress.revision = col.revision();
                                    slot.progress.records = col.catalog().len();
                                    slot.progress.segments = col_segments(&col);
                                    slot.collection = Some(col);
                                }
                            }
                            self.set_toast(format!(
                                "Compacted {}→{} segs ({} reclaimed) in {} ms",
                                before,
                                after,
                                reclaimed,
                                format_ms(elapsed_ns)
                            ));
                            self.launch_query(false);
                        }
                        Err(err) => self.set_toast(format!("Compact error: {err}")),
                    }
                }
            }
        }

        if build_just_completed {
            self.launch_query(false);
        } else if progress_advanced && !self.searching {
            let ready_for_provisional = self
                .last_provisional_query
                .is_none_or(|t| now.duration_since(t) >= PROVISIONAL_REFRESH_INTERVAL);
            if ready_for_provisional {
                self.last_provisional_query = Some(now);
                self.launch_query(false);
            }
        }

        if let Some(deadline) = self.debounce_until
            && now >= deadline
        {
            self.debounce_until = None;
            self.launch_query(false);
        }
    }

    fn apply_query_result(
        &mut self,
        append: bool,
        delivery: FileDelivery,
        result: Result<ExecutedQuery, String>,
    ) {
        match result {
            Ok(exec) => {
                self.query_error = None;
                self.provisional = !exec.complete || self.is_indexing();
                self.total = exec.total;
                self.raw_total = exec.raw_total;
                self.telemetry = Some(QueryTelemetry {
                    elapsed_ns: exec.elapsed_ns,
                    first_hit_ns: exec.first_hit_ns,
                    io: exec.io,
                    explanations: exec.explanations,
                    delivery,
                });
                if append {
                    if self.selected >= self.hits.len() && !self.raw_hits.is_empty() {
                        self.selected += exec.hits.len();
                        self.scroll += exec.hits.len();
                    }
                    self.hits.extend(exec.hits);
                    self.raw_hits.extend(exec.raw_hits);
                } else {
                    self.hits = exec.hits;
                    self.raw_hits = exec.raw_hits;
                    self.parsed_cache.clear();
                    self.selected = 0;
                    self.scroll = 0;
                }
            }
            Err(err) => {
                self.query_error = Some(err);
            }
        }
    }

    pub fn is_exporting(&self) -> bool {
        self.export_task.is_some()
    }

    pub fn cancel_active_export(&mut self) {
        if let Some(source) = self.export_cancel.take() {
            source.cancel();
        }
        if let Some(task) = self.export_task.take() {
            task.abort();
        }
        if self.bg_op.as_deref() == Some("Exporting JSON…") {
            self.bg_op = None;
        }
    }

    pub fn open_export_modal(&mut self, scope: ExportScope) {
        if self.is_exporting() {
            self.set_toast("An export is already in progress (Esc to cancel)".into());
            return;
        }
        let (col, id) = self
            .current_hit()
            .map(|h| (&h.collection, &h.id))
            .or_else(|| self.current_raw_hit().map(|h| (&h.collection, &h.id)))
            .unzip();
        self.export_modal = Some(ExportModalState::new(
            scope,
            self.total,
            col.cloned(),
            id.cloned(),
        ));
        self.overlay = Some(Overlay::Export);
    }

    fn export_job(&self, scope: ExportScope) -> Result<ExportJob, String> {
        let (index, collections) = self.workspace_index_and_scope();
        if scope == ExportScope::AllMatches {
            let query = self.current_query(0, None)?;
            if collections.is_empty() {
                return Err("No collections ready to export".into());
            }
            let include_evidence = !query.terms.is_empty();
            return Ok(ExportJob::AllMatches {
                index,
                collections,
                query,
                include_evidence,
            });
        }
        if self.view == View::Detail
            && let Some(hit) = &self.detail_standalone_hit
        {
            return Ok(ExportJob::StandaloneRecord { hit: hit.clone() });
        }
        if let Some(hit) = self.current_raw_hit() {
            return Ok(ExportJob::RawFallback {
                index,
                hit: hit.clone(),
            });
        }
        self.current_hit()
            .cloned()
            .map(|hit| ExportJob::LiveRecord { index, hit })
            .ok_or_else(|| "No record selected".into())
    }

    pub fn confirm_export(&mut self) {
        let Some(m) = self.export_modal.take() else {
            return;
        };
        self.overlay = None;
        let path = m.path.text.trim();
        if path.is_empty() {
            self.set_toast("Export path cannot be empty".into());
            return;
        }
        let dest = path.into();
        let job = match self.export_job(m.scope) {
            Ok(job) => job,
            Err(e) => {
                self.set_toast(e);
                return;
            }
        };
        let source = obj_core::CancelSource::new();
        let token = source.token();
        self.export_cancel = Some(source);
        self.export_generation += 1;
        let generation = self.export_generation;
        if self.bg_op.is_none() {
            self.bg_op = Some("Exporting JSON…".into());
        }
        let tx = self.tx.clone();
        self.export_task = Some(self.rt.spawn(async move {
            let result = run_export_job(job, dest, m.format, m.payload, token).await;
            let _ = tx.send(AppEvent::ExportDone { generation, result });
        }));
    }

    fn export_done(&mut self, result: Result<ExportOutcome, ExportRunError>) {
        self.export_task = None;
        self.export_cancel = None;
        if self.bg_op.as_deref() == Some("Exporting JSON…") {
            self.bg_op = None;
        }
        let msg = match result {
            Ok(done) => format!(
                "Exported {} {} ({}) to {} in {} ms",
                done.records,
                if done.records == 1 {
                    "record"
                } else {
                    "records"
                },
                format_bytes(done.bytes),
                done.path.display(),
                format_ms(done.elapsed_ns)
            ),
            Err(ExportRunError::Cancelled) => "Export cancelled".into(),
            Err(ExportRunError::Failed(msg)) => format!("Export failed: {msg}"),
        };
        self.set_toast(msg);
    }

    fn cancel_active_query(&mut self) {
        if let Some(source) = self.query_cancel.take() {
            source.cancel();
            self.generation += 1;
        }
        if let Some(task) = self.query_task.take() {
            task.abort();
        }
        self.searching = false;
        self.loading_more = false;
    }

    /// Schedule a debounced query refresh after typing.
    pub fn schedule_query(&mut self) {
        self.cancel_active_query();
        self.debounce_until = Some(Instant::now() + DEBOUNCE);
    }

    /// Immediately launch a query (cancelling any superseded in-flight task).
    pub fn launch_query(&mut self, append: bool) {
        self.cancel_active_query();
        self.debounce_until = None;
        let offset = if append {
            self.hits.len().max(self.raw_hits.len()) as u64
        } else {
            0
        };
        let query = match self.current_query(offset, Some(PAGE_SIZE as u64)) {
            Ok(q) => q,
            Err(err) => {
                self.query_error = Some(err);
                return;
            }
        };
        let (workspace, names) = self.workspace_index_and_scope();
        if names.is_empty() {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.searching = true;
        self.loading_more = append;
        let delivery = self.delivery;
        let tx = self.tx.clone();
        let source = obj_core::CancelSource::new();
        let token = source.token();
        self.query_cancel = Some(source);
        self.query_task = Some(self.rt.spawn(async move {
            let refs = names.iter().map(String::as_str).collect::<Vec<_>>();
            let result = match crate::runner::execute_on_index_with_options(
                &workspace,
                &refs,
                &query,
                delivery,
                (!query.terms.is_empty())
                    .then(obj_core::EvidenceOptions::default)
                    .into(),
                &token,
            )
            .await
            {
                Err(crate::runner::RunError::Cancelled) => return,
                other => other.map_err(|err| err.to_string()),
            };
            let _ = tx.send(AppEvent::QueryFinished {
                generation,
                append,
                delivery,
                result,
            });
        }));
    }

    /// Build the active `obj_core::Query` from `self.search` and `self.filter`.
    pub fn current_query(&self, offset: u64, limit: Option<u64>) -> Result<Query<'static>, String> {
        let filter = (!self.filter.text.trim().is_empty()).then_some(self.filter.text.as_str());
        let fts = (!self.search.text.is_empty()).then_some(self.search.text.as_str());
        let literal = fts.filter(|_| !self.regex_search);
        let mut query = build_query(filter, literal, self.case_sensitive, vec![], offset, limit)?;
        crate::runner::append_tag_filters(&mut query, &self.selected_tags)?;
        let specs = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                matches!(self.scope, Scope::All) || matches!(self.scope,Scope::Single(n) if n == *i)
            })
            .map(|(_, slot)| &slot.spec);
        crate::runner::apply_default_collation(&mut query, self.config.scope_collation(specs));
        if self.regex_search
            && let Some(pattern) = fts
        {
            query
                .terms
                .push(crate::runner::regex_term(pattern, self.case_sensitive));
        }
        Ok(query)
    }

    /// Extract active `Sort` label if `Filter` contains a valid `SORT BY` clause.
    pub fn active_sort_label(&self) -> Option<String> {
        let q = self.current_query(0, Some(1)).ok()?;
        let sort = q.sort.first()?;
        let arrow = match sort.direction {
            SortDirection::Ascending => "↑",
            SortDirection::Descending => "↓",
        };
        Some(format!(
            "{} {arrow}{}",
            match &sort.path {
                obj_core::Target::Data(p) => format_field_path(p),
                obj_core::Target::Metadata(f) => f.as_str().to_owned(),
            },
            sort.collation
                .as_ref()
                .map(|c| format!(" [{}]", c.locale))
                .unwrap_or_default()
        ))
    }

    pub(super) fn complete_filter(&mut self, explicit: bool) {
        let (index, selected) = self.workspace_index_and_scope();
        self.rt.block_on(
            self.autocomplete
                .update(&self.filter, explicit, &index, &selected),
        );
    }
    fn workspace_index_and_scope(&self) -> (JsonIndex, Vec<String>) {
        let mut index = JsonIndex::new();
        let mut selected = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if let Some(col) = &slot.collection {
                index.insert_collection(slot.spec.name.clone(), col.clone());
                if matches!(self.scope, Scope::All) || matches!(self.scope,Scope::Single(n) if n==i)
                {
                    selected.push(slot.spec.name.clone());
                }
            }
        }
        (index, selected)
    }

    /// Enumerate tags for the active collection scope.
    pub fn available_tags(&self) -> Vec<(String, u64)> {
        let mut counts = std::collections::BTreeMap::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if let Scope::Single(j) = self.scope
                && i != j
            {
                continue;
            }
            if let Some(col) = &slot.collection {
                for (tag, count) in col.tag_counts_sync() {
                    *counts.entry(tag).or_insert(0u64) += count;
                }
            }
        }
        let mut counts: Vec<_> = counts.into_iter().collect();
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        counts
    }
    pub fn has_any_tags(&self) -> bool {
        self.slots
            .iter()
            .filter_map(|s| s.collection.as_ref())
            .any(|col| !col.tag_counts_sync().is_empty())
    }
    pub fn scope_picker_items(&self) -> Vec<ScopePickerItem> {
        let tags = self.available_tags();
        if self.slots.len() <= 1 && !tags.is_empty() {
            let mut items = vec![ScopePickerItem::AllTags];
            items.extend(
                tags.into_iter()
                    .map(|(name, count)| ScopePickerItem::Tag { name, count }),
            );
            return items;
        }
        let mut items = vec![ScopePickerItem::AllCollections];
        items.extend((0..self.slots.len()).map(ScopePickerItem::Collection));
        if !tags.is_empty() {
            items.push(ScopePickerItem::AllTags);
            items.extend(
                tags.into_iter()
                    .map(|(name, count)| ScopePickerItem::Tag { name, count }),
            );
        }
        items
    }
    pub fn toggle_tag(&mut self, tag: &str) {
        match self
            .selected_tags
            .binary_search_by(|name| name.as_str().cmp(tag))
        {
            Ok(i) => {
                self.selected_tags.remove(i);
            }
            Err(i) => self.selected_tags.insert(i, tag.into()),
        }
    }
    pub fn select_scope_picker_item(&mut self, toggle: bool) {
        let Some(item) = self
            .scope_picker_items()
            .get(self.collection_picker)
            .cloned()
        else {
            return;
        };
        match item {
            ScopePickerItem::AllCollections if !toggle => {
                self.scope = Scope::All;
                self.column_offset = 0;
            }
            ScopePickerItem::Collection(i) if !toggle => {
                self.scope = Scope::Single(i);
                self.column_offset = 0;
                if self.slots[i].collection.is_some() {
                    let available = self.available_tags();
                    self.selected_tags
                        .retain(|tag| available.iter().any(|(name, _)| name == tag));
                }
            }
            ScopePickerItem::AllTags => self.selected_tags.clear(),
            ScopePickerItem::Tag { name, .. } if toggle => self.toggle_tag(&name),
            ScopePickerItem::Tag { name, .. } => self.selected_tags = vec![name],
            _ => return,
        }
        if !toggle {
            self.overlay = None;
        }
        self.launch_query(false);
    }

    /// Human-readable active scope name shown in the top bar.
    pub fn scope_label(&self) -> String {
        let mut label = match self.scope {
            Scope::All => format!("{} · all ({})", self.config.label, self.slots.len()),
            Scope::Single(idx) => self
                .slots
                .get(idx)
                .map_or_else(|| self.config.label.clone(), |s| s.spec.name.clone()),
        };
        if !self.selected_tags.is_empty() {
            label.push_str(" ·");
            for tag in &self.selected_tags {
                label.push(' ');
                label.push_str(&super::autocomplete::format_tag_token(tag));
            }
        }
        label
    }

    /// Display columns for the active scope (configured `columns`, falling back to indexed fields).
    pub fn visible_columns(&self) -> Vec<String> {
        let mut cols = Vec::new();
        let indices: Vec<usize> = match self.scope {
            Scope::All => (0..self.slots.len()).collect(),
            Scope::Single(i) => vec![i],
        };
        for idx in indices {
            let Some(slot) = self.slots.get(idx) else {
                continue;
            };
            let source = if !slot.spec.columns.is_empty() {
                &slot.spec.columns
            } else {
                &slot.spec.field_labels
            };
            for col in source {
                if !cols.contains(col) {
                    cols.push(col.clone());
                }
            }
        }
        cols
    }

    /// Ensure decoded `Value`s exist in `parsed_cache` for visible `Bytes`-mode hits in `range`.
    ///
    /// In `Record` mode (`hit.value.is_some()`), this is a zero-allocation no-op.
    pub fn ensure_hits_parsed(&mut self, range: std::ops::Range<usize>) {
        let end = range.end.min(self.hits.len());
        // Evict between frames so every decoded row stays available during this draw.
        if self.parsed_cache.len() > 2_000 {
            self.parsed_cache.clear();
        }
        for idx in range.start..end {
            if self.hits[idx].value.is_some() || self.hits[idx].payload.is_none() {
                continue;
            }
            let key = hit_cache_key(&self.hits[idx]);
            if self.parsed_cache.contains_key(&key) {
                continue;
            }
            if let Some(parsed) = decode_hit_value(&self.hits[idx]) {
                self.parsed_cache.insert(key, parsed);
            }
        }
    }

    /// Ensure the currently selected hit (in `View::Records` or `View::Detail`) is decoded if needed.
    pub fn ensure_current_hit_parsed(&mut self) {
        if self.view == View::Detail && self.detail_standalone_hit.is_some() {
            return;
        }
        if self.selected < self.hits.len() {
            self.ensure_hits_parsed(self.selected..self.selected + 1);
        }
    }

    /// Borrow the structured `Value` for `hit` without cloning.
    ///
    /// Call `ensure_hits_parsed` or `ensure_current_hit_parsed` first so `Bytes`-mode hits are cached.
    pub fn hit_value<'a>(&'a self, hit: &'a OwnedHit) -> Option<&'a Value> {
        // Standalone file previews own their decoded value, even when a query hit shares its ID.
        if hit.value.is_some()
            || (self.view == View::Detail && self.detail_standalone_hit.is_some())
        {
            return hit.value.as_ref();
        }
        hit.payload.as_ref()?;
        self.parsed_cache.get(&hit_cache_key(hit))
    }

    /// Currently selected hit in `View::Records` or `View::Detail`.
    pub fn current_hit(&self) -> Option<&OwnedHit> {
        if self.view == View::Detail
            && let Some(hit) = &self.detail_standalone_hit
        {
            return Some(hit);
        }
        self.hits.get(self.selected)
    }

    pub fn hit_count(&self) -> usize {
        self.hits.len() + self.raw_hits.len()
    }

    pub fn current_raw_hit(&self) -> Option<&OwnedRawHit> {
        if self.view == View::Detail && self.detail_standalone_hit.is_some() {
            return None;
        }
        self.selected
            .checked_sub(self.hits.len())
            .and_then(|i| self.raw_hits.get(i))
    }

    /// The divider occupies a screen row but cannot receive selection.
    pub fn index_at_row(&self, row: usize) -> Option<usize> {
        let index = if row < self.hits.len() {
            row
        } else if row == self.hits.len() {
            return None;
        } else {
            row - 1
        };
        (index < self.hit_count()).then_some(index)
    }

    /// Move selection in `View::Records` and auto-fetch the next virtual page near the bottom.
    pub fn move_selection(&mut self, delta: isize) {
        if self.hit_count() == 0 {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let max_idx = self.hit_count() - 1;
        let next = (self.selected as isize + delta).clamp(0, max_idx as isize) as usize;
        self.selected = next;
        let rows = self.viewport_rows.max(1);
        let row = self.selected + usize::from(self.selected >= self.hits.len());
        if row < self.scroll {
            self.scroll = row;
        } else if row >= self.scroll + rows {
            self.scroll = row + 1 - rows;
        }
        if !self.loading_more
            && !self.searching
            && ((self.hits.len() as u64) < self.total && self.selected + 12 >= self.hits.len()
                || (self.raw_hits.len() as u64) < self.raw_total
                    && self.selected + 12 >= self.hit_count())
        {
            self.launch_query(true);
        }
    }

    /// Ensure cached `FileListRow`s reflect the active scope, filter, and collection revision.
    pub fn refresh_file_rows(&mut self) -> &[FileListRow] {
        let rev_sum: u64 = self.slots.iter().map(|s| s.progress.revision).sum();
        let key = (
            self.scope,
            self.files_failed_only,
            self.file_filter.text.clone(),
            rev_sum,
        );
        if self.cached_file_key == key {
            return &self.cached_file_rows;
        }
        self.cached_file_rows.clear();
        let needle = self.file_filter.text.to_lowercase();
        let indices: Vec<usize> = match self.scope {
            Scope::All => (0..self.slots.len()).collect(),
            Scope::Single(i) => vec![i],
        };
        const FILE_ROW_CAP: usize = 50_000;
        for idx in indices {
            let Some(slot) = self.slots.get(idx) else {
                continue;
            };
            let Some(col) = &slot.collection else {
                continue;
            };
            if self.files_failed_only {
                for failed in col.failed_files() {
                    let rel = relative_display(&slot.spec.path, &failed.path);
                    if !needle.is_empty()
                        && !rel.to_lowercase().contains(&needle)
                        && !failed.message.to_lowercase().contains(&needle)
                    {
                        continue;
                    }
                    self.cached_file_rows.push(FileListRow {
                        collection: slot.spec.name.clone(),
                        handle: self.cached_file_rows.len(),
                        relative_path: rel,
                        full_path: failed.path.to_path_buf(),
                        version: failed.version,
                        status: FileRowStatus::Failed(failed.message.to_string()),
                    });
                }
            } else {
                for entry in col.files() {
                    let rel = relative_display(&slot.spec.path, &entry.path);
                    if !needle.is_empty() && !rel.to_lowercase().contains(&needle) {
                        continue;
                    }
                    self.cached_file_rows.push(file_entry_to_row(
                        &slot.spec.name,
                        &slot.spec.path,
                        entry,
                    ));
                    if self.cached_file_rows.len() >= FILE_ROW_CAP {
                        break;
                    }
                }
            }
            if self.cached_file_rows.len() >= FILE_ROW_CAP {
                break;
            }
        }
        self.cached_file_key = key;
        if self.file_selected >= self.cached_file_rows.len() {
            self.file_selected = self.cached_file_rows.len().saturating_sub(1);
        }
        &self.cached_file_rows
    }

    pub fn move_file_selection(&mut self, delta: isize) {
        let len = self.refresh_file_rows().len();
        if len == 0 {
            self.file_selected = 0;
            self.file_scroll = 0;
            return;
        }
        let next = (self.file_selected as isize + delta).clamp(0, (len - 1) as isize) as usize;
        self.file_selected = next;
        let rows = self.viewport_rows.max(1);
        if self.file_selected < self.file_scroll {
            self.file_scroll = self.file_selected;
        } else if self.file_selected >= self.file_scroll + rows {
            self.file_scroll = self.file_selected + 1 - rows;
        }
    }

    /// Open the selected file from `View::Files` directly in `View::Detail`.
    pub fn open_selected_file_detail(&mut self) {
        let selected = self.file_selected;
        let row = self.refresh_file_rows().get(selected).cloned();
        let Some(row) = row else {
            return;
        };
        let bytes = match read_bounded_file(&row.full_path, MAX_FILE_DETAIL_BYTES) {
            Ok(bytes) => Some(bytes),
            Err(msg) => {
                self.set_toast(msg);
                None
            }
        };
        let version = row.version.unwrap_or(FileVersion {
            len: bytes.as_ref().map_or(0, |b| b.len() as u64),
            created: None,
            modified: std::time::SystemTime::UNIX_EPOCH,
        });
        let end = version.len;
        let mut hit = OwnedHit {
            validation: None,
            tags: Vec::new(),
            evidence: None,
            collection: row.collection,
            id: row.relative_path,
            handle: RecordHandle {
                segment: 0,
                slot: 0,
            },
            ordinal: row.handle as u64,
            path: row.full_path,
            range: 0..end,
            version,
            payload: bytes,
            value: None,
        };
        // Decode once per open so malformed files keep their raw fallback across redraws.
        hit.value = decode_hit_value(&hit);
        self.detail_standalone_hit = Some(hit);
        self.detail.reset();
        self.detail_return_view = View::Files;
        self.view = View::Detail;
    }

    /// Open the selected record from `View::Records` in `View::Detail`.
    pub fn open_selected_record_detail(&mut self) {
        if let Some(raw) = self.current_raw_hit() {
            if raw.payload.is_none()
                && let Some(col) = self
                    .slots
                    .iter()
                    .find(|s| s.spec.name == raw.collection)
                    .and_then(|s| s.collection.as_ref())
            {
                match self.rt.block_on(col.load_raw_bytes(raw.handle)) {
                    Ok(bytes) => {
                        self.raw_hits[self.selected - self.hits.len()].payload = Some(bytes)
                    }
                    Err(err) => self.set_toast(format!("Load raw record failed: {err}")),
                }
            }
            self.detail_standalone_hit = None;
            self.detail.reset();
            self.detail.raw = true;
            self.detail_return_view = View::Records;
            self.view = View::Detail;
            return;
        }
        let Some((collection_name, handle, needs_load)) = self.hits.get(self.selected).map(|h| {
            (
                h.collection.clone(),
                h.handle,
                h.value.is_none() && h.payload.is_none(),
            )
        }) else {
            return;
        };
        // In Locator mode, load the structured record on demand via `FileCollection::load_value`.
        if needs_load
            && let Some(col) = self
                .slots
                .iter()
                .find(|s| s.spec.name == collection_name)
                .and_then(|s| s.collection.clone())
        {
            match self.rt.block_on(col.load_value(handle)) {
                Ok(val) => {
                    if let Some(hit) = self.hits.get_mut(self.selected) {
                        hit.value = Some(val);
                    }
                }
                Err(err) => {
                    self.set_toast(format!("Load record failed: {err}"));
                }
            }
        }
        self.detail_standalone_hit = None;
        self.detail.reset();
        self.detail_return_view = View::Records;
        self.view = View::Detail;
    }

    /// Build selectable choices for the `Alt+S` Sort overlay.
    pub fn sort_choices(&self) -> Vec<SortChoice> {
        let mut choices = vec![SortChoice {
            label: "Input order (no sort)".into(),
            path: None,
            indexed: true,
        }];
        let indices: Vec<usize> = match self.scope {
            Scope::All => (0..self.slots.len()).collect(),
            Scope::Single(i) => vec![i],
        };
        for idx in indices {
            let Some(slot) = self.slots.get(idx) else {
                continue;
            };
            for field in &slot.spec.field_labels {
                if !choices
                    .iter()
                    .any(|c| c.path.as_deref() == Some(field.as_str()))
                {
                    choices.push(SortChoice {
                        label: field.clone(),
                        path: Some(field.clone()),
                        indexed: true,
                    });
                }
            }
            for col in &slot.spec.columns {
                if !choices
                    .iter()
                    .any(|c| c.path.as_deref() == Some(col.as_str()))
                {
                    choices.push(SortChoice {
                        label: col.clone(),
                        path: Some(col.clone()),
                        indexed: false,
                    });
                }
            }
        }
        choices
    }

    /// Apply a chosen sort field and direction by rewriting/appending `SORT BY` in `Filter`.
    pub fn apply_sort_choice(&mut self, path: Option<&str>, descending: bool) {
        let base = strip_trailing_sort(&self.filter.text);
        let updated = match path {
            None => base.to_owned(),
            Some(field) => {
                let dir = if descending { "DESC" } else { "ASC" };
                if base.is_empty() {
                    format!("SORT BY {field} {dir}")
                } else {
                    format!("{base} SORT BY {field} {dir}")
                }
            }
        };
        self.filter.set_text(updated);
        self.launch_query(false);
    }

    /// Trigger an asynchronous `refresh()` across all built collections without freezing the UI.
    pub fn trigger_refresh(&mut self) {
        if self.bg_op.is_some() || self.is_indexing() {
            return;
        }
        let cloned: Vec<(usize, FileCollection<JsonLoader>)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.collection.clone().map(|c| (i, c)))
            .collect();
        if cloned.is_empty() {
            return;
        }
        self.bg_op = Some("Refreshing…".into());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let started = Instant::now();
            let mut updates = Vec::with_capacity(cloned.len());
            for (idx, mut col) in cloned {
                match col.refresh().await {
                    Ok(summary) => updates.push((idx, col, summary)),
                    Err(err) => {
                        let _ = tx.send(AppEvent::RefreshDone {
                            result: Err(err.to_string()),
                        });
                        return;
                    }
                }
            }
            let _ = tx.send(AppEvent::RefreshDone {
                result: Ok((updates, started.elapsed().as_nanos())),
            });
        });
    }

    /// Trigger an asynchronous `JsonIndex::save()` to the configured cache directory.
    pub fn trigger_save(&mut self) {
        if self.bg_op.is_some() || self.is_indexing() {
            return;
        }
        let Some(cache_dir) = self.config.cache_dir.clone() else {
            self.set_toast(
                "No cache directory configured (pass --cache DIR or set `cache` in obj.json)"
                    .into(),
            );
            return;
        };
        let mut index = JsonIndex::new();
        for slot in &self.slots {
            if let Some(col) = slot.collection.clone() {
                index.insert_collection(slot.spec.name.clone(), col);
            }
        }
        self.bg_op = Some("Saving index…".into());
        let tx = self.tx.clone();
        self.rt.spawn_blocking(move || {
            let started = Instant::now();
            let res = index.save(&cache_dir).map_err(|e| e.to_string()).map(|()| {
                let bytes = dir_size_bytes(&cache_dir);
                (bytes, started.elapsed().as_nanos())
            });
            let _ = tx.send(AppEvent::SaveDone { result: res });
        });
    }

    /// Trigger an asynchronous `compact()` across all collections.
    pub fn trigger_compact(&mut self) {
        if self.bg_op.is_some() || self.is_indexing() {
            return;
        }
        let cloned: Vec<(usize, FileCollection<JsonLoader>)> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.collection.clone().map(|c| (i, c)))
            .collect();
        if cloned.is_empty() {
            return;
        }
        self.bg_op = Some("Compacting…".into());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let started = Instant::now();
            let mut updates = Vec::with_capacity(cloned.len());
            for (idx, mut col) in cloned {
                match col.compact(CompactPolicy::default()).await {
                    Ok(summary) => updates.push((idx, col, summary)),
                    Err(err) => {
                        let _ = tx.send(AppEvent::CompactDone {
                            result: Err(err.to_string()),
                        });
                        return;
                    }
                }
            }
            let _ = tx.send(AppEvent::CompactDone {
                result: Ok((updates, started.elapsed().as_nanos())),
            });
        });
    }

    /// Trigger a full live index rebuild from scratch (auto-saving when an index dir is configured).
    pub fn trigger_rebuild(&mut self) {
        if self.bg_op.is_some() || self.is_indexing() {
            return;
        }
        self.cancel_active_query();
        self.build_epoch += 1;
        self.searching = false;
        self.loading_more = false;
        self.provisional = true;
        self.hits.clear();
        self.raw_hits.clear();
        self.raw_total = 0;
        self.parsed_cache.clear();
        self.total = 0;
        self.selected = 0;
        self.scroll = 0;
        self.last_provisional_query = None;
        self.auto_save_on_build = self.config.cache_dir.is_some();
        for slot in &mut self.slots {
            *slot = CollectionSlot::new(slot.spec.clone());
        }
        self.set_toast("Rebuilding index from scratch…".into());
        self.spawn_live_builds();
    }

    /// Execute one command chosen from the `Ctrl+K` Command Palette.
    pub fn execute_palette_action(&mut self, action: PaletteAction) {
        self.overlay = None;
        match action {
            PaletteAction::SwitchCollection => {
                self.collection_picker = match self.scope {
                    Scope::All => 0,
                    Scope::Single(i) => i + 1,
                };
                self.overlay = Some(Overlay::Collections);
            }
            PaletteAction::ToggleFilesView => self.toggle_files_view(),
            PaletteAction::ToggleCaseSensitivity => self.toggle_case_sensitivity(),
            PaletteAction::ToggleDeliveryMode => self.toggle_delivery(),
            PaletteAction::SortPicker => {
                self.sort_picker = 0;
                self.overlay = Some(Overlay::Sort);
            }
            PaletteAction::Diagnostics => {
                self.diag_scroll = 0;
                self.overlay = Some(Overlay::Diagnostics);
            }
            PaletteAction::TogglePreview => self.show_preview = !self.show_preview,
            PaletteAction::ToggleTheme => self.light_theme = !self.light_theme,
            PaletteAction::RefreshFromDisk => self.trigger_refresh(),
            PaletteAction::RebuildIndex => self.trigger_rebuild(),
            PaletteAction::ExportJson => self.open_export_modal(ExportScope::AllMatches),
            PaletteAction::SaveCache => self.trigger_save(),
            PaletteAction::CompactSegments => self.trigger_compact(),
            PaletteAction::Help => self.overlay = Some(Overlay::Help),
        }
    }

    pub fn toggle_files_view(&mut self) {
        self.view = if self.view == View::Files {
            View::Records
        } else {
            self.refresh_file_rows();
            View::Files
        };
    }

    pub fn toggle_case_sensitivity(&mut self) {
        self.case_sensitive = !self.case_sensitive;
        self.launch_query(false);
    }

    pub fn toggle_delivery(&mut self) {
        self.delivery = match self.delivery {
            FileDelivery::Record => FileDelivery::Bytes,
            FileDelivery::Bytes => FileDelivery::Locator,
            FileDelivery::Locator | FileDelivery::BytesAndRecord => FileDelivery::Record,
        };
        self.launch_query(false);
    }

    pub fn set_toast(&mut self, msg: String) {
        self.toast = Some((msg, Instant::now() + Duration::from_secs(6)));
    }
}

fn col_segments(col: &FileCollection<JsonLoader>) -> usize {
    col.indexes()
        .map(|info| info.covered_segments as usize)
        .max()
        .unwrap_or(0)
}

fn file_entry_to_row(col: &str, root: &std::path::Path, entry: FileEntry) -> FileListRow {
    let status = match entry.status {
        FileStatus::Parsing => FileRowStatus::Parsing,
        FileStatus::Indexed(n) => FileRowStatus::Indexed(n),
        FileStatus::Failed(f) => FileRowStatus::Failed(f.message.to_string()),
    };
    FileListRow {
        collection: col.to_owned(),
        handle: entry.handle,
        relative_path: relative_display(root, &entry.path),
        full_path: entry.path.to_path_buf(),
        version: entry.version,
        status,
    }
}

fn relative_display(root: &std::path::Path, path: &std::path::Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Format an `obj_core::Path` cleanly for display.
pub use crate::runner::format_field_path;

/// Format an `IndexTarget` for the Diagnostics & Indexes popover.
pub fn format_index_target(target: &IndexTarget) -> String {
    match target {
        IndexTarget::Field(path) => format!("field: {}", format_field_path(path)),
        IndexTarget::Fts(name) => format!("custom FTS: {name} (bigrams)"),
        IndexTarget::WholeRecord => "whole-record FTS (bigrams)".into(),
    }
}

/// Strip a trailing top-level `SORT BY ...` clause from a filter string (outside quotes).
pub fn strip_trailing_sort(input: &str) -> &str {
    let bytes = input.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && input[i..].len() >= 7 => {
                let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
                if prev_ok && input[i..i + 4].eq_ignore_ascii_case("SORT") {
                    let rest = &input[i + 4..];
                    let trimmed = rest.trim_start();
                    if rest.len() > trimmed.len()
                        && trimmed.len() >= 2
                        && trimmed[..2].eq_ignore_ascii_case("BY")
                        && trimmed[2..].starts_with(char::is_whitespace)
                    {
                        return input[..i].trim_end();
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    input.trim()
}

fn dir_size_bytes(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total += dir_size_bytes(&path);
        } else if let Ok(meta) = entry.metadata() {
            total += meta.len();
        }
    }
    total
}

fn hit_cache_key(hit: &OwnedHit) -> (String, String, u64) {
    (hit.collection.clone(), hit.id.clone(), hit.ordinal)
}

/// Read up to `max_bytes` from `path`, returning `Err` if the file exceeds `max_bytes`.
fn read_bounded_file(path: &std::path::Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    assert!(max_bytes > 0);
    assert!(max_bytes < u64::MAX);
    let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    let len = file.metadata().map_err(|err| err.to_string())?.len();
    if len > max_bytes {
        return Err(format!(
            "File too large for inline detail ({} > {} limit)",
            format_bytes(len),
            format_bytes(max_bytes)
        ));
    }
    let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|err| err.to_string())?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "File grew past {} detail limit while reading",
            format_bytes(max_bytes)
        ));
    }
    Ok(buf)
}

#[cfg(test)]
#[path = "app.test.rs"]
mod tests;
