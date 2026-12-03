//! The single write owner and its overlay UI.
//!
//! One context target opens a read-only menu; one chosen entry opens a dialog
//! that describes the operation and its risk. Only one action may run at a
//! time. Cancellation is a request: the worker settles first, then the UI shows
//! the trusted result. No failure path retries a write automatically.

use treering_core::types::{
    Action, ActionTarget, ActionResult, ActionStatus, Confirmation, ErrorCode, GraphResult,
    HeadKind, HeadState, ResetMode, SignatureInfo, TagDetailsRequest,
    TagType, UncommittedResetMode,
};
use treering_core::git::NativeRef;
use gpui::{
    AnyElement, AnyView, App, ClipboardItem, Context, Entity, FocusHandle, IntoElement,
    MouseButton, MouseDownEvent, Render, SharedString, Stateful, Subscription, Window, div,
    prelude::*, px, rgb, rgba,
};

use crate::app_state::{
    ActionIntent, AppEvent, AppState, ContextTarget, GraphSelectionRequest, StatusTone,
};
use crate::jobs::{JobError, JobSlot, Jobs};

use super::copy::{self, LocalActionKind};
use super::engine::{ActionEngine, LocalAction, LocalTarget, PreparedAction, RunOutcome};
use super::menu::{self, MenuCommand, MenuItem};
use super::text_field::TextField;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Idle,
    Running,
    Cancelling,
    ConfirmForce,
    Result,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub(crate) enum DialogField {
    Name,
    NewName,
    BranchName,
    Message,
}

#[derive(Clone)]
struct MenuState {
    target: ContextTarget,
    items: Vec<MenuItem>,
    prepared: std::sync::Arc<PreparedAction>,
}

#[derive(Clone)]
struct RunningAction {
    request_id: String,
    intent: LocalAction,
    prepared: std::sync::Arc<PreparedAction>,
}

#[derive(Clone)]
struct ConfirmState {
    prepared: std::sync::Arc<PreparedAction>,
    intent: LocalAction,
    result: ActionResult,
    branch: String,
}

#[derive(Clone)]
enum DialogKind {
    CheckoutBranch { raw_ref: Vec<u8> },
    CheckoutRemoteBranch { raw_ref: Vec<u8> },
    CreateBranch { target_oid: String },
    RenameBranch { raw_ref: Vec<u8>, from: String },
    DeleteBranch { raw_ref: Vec<u8>, name: String },
    Merge { target: LocalTarget },
    Rebase { target: LocalTarget },
    CheckoutCommit { oid: String },
    CherryPick { oid: String, parents: Vec<String> },
    Revert { oid: String, parents: Vec<String> },
    ResetBranch { oid: String },
    AddTag { target_oid: String },
    DeleteTag { raw_ref: Vec<u8>, name: String },
    DropCommit { oid: String },
    StashPush,
    StashApply { stash_id: String, selector: String },
    StashPop { stash_id: String, selector: String },
    StashDrop { stash_id: String, selector: String },
    StashBranch { stash_id: String, selector: String },
    ResetUncommitted,
    CleanUntracked,
    ResetFile { display_path: String, short_hash: String },
}

impl DialogKind {
    fn action_kind(&self) -> LocalActionKind {
        match self {
            Self::CheckoutBranch { .. } => LocalActionKind::CheckoutBranch,
            Self::CheckoutRemoteBranch { .. } => LocalActionKind::CheckoutRemoteBranch,
            Self::CreateBranch { .. } => LocalActionKind::CreateBranch,
            Self::RenameBranch { .. } => LocalActionKind::RenameBranch,
            Self::DeleteBranch { .. } => LocalActionKind::DeleteBranch,
            Self::Merge { .. } => LocalActionKind::Merge,
            Self::Rebase { .. } => LocalActionKind::Rebase,
            Self::CheckoutCommit { .. } => LocalActionKind::CheckoutCommit,
            Self::CherryPick { .. } => LocalActionKind::CherryPick,
            Self::Revert { .. } => LocalActionKind::Revert,
            Self::ResetBranch { .. } => LocalActionKind::ResetBranch,
            Self::AddTag { .. } => LocalActionKind::AddTag,
            Self::DeleteTag { .. } => LocalActionKind::DeleteTag,
            Self::DropCommit { .. } => LocalActionKind::DropCommit,
            Self::StashPush => LocalActionKind::StashPush,
            Self::StashApply { .. } => LocalActionKind::StashApply,
            Self::StashPop { .. } => LocalActionKind::StashPop,
            Self::StashDrop { .. } => LocalActionKind::StashDrop,
            Self::StashBranch { .. } => LocalActionKind::StashBranch,
            Self::ResetUncommitted => LocalActionKind::ResetUncommitted,
            Self::CleanUntracked => LocalActionKind::CleanUntracked,
            Self::ResetFile { .. } => LocalActionKind::ResetFileToRevision,
        }
    }
}

#[derive(Clone)]
struct DialogState {
    prepared: std::sync::Arc<PreparedAction>,
    title: &'static str,
    intent_description: Option<String>,
    kind: DialogKind,
    name: Option<Entity<TextField>>,
    new_name: Option<Entity<TextField>>,
    branch_name: Option<Entity<TextField>>,
    message: Option<Entity<TextField>>,
    checkout: bool,
    force_ack: bool,
    force_name: Option<String>,
    no_fast_forward: bool,
    squash: bool,
    no_commit: bool,
    ignore_date: bool,
    record_origin: bool,
    annotated: bool,
    reset_mode: ResetMode,
    uncommitted_mode: UncommittedResetMode,
    include_untracked: bool,
    include_directories: bool,
    reinstate_index: bool,
    parent_index: Option<u8>,
    trust_ack: bool,
    error: Option<String>,
}

impl DialogState {
    fn for_action(
        intent: &LocalAction,
        title: &'static str,
        prepared: std::sync::Arc<PreparedAction>,
        cx: &mut Context<ActionsController>,
    ) -> Option<Self> {
        let graph = prepared.graph.clone();
        let target = prepared.target.clone();
        let reset_preview = prepared.reset_file.clone();
        let mut dialog = Self {
            prepared,
            title,
            intent_description: None,
            kind: DialogKind::CheckoutCommit {
                oid: target.commit_oid().unwrap_or_default().to_string(),
            },
            name: None,
            new_name: None,
            branch_name: None,
            message: None,
            checkout: false,
            force_ack: false,
            force_name: None,
            no_fast_forward: false,
            squash: false,
            no_commit: false,
            ignore_date: false,
            record_origin: false,
            annotated: true,
            reset_mode: ResetMode::Mixed,
            uncommitted_mode: UncommittedResetMode::Mixed,
            include_untracked: false,
            include_directories: false,
            reinstate_index: true,
            parent_index: None,
            trust_ack: false,
            error: None,
        };
        match intent {
            LocalAction::CheckoutBranch { raw_ref } => {
                dialog.kind = DialogKind::CheckoutBranch {
                    raw_ref: raw_ref.clone(),
                };
            }
            LocalAction::CheckoutRemoteBranch {
                raw_ref,
                branch_name,
            } => {
                dialog.kind = DialogKind::CheckoutRemoteBranch {
                    raw_ref: raw_ref.clone(),
                };
                dialog.branch_name = Some(new_field(branch_name.clone(), "分支名称", cx));
            }
            LocalAction::CreateBranch {
                target_oid,
                name,
                checkout,
                force,
            } => {
                dialog.kind = DialogKind::CreateBranch {
                    target_oid: target_oid.clone(),
                };
                dialog.name = Some(new_field(name.clone(), "分支名称", cx));
                dialog.checkout = *checkout;
                dialog.force_ack = *force;
                dialog.force_name = force.then(|| name.clone());
            }
            LocalAction::RenameBranch { raw_ref, new_name } => {
                dialog.kind = DialogKind::RenameBranch {
                    raw_ref: raw_ref.clone(),
                    from: ref_name(&graph, raw_ref),
                };
                dialog.new_name = Some(new_field(new_name.clone(), "新分支名称", cx));
            }
            LocalAction::DeleteBranch { raw_ref, force } => {
                dialog.kind = DialogKind::DeleteBranch {
                    raw_ref: raw_ref.clone(),
                    name: ref_name(&graph, raw_ref),
                };
                dialog.force_ack = *force;
            }
            LocalAction::Merge {
                target,
                no_fast_forward,
                squash,
                no_commit,
            } => {
                dialog.kind = DialogKind::Merge {
                    target: target.clone(),
                };
                dialog.no_fast_forward = *no_fast_forward;
                dialog.squash = *squash;
                dialog.no_commit = *no_commit;
            }
            LocalAction::Rebase {
                target,
                ignore_date,
            } => {
                dialog.kind = DialogKind::Rebase {
                    target: target.clone(),
                };
                dialog.ignore_date = *ignore_date;
            }
            LocalAction::CheckoutCommit { oid } => {
                dialog.kind = DialogKind::CheckoutCommit { oid: oid.clone() };
            }
            LocalAction::CherryPick {
                oid,
                parent_index,
                record_origin,
                no_commit,
            } => {
                let parents = parents_of(&graph, oid);
                let parent_index = if parents.len() > 1 {
                    (*parent_index).or(Some(1))
                } else {
                    None
                };
                dialog.kind = DialogKind::CherryPick {
                    oid: oid.clone(),
                    parents,
                };
                dialog.parent_index = parent_index;
                dialog.record_origin = *record_origin;
                dialog.no_commit = *no_commit;
            }
            LocalAction::Revert { oid, parent_index } => {
                let parents = parents_of(&graph, oid);
                let parent_index = if parents.len() > 1 {
                    (*parent_index).or(Some(1))
                } else {
                    None
                };
                dialog.kind = DialogKind::Revert {
                    oid: oid.clone(),
                    parents,
                };
                dialog.parent_index = parent_index;
            }
            LocalAction::ResetBranch { oid, mode } => {
                dialog.kind = DialogKind::ResetBranch { oid: oid.clone() };
                dialog.reset_mode = *mode;
            }
            LocalAction::AddTag {
                target_oid,
                name,
                tag_type,
                message,
                force,
            } => {
                dialog.kind = DialogKind::AddTag {
                    target_oid: target_oid.clone(),
                };
                dialog.name = Some(new_field(name.clone(), "标签名称", cx));
                dialog.annotated = *tag_type == TagType::Annotated;
                dialog.message =
                    Some(new_multiline_field(message.clone(), "标签消息", cx));
                dialog.force_ack = *force;
                dialog.force_name = force.then(|| name.clone());
            }
            LocalAction::DeleteTag { raw_ref } => {
                dialog.kind = DialogKind::DeleteTag {
                    raw_ref: raw_ref.clone(),
                    name: ref_name(&graph, raw_ref),
                };
            }
            LocalAction::DropCommit { oid } => {
                dialog.kind = DialogKind::DropCommit { oid: oid.clone() };
            }
            LocalAction::StashPush {
                message,
                include_untracked,
            } => {
                dialog.kind = DialogKind::StashPush;
                dialog.message = Some(new_field(message.clone(), "stash 消息", cx));
                dialog.include_untracked = *include_untracked;
            }
            LocalAction::StashApply {
                stash_id,
                reinstate_index,
            } => {
                dialog.kind = DialogKind::StashApply {
                    stash_id: stash_id.clone(),
                    selector: stash_selector(&graph, stash_id),
                };
                dialog.reinstate_index = *reinstate_index;
            }
            LocalAction::StashPop {
                stash_id,
                reinstate_index,
            } => {
                dialog.kind = DialogKind::StashPop {
                    stash_id: stash_id.clone(),
                    selector: stash_selector(&graph, stash_id),
                };
                dialog.reinstate_index = *reinstate_index;
            }
            LocalAction::StashDrop { stash_id } => {
                dialog.kind = DialogKind::StashDrop {
                    stash_id: stash_id.clone(),
                    selector: stash_selector(&graph, stash_id),
                };
            }
            LocalAction::StashBranch {
                stash_id,
                branch_name,
            } => {
                dialog.kind = DialogKind::StashBranch {
                    stash_id: stash_id.clone(),
                    selector: stash_selector(&graph, stash_id),
                };
                dialog.name = Some(new_field(branch_name.clone(), "分支名称", cx));
            }
            LocalAction::ResetUncommitted { mode } => {
                dialog.kind = DialogKind::ResetUncommitted;
                dialog.uncommitted_mode = *mode;
            }
            LocalAction::CleanUntracked { directories } => {
                dialog.kind = DialogKind::CleanUntracked;
                dialog.include_directories = *directories;
            }
            LocalAction::ResetFileToRevision {
                details_id,
                file_id,
            } => {
                let preview = reset_preview.as_ref()
                    .filter(|preview| preview.details_id == *details_id && preview.file_id == *file_id);
                let Some(preview) = preview else {
                    return None;
                };
                dialog.kind = DialogKind::ResetFile {
                    display_path: treering_core::git::display_bytes(&preview.path).0,
                    short_hash: short_hash(&preview.commit_oid),
                };
            }
        }
        Some(dialog)
    }

