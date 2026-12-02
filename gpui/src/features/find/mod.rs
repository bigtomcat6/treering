//! Find toolbar: read-only search over loaded commits, parent/child jumps,
//! graph display choices and branch/remote/tag filters.
//!
//! Everything search-related lives in this directory. The only integration is
//! the toolbar registration line in `mounts.rs`; selection, graph requests and
//! row display all flow through the shared [`AppState`]. Confirmed options are
//! persisted through find's own core settings service under
//! `io.github.bigtomcat6.treering-find`, never the application or sidebar store.

mod find;
mod settings;

use std::ops::Range;
use std::sync::Arc;

use treering_core::types::RefType;
use gpui::{
    AnyElement, AnyView, App, Bounds, ClipboardItem, ClickEvent, Context, Div,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, IntoElement, KeyDownEvent,
    Keystroke, MouseButton, MouseDownEvent, Pixels, Render, SharedString, Subscription,
    UTF16Selection, Window, canvas, div, prelude::*, px, rgb,
};

use crate::app_state::AppState;
use crate::data::RepoGraph;
use crate::jobs::{JobError, JobSlot};
use treering_core::git::NativeRef;

use find::{FindDisplay, FindOptions, child_row, find_matches, parent_row};
use settings::{
    Confirmed, CoreSettings, date_display_label, next_date_display, patch_rows, patch_search,
    patch_timeline, is_reserved_find_letter,
};
use treering_core::types::{CommitOrder, PreferencesPatch, TimestampSource};

