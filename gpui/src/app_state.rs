//! Shared per-window UI state for the independent GPUI mounts.
//!
//! [`AppState`] is the only cross-feature contract: the graph owns painting and
//! loading presentation, while every panel may read the requested repository,
//! the published graph snapshot and the selected commit, and may mutate them
//! through the commands below. A panel keeps its own feature-specific state in
//! its own entity; only `(repo_epoch, selection_epoch)` and the graph revision
//! cross the boundary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{Context, EventEmitter, Point, Pixels};

use crate::data::{GraphQuery, RepoGraph, format_date_only};
use crate::jobs::Jobs;

/// Lightweight commit-row display configuration. The formatter is a plain
/// function, so switching it never touches core or starts a graph read.
#[derive(Clone, Copy, Debug)]
pub struct GraphDisplay {
    pub show_author: bool,
    pub show_date: bool,
    pub format_date: fn(i64) -> String,
}

impl Default for GraphDisplay {
    fn default() -> Self {
        Self {
            show_author: true,
            show_date: true,
            format_date: format_date_only,
        }
    }
}

/// A commit/ref context-menu request, emitted by [`AppState`] rather than by a
/// panel. It carries the identities needed to reject a stale target before a
/// future menu or action uses it.
#[derive(Clone, Debug)]
pub struct ContextTarget {
    pub repo_epoch: u64,
    pub graph_revision: u64,
    pub commit_oid: String,
    pub raw_ref: Option<Vec<u8>>,
    pub position: Point<Pixels>,
}

/// One window's shared state. The graph entity and every mounted panel observe
/// this entity; no panel holds another panel's entity.
pub struct AppState {
    path: PathBuf,
    has_repo: bool,
    startup_path: Option<PathBuf>,
    startup_error: Option<String>,
    auto_load_projects: bool,
    repo_epoch: u64,
    selected_oid: Option<String>,
    selection_epoch: u64,
    graph: Option<Arc<RepoGraph>>,
    graph_revision: u64,
    graph_query: GraphQuery,
    display: GraphDisplay,
    display_epoch: u64,
    jobs: Jobs,
}

impl EventEmitter<ContextTarget> for AppState {}

impl AppState {
    /// Open a window around a repository that is already known.
    pub fn new(path: PathBuf, jobs: Jobs, _cx: &mut Context<Self>) -> Self {
        Self::with_startup(path, true, None, true, jobs)
    }

    /// Window construction with an explicit project-autoload policy. Production
    /// windows load the saved list; graph/feature test windows do not open the
    /// user's application-data directory.
    pub(crate) fn new_window(
        path: PathBuf,
        auto_load_projects: bool,
        jobs: Jobs,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self::with_startup(path, true, None, auto_load_projects, jobs)
    }

    /// Open a window before a repository is selected. `startup` is an optional
    /// command-line project folder for the sidebar to register; the graph stays
    /// in its empty-selection state until a repository is opened.
    pub fn new_launch(startup: Option<PathBuf>, jobs: Jobs, _cx: &mut Context<Self>) -> Self {
        Self::with_startup(PathBuf::new(), false, startup, true, jobs)
    }

    fn with_startup(
        path: PathBuf,
        has_repo: bool,
        startup_path: Option<PathBuf>,
        auto_load_projects: bool,
        jobs: Jobs,
    ) -> Self {
        Self {
            path,
            has_repo,
            startup_path,
            startup_error: None,
            auto_load_projects,
            repo_epoch: 1,
            selected_oid: None,
            selection_epoch: 0,
            graph: None,
            graph_revision: 1,
            graph_query: GraphQuery::default(),
            display: GraphDisplay::default(),
            display_epoch: 0,
            jobs,
        }
    }

    pub fn requested_path(&self) -> &Path {
        &self.path
    }

    pub fn has_repo(&self) -> bool {
        self.has_repo
    }

    /// Production windows load the saved project list as soon as they mount.
    /// Narrow feature and graph tests construct the state without that owner.
    pub fn should_auto_load_projects(&self) -> bool {
        self.auto_load_projects
    }

    /// The optional command-line project folder. The sidebar consumes it once.
    pub fn startup_path(&self) -> Option<&Path> {
        self.startup_path.as_deref()
    }

