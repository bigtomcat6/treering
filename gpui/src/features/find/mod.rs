//! Find toolbar: read-only search over loaded commits, parent/child jumps,
//! graph display choices and branch/remote/tag filters.
//!
//! Everything search-related lives in this directory. The only integration is
//! the toolbar registration line in `mounts.rs`; selection, graph requests and
//! row display and confirmed preferences all flow through the shared [`AppState`].

mod filter;
mod find;
mod settings;
mod toolbar_buttons;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    AnyElement, AnyView, App, Bounds, ClickEvent, ClipboardItem, Context, Div, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, IntoElement, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, Pixels, Render, SharedString, Subscription, UTF16Selection, Window, canvas,
    div, prelude::*, px, rgb,
};
use treering_core::types::RefType;

use crate::app_state::{AppState, GraphRequest};
use crate::data::RepoGraph;
use crate::jobs::{JobError, JobSlot};
use crate::widgets::{Checkbox, TextInput};
use treering_core::git::NativeRef;

use filter::{
    BranchFilter, FilterMode, branch_rows, clamp_page, matching_rows, page_count, page_slice,
    parse_glob,
};
use find::{FindDisplay, FindOptions, child_row, find_matches, parent_row};
use settings::{
    Confirmed, CoreSettings, date_display_label, is_reserved_find_letter, next_date_display,
    patch_rows, patch_search, patch_timeline,
};
use treering_core::types::{CommitOrder, GraphOrder, PreferencesPatch, TimestampSource};

const BAR_BG: u32 = 0x1e2126;
const FIELD_BG: u32 = 0x141619;
const CHIP_BG: u32 = 0x2a2f36;
const CHIP_ON: u32 = 0x2f6fed;
const TEXT: u32 = 0xe5e7eb;
const DIM: u32 = 0x9ca3af;
const MUTED: u32 = 0x6b7280;
const ERROR: u32 = 0xfca5a5;
const MENU_BG: u32 = 0x20242a;

/// One-line mount entry point. The real application reads and writes the
/// shared [`crate::session::CoreSession`] preferences handle; no find-specific
/// store is opened or migrated. Unit tests may still inject an isolated
/// [`CoreSettings`] for the legacy persistence coverage.
#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    let backend = None;
    cx.new(|cx| FindBar::new(state, backend, window, cx)).into()
}

pub(super) struct FindBar {
    app: Entity<AppState>,
    backend: Option<Result<CoreSettings, String>>,
    confirmed: Confirmed,
    settings_error: Option<String>,
    focus: FocusHandle,
    query: Vec<char>,
    /// Character range selected in the query, in UTF-8 char indices.
    selection: Range<usize>,
    selection_reversed: bool,
    /// IME composition range while a native input handler is marking text.
    marked: Option<Range<usize>>,
    last_bounds: Option<Bounds<Pixels>>,
    matches: Vec<usize>,
    index: Option<usize>,
    error: Option<String>,
    branch_filter: BranchFilter,
    /// Keep queued edits separate from the applied filter so ID rebinding cannot overwrite them.
    pending_branch_filter: Option<BranchFilter>,
    branch_menu_open: bool,
    branch_page: usize,
    branch_checkboxes: HashMap<Vec<u8>, Entity<Checkbox>>,
    branch_search: Entity<TextInput>,
    branch_search_observer: Option<Subscription>,
    glob_input: Entity<TextInput>,
    glob_error: Option<String>,
    last_refs: Vec<NativeRef>,
    last_graph_request: Option<GraphRequest>,
    last_ref_id_by_raw: HashMap<Vec<u8>, String>,
    can_parent: bool,
    can_child: bool,
    return_focus: Option<FocusHandle>,
    last_repo_epoch: u64,
    last_graph_revision: u64,
    last_display_epoch: u64,
    last_selection_epoch: u64,
    last_preferences_epoch: u64,
    last_snapshot: Option<Arc<RepoGraph>>,
    last_core_graph: Option<Arc<treering_core::types::GraphResult>>,
    search: JobSlot,
    search_generation: u64,
    searching: bool,
    _state_observer: Option<Subscription>,
    _preferences_observer: Option<Subscription>,
    _shortcut_observer: Option<Subscription>,
}

