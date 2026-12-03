//! Per-repository graph view persistence (T16).
//!
//! The controller keeps one in-memory slot per requested repository path. Each
//! slot owns the restored view, the unsaved field patch, a revision and the
//! opaque core save handle captured while that repository was live. The
//! controller only models state; [`crate::app_state::AppState`] owns the GPUI
//! timer and the single serialized save worker.
//!
//! Corrections that follow the approved plan:
//! - a 500 ms debounce belongs to the repository, so switching away does not
//!   cancel it;
//! - edits are rejected unless they carry the live repository epoch;
//! - every slot keeps a monotone revision; a save result never clears newer
//!   pending fields;
//! - reopening a repository overlays the unsaved patch (including one whose
//!   save is still in flight) instead of reverting to the older stored value.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use treering_core::types::{
    FileViewType, RepoViewSaveHandle, SavedBranchFilter, SavedRepoView,
    ViewColumnWidths, ViewStatePatch,
};

/// Approved debounce for every repository's pending view fields.
pub(crate) const VIEW_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// One field patch whose debounce elapsed and which is ready for the one save
/// worker. The handle is the only repository authority a save uses.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ViewSaveJob {
    pub path: PathBuf,
    pub label: String,
    pub handle: RepoViewSaveHandle,
    pub revision: u64,
    pub patch: ViewStatePatch,
}

struct RepoViewSlot {
    view: SavedRepoView,
    /// Fields edited since the last debounce that produced a job (or the last
    /// restore in a read-only window). Never cleared on a repository switch.
    dirty: ViewStatePatch,
    revision: u64,
    /// Jobs handed to the one save worker but not yet acknowledged, in ascending
    /// revision order: at most one running plus any queued ones. Keeping every
    /// patch (instead of one "inflight" slot) lets an older failure retry only
    /// the fields no later job or edit superseded.
    outstanding: Vec<(u64, ViewStatePatch)>,
    /// The in-memory view at the moment this binding claimed its store read.
    /// A save that finishes while the read is in flight is no longer pending,
    /// but its value is newer than the read's snapshot; the delta from this
    /// base overlays the restored record so such a save is never reverted.
    restore_base: Option<SavedRepoView>,
    handle: Option<RepoViewSaveHandle>,
    label: String,
    timer_token: u64,
    timer_fired: bool,
    save_failed: bool,
    timer_task: Option<gpui::Task<()>>,
}

impl RepoViewSlot {
    fn new(label: String) -> Self {
        Self {
            view: SavedRepoView::default(),
            dirty: ViewStatePatch::default(),
            revision: 0,
            outstanding: Vec::new(),
            restore_base: None,
            handle: None,
            label,
            timer_token: 0,
            timer_fired: false,
            save_failed: false,
            timer_task: None,
        }
    }

    fn overlay_patch(&self) -> ViewStatePatch {
        let mut patch = ViewStatePatch::default();
        for (_, outstanding) in &self.outstanding {
            patch.merge(outstanding.clone());
        }
        patch.merge(self.dirty.clone());
        patch
    }

    /// Fields whose in-memory value changed after `begin_restore` captured
    /// `base`. Editing sets `dirty`, but a save completing during the restore
    /// clears that pending state while its value is still newer than the read.
    fn view_delta(&self) -> ViewStatePatch {
        let Some(base) = &self.restore_base else {
            return ViewStatePatch::default();
        };
        let current = &self.view;
        let mut delta = ViewStatePatch::default();
        if current.branch_filter != base.branch_filter {
            delta.branch_filter = Some(current.branch_filter.clone());
        }
        if current.columns != base.columns {
            delta.columns = Some(current.columns);
        }
        if current.file_view != base.file_view {
            delta.file_view = Some(current.file_view);
        }
        if current.show_remote_branches != base.show_remote_branches {
            delta.show_remote_branches = Some(current.show_remote_branches);
        }
        if current.show_tags != base.show_tags {
            delta.show_tags = Some(current.show_tags);
        }
        if current.show_stashes != base.show_stashes {
            delta.show_stashes = Some(current.show_stashes);
        }
        if current.only_follow_first_parent != base.only_follow_first_parent {
            delta.only_follow_first_parent = Some(current.only_follow_first_parent);
        }
        if current.commit_ordering != base.commit_ordering {
            delta.commit_ordering = Some(current.commit_ordering);
        }
        if current.hidden_remotes != base.hidden_remotes {
            delta.hidden_remotes = Some(current.hidden_remotes.clone());
        }
        delta
    }