    fn kind(&self) -> LocalActionKind {
        self.kind.action_kind()
    }
}

fn new_field(
    initial: impl Into<SharedString>,
    placeholder: &str,
    cx: &mut Context<ActionsController>,
) -> Entity<TextField> {
    cx.new(|cx| TextField::new(initial, placeholder.to_string(), cx))
}

fn new_multiline_field(
    initial: impl Into<SharedString>,
    placeholder: &str,
    cx: &mut Context<ActionsController>,
) -> Entity<TextField> {
    cx.new(|cx| {
        TextField::new_multiline(initial, placeholder.to_string(), "treering-action-tag-message", cx)
    })
}

fn short_hash(oid: &str) -> String {
    oid.chars().take(7).collect()
}

fn ref_name(graph: &GraphResult, raw: &[u8]) -> String {
    let (kind, short) = if let Some(short) = raw.strip_prefix(b"refs/heads/") {
        (treering_core::types::RefType::Head, short)
    } else if let Some(short) = raw.strip_prefix(b"refs/remotes/") {
        (treering_core::types::RefType::Remote, short)
    } else if let Some(short) = raw.strip_prefix(b"refs/tags/") {
        (treering_core::types::RefType::Tag, short)
    } else {
        return String::from_utf8_lossy(raw).to_string();
    };
    let name = treering_core::git::display_bytes(short).0;
    graph
        .refs
        .iter()
        .find(|reference| reference.r#type == kind && reference.name == name)
        .map(|reference| reference.name.clone())
        .unwrap_or_else(|| String::from_utf8_lossy(raw).to_string())
}

fn parents_of(graph: &GraphResult, oid: &str) -> Vec<String> {
    graph
        .commits
        .iter()
        .find(|commit| commit.hash == oid)
        .map(|commit| commit.parents.clone())
        .unwrap_or_default()
}

fn stash_selector(graph: &GraphResult, stash_id: &str) -> String {
    graph
        .commits
        .iter()
        .find_map(|commit| {
            commit
                .stash
                .as_ref()
                .filter(|entry| entry.stash_id == stash_id)
                .map(|entry| entry.selector.clone())
        })
        .unwrap_or_default()
}

fn target_label(graph: &GraphResult, target: &LocalTarget) -> String {
    match target {
        LocalTarget::Ref(raw) => ref_name(graph, raw),
        LocalTarget::Commit(oid) => short_hash(oid),
    }
}

fn raw_name(kind: treering_core::types::RefType, name: &str) -> Vec<u8> {
    let prefix = match kind {
        treering_core::types::RefType::Head => "refs/heads/",
        treering_core::types::RefType::Remote => "refs/remotes/",
        treering_core::types::RefType::Tag => "refs/tags/",
    };
    let mut raw = prefix.as_bytes().to_vec();
    raw.extend_from_slice(name.as_bytes());
    raw
}

#[derive(Clone)]
struct TagDetailsState {
    tag_name: String,
    tag_oid: String,
    commit_oid: String,
    annotated: bool,
    tagger: Option<(String, String, i64)>,
    message: String,
    signed: bool,
    signature: Option<SignatureInfo>,
    signature_unavailable: Option<String>,
    warnings: Vec<treering_core::types::Warning>,
}

pub(crate) struct ActionsController {
    state: Entity<AppState>,
    engine: std::sync::Arc<ActionEngine>,
    jobs: Jobs,
    slot: JobSlot,
    preview_slot: JobSlot,
    details_slot: JobSlot,
    preview_pending: Option<(u64, u64)>,
    details_pending: Option<(u64, u64)>,
    _state_subscription: Subscription,
    _state_observer: Subscription,
    _intent_subscription: Subscription,
    menu: Option<MenuState>,
    dialog: Option<DialogState>,
    tag_details: Option<TagDetailsState>,
    phase: Phase,
    result: Option<ActionResult>,
    error: Option<String>,
    cancel_note: Option<String>,
    current: Option<RunningAction>,
    confirm: Option<ConfirmState>,
    next_request: u64,
    focus_handle: FocusHandle,
    return_focus: Option<FocusHandle>,
    modal_focus_pending: bool,
    focus_restore_pending: bool,
}

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ActionsController::new(state, cx)).into()
}