impl FindBar {
    pub(super) fn new(
        state: Entity<AppState>,
        backend: Option<Result<CoreSettings, String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (confirmed, settings_error) = match &backend {
            Some(Ok(backend)) => match backend.load() {
                Ok(confirmed) => (confirmed, None),
                Err(error) => (Confirmed::default(), Some(error)),
            },
            Some(Err(error)) => (Confirmed::default(), Some(error.clone())),
            None => (
                Confirmed::from_preferences(state.read_with(cx, |state, _| state.preferences())),
                None,
            ),
        };
        let focus = cx.focus_handle();
        let branch_search =
            cx.new(|cx| TextInput::with_selector("", "Search branches", "find-branch-search", cx));
        let glob_input =
            cx.new(|cx| TextInput::with_selector("", "release/*", "find-branch-glob-input", cx));
        let (repo_epoch, graph_revision, display_epoch, selection_epoch, snapshot) = state
            .read_with(cx, |state, _| {
                (
                    state.repo_epoch(),
                    state.graph_revision(),
                    state.display_epoch(),
                    state.selection_epoch(),
                    state.graph(),
                )
            });
        let preferences_epoch = state.read_with(cx, |state, _| state.preferences_epoch());
        let mut bar = Self {
            app: state.clone(),
            backend,
            confirmed,
            settings_error,
            focus: focus.clone(),
            query: Vec::new(),
            selection: 0..0,
            selection_reversed: false,
            marked: None,
            last_bounds: None,
            matches: Vec::new(),
            index: None,
            error: None,
            branch_filter: BranchFilter::default(),
            pending_branch_filter: None,
            branch_menu_open: false,
            branch_page: 0,
            branch_checkboxes: HashMap::new(),
            branch_search,
            branch_search_observer: None,
            glob_input,
            glob_error: None,
            last_refs: snapshot
                .as_ref()
                .map_or_else(Vec::new, |graph| graph.refs.clone()),
            last_graph_request: None,
            last_ref_id_by_raw: HashMap::new(),
            can_parent: false,
            can_child: false,
            return_focus: None,
            last_repo_epoch: repo_epoch,
            last_graph_revision: graph_revision,
            last_display_epoch: display_epoch,
            last_selection_epoch: selection_epoch,
            last_preferences_epoch: preferences_epoch,
            last_snapshot: snapshot.clone(),
            last_core_graph: None,
            search: JobSlot::default(),
            search_generation: 0,
            searching: false,
            _state_observer: None,
            _preferences_observer: None,
            _shortcut_observer: None,
        };
        bar.apply_confirmed(cx);
        bar._state_observer = Some(cx.observe(&state, |bar, _state, cx| bar.sync(cx)));
        let search_entity = bar.branch_search.clone();
        bar.branch_search_observer = Some(cx.observe(&search_entity, |bar, _, cx| {
            bar.branch_page = 0;
            cx.notify();
        }));
        // Preference changes arrive as a typed event from the shared session
        // owner. The mounted field re-adopts case/regex/shortcut and display
        // options without being recreated or stealing focus.
        bar._preferences_observer = Some(cx.subscribe(
            &state,
            |bar, _state, event: &crate::app_state::AppEvent, cx| {
                if matches!(event, crate::app_state::AppEvent::PreferencesChanged { .. }) {
                    bar.sync(cx);
                }
            },
        ));
        // The configured find shortcut focuses the query even when the graph
        // owns focus. The configured letter is read live from `bar.confirmed`
        // on every key event so that an external preference change re-adopts
        // the shortcut without remounting the field. Parent/child chords are
        // intercepted before the graph's plain arrow handler, so Cmd/Ctrl+Up/Down
        // can never degrade to a one-row move. The field itself leaves composition
        // and standard edits to its input handler.
        let weak = cx.weak_entity();
        let owner_window = window.window_handle();
        bar._shortcut_observer = Some(cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle() != owner_window
                || event.context_stack.iter().any(|context| {
                    // These contexts own the keyboard above the toolbar. The
                    // find shortcut must not yank focus out of a preferences
                    // modal or its restore confirmation.
                    context.contains("TextField")
                        || context.contains("ActionModal")
                        || context.contains("PreferencesModal")
                        || context.contains("ConfirmDialog")
                })
            {
                return;
            }
            let Some(bar) = weak.upgrade() else {
                return;
            };
            let handled = bar.update(app, |bar, cx| {
                if matches_find_shortcut(&event.keystroke, bar.confirmed.find_letter) {
                    if !bar.focus.is_focused(window) {
                        bar.return_focus = window.focused(cx);
                        window.focus(&bar.focus);
                    }
                    return true;
                }
                if bar.branch_menu_open
                    && event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.platform
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.function
                {
                    bar.branch_menu_open = false;
                    bar.restore_graph_focus(window);
                    cx.notify();
                    return true;
                }
                if bar.focus.is_focused(window)
                    || window.focused(cx).is_none()
                    || !event.context_stack.is_empty()
                {
                    return false;
                }
                let keystroke = &event.keystroke;
                let secondary = keystroke.modifiers.platform || keystroke.modifiers.control;
                if secondary
                    && !keystroke.modifiers.alt
                    && !keystroke.modifiers.function
                    && (keystroke.key == "up" || keystroke.key == "down")
                {
                    bar.jump(keystroke.key == "up", keystroke.modifiers.shift, cx);
                    return true;
                }
                false
            });
            if handled {
                app.stop_propagation();
            }
        }));
        bar.refresh_jumps(&snapshot, cx);
        bar.sync(cx);
        bar
    }

    fn restore_graph_focus(&mut self, window: &mut Window) {
        if let Some(focus) = self.return_focus.take() {
            window.focus(&focus);
        } else {
            window.blur();
        }
    }

    fn apply_confirmed(&mut self, cx: &mut Context<Self>) {
        // Read-affecting request options are maintained by `AppState` when a
        // preference patch is applied; find only owns the row display here.
        let display = self.confirmed.display();
        self.app.update(cx, |state, cx| {
            state.set_graph_display(display, cx);
        });
    }

    /// Re-adopt search preferences from AppState when they were adopted or
    /// changed externally. The mounted field keeps the current find letter,
    /// case/regex options and display formatter without being recreated.
    /// Only the live shared authority (`backend == None`) is adopted; an
    /// injected isolated store stays authoritative in tests.
    fn adopt_live_preferences(&mut self, cx: &mut Context<Self>) -> bool {
        if self.backend.is_some() {
            return false;
        }
        let epoch = self.app.read_with(cx, |state, _| state.preferences_epoch());
        if epoch == self.last_preferences_epoch {
            return false;
        }
        self.last_preferences_epoch = epoch;
        self.confirmed =
            Confirmed::from_preferences(self.app.read_with(cx, |state, _| state.preferences()));
        true
    }

    /// One retained observer. Only queued picker edits write a graph request.
    ///
    /// Publication uses the same graph revision as the invalidation that
    /// preceded it, so a revision-only check misses the loaded snapshot. The
    /// pointer identity of `Arc<RepoGraph>` is tracked independently: a query
    /// typed before Git finishes is rerun when the snapshot arrives, and a repo
    /// switch cannot leave the old ref catalog behind.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (
            repo_epoch,
            graph_revision,
            display_epoch,
            selection_epoch,
            graph_request,
            graph_query,
            session_backed,
            graph,
            core_graph,
        ) = self.app.read_with(cx, |state, _| {
            (
                state.repo_epoch(),
                state.graph_revision(),
                state.display_epoch(),
                state.selection_epoch(),
                state.graph_request().clone(),
                state.graph_query().clone(),
                state.repo_session().is_some(),
                state.graph(),
                state.core_graph(),
            )
        });
        let mut changed = false;
        let repo_changed = repo_epoch != self.last_repo_epoch;
        if repo_changed {
            self.last_repo_epoch = repo_epoch;
            self.branch_filter = BranchFilter::default();
            // A repo switch discards any queued edits from the previous
            // repository: their raw refs have no meaning here and must never
            // bind against the new catalog.
            self.pending_branch_filter = None;
            self.branch_menu_open = false;
            self.branch_page = 0;
            self.branch_checkboxes.clear();
            self.branch_search
                .update(cx, |search, cx| search.set_value("", cx));
            self.glob_input
                .update(cx, |glob, cx| glob.set_value("", cx));
            self.glob_error = None;
            self.query.clear();
            self.selection = 0..0;
            self.marked = None;
            self.last_refs.clear();
            self.last_ref_id_by_raw.clear();
            self.last_core_graph = None;
            self.last_graph_request = None;
            changed = true;
        }
        // Retained ref ids are the exact identity authority for the request.
        // Core projects `GraphResult.refs` from the same ordered native catalog
        // that produced the snapshot, so the zip is the retained binding. Keep
        // the last complete binding while a replacement page is loading, just
        // like `last_refs`; a repo switch already cleared it.
        let core_graph_changed = match (&self.last_core_graph, &core_graph) {
            (None, None) => false,
            (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
            (None, Some(_)) => true,
            (Some(_), None) => false,
        };
        if core_graph_changed {
            self.last_core_graph = core_graph.clone();
            if let Some(core) = &core_graph {
                self.last_ref_id_by_raw.clear();
                let native = self
                    .app
                    .read_with(cx, |state, _| state.native_refs().to_vec());
                for (reference, native) in core.refs.iter().zip(&native) {
                    self.last_ref_id_by_raw
                        .insert(native.raw_name.clone(), reference.ref_id.clone());
                }
            }
            changed = true;
        }
        if core_graph.is_none() {
            self.last_core_graph = None;
        }
        // The shared request is authoritative. A change made by another panel
        // (for example an action that selects a ref) is adopted here so the
        // toolbar always shows the live filter. Session-backed windows use the
        // v2 selection with retained ids; the path-only fallback exposes exact
        // raw branches through the legacy query.
        if session_backed {
            if self.last_graph_request.as_ref() != Some(&graph_request) {
                let mut adopted = BranchFilter::default();
                let resolved = adopted.adopt_selection(
                    &graph_request.selection,
                    &self
                        .last_ref_id_by_raw
                        .iter()
                        .map(|(raw, id)| (id.clone(), raw.clone()))
                        .collect(),
                );
                let same_criteria = resolved && self.branch_filter.same_criteria(&adopted);
                // Publishing a page rewrites scoped IDs but leaves the applied criteria intact.
                let rebound = core_graph_changed
                    && same_criteria
                    && self
                        .last_graph_request
                        .as_ref()
                        .is_some_and(|previous| previous.options == graph_request.options);
                if !rebound {
                    self.pending_branch_filter = None;
                    if resolved && !same_criteria {
                        self.branch_filter = adopted;
                        self.branch_page = 0;
                    }
                    changed = true;
                }
                if resolved {
                    self.last_graph_request = Some(graph_request);
                }
            }
        } else {
            let branches = graph_query.branches.clone();
            let exact: std::collections::BTreeSet<Vec<u8>> =
                branches.clone().unwrap_or_default().into_iter().collect();
            let adopted = if exact.is_empty() {
                let next = BranchFilter::default();
                if self.branch_filter != next {
                    self.branch_filter = next;
                    true
                } else {
                    false
                }
            } else {
                let next = BranchFilter {
                    mode: FilterMode::Branches,
                    exact_raw: exact,
                    ..Default::default()
                };
                if self.branch_filter != next {
                    self.branch_filter = next;
                    true
                } else {
                    false
                }
            };
            if adopted {
                self.branch_page = 0;
                changed = true;
            }
        }
        let previous_search = (
            self.confirmed.preferences.search.case_sensitive,
            self.confirmed.preferences.search.regex,
        );
        changed |= self.adopt_live_preferences(cx);
        let search_options_changed = previous_search
            != (
                self.confirmed.preferences.search.case_sensitive,
                self.confirmed.preferences.search.regex,
            );
        let revision_changed = graph_revision != self.last_graph_revision;
        if revision_changed {
            self.last_graph_revision = graph_revision;
            self.search.invalidate();
            self.searching = false;
            self.matches.clear();
            self.index = None;
            self.error = None;
            changed = true;
        }
        let snapshot_changed = match (&self.last_snapshot, &graph) {
            (None, None) => false,
            (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
            _ => true,
        };
        if snapshot_changed {
            self.last_snapshot = graph.clone();
            if let Some(graph) = &graph {
                self.last_refs = graph.refs.clone();
            }
            // An invalidation keeps the last complete catalog for the same
            // repository so the filter remains usable while the replacement
            // graph loads. A repo switch above already cleared it.
            changed = true;
        }
        let display_changed = display_epoch != self.last_display_epoch;
        if display_changed {
            self.last_display_epoch = display_epoch;
            changed = true;
        }
        if repo_changed
            || revision_changed
            || snapshot_changed
            || display_changed
            || search_options_changed
        {
            if let Some(graph) = &graph {
                self.recompute(
                    repo_changed || revision_changed || snapshot_changed || search_options_changed,
                    Some(graph),
                    cx,
                );
            } else {
                self.search.invalidate();
                self.searching = false;
                self.matches.clear();
                self.index = None;
                self.error = None;
            }
        }
        if selection_epoch != self.last_selection_epoch {
            self.last_selection_epoch = selection_epoch;
            self.refresh_jumps(&graph, cx);
            changed = true;
        }
        if snapshot_changed || repo_changed {
            self.refresh_jumps(&graph, cx);
        }
        // A selection made while a previous filter page was loading can now
        // bind its retained ids against the newly published catalog.
        if core_graph_changed && let Some(pending) = self.pending_branch_filter.take() {
            self.publish_filter(pending, cx);
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn recompute(
        &mut self,
        reset_index: bool,
        snapshot: Option<&Arc<RepoGraph>>,
        cx: &mut Context<Self>,
    ) {
        let query: String = self.query.iter().collect();
        if query.is_empty() {
            self.search.invalidate();
            self.searching = false;
            self.matches.clear();
            self.index = None;
            self.error = None;
            cx.notify();
            return;
        }
        let Some(graph) = snapshot.cloned() else {
            self.search.invalidate();
            self.searching = false;
            self.matches.clear();
            self.index = None;
            self.error = None;
            cx.notify();
            return;
        };
        let display = self.app.read_with(cx, |state, _| state.display());
        let options = FindOptions {
            case_sensitive: self.confirmed.preferences.search.case_sensitive,
            regex: self.confirmed.preferences.search.regex,
        };
        let find_display = FindDisplay {
            show_author: display.show_author,
            show_date: display.show_date,
            format_date: display.format_date,
        };
        let generation = self.search_generation.wrapping_add(1);
        self.search_generation = generation;
        self.searching = true;
        self.matches.clear();
        self.index = None;
        self.error = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        let (repo_epoch, graph_revision) = self
            .app
            .read_with(cx, |state, _| (state.repo_epoch(), state.graph_revision()));
        let worker_graph = graph.clone();
        cx.notify();
        self.search.start(
            &jobs,
            cx,
            move |cancel| {
                find_matches(&worker_graph.commits, &query, options, find_display, || {
                    cancel.is_cancelled()
                })
            },
            move |bar, result, cx| {
                let live = bar.search_generation == generation
                    && bar.app.read_with(cx, |state, _| {
                        state.repo_epoch() == repo_epoch
                            && state.graph_revision() == graph_revision
                            && state
                                .graph()
                                .is_some_and(|current| Arc::ptr_eq(&current, &graph))
                    });
                if !live {
                    return;
                }
                bar.searching = false;
                match result {
                    Ok(Some(found)) => {
                        bar.matches = found.matches;
                        bar.error = found.error;
                        if reset_index {
                            bar.index = if bar.error.is_none() && !bar.matches.is_empty() {
                                Some(0)
                            } else {
                                None
                            };
                        } else if bar.matches.is_empty() || bar.error.is_some() {
                            bar.index = None;
                        } else if let Some(index) = bar.index {
                            bar.index = Some(index.min(bar.matches.len() - 1));
                        }
                    }
                    Ok(None) => {}
                    Err(JobError::Spawn(error)) => {
                        bar.error = Some(format!("search worker could not start: {error}"));
                    }
                    Err(JobError::Disconnected) => {
                        bar.error = Some("search worker disconnected".to_string());
                    }
                    Err(JobError::Shutdown) => return,
                }
                cx.notify();
            },
        );
    }

    fn recompute_current(&mut self, reset_index: bool, cx: &mut Context<Self>) {
        let snapshot = self.app.read_with(cx, |state, _| state.graph());
        self.recompute(reset_index, snapshot.as_ref(), cx);
    }

    fn refresh_jumps(&mut self, snapshot: &Option<Arc<RepoGraph>>, cx: &mut Context<Self>) {
        let selected = self
            .app
            .read_with(cx, |state, _| state.selected_oid().map(str::to_string));
        let Some(graph) = snapshot else {
            self.can_parent = false;
            self.can_child = false;
            return;
        };
        let Some(row) = selected
            .as_deref()
            .and_then(|oid| graph.commits.iter().position(|commit| commit.hash == oid))
        else {
            self.can_parent = false;
            self.can_child = false;
            return;
        };
        self.can_parent = parent_row(&graph.commits, row, false).is_some();
        self.can_child = child_row(&graph.commits, row, false).is_some();
    }

    fn query_text(&self) -> String {
        self.query.iter().collect()
    }

    fn set_query(&mut self, text: String, cx: &mut Context<Self>) {
        self.query = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        self.selection = self.query.len()..self.query.len();
        self.marked = None;
        self.recompute_current(true, cx);
    }

    fn selection_range(&self) -> Range<usize> {
        self.selection.start.min(self.query.len())..self.selection.end.min(self.query.len())
    }

    fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        let characters: Vec<char> = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        if characters.is_empty() {
            return;
        }
        let range = self.selection_range();
        self.query.splice(range.clone(), characters.iter().copied());
        let caret = range.start + characters.len();
        self.selection = caret..caret;
        self.selection_reversed = false;
        self.marked = None;
        self.recompute_current(true, cx);
    }

    fn backspace(&mut self, cx: &mut Context<Self>) {
        let range = self.selection_range();
        if range.is_empty() && range.start == 0 {
            return;
        }
        let remove = if range.is_empty() {
            range.start - 1..range.start
        } else {
            range.clone()
        };
        self.query.drain(remove.clone());
        let caret = remove.start;
        self.selection = caret..caret;
        self.marked = None;
        self.recompute_current(true, cx);
    }

    fn delete_forward(&mut self, cx: &mut Context<Self>) {
        let range = self.selection_range();
        if range.is_empty() && range.start >= self.query.len() {
            return;
        }
        let remove = if range.is_empty() {
            range.start..range.start + 1
        } else {
            range.clone()
        };
        self.query.drain(remove.clone());
        self.selection = remove.start..remove.start;
        self.marked = None;
        self.recompute_current(true, cx);
    }

    fn collapse_to(&mut self, caret: usize, cx: &mut Context<Self>) {
        let caret = caret.min(self.query.len());
        self.selection = caret..caret;
        self.selection_reversed = false;
        self.marked = None;
        cx.notify();
    }

    fn char_index_from_utf16(&self, offset: usize) -> usize {
        let mut consumed = 0usize;
        for (index, character) in self.query.iter().enumerate() {
            if consumed >= offset {
                return index;
            }
            consumed += character.len_utf16();
        }
        self.query.len()
    }

    fn utf16_from_char(&self, index: usize) -> usize {
        self.query
            .iter()
            .take(index.min(self.query.len()))
            .map(|character| character.len_utf16())
            .sum()
    }

    fn utf16_range(&self, range: Range<usize>) -> Range<usize> {
        self.utf16_from_char(range.start)..self.utf16_from_char(range.end)
    }

    fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let characters: Vec<char> = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        let range = range.start.min(self.query.len())..range.end.min(self.query.len());
        self.query.splice(range.clone(), characters.iter().copied());
        let caret = range.start + characters.len();
        self.selection = caret..caret;
        self.selection_reversed = false;
        self.marked = None;
        self.recompute_current(true, cx);
    }

    fn next(&mut self, direction: i32, cx: &mut Context<Self>) {
        if self.error.is_some() || self.matches.is_empty() || direction == 0 {
            self.index = None;
            cx.notify();
            return;
        }
        let count = self.matches.len() as isize;
        let current = match self.index {
            Some(index) => index as isize,
            None if direction > 0 => -1,
            None => 0,
        };
        let next = (current + direction as isize).rem_euclid(count) as usize;
        self.index = Some(next);
        let row = self.matches[next];
        let revision = self.app.read_with(cx, |state, _| state.graph_revision());
        self.app.update(cx, |state, cx| {
            state.select_row(revision, row, cx);
        });
        cx.notify();
    }

    fn jump(&mut self, parent: bool, alternative: bool, cx: &mut Context<Self>) {
        let Some(graph) = self.app.read_with(cx, |state, _| state.graph()) else {
            return;
        };
        let selected = self
            .app
            .read_with(cx, |state, _| state.selected_oid().map(str::to_string));
        let Some(selected) = selected else {
            return;
        };
        let Some(row) = graph
            .commits
            .iter()
            .position(|commit| commit.hash == selected)
        else {
            return;
        };
        let target = if parent {
            parent_row(&graph.commits, row, alternative)
        } else {
            child_row(&graph.commits, row, alternative)
        };
        let Some(target) = target else {
            return;
        };
        let revision = self.app.read_with(cx, |state, _| state.graph_revision());
        self.app.update(cx, |state, cx| {
            state.select_row(revision, target, cx);
        });
    }

    fn toggle_case(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.search.case_sensitive;
        self.update_preferences(patch_search(Some(next), None), cx);
    }

    fn toggle_regex(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.search.regex;
        self.update_preferences(patch_search(None, Some(next)), cx);
    }

    fn persist(
        &mut self,
        save: impl FnOnce(&CoreSettings) -> Result<Confirmed, String>,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let backend = self.backend.as_ref()?;
        let result = backend.as_ref().map_err(String::clone).and_then(save);
        match result {
            Ok(confirmed) => {
                self.confirmed = confirmed;
                self.settings_error = None;
                Some(true)
            }
            Err(error) => {
                self.settings_error = Some(error);
                cx.notify();
                Some(false)
            }
        }
    }

    fn update_preferences(&mut self, patch: PreferencesPatch, cx: &mut Context<Self>) -> bool {
        if self.backend.is_some() {
            match self.persist(|backend| backend.update(patch.clone()), cx) {
                Some(true) => {}
                Some(false) => return false,
                None => self.confirmed.apply_patch(&patch),
            }
        } else {
            match self
                .app
                .update(cx, |state, cx| state.update_preferences(patch.clone(), cx))
            {
                Ok(()) => self.settings_error = None,
                Err(error) => {
                    self.settings_error = Some(error);
                    cx.notify();
                    return false;
                }
            }
        }
        self.sync(cx);
        self.apply_confirmed(cx);
        if self.backend.is_some() && patch.search.is_some() {
            self.recompute_current(true, cx);
        }
        cx.notify();
        true
    }

    /// The find chips must show the effective graph options, including the
    /// per-repository overrides restored for this binding.
    fn effective_options(&self, cx: &mut Context<Self>) -> treering_core::types::GraphOptions {
        self.app.read_with(cx, |state, _| state.effective_graph_options())
    }

    /// Session-backed option toggles write a repository-scoped override. A
    /// path-only fixture keeps the legacy global preference path.
    fn toggle_repo_option(
        &mut self,
        patch: treering_core::types::ViewStatePatch,
        legacy: PreferencesPatch,
        cx: &mut Context<Self>,
    ) {
        let session_backed = self.app.read_with(cx, |state, _| state.repo_session().is_some());
        if session_backed {
            self.app
                .update(cx, |state, cx| state.note_view_options(patch, cx));
            self.confirmed = Confirmed::from_preferences(
                self.app.read_with(cx, |state, _| state.preferences()),
            );
            self.sync(cx);
        } else {
            self.update_preferences(legacy, cx);
        }
    }

    fn cycle_date_format(&mut self, cx: &mut Context<Self>) {
        let next = next_date_display(self.confirmed.preferences.timeline.date_display);
        self.update_preferences(patch_timeline(None, None, Some(next)), cx);
    }

    fn toggle_author(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.rows.show_author;
        self.update_preferences(patch_rows(Some(next), None, None, None, None), cx);
    }

    fn toggle_date(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.rows.show_date;
        self.update_preferences(patch_rows(None, Some(next), None, None, None), cx);
    }

    fn cycle_order(&mut self, cx: &mut Context<Self>) {
        let effective = self.effective_options(cx);
        let next = match effective.order {
            GraphOrder::Date => treering_core::types::RepoCommitOrdering::AuthorDate,
            GraphOrder::AuthorDate => treering_core::types::RepoCommitOrdering::Topo,
            GraphOrder::Topo => treering_core::types::RepoCommitOrdering::Date,
        };
        self.toggle_repo_option(
            treering_core::types::ViewStatePatch {
                commit_ordering: Some(next),
                ..Default::default()
            },
            patch_timeline(Some(match next {
                treering_core::types::RepoCommitOrdering::AuthorDate => CommitOrder::AuthorDate,
                treering_core::types::RepoCommitOrdering::Topo => CommitOrder::Topo,
                _ => CommitOrder::Date,
            }), None, None),
            cx,
        );
    }

    fn toggle_first_parent(&mut self, cx: &mut Context<Self>) {
        let next = !self.effective_options(cx).first_parent;
        self.toggle_repo_option(
            treering_core::types::ViewStatePatch {
                only_follow_first_parent: Some(if next {
                    treering_core::types::Override::Enabled
                } else {
                    treering_core::types::Override::Disabled
                }),
                ..Default::default()
            },
            patch_rows(None, None, None, None, Some(next)),
            cx,
        );
    }

    fn toggle_date_type(&mut self, cx: &mut Context<Self>) {
        let next = match self.confirmed.preferences.timeline.timestamp_source {
            TimestampSource::Author => TimestampSource::Commit,
            TimestampSource::Commit => TimestampSource::Author,
        };
        self.update_preferences(patch_timeline(None, Some(next), None), cx);
    }

    fn toggle_remotes(&mut self, cx: &mut Context<Self>) {
        let next = !self.effective_options(cx).show_remote_branches;
        self.toggle_repo_option(
            treering_core::types::ViewStatePatch {
                show_remote_branches: Some(if next {
                    treering_core::types::Override::Enabled
                } else {
                    treering_core::types::Override::Disabled
                }),
                ..Default::default()
            },
            patch_rows(None, None, Some(next), None, None),
            cx,
        );
    }

    fn toggle_tags(&mut self, cx: &mut Context<Self>) {
        let next = !self.effective_options(cx).show_tags;
        self.toggle_repo_option(
            treering_core::types::ViewStatePatch {
                show_tags: Some(if next {
                    treering_core::types::Override::Enabled
                } else {
                    treering_core::types::Override::Disabled
                }),
                ..Default::default()
            },
            patch_rows(None, None, None, Some(next), None),
            cx,
        );
    }

    /// Publish the current filter as the shared v2 request. Exact refs require a
    /// retained core catalog; if the request is made while a previous page is
    /// still loading, it is queued until that page is published.
    fn publish_filter(&mut self, filter: BranchFilter, cx: &mut Context<Self>) -> bool {
        let needs_ids = !filter.exact_raw.is_empty();
        let (has_session, has_catalog) = self.app.read_with(cx, |state, _| {
            (state.repo_session().is_some(), state.core_graph().is_some())
        });
        if !has_session {
            // The path-only fallback has no session-backed core catalog or
            // ref ids. T5's exact-raw authority there is `set_graph_query`,
            // which resolves the raw names against the published snapshot;
            // it is never a short display label.
            return self.publish_raw_filter(filter, cx);
        }
        // `AppState::set_graph_request` rebinds ref ids against the current
        // published catalog. While a previous filter page is loading that
        // catalog is gone; queue the selection and apply it on publication
        // rather than downgrading to a short-label fallback.
        if needs_ids && !has_catalog {
            self.pending_branch_filter = Some(filter);
            cx.notify();
            return true;
        }
        let selection = match filter.selection(&self.last_ref_id_by_raw) {
            Ok(selection) => selection,
            Err(error) => {
                self.glob_error = Some(error);
                cx.notify();
                return false;
            }
        };
        let accepted = self.app.update(cx, |state, cx| {
            let mut request = state.graph_request().clone();
            request.selection = selection.clone();
            state.set_graph_request(request, cx);
            state.graph_request().clone()
        });
        if accepted.selection != selection {
            cx.notify();
            return false;
        }
        self.pending_branch_filter = None;
        let saved = saved_branch_filter(&filter);
        self.branch_filter = filter;
        self.last_graph_request = Some(accepted);
        self.app
            .update(cx, |state, cx| state.note_view_filter(saved, cx));
        cx.notify();
        true
    }

    /// Publish through the path-only fallback's exact raw-ref request. Globs
    /// are a session-only feature, so a glob in this mode is an explicit error
    /// instead of being silently dropped.
    fn publish_raw_filter(&mut self, filter: BranchFilter, cx: &mut Context<Self>) -> bool {
        if !filter.globs.is_empty() {
            self.glob_error =
                Some("Branch patterns require a repository opened with a session".to_string());
            cx.notify();
            return false;
        }
        let branches = match filter.mode {
            FilterMode::All => None,
            FilterMode::Head => {
                // The path-only query has no Head variant; selecting the
                // current HEAD raw ref is the exact equivalent.
                self.last_refs
                    .iter()
                    .find(|reference| reference.kind == RefType::Head)
                    .map(|reference| vec![reference.raw_name.clone()])
            }
            FilterMode::Branches => Some(filter.exact_raw.iter().cloned().collect::<Vec<_>>()),
        };
        let query = self.app.read_with(cx, |state, _| {
            let mut query = state.graph_query().clone();
            query.branches = branches;
            query
        });
        self.last_graph_request = None;
        let saved = saved_branch_filter(&filter);
        self.branch_filter = filter;
        self.app
            .update(cx, |state, cx| state.set_graph_query(query, cx));
        self.app
            .update(cx, |state, cx| state.note_view_filter(saved, cx));
        self.sync(cx);
        cx.notify();
        true
    }

    /// Toggle one exact branch. Selection updates are published together so a
    /// multi-select never reloads once per checkbox.
    fn toggle_branch(&mut self, raw: &[u8], cx: &mut Context<Self>) {
        let mut filter = self.visible_branch_filter().clone();
        if let Err(error) = filter.toggle_choice(raw, &self.last_ref_id_by_raw) {
            self.glob_error = Some(error);
            cx.notify();
            return;
        }
        self.glob_error = None;
        self.publish_filter(filter, cx);
    }

    fn set_filter_mode(&mut self, mode: FilterMode, cx: &mut Context<Self>) {
        let mut filter = self.visible_branch_filter().clone();
        filter.set_mode(mode);
        self.glob_error = None;
        self.publish_filter(filter, cx);
    }

    fn add_glob(&mut self, cx: &mut Context<Self>) {
        let input = self.glob_input.read_with(cx, |input, _| input.value());
        let glob = match parse_glob(&input) {
            Ok(glob) => glob,
            Err(error) => {
                self.glob_error = Some(error);
                cx.notify();
                return;
            }
        };
        let mut filter = self.visible_branch_filter().clone();
        if let Err(error) = filter.push_glob(glob) {
            self.glob_error = Some(error);
            cx.notify();
            return;
        }
        self.glob_input
            .update(cx, |input, cx| input.set_value("", cx));
        self.glob_error = None;
        self.publish_filter(filter, cx);
    }

    fn remove_glob(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut filter = self.visible_branch_filter().clone();
        filter.remove_glob(index);
        self.publish_filter(filter, cx);
    }

    /// Refresh now, then leave the graph revision to the published page.
    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.app.update(cx, |state, cx| state.refresh_now(cx));
        self.sync(cx);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = offset.min(self.query.len());
        if self.selection_reversed {
            self.selection.start = offset;
        } else {
            self.selection.end = offset;
        }
        if self.selection.end < self.selection.start {
            self.selection_reversed = !self.selection_reversed;
            self.selection = self.selection.end..self.selection.start;
        }
        cx.notify();
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selection = 0..self.query.len();
        self.selection_reversed = false;
        self.marked = None;
        cx.notify();
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let range = self.selection_range();
        if range.is_empty() {
            return;
        }
        let text: String = self.query[range].iter().collect();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn cut_selection(&mut self, cx: &mut Context<Self>) {
        let range = self.selection_range();
        if range.is_empty() {
            return;
        }
        let text: String = self.query[range.clone()].iter().collect();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.replace_range(range, "", cx);
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace(['\n', '\r'], " ");
            self.replace_range(self.selection_range(), &text, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A composing key belongs to the IME. Navigation and character input
        // below must not race the native composition handler.
        if self.marked.is_some() {
            return;
        }
        let keystroke = &event.keystroke;
        let secondary = keystroke.modifiers.platform || keystroke.modifiers.control;
        if secondary && !keystroke.modifiers.alt && !keystroke.modifiers.function {
            let handled = match keystroke.key.as_str() {
                "up" if keystroke.modifiers.platform => {
                    self.collapse_to(0, cx);
                    true
                }
                "down" if keystroke.modifiers.platform => {
                    self.collapse_to(self.query.len(), cx);
                    true
                }
                "a" => {
                    self.select_all(cx);
                    true
                }
                "c" => {
                    self.copy_selection(cx);
                    true
                }
                "v" => {
                    self.paste_clipboard(cx);
                    true
                }
                "x" => {
                    self.cut_selection(cx);
                    true
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
            }
            // Never turn a platform chord into inserted text, but leave
            // unhandled menu accelerators (quit, hide, close, …) alone.
            return;
        }
        if !secondary && !keystroke.modifiers.alt && !keystroke.modifiers.function {
            if keystroke.modifiers.shift {
                let cursor = if self.selection_reversed {
                    self.selection.start
                } else {
                    self.selection.end
                };
                match keystroke.key.as_str() {
                    "left" => {
                        self.select_to(cursor.saturating_sub(1), cx);
                        cx.stop_propagation();
                        return;
                    }
                    "right" => {
                        self.select_to(cursor + 1, cx);
                        cx.stop_propagation();
                        return;
                    }
                    "home" => {
                        self.select_to(0, cx);
                        cx.stop_propagation();
                        return;
                    }
                    "end" => {
                        self.select_to(self.query.len(), cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => {}
                }
            }
            if keystroke.modifiers.control {
                return;
            }
        } else {
            return;
        }
        match keystroke.key.as_str() {
            "escape" => {
                if self.branch_menu_open {
                    self.branch_menu_open = false;
                } else {
                    self.set_query(String::new(), cx);
                }
                self.restore_graph_focus(window);
                cx.stop_propagation();
            }
            "enter" => {
                let direction = if keystroke.modifiers.shift { -1 } else { 1 };
                self.next(direction, cx);
                cx.stop_propagation();
            }
            "backspace" => {
                self.backspace(cx);
                cx.stop_propagation();
            }
            "delete" => {
                self.delete_forward(cx);
                cx.stop_propagation();
            }
            "left" => {
                let caret = if self.selection.is_empty() {
                    self.selection.start.saturating_sub(1)
                } else {
                    self.selection.start
                };
                self.collapse_to(caret, cx);
                cx.stop_propagation();
            }
            "right" => {
                let caret = if self.selection.is_empty() {
                    self.selection.end + 1
                } else {
                    self.selection.end
                };
                self.collapse_to(caret, cx);
                cx.stop_propagation();
            }
            "home" => {
                self.collapse_to(0, cx);
                cx.stop_propagation();
            }
            "end" => {
                self.collapse_to(self.query.len(), cx);
                cx.stop_propagation();
            }
            _ => {
                if let Some(text) = &keystroke.key_char {
                    let before = self.query.len();
                    self.insert(text, cx);
                    if self.query.len() != before {
                        cx.stop_propagation();
                    }
                }
            }
        }
    }

    fn branch_summary(&self) -> String {
        self.visible_branch_filter().summary()
    }

    fn visible_branch_filter(&self) -> &BranchFilter {
        self.pending_branch_filter
            .as_ref()
            .unwrap_or(&self.branch_filter)
    }

    fn branch_rows(&self, cx: &mut Context<Self>) -> Vec<filter::BranchRow> {
        // The picker lists exactly the branches the graph shows roots for: the
        // repository's restored `showRemoteBranches` override wins over the
        // global default until the toolbar toggles it.
        let show_remote_branches = self
            .app
            .read_with(cx, |state, _| state.effective_graph_options().show_remote_branches);
        branch_rows(
            &self.last_refs,
            show_remote_branches,
            &self.last_ref_id_by_raw,
        )
    }

    fn branch_page_count(&self, options: usize) -> usize {
        page_count(options)
    }

    fn render_branch_menu(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let search = self.branch_search.read_with(cx, |input, _| input.value());
        let branch_rows = self.branch_rows(cx);
        let rows = matching_rows(&branch_rows, &search);
        let pages = page_count(rows.len());
        let page = clamp_page(self.branch_page, rows.len());

        let mut menu = div()
            .id("find-branch-menu")
            .w_full()
            .h_full()
            .px_2()
            .gap_2()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .bg(rgb(MENU_BG))
            .text_xs()
            .text_color(rgb(TEXT))
            .on_key_down(|event, window, cx| {
                let key = &event.keystroke;
                if key.key == "tab"
                    && !key.modifiers.control
                    && !key.modifiers.platform
                    && !key.modifiers.alt
                    && !key.modifiers.function
                {
                    if key.modifiers.shift {
                        window.focus_prev();
                    } else {
                        window.focus_next();
                    }
                    cx.stop_propagation();
                }
            })
            .child(
                div()
                    .w(px(180.0))
                    .h(px(26.0))
                    .flex_shrink_0()
                    .child(self.branch_search.clone()),
            )
            .child(
                chip(
                    "All branches".to_string(),
                    self.visible_branch_filter().is_all(),
                    true,
                    "find-branch-option-all".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_filter_mode(FilterMode::All, cx);
                    this.branch_menu_open = false;
                    cx.notify();
                })),
            )
            .child(
                chip(
                    "Current branch (HEAD)".to_string(),
                    self.visible_branch_filter().is_head(),
                    true,
                    "find-branch-option-head".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_filter_mode(FilterMode::Head, cx);
                    this.branch_menu_open = false;
                    cx.notify();
                })),
            )
            .child(
                div()
                    .w(px(220.0))
                    .flex_shrink_0()
                    .child(self.glob_input.clone()),
            )
            .child(
                chip(
                    "Add pattern".to_string(),
                    false,
                    true,
                    "find-branch-glob-add".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.add_glob(cx);
                })),
            )
            .child(
                chip(
                    "Done".to_string(),
                    false,
                    true,
                    "find-branch-done".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.branch_menu_open = false;
                    cx.notify();
                })),
            );
        for (index, glob) in self.visible_branch_filter().globs.iter().enumerate() {
            let label = format!("{} ×", glob.as_str());
            menu = menu.child(
                chip(label, true, true, format!("find-branch-glob-{index}")).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.remove_glob(index, cx);
                    },
                )),
            );
        }
        if let Some(error) = &self.glob_error {
            menu = menu.child(
                div()
                    .debug_selector(|| "find-branch-glob-error".to_string())
                    .text_color(rgb(ERROR))
                    .child(SharedString::from(error.clone())),
            );
        }
        if pages > 1 {
            menu = menu.child(
                chip(
                    "‹".to_string(),
                    false,
                    page > 0,
                    "find-branch-page-prev".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.branch_page = this.branch_page.saturating_sub(1);
                    cx.notify();
                })),
            );
            menu = menu.child(
                div()
                    .debug_selector(|| "find-branch-page".to_string())
                    .mr_1()
                    .text_color(rgb(DIM))
                    .child(SharedString::from(format!("{}/{}", page + 1, pages))),
            );
            menu = menu.child(
                chip(
                    "›".to_string(),
                    false,
                    page + 1 < pages,
                    "find-branch-page-next".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.branch_page = (this.branch_page + 1).min(
                        this.branch_page_count(
                            matching_rows(
                                &this.branch_rows(cx),
                                &this.branch_search.read_with(cx, |input, _| input.value()),
                            )
                            .len(),
                        ) - 1,
                    );
                    cx.notify();
                })),
            );
        }
        if rows.is_empty() {
            menu = menu.child(
                div()
                    .debug_selector(|| "find-branch-empty".to_string())
                    .text_color(rgb(DIM))
                    .child(SharedString::from(if search.trim().is_empty() {
                        "No local or visible remote branches".to_string()
                    } else {
                        "No branches match this search".to_string()
                    })),
            );
        }
        let visible = page_slice(&rows, page);
        self.branch_checkboxes
            .retain(|raw, _| visible.iter().any(|row| &row.raw_name == raw));
        for row in visible {
            let active = self
                .visible_branch_filter()
                .is_checked(&row.raw_name, &self.last_ref_id_by_raw);
            let raw = row.raw_name.clone();
            let checkbox = self
                .branch_checkboxes
                .entry(raw.clone())
                .or_insert_with(|| {
                    cx.new(|cx| Checkbox::new(row.selector(), row.label.clone(), cx))
                });
            let owner = cx.weak_entity();
            checkbox.update(cx, |checkbox, cx| {
                if checkbox.checked() != active {
                    // Synchronize from the model without treating a repaint as a user edit.
                    checkbox.set_on_change(|_, _| {});
                    checkbox.set_checked(active, cx);
                }
                checkbox.set_on_change(move |_, cx| {
                    if let Some(owner) = owner.upgrade() {
                        owner.update(cx, |bar, cx| bar.toggle_branch(&raw, cx));
                    }
                });
            });
            menu = menu.child(
                div()
                    .flex_shrink_0()
                    .max_w(px(300.0))
                    .overflow_hidden()
                    .child(checkbox.clone()),
            );
        }
        menu.into_any_element()
    }
}