    fn take_outstanding(&mut self, revision: u64) -> Option<(usize, ViewStatePatch)> {
        let index = self
            .outstanding
            .iter()
            .position(|(outstanding, _)| *outstanding == revision)?;
        Some((index, self.outstanding.remove(index).1))
    }
}

#[derive(Default)]
pub(crate) struct ViewStateController {
    slots: HashMap<PathBuf, RepoViewSlot>,
    active: Option<PathBuf>,
    active_epoch: u64,
    restored: bool,
    restore_claimed: Option<u64>,
    view_epoch: u64,
    /// Slots whose debounce elapsed while the one save worker was busy.
    queue: VecDeque<ViewSaveJob>,
}

impl ViewStateController {
    /// Start one repository binding. The slot and its debounce survive an
    /// earlier switch; only the active pointer and the restore state reset.
    pub(crate) fn begin_repo(&mut self, path: PathBuf, epoch: u64) {
        self.active = Some(path);
        self.active_epoch = epoch;
        self.restored = false;
        self.restore_claimed = None;
        self.view_epoch = self.view_epoch.wrapping_add(1);
    }

    /// Claim the one restore for this binding. A failed read consumes the
    /// attempt too: the binding keeps defaults and no second restore read is
    /// started for it. Captures the in-memory view as the base for a delta, so
    /// a save that completes while this read is in flight is not reverted.
    pub(crate) fn begin_restore(&mut self, epoch: u64) -> Option<ViewStatePatch> {
        if epoch != self.active_epoch || self.restored || self.restore_claimed == Some(epoch) {
            return None;
        }
        let path = self.active.clone()?;
        self.restore_claimed = Some(epoch);
        if let Some(slot) = self.slots.get_mut(&path) {
            slot.restore_base = Some(slot.view.clone());
        }
        Some(self.slots.get(&path).map(RepoViewSlot::overlay_patch).unwrap_or_default())
    }

    /// The restore attempt failed without a usable stored view. The one binding
    /// keeps defaults and never starts a second restore read.
    pub(crate) fn abandon_restore(&mut self, epoch: u64) {
        if epoch == self.active_epoch {
            self.restored = true;
            if let Some(slot) = self.active.as_ref().and_then(|path| self.slots.get_mut(path)) {
                slot.restore_base = None;
            }
            self.view_epoch = self.view_epoch.wrapping_add(1);
        }
    }

    /// A restore landed after its page switched away. Keep the handle with its
    /// repository slot so a pending view-only save for that repository can
    /// still finish through the captured authority; never publish its page.
    pub(crate) fn capture_stale(&mut self, path: PathBuf, handle: Option<RepoViewSaveHandle>) {
        if let Some(slot) = self.slots.get_mut(&path)
            && handle.is_some()
        {
            slot.handle = handle;
        }
    }

    /// Apply a restore result for the current binding. Stored fields are
    /// overlaid with every unsaved patch currently known for this exact slot,
    /// including one whose save is still in flight, so A->B->A cannot revert
    /// pending edits. This never queues a save by itself.
    pub(crate) fn adopt_restore(
        &mut self,
        epoch: u64,
        path: PathBuf,
        view: SavedRepoView,
        handle: Option<RepoViewSaveHandle>,
        label: String,
    ) -> Option<SavedRepoView> {
        if epoch != self.active_epoch || self.active.as_ref() != Some(&path) {
            // The page moved before this restore landed. Do not publish it, but
            // keep the handle with its own slot so a later pending save for
            // that repository is still authorized.
            if let Some(slot) = self.slots.get_mut(&path) {
                if slot.handle.is_none() {
                    slot.handle = handle;
                }
            }
            return None;
        }
        let slot = self
            .slots
            .entry(path.clone())
            .or_insert_with(|| RepoViewSlot::new(label.clone()));
        slot.label = label;
        let delta = slot.view_delta();
        slot.view = view;
        slot.restore_base = None;
        let mut overlay = slot.overlay_patch();
        overlay.merge(delta);
        slot.view.apply_patch(&overlay);
        // A fresh restore is the current authority for this root, including
        // after a replaced directory identity. Keep the old handle only when
        // this window is read-only and the restore issued none.
        if handle.is_some() {
            slot.handle = handle;
        }
        slot.timer_fired = false;
        slot.save_failed = false;
        self.restored = true;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        Some(slot.view.clone())
    }