impl ActionsController {
    #[allow(dead_code)]
    fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let engine = match state.read_with(cx, |state, _| state.session()) {
            Some(session) => ActionEngine::for_session(session, cx.background_executor().clone()),
            None => ActionEngine::production(cx.background_executor().clone()),
        };
        Self::assemble(state, std::sync::Arc::new(engine), cx)
    }

    #[cfg(test)]
    pub(crate) fn new_with_engine(
        state: Entity<AppState>,
        engine: std::sync::Arc<ActionEngine>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::assemble(state, engine, cx)
    }

    fn assemble(
        state: Entity<AppState>,
        engine: std::sync::Arc<ActionEngine>,
        cx: &mut Context<Self>,
    ) -> Self {
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let observer = state.clone();
        let _state_subscription =
            cx.subscribe(&observer, |this, _state, event: &ContextTarget, cx| {
                this.on_context(event.clone(), cx);
            });
        let _state_observer = cx.observe(&observer, |this, state, cx| {
            let state = state.read(cx);
            let key = (state.repo_epoch(), state.graph_revision());
            this.graph_changed(key, cx);
            if this.menu.is_some() || this.dialog.is_some() || this.confirm.is_some() {
                cx.notify();
            }
        });
        let _intent_subscription = cx.subscribe(
            &observer,
            |this, _state, event: &AppEvent, cx| {
                if let AppEvent::ActionRequested(intent) = event {
                    this.on_action_intent(intent.clone(), cx);
                }
            },
        );
        Self {
            state,
            engine,
            jobs,
            slot: JobSlot::default(),
            preview_slot: JobSlot::default(),
            details_slot: JobSlot::default(),
            preview_pending: None,
            details_pending: None,
            _state_subscription,
            _state_observer,
            _intent_subscription,
            menu: None,
            dialog: None,
            tag_details: None,
            phase: Phase::Idle,
            result: None,
            error: None,
            cancel_note: None,
            current: None,
            confirm: None,
            next_request: 1,
            focus_handle: cx.focus_handle(),
            return_focus: None,
            modal_focus_pending: false,
            focus_restore_pending: false,
        }
    }

    fn on_context(&mut self, target: ContextTarget, cx: &mut Context<Self>) {
        // T10 owns the stash and uncommitted menus; this path must forward
        // every context target so those rows keep their explicit actions.
        self.prepare_target(target, None, None, cx);
    }

    fn prepare_target(&mut self, target: ContextTarget, intent: Option<ActionIntent>, reset_file: Option<(String, String)>, cx: &mut Context<Self>) {
        if matches!(
            self.phase,
            Phase::Running | Phase::Cancelling | Phase::ConfirmForce
        ) || self.dialog.is_some()
        {
            return;
        }
        if !self.target_is_current(&target, cx) {
            return;
        }
        // Read-only and stale state never suppress the menu itself: copy and
        // tag-details reads must stay available. Only write entries are disabled
        // by the builder, and final admission refuses before Git runs.
        let (path, options, displayed, session, repo, core_graph, display_path) =
            self.state.read_with(cx, |state, _| {
                (
                    state.requested_path().to_path_buf(),
                    state.graph_query().options.clone(),
                    displayed_ref(state, &target),
                    state.session(),
                    state.repo_session().cloned(),
                    state.core_graph(),
                    state.requested_path().display().to_string(),
                )
            });
        let engine = self.engine.clone();
        self.menu = None;
        self.modal_focus_pending = false;
        self.focus_restore_pending = true;
        self.preview_pending = Some(target_key(&target));
        let reset_key = reset_file.clone();
        self.preview_slot.start(&self.jobs, cx, move |cancel| {
            let reset_pair = reset_key.as_ref().map(|(details, file)| (details.as_str(), file.as_str()));
            match (session, repo, core_graph) {
                (Some(session), Some(repo), Some(core_graph)) => engine.prepare_retained(
                    &session,
                    &repo,
                    core_graph,
                    path,
                    display_path,
                    &target,
                    displayed,
                    reset_pair,
                    cancel,
                ),
                _ => engine.prepare(&path, &options, &target, displayed, reset_pair, cancel),
            }
        }, move |this, result, cx| {
            let Some(key) = this.preview_pending.take() else { return; };
            if this.state.read_with(cx, |s, _| (s.repo_epoch(), s.graph_revision())) != key { return; }
            match result {
                Ok(Ok(prepared)) => match intent {
                    Some(intent) => this.install_intent(prepared, intent, cx),
                    None => this.install_menu(prepared, cx),
                },
                Ok(Err(error)) => this.preview_error(error.message, cx),
                Err(JobError::Spawn(error)) => this.preview_error(error, cx),
                Err(JobError::Disconnected) => this.preview_error(copy::UNCERTAIN.into(), cx),
                Err(JobError::Shutdown) => {}
            }
        });
        cx.notify();
    }

    fn preview_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.result = None;
        self.error = Some(message);
        self.phase = Phase::Error;
        cx.notify();
    }

    fn install_menu(&mut self, prepared: std::sync::Arc<PreparedAction>, cx: &mut Context<Self>) {
        let target = prepared.target.clone();
        let (request, stale, read_only) = self.state.read_with(cx, |state, _| {
            (
                state.graph_request().clone(),
                state.graph_stale(),
                state.storage_mode() == crate::app_state::StorageMode::ReadOnly,
            )
        });
        let mut items = menu::build(&prepared.graph, &target, &request, stale, read_only);
        if let Err(error) = &prepared.workspace {
            for item in &mut items {
                if matches!(item.command, MenuCommand::Write(_)) && item.disabled_reason.is_none() {
                    item.disabled_reason = Some(error.message.clone());
                }
            }
        }
        if items.is_empty() {
            return;
        }
        self.menu = Some(MenuState {
            target,
            items,
            prepared,
        });
        self.modal_focus_pending = true;
        self.focus_restore_pending = false;
        self.result = None;
        self.error = None;
        self.cancel_note = None;
        self.phase = Phase::Idle;
        cx.notify();
    }

    fn graph_changed(&mut self, key: (u64, u64), cx: &mut Context<Self>) {
        if self.preview_pending.is_some_and(|pending| pending != key) {
            self.preview_pending = None;
            self.preview_slot.invalidate();
        }
        if self.details_pending.is_some_and(|pending| pending != key) {
            self.details_pending = None;
            self.details_slot.invalidate();
            self.tag_details = None;
        }
        let target = self.menu.as_ref().map(|s| &s.prepared.target)
            .or_else(|| self.dialog.as_ref().map(|s| &s.prepared.target))
            .or_else(|| self.confirm.as_ref().map(|s| &s.prepared.target));
        if target.is_some_and(|t| target_key(t) != key) {
            self.focus_restore_pending = target.is_some_and(|t| t.repo_epoch == key.0);
            if !self.focus_restore_pending { self.return_focus = None; }
            self.modal_focus_pending = false;
            self.menu = None;
            self.dialog = None;
            self.finish_force_confirmation(cx);
            self.phase = Phase::Idle;
            cx.notify();
        } else if self.current.as_ref().is_some_and(|run| run.prepared.target.repo_epoch != key.0) {
            self.modal_focus_pending = false;
            self.focus_restore_pending = false;
            self.return_focus = None;
            cx.notify();
        }
    }

    fn on_action_intent(&mut self, intent: ActionIntent, cx: &mut Context<Self>) {
        let reset_file = match &intent.action {
            Action::ResetFileToRevision { details_id, file_id } => {
                Some((details_id.clone(), file_id.clone()))
            }
            _ => None,
        };
        let target = self.state.read_with(cx, |state, _| {
            if !state.action_target_is_current(&intent) || state.session().is_none() || state.repo_session().is_none() { return None; }
            let raw_ref = match action_ref_id(&intent.action) {
                Some(id) => Some(state.core_graph()?.refs.iter().zip(state.native_refs())
                    .find(|(r, native)| r.ref_id == id && native.commit_oid.as_deref() == intent.target.commit_oid())?.1.raw_name.clone()),
                None => None,
            };
            Some(ContextTarget { repo_epoch: intent.repo_epoch, graph_revision: intent.graph_revision,
                target: intent.target.clone(), raw_ref, position: Default::default() })
        });
        if let Some(target) = target {
            self.prepare_target(target, Some(intent), reset_file, cx);
        } else {
            self.preview_error(copy::STALE.to_string(), cx);
        }
    }

    fn install_intent(&mut self, prepared: std::sync::Arc<PreparedAction>, intent: ActionIntent, cx: &mut Context<Self>) {
        let local = match prepared.localize(intent.action) {
            Ok(local) => local,
            Err(error) => { self.preview_error(error.message, cx); return; }
        };
        let (request, stale, read_only) = self.state.read_with(cx, |state, _| {
            (
                state.graph_request().clone(),
                state.graph_stale(),
                state.storage_mode() == crate::app_state::StorageMode::ReadOnly,
            )
        });
        let reset_file_intent = matches!(local, LocalAction::ResetFileToRevision { .. });
        let item = if reset_file_intent {
            // A reset-file request is issued by the details panel, not by a
            // row context menu; its binding lives in the prepared authority.
            MenuItem {
                label: "恢复文件",
                command: MenuCommand::Write(LocalAction::ResetFileToRevision {
                    details_id: String::new(),
                    file_id: String::new(),
                }),
                disabled_reason: None,
            }
        } else {
            let item = menu::build(&prepared.graph, &prepared.target, &request, stale, read_only).into_iter()
                .find(|item| match &item.command {
                    MenuCommand::Write(action) => std::mem::discriminant(action) == std::mem::discriminant(&local),
                    _ => false,
                });
            let Some(item) = item else { self.preview_error(copy::STALE.to_string(), cx); return; };
            item
        };
        if let Some(reason) = item.disabled_reason { self.preview_error(reason, cx); return; }
        // All currently supported writes require an explicit trust acknowledgement.
        // A false needs_dialog can never suppress that existing confirmation.
        self.dialog = DialogState::for_action(&local, item.label, prepared, cx);
        if self.dialog.is_none() {
            self.preview_error(copy::STALE.to_string(), cx);
            return;
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.intent_description = Some(if intent.needs_dialog { intent.description } else {
                format!("{} — confirmation required", intent.description)
            });
        }
        self.phase = Phase::Idle;
        self.result = None;
        self.error = None;
        self.cancel_note = None;
        self.modal_focus_pending = true;
        self.focus_restore_pending = false;
        cx.notify();
    }

    fn restore_focus(&mut self, window: &mut Window) {
        if self.menu.is_none()
            && self.dialog.is_none()
            && self.confirm.is_none()
            && self.tag_details.is_none()
            && !matches!(
                self.phase,
                Phase::Running | Phase::Cancelling
            )
        {
            if let Some(handle) = self.return_focus.take() {
                window.focus(&handle);
            }
        }
    }

    fn first_field_focus(&self, cx: &App) -> Option<FocusHandle> {
        let dialog = self.dialog.as_ref()?;
        dialog
            .name
            .as_ref()
            .or(dialog.new_name.as_ref())
            .or(dialog.branch_name.as_ref())
            .or(dialog.message.as_ref())
            .map(|field| field.read(cx).focus_handle())
    }

    fn choose_menu_item(
        &mut self,
        target: ContextTarget,
        item: MenuItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        // Stale/read-only are reflected as `disabled_reason` on write items by
        // the builder; re-check here as well because the graph can become stale
        // while the menu is open. Copy, tag details and branch-filter reads
        // still dispatch normally.
        let write_blocked = matches!(&item.command, MenuCommand::Write(_)).then(|| {
            self.state.read_with(cx, |state, _| {
                if state.graph_stale() {
                    Some(crate::app_state::STALE_WRITE_GUIDANCE.to_string())
                } else if state.storage_mode() == crate::app_state::StorageMode::ReadOnly {
                    Some(copy::READ_ONLY.to_string())
                } else {
                    None
                }
            })
        }).flatten();
        if let Some(reason) = write_blocked {
            self.menu = Some(menu);
            self.error = Some(reason);
            self.phase = Phase::Error;
            cx.notify();
            return;
        }
        if item.disabled_reason.is_some() || !self.prepared_is_current(&menu.prepared, cx) {
            self.dialog = None;
            self.phase = Phase::Idle;
            self.error = Some(copy::STALE.to_string());
            self.restore_focus(window);
            cx.notify();
            return;
        }
        let _ = target;
        match item.command {
            MenuCommand::Write(action) => {
                self.dialog = DialogState::for_action(&action, item.label, menu.prepared, cx);
                self.modal_focus_pending = true;
                if self.dialog.is_none() {
                    self.error = Some(copy::STALE.to_string());
                    self.restore_focus(window);
                }
                self.phase = Phase::Idle;
                self.result = None;
                self.cancel_note = None;
            }
            MenuCommand::Copy(kind) => {
                cx.write_to_clipboard(ClipboardItem::new_string(kind.text().to_string()));
                self.phase = Phase::Idle;
                self.restore_focus(window);
            }
            MenuCommand::TagDetails => {
                self.open_tag_details(menu.prepared, cx);
            }
            MenuCommand::BranchFilter { raw_ref, select } => {
                self.apply_branch_filter(raw_ref, select, cx);
                self.phase = Phase::Idle;
                self.restore_focus(window);
            }
        }
        cx.notify();
    }

    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.restore_focus(window);
        cx.notify();
    }

    fn apply_branch_filter(&mut self, raw_ref: Vec<u8>, select: bool, cx: &mut Context<Self>) {
        if !select {
            let mut request = self.state.read_with(cx, |state, _| state.graph_request().clone());
            request.selection = GraphSelectionRequest::All;
            self.state.update(cx, |state, cx| state.set_graph_request(request, cx));
            return;
        }
        // The ref id must come from the retained core page, never from a
        // display label. A ref absent from this page cannot be selected.
        let request = self.state.read_with(cx, |state, _| {
            let core = state.core_graph()?;
            let reference = core.refs.iter()
                .zip(state.native_refs())
                .find(|(_, native)| native.raw_name == raw_ref)?
                .0;
            let mut request = state.graph_request().clone();
            request.selection = GraphSelectionRequest::Branches {
                ref_ids: vec![reference.ref_id.clone()],
                names: Vec::new(),
                globs: Vec::new(),
            };
            Some(request)
        });
        match request {
            Some(request) => {
                self.state.update(cx, |state, cx| state.set_graph_request(request, cx));
            }
            None => {
                self.state.update(cx, |state, cx| {
                    state.post_status(copy::STALE, StatusTone::Error, cx);
                });
            }
        }
    }

    fn open_tag_details(
        &mut self,
        prepared: std::sync::Arc<PreparedAction>,
        cx: &mut Context<Self>,
    ) {
        let Some(ref_id) = prepared.target_ref_id.clone() else {
            self.preview_error(copy::STALE.to_string(), cx);
            return;
        };
        let reference = prepared.graph.refs.iter()
            .find(|reference| {
                reference.r#type == treering_core::types::RefType::Tag
                    && reference.ref_id == ref_id
            });
        let Some(reference) = reference else {
            self.preview_error(copy::STALE.to_string(), cx);
            return;
        };
        let annotated = reference.annotated;
        self.details_pending = Some(target_key(&prepared.target));
        let request_id = format!("tag_details_{}", self.next_request);
        self.next_request = self.next_request.wrapping_add(1);
        let request = TagDetailsRequest {
            request_id,
            repo_id: prepared.repo_id.clone(),
            query_id: prepared.query_id.clone(),
            ref_id,
        };
        self.details_slot.start(&self.jobs, cx, move |_| {
            // The fallback preview owns its temporary service and query.
            let result = prepared.service.get_tag_details(request);
            drop(prepared);
            result
        }, move |this, result, cx| {
            let Some(key) = this.details_pending.take() else { return; };
            if this.state.read_with(cx, |state, _| (state.repo_epoch(), state.graph_revision())) != key {
                return;
            }
            match result {
                Ok(Ok(details)) => {
                    this.tag_details = Some(TagDetailsState {
                        tag_name: details.name,
                        tag_oid: details.tag_oid,
                        commit_oid: details.commit_oid,
                        annotated,
                        tagger: if details.tagger.is_empty() {
                            None
                        } else {
                            Some((details.tagger, details.tagger_email, details.tagger_date))
                        },
                        message: details.message,
                        signed: details.signed,
                        signature: details.signature,
                        signature_unavailable: details.warnings.iter()
                            .find(|warning| warning.code == "signatureUnavailable")
                            .map(|warning| warning.message.clone()),
                        warnings: details.warnings,
                    });
                    this.phase = Phase::Idle;
                    this.modal_focus_pending = true;
                    this.focus_restore_pending = false;
                }
                Ok(Err(error)) => {
                    this.error = Some(error.message);
                    this.phase = Phase::Error;
                    this.focus_restore_pending = true;
                }
                Err(JobError::Spawn(error)) => {
                    this.error = Some(error);
                    this.phase = Phase::Error;
                    this.focus_restore_pending = true;
                }
                Err(JobError::Disconnected) => {
                    this.error = Some(copy::UNCERTAIN.to_string());
                    this.phase = Phase::Error;
                    this.focus_restore_pending = true;
                }
                Err(JobError::Shutdown) => {}
            }
            cx.notify();
        });
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase == Phase::Running || self.phase == Phase::Cancelling {
            return;
        }
        self.dialog = None;
        self.phase = Phase::Idle;
        self.restore_focus(window);
        cx.notify();
    }

    fn start_action(
        &mut self,
        prepared: std::sync::Arc<PreparedAction>,
        intent: LocalAction,
        cx: &mut Context<Self>,
    ) -> Result<(), ()> {
        if self.phase != Phase::Idle {
            self.error = Some(copy::BLOCKED.to_string());
            cx.notify();
            return Err(());
        }
        if self.state.read(cx).graph_stale() {
            self.error = Some(crate::app_state::STALE_WRITE_GUIDANCE.to_string());
            cx.notify();
            return Err(());
        }
        if self.state.read(cx).storage_mode() == crate::app_state::StorageMode::ReadOnly {
            self.error = Some(copy::READ_ONLY.to_string());
            cx.notify();
            return Err(());
        }
        if !self.prepared_is_current(&prepared, cx) {
            self.error = Some(copy::STALE.to_string());
            cx.notify();
            return Err(());
        }
        if let Err(error) = prepared.verify_intent(&intent) {
            self.error = Some(error.message);
            cx.notify();
            return Err(());
        }
        let engine = self.engine.clone();
        self.preview_pending = None;
        self.preview_slot.invalidate();
        let request_id = format!("act_{}", self.next_request);
        self.next_request = self.next_request.wrapping_add(1);
        self.phase = Phase::Running;
        self.state.update(cx, |state, cx| state.set_action_running(true, cx));
        self.current = Some(RunningAction {
            request_id: request_id.clone(),
            intent: intent.clone(),
            prepared: prepared.clone(),
        });
        self.menu = None;
        self.dialog = None;
        self.confirm = None;
        self.result = None;
        self.error = None;
        self.cancel_note = None;
        self.modal_focus_pending = true;
        let jobs = self.jobs.clone();
        self.slot.start(
            &jobs,
            cx,
            move |cancel| engine.run(prepared, request_id, intent, &cancel),
            |this, result, cx| this.deliver(result, cx),
        );
        cx.notify();
        Ok(())
    }

    fn deliver(&mut self, outcome: Result<RunOutcome, JobError>, cx: &mut Context<Self>) {
        let Some(current) = self.current.take() else {
            return;
        };
        let epoch = current.prepared.target.repo_epoch;
        self.cancel_note = None;
        let live_epoch = self.state.read_with(cx, |state, _| state.repo_epoch());
        if live_epoch != epoch {
            self.state.update(cx, |s, cx| s.finish_action(epoch, false, cx));
            self.phase = Phase::Idle;
            self.result = None;
            self.error = None;
            self.return_focus = None;
            self.modal_focus_pending = false;
            cx.notify();
            return;
        }
        self.modal_focus_pending = false;
        let refresh_needed = match outcome {
            Ok(RunOutcome::Completed(result)) => {
                if result.status == ActionStatus::ConfirmationRequired {
                    if !self.prepared_is_current(&current.prepared, cx) {
                        self.state.update(cx, |s, cx| s.finish_action(epoch, false, cx));
                        self.preview_error(copy::STALE.into(), cx);
                        self.focus_restore_pending = true;
                        return;
                    }
                    if let Some(Confirmation::ForceDeleteBranch { branch }) =
                        result.confirmation.clone()
                    {
                        self.confirm = Some(ConfirmState {
                            prepared: current.prepared,
                            intent: current.intent,
                            result,
                            branch,
                        });
                        self.phase = Phase::ConfirmForce;
                        self.modal_focus_pending = true;
                        cx.notify();
                        return;
                    }
                }
                let refresh = result.refresh && result.status != ActionStatus::ConfirmationRequired;
                self.result = Some(result);
                self.phase = Phase::Result;
                refresh
            }
            Ok(RunOutcome::CancelledBeforeStart) => {
                self.result = Some(cancelled_result());
                self.phase = Phase::Result;
                false
            }
            Ok(RunOutcome::Failed(error)) => {
                let refresh = matches!(error.code, ErrorCode::RepositoryChanged | ErrorCode::StaleSession);
                self.phase = Phase::Error;
                self.error = Some(error.message);
                refresh
            }
            Err(JobError::Shutdown) => {
                self.phase = Phase::Idle;
                false
            }
            Err(JobError::Spawn(message)) => {
                self.phase = Phase::Error;
                self.error = Some(message);
                false
            }
            Err(JobError::Disconnected) => {
                // The worker may have written before it panicked. The outcome
                // is unconfirmed, so re-read instead of trusting the old graph.
                self.phase = Phase::Error;
                self.error = Some(copy::UNCERTAIN.to_string());
                true
            }
        };
        self.state.update(cx, |s, cx| s.finish_action(epoch, refresh_needed, cx));
        self.focus_restore_pending = true;
        cx.notify();
    }

    fn cancel(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let restore = matches!(self.phase, Phase::ConfirmForce | Phase::Result | Phase::Error);
        match self.phase {
            Phase::Running => {
                self.phase = Phase::Cancelling;
                self.slot.request_cancel();
                if let Some(current) = &self.current {
                    match current.prepared.cancel(&current.request_id) {
                        Ok(true) => {}
                        Ok(false) => {
                            self.cancel_note = Some(copy::CANCEL_NOT_MATCHED.to_string());
                        }
                        Err(error) => {
                            self.cancel_note = Some(error.message);
                        }
                    }
                }
                cx.notify();
            }
            Phase::ConfirmForce => {
                self.finish_force_confirmation(cx);
                self.phase = Phase::Idle;
                self.result = None;
                cx.notify();
            }
            Phase::Result | Phase::Error => {
                self.result = None;
                self.error = None;
                self.phase = Phase::Idle;
                cx.notify();
            }
            Phase::Idle | Phase::Cancelling => {}
        }
        if restore {
            if let Some(window) = window {
                self.restore_focus(window);
            }
        }
    }

    fn confirm_force(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).graph_stale() {
            cx.notify();
            return;
        }
        let Some(confirm) = self.confirm.take() else {
            return;
        };
        let epoch = confirm.prepared.target.repo_epoch;
        let LocalAction::DeleteBranch { raw_ref, .. } = confirm.intent else {
            self.state.update(cx, |s, cx| s.finish_action(epoch, false, cx));
            self.phase = Phase::Idle;
            cx.notify();
            return;
        };
        self.phase = Phase::Idle;
        self.result = None;
        let intent = LocalAction::DeleteBranch {
            raw_ref,
            force: true,
        };
        if self.start_action(confirm.prepared, intent, cx).is_err() {
            self.state.update(cx, |s, cx| s.finish_action(epoch, false, cx));
            self.phase = Phase::Error;
            self.focus_restore_pending = true;
        }
    }

    fn finish_force_confirmation(&mut self, cx: &mut Context<Self>) {
        if let Some(confirm) = self.confirm.take() {
            let epoch = confirm.prepared.target.repo_epoch;
            self.state.update(cx, |s, cx| s.finish_action(epoch, false, cx));
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.result = None;
        self.error = None;
        self.finish_force_confirmation(cx);
        self.phase = Phase::Idle;
        self.restore_focus(window);
        cx.notify();
    }

    fn target_is_current(&self, target: &ContextTarget, cx: &App) -> bool {
        self.state.read_with(cx, |s, _| (s.repo_epoch(), s.graph_revision())) == target_key(target)
    }

    fn prepared_is_current(&self, prepared: &PreparedAction, cx: &App) -> bool {
        self.target_is_current(&prepared.target, cx)
    }

    fn submit_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.clone() else {
            return;
        };
        if self.phase != Phase::Idle {
            return;
        }
        if self.state.read(cx).graph_stale() {
            self.set_dialog_error(crate::app_state::STALE_WRITE_GUIDANCE, cx);
            return;
        }
        if self.state.read(cx).storage_mode() == crate::app_state::StorageMode::ReadOnly {
            self.set_dialog_error(copy::READ_ONLY, cx);
            return;
        }
        if !self.prepared_is_current(&dialog.prepared, cx) {
            self.set_dialog_error(copy::STALE, cx);
            return;
        }
        let errors = validate_dialog(&dialog, &dialog.prepared.graph, cx);
        if !errors.is_empty() {
            self.set_dialog_error(&errors.join(" "), cx);
            return;
        }
        let Some(intent) = build_intent(&dialog, &dialog.prepared.graph, cx) else {
            self.set_dialog_error(copy::FIX_FIELDS, cx);
            return;
        };
        if self.start_action(dialog.prepared.clone(), intent, cx).is_ok() {
            self.dialog = None;
            cx.notify();
        }
    }

    fn set_dialog_error(&mut self, message: &str, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.error = Some(message.to_string());
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    #[cfg(test)]
    pub(crate) fn result(&self) -> Option<&ActionResult> {
        self.result.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn confirm_branch(&self) -> Option<&str> {
        self.confirm.as_ref().map(|confirm| confirm.branch.as_str())
    }

    #[cfg(test)]
    pub(crate) fn start_for_test(
        &mut self,
        target: ContextTarget,
        intent: LocalAction,
        cx: &mut Context<Self>,
    ) -> Result<(), ()> {
        let prepared = match self.prepare_for_test(&target, cx) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.error = Some(error.message);
                self.phase = Phase::Error;
                cx.notify();
                return Err(());
            }
        };
        self.start_action(prepared, intent, cx)
    }

    #[cfg(test)]
    pub(crate) fn prepared_for_test(
        &self,
        target: ContextTarget,
        cx: &App,
    ) -> Option<std::sync::Arc<PreparedAction>> {
        self.prepare_for_test(&target, cx).ok()
    }

    #[cfg(test)]
    fn prepare_for_test(&self, target: &ContextTarget, cx: &App) -> Result<std::sync::Arc<PreparedAction>, treering_core::types::AppError> {
        let s = self.state.read(cx);
        match (s.session(), s.repo_session().cloned(), s.core_graph()) {
            (Some(session), Some(repo), Some(core_graph)) => self.engine.prepare_retained(
                &session,
                &repo,
                core_graph,
                s.requested_path().to_path_buf(),
                s.requested_path().display().to_string(),
                target,
                displayed_ref(s, target),
                None,
                Default::default(),
            ),
            _ => self.engine.prepare(
                s.requested_path(),
                &s.graph_query().options,
                target,
                displayed_ref(s, target),
                None,
                Default::default(),
            ),
        }
    }

    #[cfg(test)]
    fn prepare_for_test_with_reset(&self, target: &ContextTarget, reset: Option<(String, String)>, cx: &App) -> Result<std::sync::Arc<PreparedAction>, treering_core::types::AppError> {
        let s = self.state.read(cx);
        let reset_pair = reset.as_ref().map(|(details, file)| (details.as_str(), file.as_str()));
        match (s.session(), s.repo_session().cloned(), s.core_graph()) {
            (Some(session), Some(repo), Some(core_graph)) => self.engine.prepare_retained(
                &session,
                &repo,
                core_graph,
                s.requested_path().to_path_buf(),
                s.requested_path().display().to_string(),
                target,
                displayed_ref(s, target),
                reset_pair,
                Default::default(),
            ),
            _ => self.engine.prepare(
                s.requested_path(),
                &s.graph_query().options,
                target,
                displayed_ref(s, target),
                reset_pair,
                Default::default(),
            ),
        }
    }

    #[cfg(test)]
    pub(crate) fn start_prepared_for_test(
        &mut self,
        prepared: std::sync::Arc<PreparedAction>,
        intent: LocalAction,
        cx: &mut Context<Self>,
    ) -> Result<(), ()> {
        self.start_action(prepared, intent, cx)
    }

    #[cfg(test)]
    pub(crate) fn cancel_for_test(&mut self, cx: &mut Context<Self>) {
        self.cancel(None, cx);
    }

    #[cfg(test)]
    pub(crate) fn focus_handle_for_test(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    #[cfg(test)]
    pub(crate) fn open_menu_for_test(&mut self, target: ContextTarget, cx: &mut Context<Self>) {
        match self.prepare_for_test(&target, cx) {
            Ok(prepared) => self.install_menu(prepared, cx),
            Err(error) => self.preview_error(error.message, cx),
        }
    }

    /// Open the menu for a stash or uncommitted row with a graph page that was
    /// prepared with those rows enabled.
    #[cfg(test)]
    pub(crate) fn open_menu_for_test_with_reset(
        &mut self,
        target: ContextTarget,
        reset: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        match self.prepare_for_test_with_reset(&target, reset, cx) {
            Ok(prepared) => self.install_menu(prepared, cx),
            Err(error) => self.preview_error(error.message, cx),
        }
    }

    #[cfg(test)]
    pub(crate) fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    #[cfg(test)]
    pub(crate) fn menu_labels(&self) -> Vec<&'static str> {
        self.menu
            .as_ref()
            .map(|menu| menu.items.iter().map(|item| item.label).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn menu_count(&self) -> usize {
        self.menu.as_ref().map(|menu| menu.items.len()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn menu_disabled_reason(&self, index: usize) -> Option<String> {
        self.menu
            .as_ref()
            .and_then(|menu| menu.items.get(index))
            .and_then(|item| item.disabled_reason.clone())
    }

    /// Run one menu entry without a window, exactly like a click would. The
    /// test target uses this for copy, tag details, filter and dialog flows.
    #[cfg(test)]
    pub(crate) fn choose_menu_for_test(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let Some(item) = menu.items.get(index).cloned() else {
            self.menu = Some(menu);
            return;
        };
        if matches!(&item.command, MenuCommand::Write(_)) {
            let blocked = self.state.read_with(cx, |state, _| {
                if state.graph_stale() {
                    Some(crate::app_state::STALE_WRITE_GUIDANCE.to_string())
                } else if state.storage_mode() == crate::app_state::StorageMode::ReadOnly {
                    Some(copy::READ_ONLY.to_string())
                } else {
                    None
                }
            });
            if let Some(reason) = blocked {
                self.error = Some(reason);
                self.phase = Phase::Error;
                self.menu = Some(menu);
                cx.notify();
                return;
            }
        }
        if item.disabled_reason.is_some() {
            self.error = item.disabled_reason;
            self.phase = Phase::Error;
            self.menu = Some(menu);
            cx.notify();
            return;
        }
        if !self.prepared_is_current(&menu.prepared, cx) {
            self.error = Some(copy::STALE.to_string());
            self.phase = Phase::Error;
            cx.notify();
            return;
        }
        match item.command {
            MenuCommand::Write(action) => {
                self.dialog = DialogState::for_action(&action, item.label, menu.prepared, cx);
                self.phase = Phase::Idle;
                self.result = None;
                self.cancel_note = None;
            }
            MenuCommand::Copy(kind) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(kind.text().to_string()));
                self.phase = Phase::Idle;
            }
            MenuCommand::TagDetails => self.open_tag_details(menu.prepared, cx),
            MenuCommand::BranchFilter { raw_ref, select } => {
                self.apply_branch_filter(raw_ref, select, cx);
                self.phase = Phase::Idle;
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn dialog_open_for_test(&self) -> bool {
        self.dialog.is_some()
    }

    /// Open a reset-file confirmation from an authority that was already
    /// prepared against the core details binding (test seam for T10).
    #[cfg(test)]
    pub(crate) fn open_bound_reset_dialog_for_test(
        &mut self,
        prepared: std::sync::Arc<PreparedAction>,
        details_id: String,
        file_id: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let bound = match prepared.bind_reset_for_test(&details_id, &file_id) {
            Ok(bound) => bound,
            Err(error) => {
                self.preview_error(error.message, cx);
                return false;
            }
        };
        let intent = ActionIntent {
            repo_epoch: bound.target.repo_epoch,
            graph_revision: bound.target.graph_revision,
            action: Action::ResetFileToRevision { details_id, file_id },
            target: bound.target.target.clone(),
            description: "恢复文件".into(),
            needs_dialog: true,
        };
        self.install_intent(bound, intent, cx);
        self.dialog.is_some()
    }

    #[cfg(test)]
    pub(crate) fn dialog_accepts_trust(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.trust_ack = true;
        }
        cx.notify();
    }

    /// Set a dialog's field value (the same entity the rendered input edits).
    #[cfg(test)]
    pub(crate) fn set_dialog_field_for_test(&mut self, field: DialogField, value: &str, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            let target = match field {
                DialogField::Name => dialog.name.as_ref(),
                DialogField::NewName => dialog.new_name.as_ref(),
                DialogField::BranchName => dialog.branch_name.as_ref(),
                DialogField::Message => dialog.message.as_ref(),
            };
            if let Some(target) = target {
                target.update(cx, |input, cx| input.set_value(value, cx));
            }
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_dialog_untracked_for_test(&mut self, include: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.include_untracked = include;
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_dialog_directories_for_test(&mut self, include: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.include_directories = include;
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_dialog_reinstate_index_for_test(&mut self, include: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.reinstate_index = include;
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_dialog_uncommitted_hard_for_test(&mut self, hard: bool, cx: &mut Context<Self>) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.uncommitted_mode = if hard {
                UncommittedResetMode::Hard
            } else {
                UncommittedResetMode::Mixed
            };
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn submit_dialog_for_test(&mut self, cx: &mut Context<Self>) {
        self.submit_dialog(cx);
    }

    #[cfg(test)]
    pub(crate) fn tag_details_for_test(&self) -> Option<&TagDetailsState> {
        self.tag_details.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn dismiss_tag_details_for_test(&mut self, cx: &mut Context<Self>) {
        self.tag_details = None;
        self.phase = Phase::Idle;
        cx.notify();
    }

    /// Open a reset-file confirmation directly from the core details binding,
    /// the same request shape T8 sends through `request_action`.
    #[cfg(test)]
    pub(crate) fn open_reset_file_dialog_for_test(
        &mut self,
        target: ContextTarget,
        details_id: String,
        file_id: String,
        cx: &mut Context<Self>,
    ) -> bool {
        let prepared = match self.prepare_for_test_with_reset(
            &target,
            Some((details_id.clone(), file_id.clone())),
            cx,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.preview_error(error.message, cx);
                return false;
            }
        };
        let intent = ActionIntent {
            repo_epoch: target.repo_epoch,
            graph_revision: target.graph_revision,
            action: Action::ResetFileToRevision { details_id, file_id },
            target: target.target.clone(),
            description: "恢复文件".into(),
            needs_dialog: true,
        };
        self.install_intent(prepared, intent, cx);
        self.dialog.is_some()
    }

    #[cfg(test)]
    pub(crate) fn confirm_force_for_test(&mut self, cx: &mut Context<Self>) {
        self.confirm_force(cx);
    }
}

impl Drop for ActionsController {
    fn drop(&mut self) {
        self.slot.invalidate();
    }
}

fn target_key(target: &ContextTarget) -> (u64, u64) {
    (target.repo_epoch, target.graph_revision)
}

fn action_ref_id(action: &Action) -> Option<&str> {
    match action {
        Action::CheckoutBranch { ref_id, .. } | Action::CheckoutRemoteBranch { ref_id, .. }
        | Action::RenameBranch { ref_id, .. } | Action::DeleteBranch { ref_id, .. }
        | Action::DeleteTag { ref_id, .. }
        | Action::Merge { target: ActionTarget::Ref { ref_id }, .. }
        | Action::Rebase { target: ActionTarget::Ref { ref_id }, .. } => Some(ref_id),
        _ => None,
    }
}

fn displayed_ref(state: &AppState, target: &ContextTarget) -> Option<NativeRef> {
    let raw = target.raw_ref.as_deref()?;
    state.graph()?.refs.iter().find(|r| r.raw_name == raw).cloned()
}

fn cancelled_result() -> ActionResult {
    ActionResult {
        status: ActionStatus::Cancelled,
        steps: Vec::new(),
        confirmation: None,
        notices: Vec::new(),
        refresh: false,
    }
}

fn validate_dialog(
    dialog: &DialogState,
    graph: &GraphResult,
    cx: &Context<ActionsController>,
) -> Vec<String> {
    let mut errors = Vec::new();
    match &dialog.kind {
        DialogKind::CheckoutBranch { .. } | DialogKind::CheckoutCommit { .. } => {}
        DialogKind::CheckoutRemoteBranch { raw_ref } => {
            if let Some(field) = &dialog.branch_name {
                let name = field.read(cx).value();
                if let Some(error) = reference_name_error(&name) {
                    errors.push(error.to_string());
                } else if local_branch_collision(graph, &name) {
                    errors.push("本地分支已存在。".to_string());
                }
            }
            let _ = raw_ref;
        }
        DialogKind::CreateBranch { .. } => {
            if let Some(field) = &dialog.name {
                let name = field.read(cx).value();
                if let Some(error) = reference_name_error(&name) {
                    errors.push(error.to_string());
                } else if local_branch_is_current(graph, &name) {
                    errors.push("不能替换当前检出的分支；请使用其他分支名。".to_string());
                } else if local_branch_collision(graph, &name) && !force_confirmed(dialog, &name) {
                    errors.push("已存在同名分支，勾选强制替换后才能继续。".to_string());
                }
            }
        }
        DialogKind::RenameBranch { raw_ref, from } => {
            if let Some(field) = &dialog.new_name {
                let name = field.read(cx).value();
                if let Some(error) = reference_name_error(&name) {
                    errors.push(error.to_string());
                } else if name == *from {
                    errors.push("新名称必须与当前名称不同。".to_string());
                } else if local_branch_collision_except(graph, &name, raw_ref) {
                    errors.push("已存在同名本地分支。".to_string());
                }
            }
        }
        DialogKind::DeleteBranch { raw_ref, .. } => {
            if menu::is_current_branch_raw(graph, raw_ref) {
                errors.push(copy::CURRENT_BRANCH_DELETE.to_string());
            }
        }
        DialogKind::Merge { target } => {
            if let LocalTarget::Ref(raw) = target {
                if menu::is_current_branch_raw(graph, raw) {
                    errors.push(copy::CURRENT_BRANCH_MERGE.to_string());
                }
            }
        }
        DialogKind::Rebase { target } => {
            if let LocalTarget::Ref(raw) = target {
                if menu::is_current_branch_raw(graph, raw) {
                    errors.push(copy::CURRENT_BRANCH_REBASE.to_string());
                }
            }
        }
        DialogKind::CherryPick { parents, .. } | DialogKind::Revert { parents, .. } => {
            if parents.len() > 1 {
                match dialog.parent_index {
                    None => errors.push(copy::PARENT_INDEX_REQUIRED.to_string()),
                    Some(index) if index == 0 || usize::from(index) > parents.len() => {
                        errors.push(format!("父提交序号必须在 1 到 {} 之间。", parents.len()))
                    }
                    Some(_) => {}
                }
            }
        }
        DialogKind::ResetBranch { .. } => {}
        DialogKind::AddTag { .. } => {
            if let Some(field) = &dialog.name {
                let name = field.read(cx).value();
                if let Some(error) = reference_name_error(&name) {
                    errors.push(error.to_string());
                } else if tag_collision(graph, &name) && !force_confirmed(dialog, &name) {
                    errors.push("已存在同名标签，勾选强制替换后才能继续。".to_string());
                }
            }
            if dialog.annotated {
                if let Some(field) = &dialog.message {
                    let message = field.read(cx).value();
                    if message.is_empty() {
                        errors.push("附注标签的消息不能为空。".to_string());
                    } else if message.len() > 65_536 {
                        errors.push("标签消息不能超过 64 KiB。".to_string());
                    } else if message.contains('\0') {
                        errors.push("标签消息不能包含 NUL 字符。".to_string());
                    }
                }
            }
        }
        DialogKind::DeleteTag { .. } => {}
        DialogKind::DropCommit { oid } => {
            // Core decides the actual eligibility; this only blocks obviously
            // invalid inputs early with the target still in the snapshot.
            let Some(commit) = graph.commits.iter().find(|commit| &commit.hash == oid) else {
                errors.push(copy::STALE.to_string());
                return errors;
            };
            if commit.parents.len() > 1 {
                errors.push("合并提交不能丢弃。".to_string());
            } else if commit.parents.is_empty() {
                errors.push("根提交不能丢弃。".to_string());
            } else if graph.head.kind == HeadKind::Unborn {
                errors.push("当前分支还没有提交，无法丢弃提交。".to_string());
            }
        }
        DialogKind::StashPush => {
            if let Some(field) = &dialog.message {
                let message = field.read(cx).value();
                if message.len() > 65_536 {
                    errors.push("stash 消息不能超过 64 KiB。".to_string());
                } else if message.contains('\0') {
                    errors.push("stash 消息不能包含 NUL 字符。".to_string());
                }
            }
        }
        DialogKind::StashBranch { .. } => {
            if let Some(field) = &dialog.name {
                let name = field.read(cx).value();
                if let Some(error) = reference_name_error(&name) {
                    errors.push(error.to_string());
                } else if local_branch_collision(graph, &name) {
                    errors.push("本地分支已存在。".to_string());
                }
            }
        }
        DialogKind::StashApply { .. } | DialogKind::StashPop { .. }
        | DialogKind::StashDrop { .. } | DialogKind::ResetUncommitted
        | DialogKind::CleanUntracked | DialogKind::ResetFile { .. } => {}
    }
    if !dialog.trust_ack {
        errors.push(copy::TRUST_REQUIRED.to_string());
    }
    errors
}

fn build_intent(
    dialog: &DialogState,
    graph: &GraphResult,
    cx: &Context<ActionsController>,
) -> Option<LocalAction> {
    let field_value = |field: &Option<Entity<TextField>>| {
        field
            .as_ref()
            .map(|field| field.read(cx).value())
            .unwrap_or_default()
    };
    let action = match &dialog.kind {
        DialogKind::CheckoutBranch { raw_ref } => LocalAction::CheckoutBranch {
            raw_ref: raw_ref.clone(),
        },
        DialogKind::CheckoutRemoteBranch { raw_ref } => LocalAction::CheckoutRemoteBranch {
            raw_ref: raw_ref.clone(),
            branch_name: field_value(&dialog.branch_name),
        },
        DialogKind::CreateBranch { target_oid } => {
            let name = field_value(&dialog.name);
            let collision = local_branch_collision(graph, &name);
            let force = collision && force_confirmed(dialog, &name);
            LocalAction::CreateBranch {
                target_oid: target_oid.clone(),
                name,
                checkout: dialog.checkout,
                force,
            }
        }
        DialogKind::RenameBranch { raw_ref, .. } => LocalAction::RenameBranch {
            raw_ref: raw_ref.clone(),
            new_name: field_value(&dialog.new_name),
        },
        DialogKind::DeleteBranch { raw_ref, .. } => LocalAction::DeleteBranch {
            raw_ref: raw_ref.clone(),
            force: dialog.force_ack,
        },
        DialogKind::Merge { target } => LocalAction::Merge {
            target: target.clone(),
            no_fast_forward: dialog.no_fast_forward,
            squash: dialog.squash,
            no_commit: dialog.no_commit,
        },
        DialogKind::Rebase { target } => LocalAction::Rebase {
            target: target.clone(),
            ignore_date: dialog.ignore_date,
        },
        DialogKind::CheckoutCommit { oid } => LocalAction::CheckoutCommit { oid: oid.clone() },
        DialogKind::CherryPick { oid, .. } => LocalAction::CherryPick {
            oid: oid.clone(),
            parent_index: dialog.parent_index,
            record_origin: dialog.record_origin,
            no_commit: dialog.no_commit,
        },
        DialogKind::Revert { oid, .. } => LocalAction::Revert {
            oid: oid.clone(),
            parent_index: dialog.parent_index,
        },
        DialogKind::ResetBranch { oid } => LocalAction::ResetBranch {
            oid: oid.clone(),
            mode: dialog.reset_mode,
        },
        DialogKind::AddTag { target_oid } => {
            let name = field_value(&dialog.name);
            let message = field_value(&dialog.message);
            let collision = tag_collision(graph, &name);
            let force = collision && force_confirmed(dialog, &name);
            LocalAction::AddTag {
                target_oid: target_oid.clone(),
                name,
                tag_type: if dialog.annotated {
                    TagType::Annotated
                } else {
                    TagType::Lightweight
                },
                message: if dialog.annotated {
                    message
                } else {
                    String::new()
                },
                force,
            }
        }
        DialogKind::DeleteTag { raw_ref, .. } => LocalAction::DeleteTag {
            raw_ref: raw_ref.clone(),
        },
        DialogKind::DropCommit { oid } => LocalAction::DropCommit { oid: oid.clone() },
        DialogKind::StashPush => LocalAction::StashPush {
            message: field_value(&dialog.message),
            include_untracked: dialog.include_untracked,
        },
        DialogKind::StashApply { stash_id, .. } => LocalAction::StashApply {
            stash_id: stash_id.clone(),
            reinstate_index: dialog.reinstate_index,
        },
        DialogKind::StashPop { stash_id, .. } => LocalAction::StashPop {
            stash_id: stash_id.clone(),
            reinstate_index: dialog.reinstate_index,
        },
        DialogKind::StashDrop { stash_id, .. } => LocalAction::StashDrop {
            stash_id: stash_id.clone(),
        },
        DialogKind::StashBranch { stash_id, .. } => LocalAction::StashBranch {
            stash_id: stash_id.clone(),
            branch_name: field_value(&dialog.name),
        },
        DialogKind::ResetUncommitted => LocalAction::ResetUncommitted {
            mode: dialog.uncommitted_mode,
        },
        DialogKind::CleanUntracked => LocalAction::CleanUntracked {
            directories: dialog.include_directories,
        },
        DialogKind::ResetFile { .. } => {
            let preview = dialog.prepared.reset_file.as_ref()?;
            LocalAction::ResetFileToRevision {
                details_id: preview.details_id.clone(),
                file_id: preview.file_id.clone(),
            }
        }
    };
    Some(action)
}

fn reference_name_error(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        return Some("名称不能为空。");
    }
    if value.len() > 255 {
        return Some("名称不能超过 255 字节。");
    }
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Some("名称不能包含控制字符或空白。");
    }
    if value.starts_with('-') {
        return Some("名称不能以 - 开头。");
    }
    None
}

fn force_confirmed(dialog: &DialogState, name: &str) -> bool {
    dialog.force_ack && dialog.force_name.as_deref() == Some(name)
}

/// The authoritative attached branch from the prepared graph. Duplicate branch
/// tips never imply which branch HEAD is on; only `HeadState` can say that.
fn local_branch_is_current(graph: &GraphResult, name: &str) -> bool {
    graph.head.kind == HeadKind::Attached
        && graph.head.branch_name.as_deref() == Some(name)
}

fn local_branch_collision(graph: &GraphResult, name: &str) -> bool {
    graph.refs.iter().any(|reference| {
        reference.r#type == treering_core::types::RefType::Head && reference.name == name
    })
}

fn local_branch_collision_except(graph: &GraphResult, name: &str, raw: &[u8]) -> bool {
    graph.refs.iter().any(|reference| {
        reference.r#type == treering_core::types::RefType::Head
            && reference.name == name
            && raw_name(treering_core::types::RefType::Head, &reference.name) != raw
    })
}

fn tag_collision(graph: &GraphResult, name: &str) -> bool {
    graph.refs.iter().any(|reference| {
        reference.r#type == treering_core::types::RefType::Tag && reference.name == name
    })
}

impl Render for ActionsController {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_restore_pending) {
            // Don't overwrite a focus change the user made while Git ran.
            if window.focused(cx).is_none() || self.focus_handle.contains_focused(window, cx) {
                self.restore_focus(window);
            } else {
                self.return_focus = None;
            }
        }
        if self.modal_focus_pending {
            if self.return_focus.is_none() {
                self.return_focus = window.focused(cx);
            }
            if let Some(handle) = self.first_field_focus(cx) {
                window.focus(&handle);
            } else {
                window.focus(&self.focus_handle);
            }
            self.modal_focus_pending = false;
        }
        let mut root = div().absolute().inset_0();
        let mut modal = false;
        if self.menu.is_some() {
            root = root.child(self.render_menu(cx));
            modal = true;
        }
        if self.dialog.is_some() {
            root = root.child(self.render_dialog(cx));
            modal = true;
        }
        if self.confirm.is_some() {
            root = root.child(self.render_confirm(cx));
            modal = true;
        }
        if self.tag_details.is_some() {
            root = root.child(self.render_tag_details(cx));
            modal = true;
        }
        if matches!(
            self.phase,
            Phase::Running | Phase::Cancelling | Phase::Result | Phase::Error
        ) {
            root = root.child(self.render_activity(cx));
            modal |= self.current.as_ref().is_some_and(|run| {
                run.prepared.target.repo_epoch == self.state.read(cx).repo_epoch()
            });
        }
        if modal {
            root.key_context("ActionModal")
                .track_focus(&self.focus_handle)
                .into_any_element()
        } else {
            root.into_any_element()
        }
    }
}

impl ActionsController {
    fn render_menu(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(menu) = self.menu.clone() else {
            return div().into_any_element();
        };
        let x = f32::from(menu.target.position.x);
        let y = f32::from(menu.target.position.y);
        let item_height = 26.0f32;
        let max_y = crate::view::WINDOW_HEIGHT - (menu.items.len() as f32 * item_height + 16.0);
        let x = x.min(crate::view::WINDOW_WIDTH - 250.0).max(4.0);
        let y = y.min(max_y.max(4.0));
        let mut list = div()
            .id("treering-action-menu")
            .debug_selector(|| "treering-action-menu".to_string())
            .absolute()
            .left(px(x))
            .top(px(y))
            .w(px(236.0))
            .flex()
            .flex_col()
            .py_1()
            .bg(rgb(0x23272d))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_md()
            .occlude();
        let stale = self.state.read(cx).graph_stale();
        let read_only = self.state.read(cx).storage_mode() == crate::app_state::StorageMode::ReadOnly;
        if stale {
            list = list.child(dialog_note(crate::app_state::STALE_WRITE_GUIDANCE));
        }
        for (index, item) in menu.items.clone().into_iter().enumerate() {
            // A menu can become stale/read-only while it is open. Overlay the
            // live reason on write entries only; copy and tag details stay
            // clickable, and admission still rechecks before any Git step.
            let disabled = if matches!(item.command, MenuCommand::Write(_)) {
                if stale {
                    Some(copy::GRAPH_STALE.to_string())
                } else if read_only {
                    Some(copy::READ_ONLY.to_string())
                } else {
                    item.disabled_reason.clone()
                }
            } else {
                item.disabled_reason.clone()
            };
            let target = menu.target.clone();
            let label = item.label;
            let mut entry = div()
                .id(label)
                .debug_selector(move || format!("treering-action-item-{index}"))
                .px_3()
                .py_1()
                .text_sm()
                .flex()
                .flex_col()
                .gap_1();
            // Only entries with a reason (writes while stale/read-only, or a
            // context-specific precondition) are disabled. Copy and tag-details
            // remain clickable and are dispatched normally below.
            if let Some(reason) = &disabled {
                entry = entry.opacity(0.55).child(SharedString::from(label)).child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9aa1aa))
                        .child(SharedString::from(reason.clone())),
                );
            } else {
                entry = entry
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x2d333b)))
                    .on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                        this.choose_menu_item(target.clone(), item.clone(), window, cx);
                    }))
                    .child(SharedString::from(label));
            }
            list = list.child(entry);
        }
        div()
            .absolute()
            .inset_0()
            .child(div().absolute().inset_0().occlude().on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_menu(window, cx)),
            ))
            .child(list)
            .into_any_element()
    }

    fn render_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(dialog) = self.dialog.clone() else {
            return div().into_any_element();
        };
        let graph = dialog.prepared.graph.clone();
        let prepared = dialog.prepared.clone();
        let kind = dialog.kind();
        let mut panel = div()
            .id("action-dialog")
            .debug_selector(|| "treering-action-dialog".to_string())
            .w(px(520.0))
            .max_h(px(660.0))
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(0x1f2329))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_lg()
            .text_sm()
            // Solid's CommitList passes the selected menu label to ActionDialog.
            .child(div().id("action-title").debug_selector(move || format!("treering-action-title-{}", dialog.title))
                .text_lg().child(SharedString::from(dialog.title)))
            .children(dialog.intent_description.clone().map(|description| div().text_xs().child(SharedString::from(description))))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9aa1aa))
                    .child(SharedString::from(format!(
                        "仓库：{}",
                        prepared.display_path
                    ))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9aa1aa))
                    .child(SharedString::from(head_label(&prepared.head))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9aa1aa))
                    .child(SharedString::from(format!(
                        "目标：{}",
                        dialog_target_label(&dialog, &graph)
                    ))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xd8b46a))
                    .child(SharedString::from(format!(
                        "{} {}",
                        copy::TRUST_WARNING,
                        copy::TRUST_ONLY_TRUSTED
                    ))),
            )
            .child(trust_toggle(
                dialog.trust_ack,
                cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(dialog) = this.dialog.as_mut() {
                        dialog.trust_ack = !dialog.trust_ack;
                    }
                    cx.notify();
                }),
            ))
            .when(!copy::risk(kind).is_empty(), |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xb8c0ca))
                        .child(SharedString::from(copy::risk(kind))),
                )
            });

        panel = match &dialog.kind {
            DialogKind::CheckoutBranch { .. } => {
                panel.child(dialog_note("本次只检出，不执行检出后的拉取。"))
            }
            DialogKind::CheckoutCommit { .. } => panel,
            DialogKind::CheckoutRemoteBranch { .. } => panel
                .child(field_label(copy::FIELD_BRANCH_NAME))
                .child(field_element(&dialog.branch_name)),
            DialogKind::CreateBranch { .. } => {
                let name = dialog
                    .name
                    .as_ref()
                    .map(|field| field.read(cx).value())
                    .unwrap_or_default();
                let collision = local_branch_collision(&graph, &name);
                let current = local_branch_is_current(&graph, &name);
                let mut next = panel
                    .child(field_label(copy::FIELD_NAME))
                    .child(field_element(&dialog.name))
                    .child(toggle_row(
                        copy::CREATE_CHECKOUT,
                        dialog.checkout,
                        cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            if let Some(dialog) = this.dialog.as_mut() {
                                dialog.checkout = !dialog.checkout;
                            }
                            cx.notify();
                        }),
                    ));
                if collision && !current {
                    next =
                        next.child(div().text_xs().text_color(rgb(0xd8b46a)).child(
                            SharedString::from(format!("已存在同名分支“{name}”，替换会移动它。")),
                        ))
                        .child(toggle_row(
                            copy::CREATE_FORCE,
                            dialog.force_ack && dialog.force_name.as_deref() == Some(name.as_str()),
                            cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(dialog) = this.dialog.as_mut() {
                                    let name = dialog
                                        .name
                                        .as_ref()
                                        .map(|field| field.read(cx).value())
                                        .unwrap_or_default();
                                    dialog.force_ack = !(dialog.force_ack
                                        && dialog.force_name.as_deref() == Some(name.as_str()));
                                    dialog.force_name = dialog.force_ack.then_some(name);
                                }
                                cx.notify();
                            }),
                        ));
                }
                next
            }
            DialogKind::RenameBranch { .. } => panel
                .child(field_label(copy::FIELD_NEW_NAME))
                .child(field_element(&dialog.new_name)),
            DialogKind::DeleteBranch { name, .. } => panel
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9aa1aa))
                        .child(SharedString::from(format!("本地分支：{name}"))),
                )
                .child(toggle_row(
                    copy::DELETE_FORCE,
                    dialog.force_ack,
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        if let Some(dialog) = this.dialog.as_mut() {
                            dialog.force_ack = !dialog.force_ack;
                        }
                        cx.notify();
                    }),
                ))
                .child(dialog_note("未完全合并时后端会先返回确认，不会直接删除。")),
            DialogKind::Merge { .. } => {
                let mut next = panel
                    .child(toggle_row(
                        copy::MERGE_NO_FF,
                        dialog.no_fast_forward,
                        cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            if let Some(dialog) = this.dialog.as_mut() {
                                if !dialog.squash {
                                    dialog.no_fast_forward = !dialog.no_fast_forward;
                                }
                            }
                            cx.notify();
                        }),
                    ))
                    .child(toggle_row(
                        copy::MERGE_SQUASH,
                        dialog.squash,
                        cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            if let Some(dialog) = this.dialog.as_mut() {
                                dialog.squash = !dialog.squash;
                                if dialog.squash {
                                    dialog.no_fast_forward = false;
                                }
                            }
                            cx.notify();
                        }),
                    ))
                    .child(toggle_row(
                        copy::MERGE_NO_COMMIT,
                        dialog.no_commit,
                        cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                            if let Some(dialog) = this.dialog.as_mut() {
                                dialog.no_commit = !dialog.no_commit;
                            }
                            cx.notify();
                        }),
                    ));
                if dialog.squash {
                    next = next.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9aa1aa))
                            .child(SharedString::from(copy::MERGE_SQUASH_NOTE)),
                    );
                }
                next
            }
            DialogKind::Rebase { .. } => panel.child(toggle_row(
                copy::REBASE_IGNORE_DATE,
                dialog.ignore_date,
                cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(dialog) = this.dialog.as_mut() {
                        dialog.ignore_date = !dialog.ignore_date;
                    }
                    cx.notify();
                }),
            )),
            DialogKind::CherryPick { parents, .. } | DialogKind::Revert { parents, .. } => {
                let mut next = panel;
                if parents.len() > 1 {
                    next = next
                        .child(field_label(copy::PARENT_INDEX_LABEL))
                        .child(parent_choices(dialog.parent_index, parents, cx))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x9aa1aa))
                                .child(SharedString::from(copy::PARENT_INDEX_NOTE)),
                        );
                } else {
                    next = next.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9aa1aa))
                            .child(SharedString::from(copy::PARENT_INDEX_NONE_NOTE)),
                    );
                }
                if matches!(&dialog.kind, DialogKind::CherryPick { .. }) {
                    next = next
                        .child(toggle_row(
                            copy::CHERRY_PICK_RECORD_ORIGIN,
                            dialog.record_origin,
                            cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(dialog) = this.dialog.as_mut() {
                                    dialog.record_origin = !dialog.record_origin;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(toggle_row(
                            copy::CHERRY_PICK_NO_COMMIT,
                            dialog.no_commit,
                            cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(dialog) = this.dialog.as_mut() {
                                    dialog.no_commit = !dialog.no_commit;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x9aa1aa))
                                .child(SharedString::from(copy::CHERRY_PICK_NO_COMMIT_NOTE)),
                        );
                } else {
                    next = next.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9aa1aa))
                            .child(SharedString::from(copy::REVERT_NOTE)),
                    );
                }
                next
            }
            DialogKind::ResetBranch { oid } => {
                let mut next = panel.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xc8ced6))
                        .child(SharedString::from(reset_destination_label(&dialog.prepared.head, oid))),
                );
                next = next.child(field_label(copy::RESET_MODE_LABEL));
                for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
                    next = next.child(radio_row(
                        copy::reset_mode_label(mode),
                        dialog.reset_mode == mode,
                        mode,
                        cx,
                    ));
                }
                for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
                    next = next.child(div().text_xs().text_color(rgb(0x9aa1aa)).child(
                        SharedString::from(format!(
                            "{}：{}",
                            copy::reset_mode_label(mode),
                            copy::reset_mode_help(mode)
                        )),
                    ));
                }
                if dialog.reset_mode == ResetMode::Hard {
                    next = next.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xe07b7b))
                            .child(SharedString::from(copy::RESET_HARD_WARNING)),
                    );
                }
                next
            }
            DialogKind::AddTag { .. } => {
                let name = dialog
                    .name
                    .as_ref()
                    .map(|field| field.read(cx).value())
                    .unwrap_or_default();
                let collision = tag_collision(&graph, &name);
                let mut next = panel
                    .child(field_label(copy::FIELD_TAG_NAME))
                    .child(field_element(&dialog.name))
                    .child(field_label("标签类型"))
                    .child(radio_annotated(dialog.annotated, cx));
                if dialog.annotated {
                    next = next
                        .child(field_label(copy::FIELD_TAG_MESSAGE))
                        .child(field_element(&dialog.message))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x9aa1aa))
                                .child(SharedString::from(copy::ADD_TAG_MESSAGE_NOTE)),
                        );
                }
                if collision {
                    next =
                        next.child(div().text_xs().text_color(rgb(0xd8b46a)).child(
                            SharedString::from(format!("已存在同名标签“{name}”，替换会移动它。")),
                        ))
                        .child(toggle_row(
                            copy::TAG_FORCE,
                            dialog.force_ack && dialog.force_name.as_deref() == Some(name.as_str()),
                            cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                if let Some(dialog) = this.dialog.as_mut() {
                                    let name = dialog
                                        .name
                                        .as_ref()
                                        .map(|field| field.read(cx).value())
                                        .unwrap_or_default();
                                    dialog.force_ack = !(dialog.force_ack
                                        && dialog.force_name.as_deref() == Some(name.as_str()));
                                    dialog.force_name = dialog.force_ack.then_some(name);
                                }
                                cx.notify();
                            }),
                        ));
                }
                next
            }
            DialogKind::DeleteTag { name, .. } => panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe07b7b))
                    .child(SharedString::from(format!(
                        "标签“{name}”。{}",
                        copy::DELETE_TAG_NOTE
                    ))),
            ),
            DialogKind::DropCommit { oid } => panel
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xc8ced6))
                        .child(SharedString::from(format!(
                            "提交：{}",
                            short_hash(oid)
                        ))),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xe07b7b))
                        .child(SharedString::from(copy::DROP_COMMIT_WARNING)),
                ),
            DialogKind::StashPush => panel
                .child(field_label(copy::FIELD_STASH_MESSAGE))
                .child(field_element(&dialog.message))
                .child(toggle_row(
                    copy::STASH_INCLUDE_UNTRACKED,
                    dialog.include_untracked,
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        if let Some(dialog) = this.dialog.as_mut() {
                            dialog.include_untracked = !dialog.include_untracked;
                        }
                        cx.notify();
                    }),
                ))
                .child(dialog_note(copy::STASH_EMPTY_NOTE)),
            DialogKind::StashApply { selector, .. }
            | DialogKind::StashPop { selector, .. } => panel
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xc8ced6))
                        .child(SharedString::from(format!("stash：{selector}"))),
                )
                .child(toggle_row(
                    copy::STASH_REINSTATE_INDEX,
                    dialog.reinstate_index,
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        if let Some(dialog) = this.dialog.as_mut() {
                            dialog.reinstate_index = !dialog.reinstate_index;
                        }
                        cx.notify();
                    }),
                )),
            DialogKind::StashBranch { selector, .. } => panel
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xc8ced6))
                        .child(SharedString::from(format!("stash：{selector}"))),
                )
                .child(field_label(copy::FIELD_BRANCH_NAME))
                .child(field_element(&dialog.name)),
            DialogKind::StashDrop { selector, .. } => panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe07b7b))
                    .child(SharedString::from(format!(
                        "stash：{selector}。{}",
                        copy::STASH_DROP_WARNING
                    ))),
            ),
            DialogKind::ResetUncommitted => {
                let mut next = panel
                    .child(field_label(copy::RESET_UNCOMMITTED_LABEL))
                    .child(uncommitted_mode_row(
                        copy::RESET_UNCOMMITTED_MIXED,
                        dialog.uncommitted_mode == UncommittedResetMode::Mixed,
                        UncommittedResetMode::Mixed,
                        cx,
                    ))
                    .child(uncommitted_mode_row(
                        copy::RESET_UNCOMMITTED_HARD,
                        dialog.uncommitted_mode == UncommittedResetMode::Hard,
                        UncommittedResetMode::Hard,
                        cx,
                    ))
                    .child(dialog_note(copy::RESET_UNCOMMITTED_MIXED_HELP));
                if dialog.uncommitted_mode == UncommittedResetMode::Hard {
                    next = next
                        .child(dialog_note(copy::RESET_UNCOMMITTED_HARD_HELP))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xe07b7b))
                                .child(SharedString::from(copy::RESET_UNCOMMITTED_HARD_WARNING)),
                        );
                }
                next
            }
            DialogKind::CleanUntracked => panel
                .child(toggle_row(
                    copy::CLEAN_DIRECTORIES,
                    dialog.include_directories,
                    cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                        if let Some(dialog) = this.dialog.as_mut() {
                            dialog.include_directories = !dialog.include_directories;
                        }
                        cx.notify();
                    }),
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xe07b7b))
                        .child(SharedString::from(copy::CLEAN_WARNING)),
                ),
            DialogKind::ResetFile { display_path, short_hash } => panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe0c27b))
                    .child(SharedString::from(format!(
                        "{}{}{}{}{}",
                        copy::RESET_FILE_PREFIX,
                        display_path,
                        copy::RESET_FILE_MIDDLE,
                        short_hash,
                        copy::RESET_FILE_SUFFIX
                    ))),
            ),
        };

        let stale = self.state.read(cx).graph_stale();
        if let Some(error) = stale.then_some(crate::app_state::STALE_WRITE_GUIDANCE).or(dialog.error.as_deref()) {
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe07b7b))
                    .child(SharedString::from(error.to_string())),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    button("取消")
                        .debug_selector(|| "treering-action-cancel".to_string())
                        .on_click(
                            cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.close_dialog(window, cx)),
                        ),
                )
                .child(
                    button(copy::submit_label(kind))
                        .debug_selector(|| "treering-action-submit".to_string())
                        .bg(rgb(0x3d6fd8))
                        .when(stale, |button| button.opacity(0.55))
                        .when(!stale, |button| button.on_click(
                            cx.listener(|this, _: &gpui::ClickEvent, _, cx| this.submit_dialog(cx)),
                        )),
                ),
        );
        backdrop(panel).into_any_element()
    }

    fn render_confirm(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(confirm) = self.confirm.clone() else {
            return div().into_any_element();
        };
        let mut panel = div()
            .w(px(480.0))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(0x1f2329))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_lg()
            .text_sm()
            .child(div().text_lg().child(SharedString::from("强制删除分支")))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xe0c27b))
                    .child(SharedString::from(format!(
                        "{}{}{}",
                        copy::FORCE_DELETE_PROMPT,
                        confirm.branch,
                        copy::FORCE_DELETE_PROMPT_SUFFIX
                    ))),
            );
        let messages: Vec<String> = confirm
            .result
            .steps
            .iter()
            .filter_map(|step| step.message.clone())
            .collect();
        for message in messages {
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xb8c0ca))
                    .child(SharedString::from(message)),
            );
        }
        let stale = self.state.read(cx).graph_stale();
        if stale {
            panel = panel.child(dialog_note(crate::app_state::STALE_WRITE_GUIDANCE));
        }
        panel =
            panel
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9aa1aa))
                        .child(SharedString::from(copy::FORCE_DELETE_NOTE)),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(button(copy::KEEP_BRANCH)
                            .debug_selector(|| "treering-action-keep-branch".to_string())
                            .on_click(
                            cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.cancel(Some(window), cx)),
                        ))
                        .child(
                            button(copy::CONFIRM_FORCE_DELETE)
                                .debug_selector(|| "treering-action-force-delete".to_string())
                                .bg(rgb(0xb04444))
                                .when(stale, |button| button.opacity(0.55))
                                .when(!stale, |button| button.on_click(cx.listener(|this, _: &gpui::ClickEvent, _, cx| {
                                    this.confirm_force(cx)
                                }))),
                        ),
                );
        backdrop(panel).into_any_element()
    }

    fn render_activity(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut panel = div()
            .id("action-activity")
            .debug_selector(|| "treering-action-activity".to_string())
            .absolute()
            .left(px(16.0))
            .top(px(52.0))
            .w(px(560.0))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .bg(rgb(0x21262d))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_md()
            .text_sm();
        match self.phase {
            Phase::Running | Phase::Cancelling => {
                panel = panel.child(SharedString::from(if self.phase == Phase::Cancelling {
                    copy::PROGRESS_CANCELLING
                } else {
                    copy::PROGRESS_RUNNING
                }));
                if self.phase == Phase::Running {
                    panel = panel.child(div().flex().justify_end().child(
                        button(copy::CANCEL_ACTION).on_click(
                            cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.cancel(Some(window), cx)),
                        ),
                    ));
                }
                if let Some(note) = &self.cancel_note {
                    panel = panel.child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xd8b46a))
                            .child(SharedString::from(note.clone())),
                    );
                }
            }
            Phase::Result => {
                if let Some(result) = &self.result {
                    panel =
                        panel
                            .child(
                                div()
                                    .id("action-result")
                                    .debug_selector(|| "treering-action-result".to_string())
                                    .text_base()
                                    .child(SharedString::from(copy::action_summary(result))),
                            )
                            .child(div().flex().flex_col().gap_1().children(
                                result.steps.iter().map(|step| {
                                    let message = step.message.clone().unwrap_or_default();
                                    let target = step.target.clone().unwrap_or_default();
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0xb8c0ca))
                                        .child(SharedString::from(format!(
                                            "{} {} {}{}",
                                            copy::step_status(step.status),
                                            copy::step_kind_label(step.step),
                                            target,
                                            if message.is_empty() {
                                                String::new()
                                            } else {
                                                format!("：{message}")
                                            }
                                        )))
                                        .into_any_element()
                                }),
                            ));
                    if !result.notices.is_empty() {
                        panel = panel.child(div().flex().flex_col().gap_1().children(
                            result.notices.iter().map(|notice| {
                                div()
                                    .text_xs()
                                    .text_color(rgb(0xd8b46a))
                                    .child(SharedString::from(format!(
                                        "{} {}",
                                        notice.code, notice.message
                                    )))
                                    .into_any_element()
                            }),
                        ));
                    }
                    panel = panel.child(div().flex().justify_end().child(
                        button(copy::DISMISS).on_click(
                            cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.dismiss(window, cx)),
                        ),
                    ));
                }
            }
            Phase::Error => {
                panel = panel
                    .child(
                        div()
                            .id("action-error")
                            .debug_selector(|| "treering-action-error".to_string())
                            .text_base()
                            .text_color(rgb(0xe07b7b))
                            .child(SharedString::from("操作失败。")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xd8b8b8))
                            .child(SharedString::from(
                                self.error
                                    .clone()
                                    .unwrap_or_else(|| copy::UNCERTAIN.to_string()),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .child(button(copy::DISMISS).on_click(
                                cx.listener(|this, _: &gpui::ClickEvent, window, cx| this.dismiss(window, cx)),
                            )),
                    );
            }
            Phase::Idle | Phase::ConfirmForce => {}
        }
        panel.into_any_element()
    }

    fn render_tag_details(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.tag_details.clone() else {
            return div().into_any_element();
        };
        let mut panel = div()
            .id("tag-details")
            .debug_selector(|| "treering-tag-details".to_string())
            .w(px(520.0))
            .max_h(px(660.0))
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .bg(rgb(0x1f2329))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_lg()
            .text_sm()
            .child(div().text_lg().child(SharedString::from(format!("标签：{}", details.tag_name))))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9aa1aa))
                    .child(SharedString::from(format!("指向提交：{}", details.commit_oid))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9aa1aa))
                    .child(SharedString::from(if details.annotated {
                        format!("类型：附注标签（对象 {}）", details.tag_oid)
                    } else {
                        format!("类型：轻量标签（直接指向提交 {}）", details.commit_oid)
                    })),
            );
        if let Some((tagger, email, date)) = &details.tagger {
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xb8c0ca))
                    .child(SharedString::from(format!(
                        "打标签：{tagger} <{email}> {}",
                        crate::data::format_date(*date)
                    ))),
            );
        }
        panel = panel.child(
            div()
                .text_xs()
                .text_color(rgb(0x9aa1aa))
                .child(SharedString::from(if details.signed {
                    "签名：已签名"
                } else {
                    "签名：无签名"
                })),
        );
        if let Some(signature) = &details.signature {
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xb8c0ca))
                    .child(SharedString::from(format!(
                        "校验结果：{} 签名人：{} 密钥：{}",
                        signature_status_label(signature.status),
                        if signature.signer.is_empty() { "未知" } else { &signature.signer },
                        if signature.key.is_empty() { "未知" } else { &signature.key },
                    ))),
            );
        } else if let Some(reason) = &details.signature_unavailable {
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xd8b46a))
                    .child(SharedString::from(format!("签名校验不可用：{reason}"))),
            );
        }
        if !details.message.is_empty() {
            let inline = crate::text::InlineText::parse(&details.message);
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xc8ced6))
                    .child(inline.styled_text(&gpui::TextStyle::default())),
            );
        }
        for warning in &details.warnings {
            if warning.code == "signatureUnavailable" {
                continue;
            }
            panel = panel.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xd8b46a))
                    .child(SharedString::from(format!("{} {}", warning.code, warning.message))),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .child(button(copy::DISMISS).on_click(
                    cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                        this.tag_details = None;
                        this.phase = Phase::Idle;
                        this.restore_focus(window);
                        cx.notify();
                    }),
                )),
        );
        backdrop(panel).into_any_element()
    }
}