fn matches_find_shortcut(keystroke: &Keystroke, letter: Option<char>) -> bool {
    let Some(letter) = letter else {
        return false;
    };
    if keystroke.modifiers.alt
        || keystroke.modifiers.function
        || !(keystroke.modifiers.platform || keystroke.modifiers.control)
        || is_reserved_find_letter(letter)
    {
        return false;
    }
    let mut characters = keystroke.key.chars();
    let Some(key) = characters.next() else {
        return false;
    };
    characters.next().is_none() && key.to_ascii_uppercase() == letter
}

fn chip(label: String, active: bool, enabled: bool, selector: String) -> gpui::Stateful<Div> {
    let background = if !enabled {
        0x23272c
    } else if active {
        CHIP_ON
    } else {
        CHIP_BG
    };
    let foreground = if enabled { TEXT } else { MUTED };
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector.clone())
        .h(px(24.0))
        .px_2()
        .mr_1()
        .flex()
        .items_center()
        .rounded_sm()
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .text_xs()
        .child(SharedString::from(label))
}

fn saved_branch_filter(filter: &BranchFilter) -> treering_core::types::SavedBranchFilter {
    let refs: Vec<Vec<u8>> = filter.exact_raw.iter().cloned().collect();
    let globs: Vec<String> = filter.globs.iter().map(|glob| glob.wire().to_owned()).collect();
    // Ambiguous display names are never persisted as ref identities. If a
    // Branches request carried only names, the honest stored fallback is All.
    let mode = match filter.mode {
        filter::FilterMode::All => treering_core::types::SavedFilterMode::All,
        filter::FilterMode::Head => treering_core::types::SavedFilterMode::Head,
        filter::FilterMode::Branches if refs.is_empty() && globs.is_empty() => {
            treering_core::types::SavedFilterMode::All
        }
        filter::FilterMode::Branches => treering_core::types::SavedFilterMode::Branches,
    };
    treering_core::types::SavedBranchFilter { mode, refs, globs }
}