    /// Record one live UI field edit. Stale epochs are rejected before any
    /// timer or queue is touched. Returns the debounce token AppState must
    /// schedule; the caller checks for a writable handle separately.
    pub(crate) fn note_edit(
        &mut self,
        epoch: u64,
        path: PathBuf,
        label: String,
        patch: ViewStatePatch,
    ) -> Option<(u64, bool)> {
        if epoch != self.active_epoch || self.active.as_ref() != Some(&path) {
            return None;
        }
        let slot = self
            .slots
            .entry(path)
            .or_insert_with(|| RepoViewSlot::new(label));
        slot.view.apply_patch(&patch);
        slot.dirty.merge(patch);
        slot.revision = slot.revision.wrapping_add(1);
        slot.timer_token = slot.timer_token.wrapping_add(1);
        slot.timer_fired = false;
        slot.save_failed = false;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        Some((slot.revision, slot.handle.is_some()))
    }

    /// One debounce elapsed. If the single save worker is busy, the queue keeps
    /// the exact ready job. Revisions are allocated per slot, so a later patch
    /// can never be overtaken by an older one for the same repository. Every
    /// handed-off patch stays in `outstanding` until its own result arrives.
    pub(crate) fn mark_timer_fired(&mut self, path: PathBuf, token: u64) -> Option<ViewSaveJob> {
        let slot = self.slots.get_mut(&path)?;
        if slot.timer_token != token || slot.save_failed {
            return None;
        }
        slot.timer_fired = true;
        let Some(handle) = slot.handle.clone() else {
            // Read-only or not yet restored: values stay in memory and are
            // overlaid on the next reopen.
            return None;
        };
        if slot.dirty.is_empty() {
            return None;
        }
        let revision = slot.revision;
        let patch = std::mem::take(&mut slot.dirty);
        slot.outstanding.push((revision, patch.clone()));
        Some(ViewSaveJob {
            path,
            label: slot.label.clone(),
            handle,
            revision,
            patch,
        })
    }

    /// The one save worker completed successfully. The result is the latest
    /// merged record; newer outstanding patches and edits overlay it and remain
    /// queued. An older success never clears a newer outstanding patch.
    pub(crate) fn save_succeeded(&mut self, job: &ViewSaveJob, saved: SavedRepoView) {
        let Some(slot) = self.slots.get_mut(&job.path) else {
            return;
        };
        slot.take_outstanding(job.revision);
        let pending = slot.overlay_patch();
        slot.view = saved;
        slot.view.apply_patch(&pending);
        slot.timer_fired = false;
        slot.save_failed = false;
    }

    /// A save failed. Only its fields that no newer outstanding job or edit
    /// supersedes return to the retry queue; a stale failure must never
    /// overwrite the newer value that already succeeded or is about to be
    /// saved. The status line attributes the failure to this repository's
    /// label in AppState.
    pub(crate) fn save_failed(&mut self, job: &ViewSaveJob) {
        let Some(slot) = self.slots.get_mut(&job.path) else {
            return;
        };
        let failed_at = match slot.take_outstanding(job.revision) {
            Some((index, _)) => index,
            None => slot.outstanding.len(),
        };
        let newer: Vec<ViewStatePatch> = slot
            .outstanding
            .iter()
            .skip(failed_at)
            .map(|(_, patch)| patch.clone())
            .collect();
        let mut retry = job.patch.clone();
        for patch in &newer {
            retry.remove_fields_set_by(patch);
        }
        retry.remove_fields_set_by(&slot.dirty);
        let mut merged = retry;
        merged.merge(std::mem::take(&mut slot.dirty));
        slot.dirty = merged;
        // A newer edit already reset the failure latch and armed its own
        // debounce; only a failure for the latest revision blocks auto-retry.
        slot.save_failed = slot.revision == job.revision;
        slot.timer_fired = false;
    }

    /// A save for one repository is in flight; the one worker is serialized.
    pub(crate) fn queue_job(&mut self, job: ViewSaveJob) {
        self.queue.push_back(job);
    }

    pub(crate) fn next_job(&mut self) -> Option<ViewSaveJob> {
        self.queue.pop_front()
    }

    pub(crate) fn token_matches(&self, path: &std::path::Path, token: u64) -> bool {
        self.slots.get(path).is_some_and(|slot| slot.timer_token == token)
    }

    pub(crate) fn is_restored(&self) -> bool {
        self.restored
    }

    /// Arm a debounce for the active slot after a restore overlaid an unsaved
    /// patch. This never fires for a clean restore.
    pub(crate) fn arm_active(&mut self) -> Option<(PathBuf, u64)> {
        let path = self.active.clone()?;
        let slot = self.slots.get_mut(&path)?;
        if slot.dirty.is_empty() || slot.handle.is_none() {
            return None;
        }
        slot.timer_token = slot.timer_token.wrapping_add(1);
        slot.timer_fired = false;
        Some((path, slot.timer_token))
    }