fn signature_status_label(status: treering_core::types::SignatureStatus) -> &'static str {
    use treering_core::types::SignatureStatus::*;
    match status {
        G => "良好（G）",
        U => "有效但未知信任（U）",
        X => "签名已过期（X）",
        Y => "密钥已过期（Y）",
        R => "密钥已撤销（R）",
        E => "无法校验（E）",
        B => "签名损坏（B）",
    }
}

fn dialog_note(text: &'static str) -> AnyElement {
    div()
        .text_xs()
        .text_color(rgb(0x9aa1aa))
        .child(SharedString::from(text))
        .into_any_element()
}

fn field_label(text: &'static str) -> AnyElement {
    div()
        .text_xs()
        .text_color(rgb(0xb8c0ca))
        .child(SharedString::from(text))
        .into_any_element()
}

fn field_element(field: &Option<Entity<TextField>>) -> AnyElement {
    match field {
        Some(field) => div().child(field.clone()).into_any_element(),
        None => div().into_any_element(),
    }
}

fn trust_toggle(
    checked: bool,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let check = div()
        .w(px(14.0))
        .h(px(14.0))
        .border_1()
        .border_color(rgb(0x6b7683))
        .rounded_sm()
        .when(checked, |element| element.bg(rgb(0x3d6fd8)));
    div()
        .id("trust")
        .debug_selector(|| "treering-action-trust".to_string())
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .on_click(listener)
        .child(check)
        .child(div().text_xs().child(SharedString::from(copy::TRUST_ACK)))
        .into_any_element()
}