fn graph_order_label(order: GraphOrder) -> &'static str {
    match order {
        GraphOrder::Date => "Date",
        GraphOrder::AuthorDate => "Auth",
        GraphOrder::Topo => "Topo",
    }
}

fn date_type_label(confirmed: &Confirmed) -> &'static str {
    match confirmed.preferences.timeline.timestamp_source {
        TimestampSource::Author => "A-Date",
        TimestampSource::Commit => "C-Date",
    }
}

impl EntityInputHandler for FindBar {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.char_index_from_utf16(range_utf16.start)
            ..self.char_index_from_utf16(range_utf16.end);
        adjusted_range.replace(self.utf16_range(range.clone()));
        Some(self.query[range].iter().collect())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.utf16_range(self.selection_range()),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked
            .as_ref()
            .map(|range| self.utf16_range(range.clone()))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|range| {
                self.char_index_from_utf16(range.start)..self.char_index_from_utf16(range.end)
            })
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection_range());
        self.replace_range(range, text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|range| {
                self.char_index_from_utf16(range.start)..self.char_index_from_utf16(range.end)
            })
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection_range());
        self.replace_range(range.clone(), new_text, cx);
        let inserted = new_text
            .chars()
            .filter(|character| !character.is_control())
            .count();
        self.marked = if inserted == 0 {
            None
        } else {
            Some(range.start..range.start + inserted)
        };
        let caret = range.start + inserted;
        self.selection = caret..caret;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(self.last_bounds.unwrap_or(element_bounds))
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for FindBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.branch_menu_open {
            self.render_branch_menu(cx).into_any_element()
        } else {
            self.render_normal(window, cx)
        }
    }
}

