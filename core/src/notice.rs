use std::sync::Arc;

/// One asynchronous core signal.
///
/// A repository change carries both the opaque repository binding and the
/// watch-gate revision. The revision is monotonic for the installed watcher;
/// a delayed notice from a previous binding can therefore be rejected before
/// it changes any window state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    RepoChanged { repo_id: String, revision: u64 },
    PromptPending(u64),
    AvatarsReady(u64),
}

pub type Notifier = Arc<dyn Fn(Notice) + Send + Sync>;