fn toggle_row(
    label: &'static str,
    checked: bool,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let check = div()
        .w(px(14.0))
        .h(px(14.0))
        .border_1()
        .border_color(rgb(0x6b7683))
        .rounded_sm()
        .when(checked, |element| element.bg(rgb(0x3d6fd8)));
    div()
        .id(label)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .on_click(listener)
        .child(check)
        .child(div().text_xs().child(SharedString::from(label)))
        .into_any_element()
}

fn radio_row(
    label: &'static str,
    checked: bool,
    mode: ResetMode,
    cx: &mut Context<ActionsController>,
) -> AnyElement {
    let dot = div()
        .w(px(12.0))
        .h(px(12.0))
        .rounded_full()
        .border_1()
        .border_color(rgb(0x6b7683))
        .when(checked, |element| element.bg(rgb(0x3d6fd8)));
    div()
        .id(label)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            if let Some(dialog) = this.dialog.as_mut() {
                dialog.reset_mode = mode;
            }
            cx.notify();
        }))
        .child(dot)
        .child(div().text_xs().child(SharedString::from(label)))
        .into_any_element()
}

fn uncommitted_mode_row(
    label: &'static str,
    checked: bool,
    mode: UncommittedResetMode,
    cx: &mut Context<ActionsController>,
) -> AnyElement {
    let dot = div()
        .w(px(12.0))
        .h(px(12.0))
        .rounded_full()
        .border_1()
        .border_color(rgb(0x6b7683))
        .when(checked, |element| element.bg(rgb(0x3d6fd8)));
    div()
        .id(label)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            if let Some(dialog) = this.dialog.as_mut() {
                dialog.uncommitted_mode = mode;
            }
            cx.notify();
        }))
        .child(dot)
        .child(div().text_xs().child(SharedString::from(label)))
        .into_any_element()
}

