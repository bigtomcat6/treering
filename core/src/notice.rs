use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice { RepoChanged(u64), PromptPending(u64), AvatarsReady(u64) }

pub type Notifier = Arc<dyn Fn(Notice) + Send + Sync>;