    pub(crate) fn set_timer_task(&mut self, path: &PathBuf, task: gpui::Task<()>) {
        if let Some(slot) = self.slots.get_mut(path) {
            slot.timer_task = Some(task);
        }
    }

    /// Keep a repair newer than any queued or running save. Those jobs carry
    /// immutable patches, so only a new patch can correct what they write.
    pub(crate) fn set_effective_filter(
        &mut self,
        filter: SavedBranchFilter,
        repair_missing_refs: bool,
    ) -> Option<(PathBuf, u64)> {
        let slot = self.slots.get_mut(self.active.as_ref()?)?;
        if slot.view.branch_filter == filter {
            return None;
        }
        slot.view.branch_filter = filter.clone();
        if !repair_missing_refs {
            return None;
        }
        slot.dirty.branch_filter = Some(filter);
        slot.revision = slot.revision.wrapping_add(1);
        slot.save_failed = false;
        self.arm_active()
    }

    /// Whether the one restore for this binding was claimed but has not
    /// settled. A graph read must not start while this is true: it would read
    /// the pre-restore request and consume the epoch's only read.
    pub(crate) fn restore_pending(&self) -> bool {
        self.restore_claimed.is_some() && !self.restored
    }

    pub(crate) fn view(&self) -> SavedRepoView {
        if !self.restored {
            return SavedRepoView::default();
        }
        self.active
            .as_ref()
            .and_then(|path| self.slots.get(path))
            .map(|slot| slot.view.clone())
            .unwrap_or_default()
    }

    pub(crate) fn view_epoch(&self) -> u64 {
        self.view_epoch
    }

    pub(crate) fn columns(&self) -> ViewColumnWidths {
        self.view().columns
    }

    pub(crate) fn file_view(&self) -> FileViewType {
        self.view().file_view
    }
}

#[cfg(test)]
mod tests {
    use super::{RepoViewSlot, ViewSaveJob, ViewStateController};
    use std::path::PathBuf;
    use treering_core::types::{
        SavedBranchFilter, SavedFilterMode, SavedRepoView, ViewColumnWidths, ViewStatePatch,
    };

    fn path() -> PathBuf {
        PathBuf::from("/view-state-slot")
    }

    fn controller_with_handle() -> ViewStateController {
        let mut controller = ViewStateController::default();
        let path = path();
        controller.begin_repo(path.clone(), 1);
        let _ = controller.begin_restore(1);
        controller.adopt_restore(
            1,
            path,
            SavedRepoView::default(),
            Some(treering_core::types::RepoViewSaveHandle::for_test()),
            "fixture".into(),
        );
        controller
    }

    fn fire(controller: &mut ViewStateController, patch: ViewStatePatch) -> Option<ViewSaveJob> {
        let (token, _) = controller.note_edit(
            1,
            path(),
            "fixture".into(),
            patch,
        )?;
        controller.mark_timer_fired(path(), token)
    }

    fn columns(value: u16) -> ViewColumnWidths {
        ViewColumnWidths { author: value, date: 100, hash: 60 }
    }

    fn branches(refs: &[&[u8]]) -> SavedBranchFilter {
        SavedBranchFilter {
            mode: SavedFilterMode::Branches,
            refs: refs.iter().map(|raw| raw.to_vec()).collect(),
            globs: vec![],
        }
    }

    #[test]
    fn repaired_filter_stays_visible_and_saves_behind_older_jobs() {
        let mut controller = controller_with_handle();
        let exact = b"refs/heads/kept-\xff";
        let original = branches(&[exact, b"refs/heads/vanished"]);
        let repaired = branches(&[exact]);
        let patch = ViewStatePatch {
            branch_filter: Some(original.clone()),
            ..Default::default()
        };
        let running = fire(&mut controller, patch.clone()).unwrap();
        let queued = fire(&mut controller, patch).unwrap();
        controller.queue_job(queued.clone());

        controller.begin_repo(path(), 2);
        controller.begin_restore(2).unwrap();
        let saved = SavedRepoView { branch_filter: original, ..Default::default() };
        controller
            .adopt_restore(2, path(), saved.clone(), Some(running.handle.clone()), "fixture".into())
            .unwrap();
        let debounce = controller.set_effective_filter(repaired.clone(), true);
        assert_eq!(controller.view().branch_filter, repaired);
        let (path, token) = debounce.expect("the repair needs a corrective save");
        let corrective = controller.mark_timer_fired(path, token).unwrap();
        controller.queue_job(corrective.clone());

        controller.save_succeeded(&running, saved.clone());
        assert_eq!(controller.view().branch_filter, repaired);
        let next = controller.next_job().unwrap();
        assert!(next == queued, "the original queued job is unchanged");
        controller.save_succeeded(&next, saved);
        assert_eq!(
            controller.view().branch_filter, repaired,
            "the late stale success must not repaint"
        );

        let next = controller.next_job().unwrap();
        assert!(next == corrective);
        assert_eq!(next.patch.branch_filter, Some(repaired.clone()));
        controller.save_succeeded(&next, SavedRepoView {
            branch_filter: repaired.clone(),
            ..Default::default()
        });
        assert_eq!(controller.view().branch_filter, repaired);
        assert!(controller.arm_active().is_none());
    }

