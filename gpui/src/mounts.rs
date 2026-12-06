//! The only feature registration table for a window.
//!
//! Each slot holds independently owned view entities; panels communicate only
//! through [`AppState`]. Adding a feature is one statement per mount:
//!
//! ```ignore
//! mount!(detail, "features/my_panel/mod.rs", state, window, cx);
//! ```
//!
//! The macro gives every statement an independent `#[path] mod feature` scope,
//! so a module only needs its own directory and that one registration line.
//! There is no second `mod`/export, registry edit, dynamic loader, or empty
//! placeholder panel. An unoccupied single slot is `None`; an empty overlay
//! collection paints nothing. Neither contributes size, focus or hit target.

use gpui::{AnyView, App, Entity, Window};

use crate::app_state::AppState;

pub(crate) struct Mounts {
    pub sidebar: Option<AnyView>,
    pub detail: Option<AnyView>,
    pub toolbar: Option<AnyView>,
    /// Registered bottom-to-top; the view paints entries in this order.
    pub overlays: Vec<AnyView>,
}

// Both macros expand to a locally scoped module plus one mount call, so each
// registration line does not need a shared `mod` or export anywhere else.
#[allow(unused_macros)]
macro_rules! mount {
    ($slot:ident, $file:literal, $state:expr, $window:expr, $cx:expr) => {{
        #[path = $file]
        mod feature;
        $slot = Some(feature::mount($state.clone(), $window, $cx));
    }};
}

/// Append one independently owned overlay. Registration order is paint order:
/// later entries paint above earlier ones, so keyboard-owning modals such as
/// the actions dialog register last and stay on top.
macro_rules! mount_overlay {
    ($overlays:ident, $file:literal, $state:expr, $window:expr, $cx:expr) => {{
        #[path = $file]
        mod feature;
        $overlays.push(feature::mount($state.clone(), $window, $cx));
    }};
}

