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
    FileViewType, RepoViewSaveHandle, SavedBranchFilter, SavedFilterMode, SavedRepoView,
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
    /// Fields edited since the last successful save (or the last restore in a
    /// read-only window). Never cleared on a repository switch.
    dirty: ViewStatePatch,
    revision: u64,
    /// A patch handed to the save worker but not yet acknowledged. It is
    /// overlaid on reopen so an in-flight save never reverts the visible value.
    inflight: Option<(u64, ViewStatePatch)>,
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
            inflight: None,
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
        if let Some((_, inflight)) = &self.inflight {
            patch.merge(inflight.clone());
        }
        patch.merge(self.dirty.clone());
        patch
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
    /// started for it.
    pub(crate) fn begin_restore(&mut self, epoch: u64) -> Option<ViewStatePatch> {
        if epoch != self.active_epoch || self.restored || self.restore_claimed == Some(epoch) {
            return None;
        }
        let path = self.active.clone()?;
        self.restore_claimed = Some(epoch);
        Some(self.slots.get(&path).map(RepoViewSlot::overlay_patch).unwrap_or_default())
    }

    /// The restore attempt failed without a usable stored view. The one binding
    /// keeps defaults and never starts a second restore read.
    pub(crate) fn abandon_restore(&mut self, epoch: u64) {
        if epoch == self.active_epoch {
            self.restored = true;
            self.view_epoch = self.view_epoch.wrapping_add(1);
        }
    }

    /// A restore landed after its page switched away. Keep the handle with its
    /// repository slot so a pending view-only save for that repository can
    /// still finish through the captured authority; never publish its page.
    pub(crate) fn capture_stale(&mut self, path: PathBuf, handle: Option<RepoViewSaveHandle>) {
        if let Some(slot) = self.slots.get_mut(&path) {
            if slot.handle.is_none() {
                slot.handle = handle;
            }
        }
    }

    /// The current slot's unsaved fields, used when publishing an already
    /// applied restore and when the save worker needs the latest patch.
    pub(crate) fn pending_patch(&self) -> ViewStatePatch {
        self.active
            .as_ref()
            .and_then(|path| self.slots.get(path))
            .map(RepoViewSlot::overlay_patch)
            .unwrap_or_default()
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
        slot.view = view;
        slot.view.apply_patch(&slot.overlay_patch());
        if slot.handle.is_none() {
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
    /// can never be overtaken by an older one for the same repository.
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
        slot.inflight = Some((revision, patch.clone()));
        Some(ViewSaveJob {
            path,
            label: slot.label.clone(),
            handle,
            revision,
            patch,
        })
    }

    /// The one save worker completed successfully. The result is the latest
    /// merged record; newer pending edits overlay it and remain queued.
    pub(crate) fn save_succeeded(&mut self, job: &ViewSaveJob, saved: SavedRepoView) {
        let Some(slot) = self.slots.get_mut(&job.path) else {
            return;
        };
        if slot.inflight.as_ref().map(|(revision, _)| *revision) == Some(job.revision) {
            slot.inflight = None;
        }
        let pending = slot.overlay_patch();
        slot.view = saved;
        slot.view.apply_patch(&pending);
        slot.timer_fired = false;
        slot.save_failed = false;
    }

    /// A save failed. The dirty values stay in memory; the failed patch merges
    /// back under any newer edit and is retried only by the next edit or
    /// reopen. The status line attributes the failure to this repository's
    /// label in AppState.
    pub(crate) fn save_failed(&mut self, job: &ViewSaveJob) {
        let Some(slot) = self.slots.get_mut(&job.path) else {
            return;
        };
        if slot.inflight.as_ref().map(|(revision, _)| *revision) == Some(job.revision) {
            slot.inflight = None;
        }
        let newer = std::mem::take(&mut slot.dirty);
        let mut merged = job.patch.clone();
        merged.merge(newer);
        slot.dirty.merge(merged);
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

    pub(crate) fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(crate) fn token_matches(&self, path: &std::path::Path, token: u64) -> bool {
        self.slots.get(path).is_some_and(|slot| slot.timer_token == token)
    }

    pub(crate) fn is_restored(&self) -> bool {
        self.restored
    }

    pub(crate) fn dirty(&self, path: &PathBuf) -> bool {
        self.slots
            .get(path)
            .is_some_and(|slot| !slot.dirty.is_empty() && slot.handle.is_some())
    }

    pub(crate) fn timer_fired(&self, path: &PathBuf) -> bool {
        self.slots.get(path).is_some_and(|slot| slot.timer_fired)
    }

    pub(crate) fn mark_debounce_landed(&mut self, path: &PathBuf) {
        if let Some(slot) = self.slots.get_mut(path) {
            slot.timer_fired = false;
        }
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

    pub(crate) fn active_path(&self) -> Option<&PathBuf> {
        self.active.as_ref()
    }

    pub(crate) fn label(&self, path: &PathBuf) -> String {
        self.slots.get(path).map(|slot| slot.label.clone()).unwrap_or_default()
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

    pub(crate) fn handle_for_active(&self) -> Option<RepoViewSaveHandle> {
        self.active
            .as_ref()
            .and_then(|path| self.slots.get(path))
            .and_then(|slot| slot.handle.clone())
    }

    pub(crate) fn is_read_only_slot(&self) -> bool {
        self.active
            .as_ref()
            .and_then(|path| self.slots.get(path))
            .is_some_and(|slot| slot.handle.is_none())
    }
}

/// Convert a branch filter to the exact raw shape stored in `RepoState.view`.
pub(crate) fn saved_filter(
    mode: SavedFilterMode,
    raw: &[Vec<u8>],
    globs: &[String],
) -> SavedBranchFilter {
    SavedBranchFilter {
        mode,
        refs: raw.to_vec(),
        globs: globs.to_vec(),
    }
}