fn radio_annotated(annotated: bool, cx: &mut Context<ActionsController>) -> AnyElement {
    let mut row = div().flex().gap_3();
    for (label, value) in [
        (copy::ADD_TAG_ANNOTATED, true),
        (copy::ADD_TAG_LIGHTWEIGHT, false),
    ] {
        let selected = annotated == value;
        let dot = div()
            .w(px(12.0))
            .h(px(12.0))
            .rounded_full()
            .border_1()
            .border_color(rgb(0x6b7683))
            .when(selected, |element| element.bg(rgb(0x3d6fd8)));
        row = row.child(
            div()
                .id(label)
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(dialog) = this.dialog.as_mut() {
                        dialog.annotated = value;
                        if !value {
                            dialog.force_ack = false;
                        }
                    }
                    cx.notify();
                }))
                .child(dot)
                .child(div().text_xs().child(SharedString::from(label))),
        );
    }
    row.into_any_element()
}

fn parent_choices(
    current: Option<u8>,
    parents: &[String],
    cx: &mut Context<ActionsController>,
) -> AnyElement {
    let mut row = div().flex().flex_wrap().gap_2();
    for (index, oid) in parents.iter().enumerate() {
        let number = index as u8 + 1;
        let selected = current == Some(number);
        let label = format!("{number} — {}", short_hash(oid));
        row = row.child(
            div()
                .id(gpui::ElementId::named_usize("parent-choice", index))
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(if selected {
                    rgb(0x3d6fd8)
                } else {
                    rgb(0x4b525c)
                })
                .when(selected, |element| element.bg(rgb(0x2d3f63)))
                .cursor_pointer()
                .text_xs()
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    if let Some(dialog) = this.dialog.as_mut() {
                        dialog.parent_index = Some(number);
                    }
                    cx.notify();
                }))
                .child(SharedString::from(label)),
        );
    }
    row.into_any_element()
}