impl Mounts {
    #[allow(unused_variables, unused_mut, unused_assignments)]
    pub(crate) fn build(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> Self {
        let mut sidebar: Option<AnyView> = None;
        let mut detail: Option<AnyView> = None;
        let mut toolbar: Option<AnyView> = None;
        let mut overlays: Vec<AnyView> = Vec::new();

        // Sidebar mount point (left), one line per feature:
        mount!(sidebar, "features/project_tree/mod.rs", state, window, cx);
        //
        // Detail mount point (right), one line per feature:
        //   mount!(detail, "features/details/mod.rs", state, window, cx);
        #[cfg(not(test))] mount!(detail, "features/details/mod.rs", state, window, cx);
        #[cfg(test)]
        mount!(detail, "features/sample_panel/mod.rs", state, window, cx);
        //
        // Toolbar mount point (top), one line per feature:
        mount!(toolbar, "features/find/mod.rs", state, window, cx);
        //
        // Overlay mount point (deferred last), one line per feature. Lines are
        // ordered bottom-to-top: the preferences modal is below the actions
        // modal, and the credential prompt is topmost so it owns focus over
        // lower overlays.
        mount_overlay!(overlays, "features/preferences/mod.rs", state, window, cx);
        mount_overlay!(overlays, "features/actions/mod.rs", state, window, cx);
        mount_overlay!(overlays, "features/prompts/mod.rs", state, window, cx);

        Self {
            sidebar,
            detail,
            toolbar,
            overlays,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::app_state::ContextTarget;
    use crate::data::{CommitRow, GraphLayout, RefKind, RefLabel, RepoGraph};
    use crate::jobs::Jobs;
    use crate::view::WindowView;
    use treering_core::types::RefType;
    use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
    use std::sync::mpsc;
    use std::time::Duration;

    const FIRST: &str = "1111111111111111111111111111111111111111";
    const SECOND: &str = "2222222222222222222222222222222222222222";
    const RAW_BRANCH: &[u8] = b"refs/heads/main";

    fn fixture_graph() -> RepoGraph {
        let layout = GraphLayout::from_commits(
            [
                (FIRST.to_string(), vec![SECOND.to_string()]),
                (SECOND.to_string(), Vec::new()),
            ],
            false,
        )
        .unwrap();
        let refs = vec![
            RefLabel {
                name: "HEAD".to_string(),
                kind: RefKind::Head,
                raw_name: None,
            },
            RefLabel {
                name: "main".to_string(),
                kind: RefKind::Branch,
                raw_name: Some(RAW_BRANCH.to_vec()),
            },
        ];
        RepoGraph {
            repo_label: "fixture".to_string(),
            path: "fixture".to_string(),
            head: Some(FIRST.to_string()),
            commits: vec![
                CommitRow {
                    hash: FIRST.to_string(),
                    parents: vec![SECOND.to_string()],
                    subject: "fixture first".to_string(),
                    author: "Fixture".to_string(),
                    date: 1_700_000_000,
                    refs,
                },
                CommitRow {
                    hash: SECOND.to_string(),
                    parents: Vec::new(),
                    subject: "fixture second".to_string(),
                    author: "Fixture".to_string(),
                    date: 1_700_000_060,
                    refs: Vec::new(),
                },
            ],
            layout,
            more_commits_available: false,
            refs: vec![treering_core::git::NativeRef {
                raw_name: RAW_BRANCH.to_vec(),
                name: "main".to_string(),
                kind: RefType::Head,
                object_oid: FIRST.to_string(),
                commit_oid: Some(FIRST.to_string()),
                symbolic_target: None,
                annotated: false,
            }],
        }
    }

    #[gpui::test]
    fn sample_panel_mount_observes_commit_selection(cx: &mut TestAppContext) {
        let (window_view, cx) = cx.add_window_view(|window, cx| {
            WindowView::new_loaded(
                "fixture".into(),
                fixture_graph(),
                Jobs::default(),
                window,
                cx,
            )
        });
        let state = window_view.read_with(cx, |view, _| view.state());
        let graph = window_view.read_with(cx, |view, _| view.graph());

        assert!(
            cx.debug_bounds("sample-panel").is_some(),
            "the one-line detail registration must mount the sample panel"
        );
        let first_selector: &'static str =
            Box::leak(format!("sample-panel-selected-{FIRST}").into_boxed_str());
        let second_selector: &'static str =
            Box::leak(format!("sample-panel-selected-{SECOND}").into_boxed_str());
        assert!(cx.debug_bounds(first_selector).is_some());
        assert!(cx.debug_bounds(second_selector).is_none());

        let list = cx.debug_bounds("treering-list").expect("graph list must render");
        let row_one_y = list.origin.y + px(crate::graph::ROW_HEIGHT * 1.5);
        cx.simulate_click(
            point(list.origin.x + px(300.0), row_one_y),
            Modifiers::none(),
        );
        cx.run_until_parked();

        assert!(
            cx.debug_bounds(second_selector).is_some(),
            "the retained AppState observer must reveal the second full OID"
        );
        assert_eq!(graph.read_with(cx, |graph, _| graph.last_render().selected), 1);
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string())
        );

        // Badge context targeting carries real raw ref identity, is emitted
        // only once despite bubbling, and never changes selection.
        let (target_tx, target_rx) = mpsc::channel();
        let _subscription = state.update(cx, |_, cx| {
            cx.subscribe_self(move |_, event: &ContextTarget, _| {
                let _ = target_tx.send(event.clone());
            })
        });
        let badge = cx
            .debug_bounds("treering-ref-0-1")
            .expect("the raw branch badge must render");
        cx.simulate_mouse_down(
            point(badge.origin.x + px(4.0), badge.origin.y + px(8.0)),
            MouseButton::Right,
            Modifiers::none(),
        );
        cx.run_until_parked();

        let target = target_rx
            .recv_timeout(Duration::from_millis(200))
            .expect("one context target must be emitted");
        assert!(
            target_rx.try_recv().is_err(),
            "badge must stop the duplicate row-bubbled context target"
        );
        assert_eq!(target.commit_oid(), Some(FIRST));
        assert_eq!(target.raw_ref.as_deref(), Some(RAW_BRANCH));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some(SECOND.to_string()),
            "a context target must not change selection"
        );
        assert!(cx.debug_bounds(second_selector).is_some());
    }
}