    /// Why the command-line project folder could not be registered. The graph
    /// area shows this while no repository is selected.
    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub fn report_startup_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.startup_error = Some(message.into());
        cx.notify();
    }

    pub fn jobs(&self) -> Jobs {
        self.jobs.clone()
    }

    pub fn repo_epoch(&self) -> u64 {
        self.repo_epoch
    }

    pub fn graph_revision(&self) -> u64 {
        self.graph_revision
    }

    pub fn graph_query(&self) -> &GraphQuery {
        &self.graph_query
    }

    pub fn selected_oid(&self) -> Option<&str> {
        self.selected_oid.as_deref()
    }

    pub fn selection_epoch(&self) -> u64 {
        self.selection_epoch
    }

    pub fn graph(&self) -> Option<Arc<RepoGraph>> {
        self.graph.clone()
    }

    pub fn display(&self) -> GraphDisplay {
        self.display
    }

    pub fn display_epoch(&self) -> u64 {
        self.display_epoch
    }

    /// Switch repositories. This clears the graph and selection (reporting the
    /// new empty identity); an unchanged path is a no-op.
    pub fn open_repo(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.has_repo && path == self.path {
            return;
        }
        self.path = path;
        self.has_repo = true;
        self.startup_error = None;
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph = None;
        self.set_selected(None);
        cx.notify();
    }

    /// Reload the current request. The previous snapshot is invalidated, but the
    /// selected OID is retained until publication resolves it in the new graph.
    pub fn refresh_graph(&mut self, cx: &mut Context<Self>) {
        if !self.has_repo {
            return;
        }
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph = None;
        cx.notify();
    }

    /// Replace the request and reload. Like a refresh, the previous OID is kept
    /// until publication.
    pub fn set_graph_query(&mut self, query: GraphQuery, cx: &mut Context<Self>) {
        if !self.has_repo || query == self.graph_query {
            return;
        }
        self.graph_query = query;
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph = None;
        cx.notify();
    }

    /// Select a row from a rendered snapshot. Stale revisions and out-of-range
    /// rows are rejected. An unchanged OID does not notify.
    pub fn select_row(&mut self, graph_revision: u64, row: usize, cx: &mut Context<Self>) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let Some(graph) = &self.graph else {
            return false;
        };
        let Some(commit) = graph.commits.get(row) else {
            return false;
        };
        let oid = commit.hash.clone();
        if self.selected_oid.as_deref() == Some(oid.as_str()) {
            return true;
        }
        self.selected_oid = Some(oid);
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        cx.notify();
        true
    }

    /// Publish a graph produced for `graph_revision`, resolving the selection
    /// atomically: keep the previous OID when it still exists, otherwise select
    /// the first row (or nothing for an empty graph).
    pub fn publish_graph(
        &mut self,
        graph_revision: u64,
        graph: Arc<RepoGraph>,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let resolved = self
            .selected_oid
            .as_ref()
            .filter(|oid| graph.commits.iter().any(|commit| &commit.hash == *oid))
            .cloned()
            .or_else(|| graph.commits.first().map(|commit| commit.hash.clone()));
        self.set_selected(resolved);
        self.graph = Some(graph);
        cx.notify();
        true
    }

    /// Update row display options without a core reload. The formatter is a
    /// plain function pointer, so equality is intentionally not compared.
    pub fn set_graph_display(&mut self, display: GraphDisplay, cx: &mut Context<Self>) {
        self.display = display;
        self.display_epoch = self.display_epoch.wrapping_add(1);
        cx.notify();
    }

    /// Emit one context target if `graph_revision` and the commit/ref identity
    /// still match the live snapshot. This never changes selection or notifies.
    pub fn emit_context_target(
        &mut self,
        graph_revision: u64,
        commit_oid: &str,
        raw_ref: Option<Vec<u8>>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let Some(graph) = &self.graph else {
            return false;
        };
        if !graph.commits.iter().any(|commit| commit.hash == commit_oid) {
            return false;
        }
        if let Some(raw) = &raw_ref {
            let known = graph.refs.iter().any(|reference| {
                &reference.raw_name == raw && reference.commit_oid.as_deref() == Some(commit_oid)
            });
            if !known {
                return false;
            }
        }
        let target = ContextTarget {
            repo_epoch: self.repo_epoch,
            graph_revision: self.graph_revision,
            commit_oid: commit_oid.to_string(),
            raw_ref,
            position,
        };
        cx.emit(target);
        true
    }

    fn set_selected(&mut self, oid: Option<String>) {
        if self.selected_oid != oid {
            self.selected_oid = oid;
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{CommitRow, GraphLayout, GraphQuery, RefLabel};
    use crate::jobs::Jobs;
    use gpui::{AppContext as _, Entity, TestAppContext};

    fn graph(label: &str, rows: &[&str]) -> RepoGraph {
        let hashes: Vec<String> = rows.iter().map(|row| (*row).to_string()).collect();
        let layout = GraphLayout::from_commits(
            hashes
                .iter()
                .enumerate()
                .map(|(index, hash)| {
                    (
                        hash.clone(),
                        hashes.get(index + 1).cloned().into_iter().collect(),
                    )
                }),
            false,
        )
        .unwrap();
        RepoGraph {
            repo_label: label.to_string(),
            path: label.to_string(),
            head: hashes.first().cloned(),
            commits: hashes
                .into_iter()
                .enumerate()
                .map(|(index, hash)| CommitRow {
                    hash,
                    parents: Vec::new(),
                    subject: format!("row {index}"),
                    author: "Fixture".to_string(),
                    date: 1_700_000_000 + index as i64,
                    refs: Vec::<RefLabel>::new(),
                })
                .collect(),
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        }
    }

    fn new_state(cx: &mut TestAppContext, path: &str) -> Entity<AppState> {
        let jobs = Jobs::default();
        cx.new(|cx| AppState::new(path.into(), jobs, cx))
    }

    #[gpui::test]
    fn publish_refresh_retains_oid_until_the_new_snapshot(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        let publish = |cx: &mut TestAppContext, revision: u64, snapshot: RepoGraph| {
            state.update(cx, |state, cx| {
                state.publish_graph(revision, Arc::new(snapshot), cx);
            });
        };
        publish(cx, 1, graph("repo-a", &["a", "b"]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));
        let first_epoch = state.read_with(cx, |state, _| state.selection_epoch());

        state.update(cx, |state, cx| state.refresh_graph(cx));
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 2);
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));

        // `a` moved from row 0 to row 1; the OID survives the refresh.
        publish(cx, 2, graph("repo-a", &["b", "a"]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch);

        // A stale publication cannot replace the current snapshot.
        state.update(cx, |state, cx| state.refresh_graph(cx));
        publish(cx, 2, graph("repo-stale", &["stale"]));
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));

        // Empty graphs have no selected row.
        publish(cx, 3, graph("repo-a", &[]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), None);
    }

    #[gpui::test]
    fn selection_and_context_targets_are_stamped_and_stale_safe(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        let raw = b"refs/heads/main".to_vec();
        let mut snapshot = graph("repo-a", &["a", "b"]);
        snapshot
            .refs
            .push(treering_core::git::NativeRef {
                raw_name: raw.clone(),
                name: "main".to_string(),
                kind: treering_core::types::RefType::Head,
                object_oid: "a".to_string(),
                commit_oid: Some("a".to_string()),
                symbolic_target: None,
                annotated: false,
            });
        state.update(cx, |state, cx| {
            state.publish_graph(1, Arc::new(snapshot), cx);
        });
        let first_epoch = state.read_with(cx, |state, _| state.selection_epoch());
        assert!(!state.update(cx, |state, cx| state.select_row(1, 7, cx)));
        assert!(state.update(cx, |state, cx| state.select_row(1, 0, cx)));
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch);
        assert!(state.update(cx, |state, cx| state.select_row(1, 1, cx)));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("b".to_string()));
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch + 1);

        state.update(cx, |state, cx| {
            let position = gpui::point(gpui::px(1.0), gpui::px(2.0));
            assert!(state.emit_context_target(1, "a", Some(raw.clone()), position, cx));
            assert!(!state.emit_context_target(0, "a", None, position, cx));
            assert!(!state.emit_context_target(1, "missing", None, position, cx));
            assert!(!state.emit_context_target(
                1,
                "a",
                Some(b"refs/heads/missing".to_vec()),
                position,
                cx
            ));
        });

        let revision_before_display = state.read_with(cx, |state, _| state.graph_revision());
        let epoch_before_display = state.read_with(cx, |state, _| state.display_epoch());
        let mut display = state.read_with(cx, |state, _| state.display());
        display.show_author = false;
        state.update(cx, |state, cx| state.set_graph_display(display, cx));
        assert!(!state.read_with(cx, |state, _| state.display().show_author));
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision_before_display,
            "display changes must not request a core reload"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.display_epoch()),
            epoch_before_display + 1
        );

        // A query change is a graph revision change without a core reload here.
        let mut query = GraphQuery::default();
        query.branches = Some(vec![b"refs/heads/main".to_vec()]);
        state.update(cx, |state, cx| state.set_graph_query(query, cx));
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 2);
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        assert_eq!(state.read_with(cx, |state, _| state.repo_epoch()), 2);
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 3);
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), None);
    }
}