impl FindBar {
    fn render_normal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let focused = self.focus.is_focused(window);
        let query = self.query_text();
        let total = self.matches.len();
        let current = self.index.map(|index| index + 1).unwrap_or(0);
        let status_selector = if self.error.is_some() {
            "find-status-error".to_string()
        } else if self.searching {
            "find-status-searching".to_string()
        } else {
            format!("find-status-{current}-of-{total}")
        };
        let case_selector = if self.confirmed.preferences.search.case_sensitive {
            "find-case-on"
        } else {
            "find-case-off"
        };
        let regex_selector = if self.confirmed.preferences.search.regex {
            "find-regex-on"
        } else {
            "find-regex-off"
        };
        let author_selector = if self.confirmed.preferences.rows.show_author {
            "find-author-on"
        } else {
            "find-author-off"
        };
        let date_selector = if self.confirmed.preferences.rows.show_date {
            "find-date-on"
        } else {
            "find-date-off"
        };
        let options = self.effective_options(cx);
        let remote_selector = if options.show_remote_branches {
            "find-remotes-on"
        } else {
            "find-remotes-off"
        };
        let tags_selector = if options.show_tags {
            "find-tags-on"
        } else {
            "find-tags-off"
        };
        let first_parent_selector = if options.first_parent {
            "find-first-parent-on"
        } else {
            "find-first-parent-off"
        };
        let branch_selector = if self.visible_branch_filter().is_all() {
            "find-branch-active-all".to_string()
        } else if self.visible_branch_filter().is_head() {
            "find-branch-active-head".to_string()
        } else {
            "find-branch-active-selection".to_string()
        };
        let parent_selector = if self.can_parent {
            "find-parent-enabled"
        } else {
            "find-parent-disabled"
        };
        let child_selector = if self.can_child {
            "find-child-enabled"
        } else {
            "find-child-disabled"
        };
        let branch_summary = self.branch_summary();
        let date_format_label =
            date_display_label(self.confirmed.preferences.timeline.date_display);
        let date_format_selector = format!("find-date-format-{}", date_format_label);
        let order = graph_order_label(self.effective_options(cx).order);
        let date_type = date_type_label(&self.confirmed);
        let mut root = div()
            .id("find-toolbar")
            .relative()
            .w_full()
            .h_full()
            .px_2()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .bg(rgb(BAR_BG))
            .text_xs()
            .text_color(rgb(TEXT));

        let query_debug = "find-query".to_string();
        let caret = self.selection.end.min(self.query.len());
        let displayed = if query.is_empty() {
            "Find loaded commits".to_string()
        } else if focused {
            let mut text = String::with_capacity(query.len() + 1);
            for (index, character) in self.query.iter().enumerate() {
                if index == caret {
                    text.push('|');
                }
                text.push(*character);
            }
            if caret == self.query.len() {
                text.push('|');
            }
            text
        } else {
            query.clone()
        };
        let input_entity = cx.entity();
        let input_focus = self.focus.clone();
        let handler_entity = input_entity.clone();
        let input_handler = canvas(
            |bounds, _, _| bounds,
            move |bounds, _, window, cx| {
                let _ = input_entity.update(cx, |bar, _| bar.last_bounds = Some(bounds));
                window.handle_input(
                    &input_focus,
                    ElementInputHandler::new(bounds, handler_entity.clone()),
                    cx,
                );
            },
        )
        .absolute()
        .left_0()
        .top_0()
        .w_full()
        .h_full();
        root = root.child(
            div()
                .id("find-query")
                .debug_selector(move || query_debug.clone())
                .track_focus(&self.focus)
                .key_context("TextField")
                .on_key_down(cx.listener(FindBar::on_key_down))
                .relative()
                .w(px(230.0))
                .h(px(24.0))
                .flex_shrink_0()
                .mr_1()
                .px_2()
                .flex()
                .items_center()
                .rounded_sm()
                .bg(rgb(FIELD_BG))
                .border_1()
                .border_color(if focused { rgb(CHIP_ON) } else { rgb(0x3a4048) })
                .text_color(if query.is_empty() {
                    rgb(MUTED)
                } else {
                    rgb(TEXT)
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this: &mut FindBar, _: &MouseDownEvent, window, cx| {
                        if !this.focus.is_focused(window) {
                            this.return_focus = window.focused(cx);
                            window.focus(&this.focus);
                        }
                    }),
                )
                .child(input_handler)
                .child(SharedString::from(displayed)),
        );
        let status_display = if self.error.is_some() {
            "!".to_string()
        } else if self.searching {
            "…".to_string()
        } else {
            format!("{current} / {total}")
        };
        root = root.child(
            div()
                .id("find-status")
                .debug_selector(move || status_selector.clone())
                .w(px(52.0))
                .flex_shrink_0()
                .text_color(if self.error.is_some() {
                    rgb(ERROR)
                } else {
                    rgb(DIM)
                })
                .child(SharedString::from(status_display)),
        );