fn button(label: &'static str) -> Stateful<gpui::Div> {
    div()
        .id(label)
        .px_3()
        .py_1()
        .rounded_md()
        .bg(rgb(0x2d333b))
        .cursor_pointer()
        .text_xs()
        .child(SharedString::from(label))
}

fn backdrop(panel: impl IntoElement) -> gpui::Div {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000088))
        .occlude()
        .child(panel)
}

fn dialog_target_label(dialog: &DialogState, graph: &GraphResult) -> String {
    match &dialog.kind {
        DialogKind::CheckoutCommit { oid }
        | DialogKind::CherryPick { oid, .. }
        | DialogKind::Revert { oid, .. }
        | DialogKind::ResetBranch { oid } => short_hash(oid),
        DialogKind::CreateBranch { target_oid }
        | DialogKind::AddTag { target_oid } => short_hash(target_oid),
        DialogKind::CheckoutBranch { raw_ref }
        | DialogKind::CheckoutRemoteBranch { raw_ref }
        | DialogKind::RenameBranch { raw_ref, .. }
        | DialogKind::DeleteBranch { raw_ref, .. }
        | DialogKind::DeleteTag { raw_ref, .. } => ref_name(graph, raw_ref),
        DialogKind::Merge { target } | DialogKind::Rebase { target } => target_label(graph, target),
        DialogKind::DropCommit { oid } => short_hash(oid),
        DialogKind::StashPush | DialogKind::ResetUncommitted
        | DialogKind::CleanUntracked => "工作区".to_string(),
        DialogKind::StashApply { selector, .. }
        | DialogKind::StashPop { selector, .. }
        | DialogKind::StashDrop { selector, .. }
        | DialogKind::StashBranch { selector, .. } => selector.clone(),
        DialogKind::ResetFile { display_path, .. } => display_path.clone(),
    }
}

pub(super) fn reset_destination_label(head: &HeadState, oid: &str) -> String {
    let short = short_hash(oid);
    match head.kind {
        HeadKind::Attached => head
            .branch_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(|name| format!("将把本地分支“{name}”重置到 {short}。"))
            .unwrap_or_else(|| "当前分支还没有提交，无法重置。".to_string()),
        HeadKind::Detached => {
            format!("当前处于分离 HEAD；重置会将 HEAD 移到 {short}，不会移动任何本地分支。")
        }
        HeadKind::Unborn => "当前分支还没有提交，无法重置。".to_string(),
    }
}

fn head_label(head: &HeadState) -> String {
    match head.kind {
        HeadKind::Attached => format!(
            "HEAD：分支 {} @ {}",
            head.branch_name.as_deref().unwrap_or("?"),
            head.oid.as_deref().map(short_hash).unwrap_or_else(|| "?".into())
        ),
        HeadKind::Detached => format!(
            "HEAD：分离 @ {}",
            head.oid.as_deref().map(short_hash).unwrap_or_else(|| "?".into())
        ),
        HeadKind::Unborn => format!(
            "HEAD：尚无提交（{}）",
            head.branch_name.as_deref().unwrap_or("?")
        ),
    }
}
