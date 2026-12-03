//! Session-backed remote configuration reads for repository settings.
//!
//! The read goes through the one application [`CoreSession`] and the exact
//! bound `repo_id`; it never discovers or registers a repository path. Core's
//! renderer projection withholds all configured URLs. Only unambiguous rows may
//! carry revisions.

use treering_core::types::{ErrorCode, RepoConfigRequest};

use crate::session::CoreSession;

use super::model::RemoteInfo;

/// Explain a failed config read without merging unlike causes.
pub fn read_error_message(error: &treering_core::types::AppError) -> String {
    match error.code {
        ErrorCode::RepoUnavailable => "The repository is unavailable; reopen it and try again.".into(),
        ErrorCode::StaleRequest => "Repository state changed; reload.".into(),
        ErrorCode::Busy => "Git is busy; try again after it finishes.".into(),
        ErrorCode::Timeout => "Reading the remote configuration timed out.".into(),
        ErrorCode::NotConfigured => "Git is not configured.".into(),
        ErrorCode::GitMissing => "Git is missing.".into(),
        ErrorCode::PermissionDenied => "The remote configuration is not readable (permission denied).".into(),
        _ => error.message.clone(),
    }
}

/// Read the configured remotes for one already-open repository.
pub fn read_remotes(session: &CoreSession, repo_id: &str) -> Result<Vec<RemoteInfo>, String> {
    if repo_id.is_empty() {
        return Err("No repository is open.".to_string());
    }
    let config = session
        .service()
        .get_repo_config(RepoConfigRequest {
            request_id: "repo-settings-read".into(),
            repo_id: repo_id.to_string(),
        })
        .map_err(|error| read_error_message(&error))?;
    let mut remotes: Vec<RemoteInfo> = config
        .remotes
        .into_iter()
        .map(RemoteInfo::from_config)
        .collect();
    remotes.sort_by(|left, right| left.name.cmp(&right.name));
    for index in 1..remotes.len() {
        if remotes[index - 1].name == remotes[index].name {
            remotes[index - 1].revision = None;
            remotes[index].revision = None;
        }
    }
    Ok(remotes)
}