        root = root
            .child(
                chip("↑".to_string(), false, total > 0, "find-prev".to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.next(-1, cx))),
            )
            .child(
                chip("↓".to_string(), false, total > 0, "find-next".to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.next(1, cx))),
            )
            .child(
                chip(
                    "Aa".to_string(),
                    self.confirmed.preferences.search.case_sensitive,
                    true,
                    case_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_case(cx))),
            )
            .child(
                chip(
                    ".*".to_string(),
                    self.confirmed.preferences.search.regex,
                    true,
                    regex_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_regex(cx))),
            )
            .child(
                chip(
                    date_format_label.to_string(),
                    false,
                    true,
                    date_format_selector,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_date_format(cx))),
            )
            .child(
                chip(
                    "Au".to_string(),
                    self.confirmed.preferences.rows.show_author,
                    true,
                    author_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_author(cx))),
            )
            .child(
                chip(
                    "Da".to_string(),
                    self.confirmed.preferences.rows.show_date,
                    true,
                    date_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_date(cx))),
            )
            .child(
                chip(order.to_string(), false, true, "find-order".to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_order(cx))),
            )
            .child(
                chip(
                    "1st".to_string(),
                    self.effective_options(cx).first_parent,
                    true,
                    first_parent_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_first_parent(cx))),
            )
            .child(
                chip(
                    date_type.to_string(),
                    false,
                    true,
                    "find-date-type".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_date_type(cx))),
            )
            .child(
                chip(
                    "Remote hist".to_string(),
                    self.effective_options(cx).show_remote_branches,
                    true,
                    remote_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_remotes(cx))),
            )
            .child(
                chip(
                    "Tag hist".to_string(),
                    self.effective_options(cx).show_tags,
                    true,
                    tags_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_tags(cx))),
            )
            .child(
                div()
                    .debug_selector(|| "find-branch-toggle".to_string())
                    .child(
                        chip(
                            format!("Branch: {branch_summary}"),
                            !self.visible_branch_filter().is_all(),
                            true,
                            branch_selector,
                        )
                        .max_w(px(220.0))
                        .truncate()
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.branch_menu_open = !this.branch_menu_open;
                                if this.branch_menu_open {
                                    this.branch_page = 0;
                                }
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                chip(
                    "Refresh".to_string(),
                    false,
                    true,
                    "find-refresh".to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_now(cx))),
            );
        // Every extension item only emits its typed panel request through the
        // shared state; the one mounted overlay owns the panel.
        for item in toolbar_buttons::items(self.app.clone()) {
            root = root.child(item);
        }
        root = root
            .child(
                chip(
                    "Parent".to_string(),
                    false,
                    self.can_parent,
                    parent_selector.to_string(),
                )
                .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                    this.jump(true, event.modifiers().shift, cx)
                })),
            )
            .child(
                chip(
                    "Child".to_string(),
                    false,
                    self.can_child,
                    child_selector.to_string(),
                )
                .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                    this.jump(false, event.modifiers().shift, cx)
                })),
            );

        if self.error.is_some() {
            let error = self.error.clone().unwrap_or_default();
            root = root.child(
                div()
                    .id("find-error")
                    .debug_selector(|| "find-error".to_string())
                    .max_w(px(180.0))
                    .truncate()
                    .text_color(rgb(ERROR))
                    .child(SharedString::from(error)),
            );
        }
        if self.settings_error.is_some() {
            let label = if self.backend.as_ref().is_some_and(Result::is_err) {
                "read-only"
            } else {
                "settings!"
            };
            root = root.child(
                div()
                    .id("find-settings-error")
                    .debug_selector(|| "find-settings-error".to_string())
                    .ml_1()
                    .text_color(rgb(ERROR))
                    .child(SharedString::from(label)),
            );
        }
        root.into_any_element()
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::app_state::GraphSelectionRequest;
    use crate::data::{CommitRow, GraphLayout, RefKind, RefLabel};
    use crate::jobs::Jobs;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, point, px};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const FIRST: &str = "1111111111111111111111111111111111111111";
    const SECOND: &str = "2222222222222222222222222222222222222222";
    const THIRD: &str = "3333333333333333333333333333333333333333";
    const FOURTH: &str = "4444444444444444444444444444444444444444";

    fn native(raw: &[u8], name: &str, kind: RefType, oid: &str) -> NativeRef {
        NativeRef {
            raw_name: raw.to_vec(),
            name: name.to_string(),
            kind,
            object_oid: oid.to_string(),
            commit_oid: Some(oid.to_string()),
            symbolic_target: None,
            annotated: false,
        }
    }

    fn fixture_graph() -> RepoGraph {
        let layout = GraphLayout::from_commits(
            [
                (FIRST.to_string(), vec![SECOND.to_string()]),
                (SECOND.to_string(), vec![THIRD.to_string()]),
                (THIRD.to_string(), vec![FOURTH.to_string()]),
                (FOURTH.to_string(), Vec::new()),
            ],
            false,
        )
        .unwrap();
        RepoGraph {
            repo_label: "fixture".to_string(),
            path: "fixture".to_string(),
            head: Some(FIRST.to_string()),
            commits: vec![
                CommitRow {
                    hash: FIRST.to_string(),
                    parents: vec![SECOND.to_string()],
                    subject: "fixture first".to_string(),
                    author: "Contributor".to_string(),
                    date: 1_700_000_000,
                    refs: vec![RefLabel {
                        name: "main".to_string(),
                        kind: RefKind::Branch,
                        raw_name: Some(b"refs/heads/main".to_vec()),
                    }],
                },
                CommitRow {
                    hash: SECOND.to_string(),
                    parents: vec![THIRD.to_string()],
                    subject: "fixture second".to_string(),
                    author: "Contributor".to_string(),
                    date: 1_700_000_060,
                    refs: Vec::new(),
                },
                CommitRow {
                    hash: THIRD.to_string(),
                    parents: vec![FOURTH.to_string()],
                    subject: "other third".to_string(),
                    author: "Contributor".to_string(),
                    date: 1_700_000_120,
                    refs: Vec::new(),
                },
                CommitRow {
                    hash: FOURTH.to_string(),
                    parents: Vec::new(),
                    subject: "last fourth".to_string(),
                    author: "Contributor".to_string(),
                    date: 1_700_000_180,
                    refs: Vec::new(),
                },
            ],
            layout,
            more_commits_available: false,
            refs: vec![
                native(b"refs/heads/main", "main", RefType::Head, FIRST),
                native(b"refs/tags/v1", "v1", RefType::Tag, FIRST),
            ],
        }
    }

    fn find_for_graph<'a>(
        cx: &'a mut TestAppContext,
        graph: Option<RepoGraph>,
    ) -> (Entity<AppState>, Entity<FindBar>, &'a mut VisualTestContext) {
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        if let Some(graph) = graph {
            let revision = state.read_with(cx, |state, _| state.graph_revision());
            state.update(cx, |state, cx| {
                state.publish_graph(revision, Arc::new(graph), cx)
            });
        }
        let (find, cx) =
            cx.add_window_view(|window, cx| FindBar::new(state.clone(), None, window, cx));
        (state, find, cx)
    }

    /// One published session-style page carrying retained core ref ids. The
    /// production `set_graph_request` path requires the captured catalog; a
    /// bare `publish_graph` fixture has none.
    fn core_result(graph: &RepoGraph) -> treering_core::types::GraphResult {
        use treering_core::types::{
            EffectiveSelection, GraphRef, HeadKind, HeadState, HistoryState,
        };
        treering_core::types::GraphResult {
            query_id: "graph_fixture".to_string(),
            head: HeadState {
                kind: HeadKind::Attached,
                oid: graph.head.clone(),
                branch_name: Some("main".to_string()),
            },
            refs: graph
                .refs
                .iter()
                .enumerate()
                .map(|(index, reference)| GraphRef {
                    ref_id: format!("ref_{index}"),
                    name: reference.name.clone(),
                    r#type: reference.kind,
                    commit_oid: reference.commit_oid.clone(),
                    object_oid: reference.object_oid.clone(),
                    symbolic_target: None,
                    annotated: false,
                    remote: None,
                })
                .collect(),
            branch_options: Vec::new(),
            remotes: Vec::new(),
            selection: EffectiveSelection::All,
            commits: Vec::new(),
            uncommitted: None,
            requested_count: graph.commits.len(),
            more_commits_available: false,
            limit_reached: false,
            warnings: Vec::new(),
            state: HistoryState::Ready,
        }
    }

    /// Publish a graph together with its captured core result and exact native
    /// refs, exactly as `publish_session_graph` does in production.
    fn publish_session_fixture(
        state: &Entity<AppState>,
        graph: RepoGraph,
        cx: &mut VisualTestContext,
    ) {
        let result = Arc::new(core_result(&graph));
        let native = graph.refs.clone();
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        state.update(cx, |state, cx| {
            let loaded = crate::data::LoadedGraph {
                view: graph,
                result,
                native_refs: native,
            };
            assert!(state.publish_session_graph(revision, loaded, cx));
        });
        cx.run_until_parked();
    }

    fn find_for_session_graph<'a>(
        cx: &'a mut TestAppContext,
        graph: RepoGraph,
    ) -> (Entity<AppState>, Entity<FindBar>, &'a mut VisualTestContext) {
        let (state, find, cx) = find_for_graph(cx, None);
        // A session-backed window is what enables retained ref ids.
        state.update(cx, |state, cx| {
            state.open_session_repo("fixture".into(), "repo_fixture".into(), None, cx);
        });
        publish_session_fixture(&state, graph, cx);
        (state, find, cx)
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        cx.simulate_click(
            point(bounds.origin.x + px(4.0), bounds.origin.y + px(10.0)),
            Modifiers::none(),
        );
        cx.run_until_parked();
    }

    fn set_branch_search(find: &Entity<FindBar>, cx: &mut VisualTestContext, text: &str) {
        find.update(cx, |bar, cx| {
            bar.branch_search
                .update(cx, |input, cx| input.set_value(text, cx));
        });
        cx.run_until_parked();
    }

    fn settle(find: &Entity<FindBar>, cx: &mut VisualTestContext) {
        for _ in 0..4_000 {
            cx.run_until_parked();
            if !find.read_with(cx, |bar, _| bar.searching) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
            cx.executor().advance_clock(Duration::from_millis(20));
        }
        panic!("find search did not settle");
    }

    #[gpui::test]
    fn shortcuts_only_change_selection_in_their_own_window(cx: &mut TestAppContext) {
        let (first, _, _) = find_for_graph(cx, Some(fixture_graph()));
        let (second, find, window) = find_for_graph(cx, Some(fixture_graph()));
        let selected = |state: &Entity<AppState>, window: &VisualTestContext| {
            state.read_with(window, |state, _| state.selected_oid().unwrap().to_owned())
        };
        window.simulate_keystrokes("secondary-up");
        assert_eq!(selected(&first, window), FIRST);
        assert_eq!(selected(&second, window), FIRST, "no focused key owner");

        let unmarked = window.update(|window, cx| {
            let focus = cx.focus_handle();
            window.focus(&focus);
            focus
        });
        window.simulate_keystrokes("secondary-up");
        assert_eq!(selected(&first, window), FIRST);
        assert_eq!(selected(&second, window), SECOND);

        window.simulate_keystrokes("secondary-f");
        assert!(window.update(|window, cx| find.read(cx).focus.is_focused(window)));
        window.simulate_input("fixture");
        settle(&find, window);
        assert!(window.debug_bounds("find-status-1-of-2").is_some());
        window.simulate_keystrokes("escape");
        assert!(window.update(|window, _| unmarked.is_focused(window)));
    }

    struct KeyOwnerFixture {
        find: Entity<FindBar>,
        focus: FocusHandle,
        context: &'static str,
        received: Vec<String>,
    }

    impl Render for KeyOwnerFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().child(self.find.clone()).child(
                div()
                    .track_focus(&self.focus)
                    .key_context(self.context)
                    .on_key_down(cx.listener(|owner, event: &KeyDownEvent, _, _| {
                        owner.received.push(event.keystroke.key.clone());
                    })),
            )
        }
    }

    #[gpui::test]
    fn modal_and_text_field_own_their_find_arrow_and_escape_chords(cx: &mut TestAppContext) {
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        state.update(cx, |s, cx| {
            s.publish_graph(s.graph_revision(), Arc::new(fixture_graph()), cx)
        });
        let (root, window) = cx.add_window_view(|window, cx| {
            let find = cx.new(|cx| FindBar::new(state.clone(), None, window, cx));
            let focus = cx.focus_handle();
            window.focus(&focus);
            KeyOwnerFixture {
                find,
                focus,
                context: "ActionModal",
                received: Vec::new(),
            }
        });
        click(window, "find-branch-toggle");
        for context in ["ActionModal", "TextField"] {
            root.update(window, |root, cx| {
                root.context = context;
                root.received.clear();
                cx.notify();
            });
            window.run_until_parked();
            window.simulate_keystrokes("escape secondary-up secondary-down secondary-f");
            root.read_with(window, |root, cx| {
                assert_eq!(root.received, ["escape", "up", "down", "f"], "{context}");
                assert!(root.find.read(cx).branch_menu_open);
            });
            assert!(window.update(|window, cx| root.read(cx).focus.is_focused(window)));
            assert_eq!(
                state.read_with(window, |s, _| s.selected_oid().unwrap().to_owned()),
                FIRST
            );
        }
    }

    #[gpui::test]
    fn toolbar_searches_cycles_and_reports_invalid_regex(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));

        // The configured find shortcut focuses the query; typed characters stay
        // in the toolbar and do not move graph selection.
        cx.simulate_keystrokes("secondary-f");
        cx.simulate_input("fixture");
        settle(&find, cx);
        assert!(
            cx.debug_bounds("find-status-1-of-2").is_some(),
            "the query must match the two fixture subjects"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string()),
            "typing must not move graph selection"
        );

        cx.simulate_keystrokes("enter");
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string())
        );
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string())
        );

        // No match: the status is 0 / 0 and nothing moves.
        find.update(cx, |bar, cx| bar.set_query("zzz".to_string(), cx));
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-0-of-0").is_some());
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string())
        );

        // Invalid regex is an inline error and never navigates.
        find.update(cx, |bar, cx| bar.set_query(String::new(), cx));
        click(cx, "find-regex-off");
        assert!(cx.debug_bounds("find-regex-on").is_some());
        find.update(cx, |bar, cx| bar.set_query("(".to_string(), cx));
        settle(&find, cx);
        assert!(cx.debug_bounds("find-error").is_some());
        assert!(cx.debug_bounds("find-status-error").is_some());
        find.update(cx, |bar, cx| bar.next(1, cx));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string())
        );
    }

    #[gpui::test]
    fn parent_child_buttons_reach_loaded_commits(cx: &mut TestAppContext) {
        let (state, _find, cx) = find_for_graph(cx, Some(fixture_graph()));
        assert!(cx.debug_bounds("find-parent-enabled").is_some());
        click(cx, "find-parent-enabled");
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string())
        );
        assert!(cx.debug_bounds("find-child-enabled").is_some());
        click(cx, "find-child-enabled");
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string())
        );
    }

    #[gpui::test]
    fn display_changes_keep_the_selected_oid_and_do_not_reload_graph(cx: &mut TestAppContext) {
        let (state, _find, cx) = find_for_graph(cx, Some(fixture_graph()));
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        assert!(state.update(cx, |state, cx| state.select_row(revision, 1, cx)));
        cx.run_until_parked();

        click(cx, "find-author-on");
        assert!(!state.read_with(cx, |state, _| state.display().show_author));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string())
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision,
            "display changes must not request a core reload"
        );

        assert_eq!(
            state.read_with(cx, |state, _| (state.display().format_date)(1_700_000_000)),
            "2023-11-14",
            "the visible date defaults to the UTC calendar day"
        );
        click(cx, "find-date-format-Day");
        assert!(cx.debug_bounds("find-date-format-Time").is_some());
        assert_eq!(
            state.read_with(cx, |state, _| (state.display().format_date)(1_700_000_000)),
            "2023-11-14 22:13",
            "the full timestamp remains selectable"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string())
        );
    }

    #[gpui::test]
    fn branch_menu_lists_local_and_visible_remote_refs_and_stays_open(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_session_graph(cx, fixture_graph());
        click(cx, "find-branch-toggle");
        assert!(cx.debug_bounds("find-branch-option-all").is_some());
        assert!(cx.debug_bounds("find-branch-option-head").is_some());
        assert!(
            cx.debug_bounds("find-branch-option-refs/heads/main")
                .is_some(),
            "local branches are listed with checkboxes"
        );
        assert!(
            cx.debug_bounds("find-branch-option-refs/tags/v1").is_none(),
            "tags are not branch rows"
        );
        click(cx, "find-branch-option-refs/heads/main");
        assert!(
            find.read_with(cx, |bar, _| bar.branch_menu_open),
            "multi-select keeps the menu open for another checkbox"
        );
        assert!(
            cx.debug_bounds("find-branch-option-head").is_some(),
            "the multi-select list remains available"
        );
        click(cx, "find-branch-done");
        assert!(
            cx.debug_bounds("find-branch-toggle").is_some(),
            "Done returns to the normal toolbar"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_request().selection.clone()),
            GraphSelectionRequest::Branches {
                ref_ids: vec!["ref_0".to_string()],
                names: Vec::new(),
                globs: Vec::new(),
            },
            "the request carries the exact retained ref id"
        );
    }

    #[gpui::test]
    fn large_branch_catalog_is_paged_and_every_visible_ref_is_reachable(cx: &mut TestAppContext) {
        let mut graph = fixture_graph();
        let mut refs = Vec::new();
        for index in 0..5_000 {
            let raw = format!("refs/heads/branch-{index:04}");
            refs.push(native(
                raw.as_bytes(),
                &format!("branch-{index:04}"),
                RefType::Head,
                FIRST,
            ));
        }
        let remote = native(
            b"refs/remotes/origin/main",
            "origin/main",
            RefType::Remote,
            SECOND,
        );
        refs.push(remote.clone());
        graph.refs = refs;
        let (state, find, cx) = find_for_session_graph(cx, graph);

        click(cx, "find-branch-toggle");
        assert!(
            cx.debug_bounds("find-branch-page").is_some(),
            "a 5000-branch catalog must page instead of painting every row"
        );
        assert!(cx.debug_bounds("find-branch-page-next").is_some());
        assert!(
            cx.debug_bounds("find-branch-option-refs/heads/branch-0000")
                .is_some()
        );
        assert!(
            cx.debug_bounds("find-branch-option-refs/remotes/origin/main")
                .is_none(),
            "the first page must be bounded"
        );

        // Search reaches a branch without walking all 5000 pages.
        set_branch_search(&find, cx, "branch-4999");
        assert!(
            cx.debug_bounds("find-branch-option-refs/heads/branch-4999")
                .is_some(),
            "the search box narrows the paged list"
        );
        click(cx, "find-branch-option-refs/heads/branch-4999");
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_request().selection.clone()),
            GraphSelectionRequest::Branches {
                ref_ids: vec!["ref_4999".to_string()],
                names: Vec::new(),
                globs: Vec::new(),
            }
        );

        // Clearing the search restores paging; the trailing remote is on the
        // last page and remains reachable.
        set_branch_search(&find, cx, "");
        for _ in 0..500 {
            if cx
                .debug_bounds("find-branch-option-refs/remotes/origin/main")
                .is_some()
            {
                break;
            }
            click(cx, "find-branch-page-next");
        }
        assert!(
            cx.debug_bounds("find-branch-option-refs/remotes/origin/main")
                .is_some(),
            "the visible remote branch must be reachable by paging"
        );
    }

    #[gpui::test]
    fn tag_history_toggle_does_not_disturb_a_branch_selection(cx: &mut TestAppContext) {
        let (state, _find, cx) = find_for_session_graph(cx, fixture_graph());
        // Select a local branch via the multi-select menu.
        click(cx, "find-branch-toggle");
        click(cx, "find-branch-option-refs/heads/main");
        click(cx, "find-branch-done");
        let before = state.read_with(cx, |state, _| state.graph_request().selection.clone());
        let view_epoch = state.read_with(cx, |state, _| state.view_epoch());
        // Toggle tag history off; the exact branch selection must stay intact.
        click(cx, "find-tags-on");
        cx.run_until_parked();
        let after = state.read_with(cx, |state, _| state.graph_request().selection.clone());
        assert_eq!(
            after, before,
            "toggling tag history must not disturb the branch filter"
        );
        // This fixture has no mounted GraphView, so no first-read restore is
        // adopted for the fake repository binding. The observable contract
        // here is that the session-backed click records a repository view edit
        // instead of rewriting the global default. The mounted restore case in
        // `gpui/tests/view_state.rs` proves the edited option reaches the graph
        // request once the restore is adopted.
        state.read_with(cx, |state, _| {
            assert!(
                state.view_epoch() > view_epoch,
                "tag history is recorded in the repository view"
            );
            assert!(
                state.preferences().rows.show_tags,
                "the session-backed toggle must not rewrite the global default"
            );
        });
    }

    #[gpui::test]
    fn native_input_replacement_updates_the_search(cx: &mut TestAppContext) {
        let (_state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        cx.update(|window, cx| {
            find.update(cx, |bar, cx| {
                bar.replace_text_in_range(None, "fixture", window, cx);
            });
        });
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-1-of-2").is_some());
    }

    #[gpui::test]
    fn standard_selection_and_ime_do_not_get_lost(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        click(cx, "find-query");
        cx.simulate_input("fixture");
        settle(&find, cx);
        cx.simulate_keystrokes("secondary-a");
        assert_eq!(
            find.read_with(cx, |bar, _| bar.selection.clone()),
            0..7,
            "Cmd/Ctrl+A selects the query instead of being swallowed"
        );
        cx.simulate_input("other");
        settle(&find, cx);
        assert_eq!(
            find.read_with(cx, |bar, _| bar.query_text()),
            "other".to_string()
        );

        find.update(cx, |bar, cx| bar.set_query("fixture".to_string(), cx));
        settle(&find, cx);
        cx.update(|window, cx| {
            find.update(cx, |bar, cx| {
                bar.replace_and_mark_text_in_range(None, "x", None, window, cx);
            });
        });
        assert!(find.read_with(cx, |bar, _| bar.marked.is_some()));
        cx.simulate_keystrokes("enter");
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(FIRST.to_string()),
            "Enter during IME composition must not navigate"
        );
    }

    #[gpui::test]
    fn publication_after_typing_updates_matches_and_ref_catalog(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_graph(cx, None);
        find.update(cx, |bar, cx| bar.set_query("fixture".to_string(), cx));
        assert!(
            cx.debug_bounds("find-status-0-of-0").is_some(),
            "no snapshot is loaded yet"
        );
        assert!(find.read_with(cx, |bar, _| bar.last_refs.is_empty()));

        let revision = state.read_with(cx, |state, _| state.graph_revision());
        state.update(cx, |state, cx| {
            state.publish_graph(revision, Arc::new(fixture_graph()), cx)
        });
        settle(&find, cx);
        assert!(
            cx.debug_bounds("find-status-1-of-2").is_some(),
            "publication must rerun the query even though the request revision did not change"
        );
        assert_eq!(
            find.read_with(cx, |bar, _| bar.last_refs.len()),
            2,
            "the published ref catalog must arrive with the snapshot"
        );
    }

    #[gpui::test]
    fn repo_switch_replaces_the_published_ref_catalog(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        assert_eq!(find.read_with(cx, |bar, _| bar.last_refs.len()), 2);

        let mut other = fixture_graph();
        other.repo_label = "other".to_string();
        other.path = "other".to_string();
        other.refs = vec![native(b"refs/heads/other", "other", RefType::Head, SECOND)];
        state.update(cx, |state, cx| state.open_repo("other".into(), cx));
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        state.update(cx, |state, cx| {
            state.publish_graph(revision, Arc::new(other), cx)
        });
        cx.run_until_parked();
        let refs = find.read_with(cx, |bar, _| {
            bar.last_refs
                .iter()
                .map(|reference| reference.raw_name.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(refs, vec![b"refs/heads/other".to_vec()]);
        assert!(
            cx.debug_bounds("find-branch-active-all").is_some(),
            "a stale branch filter must be cleared on repo switch"
        );
    }

    #[gpui::test]
    fn one_hundred_thousand_edits_do_not_scan_on_the_ui_thread(cx: &mut TestAppContext) {
        let mut commits = Vec::with_capacity(100_000);
        for index in 0..100_000 {
            commits.push(CommitRow {
                hash: format!("{index:040x}"),
                parents: if index + 1 < 100_000 {
                    vec![format!("{:040x}", index + 1)]
                } else {
                    Vec::new()
                },
                subject: format!("fixture commit {index:05}"),
                author: "Fixture".to_string(),
                date: 1_700_000_000 + index as i64,
                refs: Vec::new(),
            });
        }
        // This fixture exercises find, not painting. As with the old empty
        // layout fixture, the graph view tolerates absent geometry row data.
        let layout = GraphLayout::default();
        let graph = RepoGraph {
            repo_label: "big".to_string(),
            path: "big".to_string(),
            head: commits.first().map(|commit| commit.hash.clone()),
            commits,
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        };
        let (_state, find, cx) = find_for_graph(cx, Some(graph));

        let started = Instant::now();
        find.update(cx, |bar, cx| bar.set_query("99999".to_string(), cx));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "editing returned to the UI thread after {:?}",
            started.elapsed()
        );
        assert!(
            find.read_with(cx, |bar, _| bar.searching),
            "the 100k scan must be a background job, not a synchronous edit"
        );
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-1-of-1").is_some());
    }

    #[gpui::test]
    fn clearing_query_cancels_the_running_worker_between_rows(cx: &mut TestAppContext) {
        use std::sync::{Mutex, mpsc};
        type Gate = (mpsc::Sender<()>, mpsc::Receiver<()>);
        static FIRST_ROW: Mutex<Option<Gate>> = Mutex::new(None);
        static ROWS: AtomicUsize = AtomicUsize::new(0);
        fn counted_date(_: i64) -> String {
            ROWS.fetch_add(1, Ordering::Relaxed);
            let gate = FIRST_ROW.lock().unwrap().take();
            if let Some((entered, resume)) = gate {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            String::new()
        }

        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let (entered, scanning) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        *FIRST_ROW.lock().unwrap() = Some((entered, wait));
        state.update(cx, |state, cx| {
            state.set_graph_display(
                crate::app_state::GraphDisplay {
                    format_date: counted_date,
                    ..state.display()
                },
                cx,
            );
        });
        find.update(cx, |bar, cx| bar.set_query("unmatched".to_string(), cx));
        scanning.recv_timeout(Duration::from_secs(5)).unwrap();
        find.update(cx, |bar, cx| bar.set_query(String::new(), cx));
        resume.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !jobs.is_finished() {
            assert!(Instant::now() < deadline, "superseded worker did not exit");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(ROWS.load(Ordering::Relaxed), 1);
        assert!(cx.debug_bounds("find-status-0-of-0").is_some());
    }

    #[gpui::test]
    fn repo_switch_clears_a_branch_selection_on_repo_switch(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_session_graph(cx, fixture_graph());
        find.update(cx, |find, cx| {
            let mut filter = BranchFilter::default();
            filter
                .toggle_raw(b"refs/heads/main")
                .expect("select one branch");
            find.publish_filter(filter, cx);
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_request().selection.clone()),
            GraphSelectionRequest::Branches {
                ref_ids: vec!["ref_0".to_string()],
                names: Vec::new(),
                globs: Vec::new(),
            },
            "session-backed exact selection is applied immediately"
        );

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_request().selection.clone()),
            GraphSelectionRequest::All,
            "a branch raw name from the old repository must not filter the new one"
        );
        assert_eq!(
            find.read_with(cx, |find, _| find.branch_filter.clone()),
            BranchFilter::default(),
            "the toolbar must show All after a repository switch"
        );
    }

    #[gpui::test]
    fn mounted_find_adopts_external_preferences_and_shortcut_without_recreation(
        cx: &mut TestAppContext,
    ) {
        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        let revision = state.read_with(cx, |state, _| state.graph_revision());

        find.update(cx, |bar, cx| bar.set_query("FIXTURE.*".into(), cx));
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-0-of-0").is_some());

        // Both changes come from another panel, without editing the query.
        state.update(cx, |state, cx| {
            state
                .update_preferences(patch_search(None, Some(true)), cx)
                .expect("apply live preferences");
        });
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-1-of-2").is_some());
        state.update(cx, |state, cx| {
            state
                .update_preferences(patch_search(Some(true), None), cx)
                .expect("apply live preferences");
        });
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-0-of-0").is_some());

        find.read_with(cx, |bar, _| {
            assert!(bar.confirmed.preferences.search.case_sensitive);
            assert!(bar.confirmed.preferences.search.regex);
            assert_eq!(
                bar.last_preferences_epoch, 2,
                "the mounted field adopted the new epoch"
            );
        });

        // Adoption did not request a graph reload; display-only preferences update
        // the row formatting without invalidating the snapshot.
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision,
            "search preferences do not invalidate the graph"
        );

        // Dispatching now uses the live shortcut letter. Switch it to G.
        state.update(cx, |state, cx| {
            state
                .update_preferences(
                    treering_core::types::PreferencesPatch {
                        search: Some(treering_core::types::SearchPatch {
                            find_shortcut: Some("G".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    cx,
                )
                .expect("apply find shortcut");
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("secondary-g");
        assert!(cx.update(|window, cx| find.read(cx).focus.is_focused(window)));
        assert!(
            cx.debug_bounds("find-query").is_some(),
            "the toolbar must remain mounted and visible"
        );
        assert!(find.read_with(cx, |bar, _| bar.confirmed.find_letter == Some('G')));
    }

    #[gpui::test]
    fn confirmed_find_options_persist_through_core_with_isolated_storage(cx: &mut TestAppContext) {
        let dir = TempDir::new();
        let backend = CoreSettings::open(dir.0.clone()).expect("open isolated settings");
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        let (find, window) =
            cx.add_window_view(|window, cx| FindBar::new(state, Some(Ok(backend)), window, cx));
        find.update(window, |find, cx| find.toggle_case(cx));
        find.update(window, |find, cx| find.toggle_regex(cx));
        let saved =
            fs::read_to_string(dir.0.join("preferences-v1.json")).expect("read saved find options");
        assert!(saved.contains("\"caseSensitive\":true"));
        assert!(saved.contains("\"regex\":true"));
    }

    #[gpui::test]
    fn a_contending_instance_searches_and_refuses_to_claim_a_save(cx: &mut TestAppContext) {
        let dir = TempDir::new();
        let owner = CoreSettings::open(dir.0.clone()).expect("open owner");
        owner.update(patch_search(Some(true), None)).unwrap();
        let contender = CoreSettings::open(dir.0.clone());
        assert!(contender.is_err());
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        state.update(cx, |state, cx| {
            state.publish_graph(revision, Arc::new(fixture_graph()), cx)
        });
        let (find, cx) = cx
            .add_window_view(|window, cx| FindBar::new(state.clone(), Some(contender), window, cx));
        assert!(cx.debug_bounds("find-settings-error").is_some());
        assert!(!find.read_with(cx, |bar, _| bar.confirmed.preferences.search.case_sensitive));
        find.update(cx, |bar, cx| bar.set_query("fixture".to_string(), cx));
        settle(&find, cx);
        assert!(cx.debug_bounds("find-status-1-of-2").is_some());
        click(cx, "find-regex-off");
        assert!(
            !find.read_with(cx, |bar, _| bar.confirmed.preferences.search.regex),
            "a refused save must leave the live confirmed option untouched"
        );
        let loaded = owner.load().expect("owner still reads");
        assert!(!loaded.preferences.search.regex);
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "treering-find-ui-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