const BAR_BG: u32 = 0x1e2126;
const FIELD_BG: u32 = 0x141619;
const CHIP_BG: u32 = 0x2a2f36;
const CHIP_ON: u32 = 0x2f6fed;
const TEXT: u32 = 0xe5e7eb;
const DIM: u32 = 0x9ca3af;
const MUTED: u32 = 0x6b7280;
const ERROR: u32 = 0xfca5a5;
const MENU_BG: u32 = 0x20242a;
const BRANCH_PAGE_SIZE: usize = 12;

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
    branch_filter: Option<Vec<u8>>,
    branch_menu_open: bool,
    branch_page: usize,
    last_refs: Vec<NativeRef>,
    can_parent: bool,
    can_child: bool,
    return_focus: Option<FocusHandle>,
    last_repo_epoch: u64,
    last_graph_revision: u64,
    last_display_epoch: u64,
    last_selection_epoch: u64,
    last_snapshot: Option<Arc<RepoGraph>>,
    search: JobSlot,
    search_generation: u64,
    searching: bool,
    _state_observer: Option<Subscription>,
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
        let find_letter = confirmed.find_letter;
        let focus = cx.focus_handle();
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
            branch_filter: None,
            branch_menu_open: false,
            branch_page: 0,
            last_refs: snapshot
                .as_ref()
                .map_or_else(Vec::new, |graph| graph.refs.clone()),
            can_parent: false,
            can_child: false,
            return_focus: None,
            last_repo_epoch: repo_epoch,
            last_graph_revision: graph_revision,
            last_display_epoch: display_epoch,
            last_selection_epoch: selection_epoch,
            last_snapshot: snapshot.clone(),
            search: JobSlot::default(),
            search_generation: 0,
            searching: false,
            _state_observer: None,
            _shortcut_observer: None,
        };
        bar.apply_confirmed(cx);
        bar._state_observer = Some(cx.observe(&state, |bar, _state, cx| bar.sync(cx)));
        // The configured find shortcut focuses the query even when the graph
        // owns focus. Parent/child chords are intercepted before the graph's
        // plain arrow handler, so Cmd/Ctrl+Up/Down can never degrade to a
        // one-row move. The field itself leaves composition and standard edits
        // to its input handler.
        let weak = cx.weak_entity();
        let owner_window = window.window_handle();
        bar._shortcut_observer = Some(cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle() != owner_window
                || event.context_stack.iter().any(|context| {
                    context.contains("TextField") || context.contains("ActionModal")
                })
            {
                return;
            }
            let Some(bar) = weak.upgrade() else {
                return;
            };
            let handled = bar
                .update(app, |bar, cx| {
                    if matches_find_shortcut(&event.keystroke, find_letter) {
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
                    let secondary =
                        keystroke.modifiers.platform || keystroke.modifiers.control;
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
        let display = self.confirmed.display();
        self.app.update(cx, |state, cx| {
            state.set_graph_display(display, cx);
        });
        let query = self
            .app
            .read_with(cx, |state, _| {
                let mut query = state.graph_query().clone();
                query.branches = self.branch_filter.as_ref().map(|raw| vec![raw.clone()]);
                query
            });
        let changed = self
            .app
            .read_with(cx, |state, _| state.graph_query() != &query);
        if changed {
            self.app.update(cx, |state, cx| {
                state.set_graph_query(query, cx);
            });
        }
    }

    /// One retained observer. It never writes selection back into shared state.
    ///
    /// Publication uses the same graph revision as the invalidation that
    /// preceded it, so a revision-only check misses the loaded snapshot. The
    /// pointer identity of `Arc<RepoGraph>` is tracked independently: a query
    /// typed before Git finishes is rerun when the snapshot arrives, and a repo
    /// switch cannot leave the old ref catalog behind.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (repo_epoch, graph_revision, display_epoch, selection_epoch, snapshot) =
            self.app.read_with(cx, |state, _| {
                (
                    state.repo_epoch(),
                    state.graph_revision(),
                    state.display_epoch(),
                    state.selection_epoch(),
                    state.graph(),
                )
            });
        let mut changed = false;
        let repo_changed = repo_epoch != self.last_repo_epoch;
        if repo_changed {
            self.last_repo_epoch = repo_epoch;
            self.branch_filter = None;
            self.branch_menu_open = false;
            self.branch_page = 0;
            self.query.clear();
            self.selection = 0..0;
            self.marked = None;
            self.last_refs.clear();
            let query = self.app.read_with(cx, |state, _| state.graph_query().clone());
            let query_changed = self
                .app
                .read_with(cx, |state, _| state.graph_query() != &query);
            if query_changed {
                self.app.update(cx, |state, cx| {
                    state.set_graph_query(query, cx);
                });
            }
            changed = true;
        }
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
        let snapshot_changed = match (&self.last_snapshot, &snapshot) {
            (None, None) => false,
            (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
            _ => true,
        };
        if snapshot_changed {
            self.last_snapshot = snapshot.clone();
            if let Some(graph) = &snapshot {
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
        if repo_changed || revision_changed || snapshot_changed || display_changed {
            if let Some(graph) = &snapshot {
                self.recompute(
                    repo_changed || revision_changed || snapshot_changed,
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
            self.refresh_jumps(&snapshot, cx);
            changed = true;
        }
        if snapshot_changed || repo_changed {
            self.refresh_jumps(&snapshot, cx);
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
        let (repo_epoch, graph_revision) = self.app.read_with(cx, |state, _| {
            (state.repo_epoch(), state.graph_revision())
        });
        let worker_graph = graph.clone();
        cx.notify();
        self.search.start(
            &jobs,
            cx,
            move |cancel| {
                find_matches(
                    &worker_graph.commits,
                    &query,
                    options,
                    find_display,
                    || cancel.is_cancelled(),
                )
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
            match self.app.update(cx, |state, cx| {
                state.update_preferences(patch.clone(), cx)
            }) {
                Ok(()) => {
                    self.confirmed = Confirmed::from_preferences(
                        self.app.read_with(cx, |state, _| state.preferences()),
                    );
                    self.settings_error = None;
                }
                Err(error) => {
                    self.settings_error = Some(error);
                    cx.notify();
                    return false;
                }
            }
        }
        self.confirmed = Confirmed::from_preferences(
            self.app.read_with(cx, |state, _| state.preferences()),
        );
        self.apply_confirmed(cx);
        self.sync(cx);
        cx.notify();
        true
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
        let next = match self.confirmed.preferences.timeline.commit_order {
            CommitOrder::Date => CommitOrder::AuthorDate,
            CommitOrder::AuthorDate => CommitOrder::Topo,
            CommitOrder::Topo => CommitOrder::Date,
        };
        self.update_preferences(patch_timeline(Some(next), None, None), cx);
    }

    fn toggle_first_parent(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.rows.first_parent_only;
        self.update_preferences(patch_rows(None, None, None, None, Some(next)), cx);
    }

    fn toggle_date_type(&mut self, cx: &mut Context<Self>) {
        let next = match self.confirmed.preferences.timeline.timestamp_source {
            TimestampSource::Author => TimestampSource::Commit,
            TimestampSource::Commit => TimestampSource::Author,
        };
        self.update_preferences(patch_timeline(None, Some(next), None), cx);
    }

    fn hide_filtered_kind(&mut self, kind: RefType) {
        let Some(raw) = &self.branch_filter else {
            return;
        };
        let hidden = self
            .last_refs
            .iter()
            .any(|reference| &reference.raw_name == raw && reference.kind == kind);
        if hidden {
            self.branch_filter = None;
        }
    }

    fn toggle_remotes(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.rows.show_remote_branches;
        let previous = self.branch_filter.clone();
        if !next {
            self.hide_filtered_kind(RefType::Remote);
        }
        if !self.update_preferences(patch_rows(None, None, Some(next), None, None), cx) {
            self.branch_filter = previous;
        }
    }

    fn toggle_tags(&mut self, cx: &mut Context<Self>) {
        let next = !self.confirmed.preferences.rows.show_tags;
        let previous = self.branch_filter.clone();
        if !next {
            self.hide_filtered_kind(RefType::Tag);
        }
        if !self.update_preferences(patch_rows(None, None, None, Some(next), None), cx) {
            self.branch_filter = previous;
        }
    }

    fn select_branch(&mut self, raw: Option<Vec<u8>>, cx: &mut Context<Self>) {
        self.branch_menu_open = false;
        self.branch_filter = raw;
        let query = self
            .app
            .read_with(cx, |state, _| {
                let mut query = state.graph_query().clone();
                query.branches = self.branch_filter.as_ref().map(|raw| vec![raw.clone()]);
                query
            });
        let changed = self
            .app
            .read_with(cx, |state, _| state.graph_query() != &query);
        if changed {
            self.app.update(cx, |state, cx| {
                state.set_graph_query(query, cx);
            });
        }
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
        let Some(raw) = &self.branch_filter else {
            return "All branches".to_string();
        };
        String::from_utf8_lossy(raw).to_string()
    }

    fn visible_refs(&self) -> Vec<&NativeRef> {
        let mut refs: Vec<&NativeRef> = self
            .last_refs
            .iter()
            .filter(|reference| {
                reference.symbolic_target.is_none()
                    && match reference.kind {
                        RefType::Remote => self.confirmed.preferences.rows.show_remote_branches,
                        RefType::Tag => self.confirmed.preferences.rows.show_tags,
                        RefType::Head => true,
                    }
            })
            .collect();
        refs.sort_by(|left, right| {
            let rank = |kind: &RefType| match kind {
                RefType::Head => 0,
                RefType::Remote => 1,
                RefType::Tag => 2,
            };
            rank(&left.kind)
                .cmp(&rank(&right.kind))
                .then_with(|| left.raw_name.cmp(&right.raw_name))
        });
        refs
    }

    fn branch_options(&self) -> Vec<(Option<Vec<u8>>, String, String)> {
        let mut options: Vec<(Option<Vec<u8>>, String, String)> = Vec::new();
        options.push((None, "All branches".to_string(), "all".to_string()));
        let mut seen = std::collections::HashSet::new();
        for reference in self.visible_refs() {
            if !seen.insert(reference.raw_name.clone()) {
                continue;
            }
            let raw = String::from_utf8_lossy(&reference.raw_name).to_string();
            let kind = match reference.kind {
                RefType::Head => "branch",
                RefType::Remote => "remote",
                RefType::Tag => "tag",
            };
            options.push((
                Some(reference.raw_name.clone()),
                format!("{kind}: {raw}"),
                raw,
            ));
        }
        options
    }

    fn branch_page_count(&self, options: usize) -> usize {
        let refs = options.saturating_sub(1);
        (refs + BRANCH_PAGE_SIZE - 1).max(BRANCH_PAGE_SIZE) / BRANCH_PAGE_SIZE
    }

    fn page_for_filter(&self, options: &[(Option<Vec<u8>>, String, String)]) -> usize {
        let Some(current) = &self.branch_filter else {
            return 0;
        };
        options
            .iter()
            .position(|(raw, _, _)| raw.as_ref() == Some(current))
            .map(|index| index.saturating_sub(1) / BRANCH_PAGE_SIZE)
            .unwrap_or(0)
    }

    fn render_branch_menu(&self, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let options = self.branch_options();
        let pages = self.branch_page_count(options.len());
        let page = self.branch_page.min(pages - 1);
        let start = 1 + page * BRANCH_PAGE_SIZE;
        let end = (start + BRANCH_PAGE_SIZE).min(options.len());

        let mut menu = div()
            .id("find-branch-menu")
            .w_full()
            .h_full()
            .px_2()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .bg(rgb(MENU_BG))
            .text_xs()
            .text_color(rgb(TEXT));
        menu = menu.child(
            chip(
                "Branch filter: All".to_string(),
                self.branch_filter.is_none(),
                true,
                "find-branch-option-all".to_string(),
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.select_branch(None, cx);
            })),
        );
        if page > 0 {
            menu = menu.child(
                chip("‹".to_string(), false, true, "find-branch-page-prev".to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.branch_page = this.branch_page.saturating_sub(1);
                        cx.notify();
                    })),
            );
        }
        if pages > 1 {
            menu = menu.child(
                div()
                    .debug_selector(|| "find-branch-page".to_string())
                    .mr_1()
                    .text_color(rgb(DIM))
                    .child(SharedString::from(format!("{}/{}", page + 1, pages))),
            );
        }
        if page + 1 < pages {
            menu = menu.child(
                chip("›".to_string(), false, true, "find-branch-page-next".to_string())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.branch_page = (this.branch_page + 1).min(this.branch_page_count(this.branch_options().len()) - 1);
                        cx.notify();
                    })),
            );
        }
        if options.len() > 1 {
            for (raw, label, selector) in options[start..end].iter() {
                let active = self
                    .branch_filter
                    .as_ref()
                    .is_some_and(|current| Some(current) == raw.as_ref());
                let debug = format!("find-branch-option-{selector}");
                let click_raw = raw.clone();
                menu = menu.child(
                    chip(label.clone(), active, true, debug)
                        .max_w(px(300.0))
                        .truncate()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.select_branch(click_raw.clone(), cx);
                        })),
                );
            }
        }
        menu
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