    #[test]
    fn newer_filter_edit_supersedes_a_pending_repair() {
        let mut controller = controller_with_handle();
        let running = fire(&mut controller, ViewStatePatch {
            branch_filter: Some(branches(&[b"refs/heads/vanished"])),
            ..Default::default()
        }).unwrap();
        let (path, repair_timer) = controller
            .set_effective_filter(SavedBranchFilter::default(), true)
            .expect("pending repair");

        let user_filter = branches(&[b"refs/heads/user-choice"]);
        let (user_timer, _) = controller
            .note_edit(1, path.clone(), "fixture".into(), ViewStatePatch {
                branch_filter: Some(user_filter.clone()),
                ..Default::default()
            })
            .unwrap();
        assert!(controller.mark_timer_fired(path.clone(), repair_timer).is_none());
        controller.save_failed(&running);
        assert_eq!(controller.view().branch_filter, user_filter);
        let next = controller.mark_timer_fired(path, user_timer).unwrap();
        assert_eq!(next.patch.branch_filter, Some(user_filter));
    }

    #[test]
    fn older_failure_never_overwrites_a_newer_succeeded_edit() {
        let mut controller = controller_with_handle();
        let job1 = fire(
            &mut controller,
            ViewStatePatch { columns: Some(columns(200)), ..ViewStatePatch::default() },
        )
        .expect("first job");
        let job2 = fire(
            &mut controller,
            ViewStatePatch { columns: Some(columns(250)), ..ViewStatePatch::default() },
        )
        .expect("second job");
        let job3 = fire(
            &mut controller,
            ViewStatePatch { columns: Some(columns(300)), ..ViewStatePatch::default() },
        )
        .expect("third job");

        // The oldest save failed. Its column value is superseded twice, so it
        // must not return to the retry queue and later repaint 200 over 300.
        controller.save_failed(&job1);
        let mut saved = SavedRepoView::default();
        saved.columns = columns(250);
        controller.save_succeeded(&job2, saved);
        assert_eq!(controller.view().columns, columns(300));
        let mut saved = SavedRepoView::default();
        saved.columns = columns(300);
        controller.save_succeeded(&job3, saved);
        assert_eq!(
            controller.view().columns,
            columns(300),
            "the newest value stays after every result settles"
        );
        assert_ne!(
            controller.view().columns.author,
            200,
            "the stale failed value must not repaint"
        );
    }

    #[test]
    fn failed_save_retries_only_fields_no_newer_job_or_edit_superseded() {
        let mut controller = controller_with_handle();
        let failed = fire(
            &mut controller,
            ViewStatePatch {
                columns: Some(columns(200)),
                file_view: Some(treering_core::types::FileViewType::List),
                ..ViewStatePatch::default()
            },
        )
        .expect("failed job");
        let newer = fire(
            &mut controller,
            ViewStatePatch { columns: Some(columns(250)), ..ViewStatePatch::default() },
        )
        .expect("newer job");

        controller.save_failed(&failed);
        let slot: &RepoViewSlot = controller.slots.get(&path()).expect("slot");
        assert_eq!(
            slot.dirty.columns, None,
            "the superseded column value is not retried"
        );
        assert_eq!(
            slot.dirty.file_view,
            Some(treering_core::types::FileViewType::List),
            "the field no newer job touched stays queued for the next save"
        );
        assert!(!slot.save_failed, "a newer job still owns the failure latch");
        let _ = newer;
    }

    #[test]
    fn latest_failure_keeps_the_whole_patch_for_the_next_edit() {
        let mut controller = controller_with_handle();
        let failed = fire(
            &mut controller,
            ViewStatePatch { columns: Some(columns(200)), ..ViewStatePatch::default() },
        )
        .expect("failed job");
        controller.save_failed(&failed);
        let slot = controller.slots.get(&path()).expect("slot");
        assert_eq!(slot.dirty.columns, Some(columns(200)));
        assert!(slot.save_failed);
    }
}