fn order_label(confirmed: &Confirmed) -> &'static str {
    match confirmed.preferences.timeline.commit_order {
        CommitOrder::Date => "Date",
        CommitOrder::AuthorDate => "Auth",
        CommitOrder::Topo => "Topo",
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
        let remote_selector = if self.confirmed.preferences.rows.show_remote_branches {
            "find-remotes-on"
        } else {
            "find-remotes-off"
        };
        let tags_selector = if self.confirmed.preferences.rows.show_tags {
            "find-tags-on"
        } else {
            "find-tags-off"
        };
        let first_parent_selector = if self.confirmed.preferences.rows.first_parent_only {
            "find-first-parent-on"
        } else {
            "find-first-parent-off"
        };
        let branch_selector = match &self.branch_filter {
            Some(raw) => format!("find-branch-active-{}", String::from_utf8_lossy(raw)),
            None => "find-branch-active-all".to_string(),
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
        let date_format_label = date_display_label(self.confirmed.preferences.timeline.date_display);
        let date_format_selector = format!("find-date-format-{}", date_format_label);
        let order = order_label(&self.confirmed);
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
                    self.confirmed.preferences.rows.first_parent_only,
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
                    self.confirmed.preferences.rows.show_remote_branches,
                    true,
                    remote_selector.to_string(),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_remotes(cx))),
            )
            .child(
                chip(
                    "Tag hist".to_string(),
                    self.confirmed.preferences.rows.show_tags,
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
                            self.branch_filter.is_some(),
                            true,
                            branch_selector,
                        )
                        .max_w(px(190.0))
                        .truncate()
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.branch_menu_open = !this.branch_menu_open;
                                if this.branch_menu_open {
                                    let options = this.branch_options();
                                    this.branch_page = this.page_for_filter(&options);
                                }
                                cx.notify();
                            },
                        )),
                    ),
            )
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
            div()
                .child(self.find.clone())
                .child(div().track_focus(&self.focus).key_context(self.context).on_key_down(
                    cx.listener(|owner, event: &KeyDownEvent, _, _| {
                        owner.received.push(event.keystroke.key.clone());
                    }),
                ))
        }
    }

    #[gpui::test]
    fn modal_and_text_field_own_their_find_arrow_and_escape_chords(cx: &mut TestAppContext) {
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        state.update(cx, |s, cx| s.publish_graph(s.graph_revision(), Arc::new(fixture_graph()), cx));
        let (root, window) = cx.add_window_view(|window, cx| {
            let find = cx.new(|cx| FindBar::new(state.clone(), None, window, cx));
            let focus = cx.focus_handle();
            window.focus(&focus);
            KeyOwnerFixture { find, focus, context: "ActionModal", received: Vec::new() }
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
            assert_eq!(state.read_with(window, |s, _| s.selected_oid().unwrap().to_owned()), FIRST);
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
    fn display_changes_keep_the_selected_oid_and_do_not_reload_graph(
        cx: &mut TestAppContext,
    ) {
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
    fn branch_menu_lists_loaded_refs_and_closes_after_apply(cx: &mut TestAppContext) {
        let (state, _find, cx) = find_for_graph(cx, Some(fixture_graph()));
        click(cx, "find-branch-toggle");
        assert!(cx.debug_bounds("find-branch-option-all").is_some());
        assert!(
            cx.debug_bounds("find-branch-option-refs/heads/main")
                .is_some()
        );
        assert!(
            cx.debug_bounds("find-branch-option-refs/tags/v1")
                .is_some(),
            "the tag is part of the full catalog"
        );
        click(cx, "find-branch-option-refs/heads/main");
        assert!(
            cx.debug_bounds("find-branch-toggle").is_some(),
            "applying a branch option returns to the normal toolbar"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            Some(vec![b"refs/heads/main".to_vec()])
        );
    }

    #[gpui::test]
    fn large_branch_catalog_is_paged_and_every_ref_is_reachable(cx: &mut TestAppContext) {
        let mut graph = fixture_graph();
        let mut refs = Vec::new();
        for index in 0..130 {
            let raw = format!("refs/heads/branch-{index:03}");
            refs.push(native(
                raw.as_bytes(),
                &format!("branch-{index:03}"),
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
        let tag = native(b"refs/tags/release", "release", RefType::Tag, THIRD);
        refs.push(remote.clone());
        refs.push(tag.clone());
        graph.refs = refs;
        let (state, _find, cx) = find_for_graph(cx, Some(graph));

        click(cx, "find-branch-toggle");
        assert!(cx.debug_bounds("find-branch-page").is_some());
        assert!(cx.debug_bounds("find-branch-page-next").is_some());
        assert!(
            cx.debug_bounds("find-branch-option-refs/remotes/origin/main")
                .is_none(),
            "the first page must be bounded"
        );
        for _ in 0..32 {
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
            "remote refs must be reachable by paging, not dropped by a cap"
        );
        assert!(
            cx.debug_bounds("find-branch-option-refs/tags/release")
                .is_some(),
            "tags after the branch list must also be reachable"
        );
        click(cx, "find-branch-option-refs/remotes/origin/main");
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            Some(vec![b"refs/remotes/origin/main".to_vec()])
        );
    }

    #[gpui::test]
    fn tag_history_toggle_clears_an_explicit_tag_root(cx: &mut TestAppContext) {
        let (state, _find, cx) = find_for_graph(cx, Some(fixture_graph()));
        click(cx, "find-branch-toggle");
        click(cx, "find-branch-option-refs/tags/v1");
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            Some(vec![b"refs/tags/v1".to_vec()])
        );
        click(cx, "find-tags-on");
        assert!(!state.read_with(cx, |state, _| {
            state.graph_query().options.show_tags
        }));
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            None,
            "turning tag history off must not leave an explicit tag root behind"
        );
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
        other.refs = vec![native(
            b"refs/heads/other",
            "other",
            RefType::Head,
            SECOND,
        )];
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
            state.set_graph_display(crate::app_state::GraphDisplay {
                format_date: counted_date,
                ..state.display()
            }, cx);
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
    fn repo_switch_clears_a_stale_branch_filter(cx: &mut TestAppContext) {
        let (state, find, cx) = find_for_graph(cx, Some(fixture_graph()));
        find.update(cx, |find, cx| {
            find.select_branch(Some(b"refs/heads/main".to_vec()), cx)
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            Some(vec![b"refs/heads/main".to_vec()])
        );

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_query().branches.clone()),
            None,
            "a branch raw name from the old repository must not filter the new one"
        );
    }

    #[gpui::test]
    fn confirmed_find_options_persist_through_core_with_isolated_storage(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new();
        let backend = CoreSettings::open(dir.0.clone()).expect("open isolated settings");
        let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
        let (find, window) =
            cx.add_window_view(|window, cx| FindBar::new(state, Some(Ok(backend)), window, cx));
        find.update(window, |find, cx| find.toggle_case(cx));
        find.update(window, |find, cx| find.toggle_regex(cx));
        let saved = fs::read_to_string(dir.0.join("preferences-v1.json")).expect("read saved find options");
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
        let (find, cx) = cx.add_window_view(|window, cx| {
            FindBar::new(state.clone(), Some(contender), window, cx)
        });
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
