//! Pure model for the repository-settings slice.
//!
//! The panel never edits a list in place. It reads remotes from core, then
//! submits one exact typed [`Action`] through an [`ActionOwner`]. Until T14
//! installs the production owner, this slice stays unmounted.

use std::fmt;

use treering_core::types::{Action, RemoteConfig, UrlIntent as CoreUrlIntent};

use crate::app_state::RowTarget;
use crate::session::ActionIntent;

/// The one conflict explanation required for remote edits.
pub const CONFLICT_MESSAGE: &str = "Remote configuration changed; reload.";

/// A configured URL that is safe to render and to include in `Debug` output.
///
/// Display masks user info; `Debug` never includes any URL text.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedUrl(String);

impl RedactedUrl {
    pub fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }

    /// The display form with any user-info credential replaced by `***`.
    pub fn masked(&self) -> String {
        mask_url(&self.0)
    }
}

impl fmt::Display for RedactedUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.masked())
    }
}

impl fmt::Debug for RedactedUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Replace credentials in a URL's user-info part with `***`.
///
/// Only the authority/user part is masked; an `@` later in the path is left
/// alone. Credentials may also appear in a scp-like `user@host:path` remote.
pub fn mask_url(url: &str) -> String {
    if let Some((scheme, _)) = url.split_once("://")
        && scheme.as_bytes().split_first().is_some_and(|(first, rest)| {
            first.is_ascii_alphabetic()
                && rest
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(byte))
        })
    {
        let authority_start = scheme.len() + 3;
        let authority_end = url[authority_start..]
            .find(['/', '?', '#'])
            .map_or(url.len(), |offset| authority_start + offset);
        if let Some(at) = url[authority_start..authority_end].rfind('@') {
            let at = authority_start + at;
            if at > authority_start {
                return format!("{}{}{}", &url[..authority_start], "***", &url[at..]);
            }
        }
        return url.to_string();
    }

    // scp-like `user@host:path` has no scheme. Require both an `@` and a `:`
    // before any slash so an ordinary local path containing `@` is untouched.
    let at = url.find('@');
    let colon = url.find(':');
    let slash = url.find('/');
    if let (Some(at), Some(colon)) = (at, colon) {
        if at > 0
            && at < colon
            && slash.is_none_or(|slash| colon < slash)
            && !url[..at].bytes().any(|byte| byte.is_ascii_whitespace())
        {
            return format!("***{}", &url[at..]);
        }
    }
    url.to_string()
}

/// One remote as returned by core. `url` and `push_url` are optional because
/// core's renderer projection currently withholds credential-bearing URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteInfo {
    pub name: String,
    pub url: Option<RedactedUrl>,
    pub push_url: Option<RedactedUrl>,
    pub revision: Option<String>,
}

impl RemoteInfo {
    pub fn from_config(config: RemoteConfig) -> Self {
        let revision = require_revision(&config.name, config.revision).ok();
        Self {
            name: config.name,
            url: config.url.map(RedactedUrl::new),
            push_url: config.push_url.map(RedactedUrl::new),
            revision,
        }
    }

    /// A fresh, non-empty revision token is required for every existing-remote
    /// edit. A missing token means this snapshot cannot authorize that write.
    pub fn expected_revision(&self) -> Result<String, IntentError> {
        require_revision(&self.name, self.revision.clone())
    }

    /// The fetch URL for display; a configured push URL overrides it only for
    /// push operations, never for the fetch row.
    pub fn fetch_display(&self) -> Option<String> {
        self.url.as_ref().map(RedactedUrl::masked)
    }

    /// The push URL for display, falling back to the fetch URL when Git would.
    pub fn push_display(&self) -> Option<String> {
        self.push_url
            .as_ref()
            .or(self.url.as_ref())
            .map(RedactedUrl::masked)
    }
}

/// Three-way URL edit. Fetch clear is passed to core for validation; push clear
/// is refused until the action owner can guarantee an effective fetch fallback.
#[derive(Clone, PartialEq, Eq)]
pub enum UrlIntent {
    Keep,
    Replace(String),
    Clear,
}

impl UrlIntent {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Keep => "Keep",
            Self::Replace(_) => "Replace",
            Self::Clear => "Clear",
        }
    }

    fn to_core(&self) -> CoreUrlIntent {
        match self {
            Self::Keep => CoreUrlIntent::Unchanged {},
            Self::Replace(value) => CoreUrlIntent::Replace {
                value: value.clone(),
            },
            Self::Clear => CoreUrlIntent::Clear {},
        }
    }
}

impl fmt::Debug for UrlIntent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Keep => formatter.write_str("Keep"),
            Self::Replace(_) => formatter.write_str("Replace(<redacted>)"),
            Self::Clear => formatter.write_str("Clear"),
        }
    }
}

/// Form state for add/edit operations. `Debug` never prints raw URLs.
#[derive(Clone, PartialEq, Eq)]
pub enum FormState {
    Add {
        name: String,
        fetch_url: String,
        push_url: String,
    },
    Edit {
        name: String,
        original_revision: Option<String>,
        fetch_intent: UrlIntent,
        push_intent: UrlIntent,
    },
}

impl fmt::Debug for FormState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Add { name, .. } => formatter
                .debug_struct("Add")
                .field("name", name)
                .field("fetch_url", &"<redacted>")
                .field("push_url", &"<redacted>")
                .finish(),
            Self::Edit {
                name,
                original_revision,
                fetch_intent,
                push_intent,
            } => formatter
                .debug_struct("Edit")
                .field("name", name)
                .field("original_revision", original_revision)
                .field("fetch_intent", fetch_intent)
                .field("push_intent", push_intent)
                .finish(),
        }
    }
}

/// Confirmation dialog state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmState {
    DeleteRemote { name: String },
    PruneRemote { name: String },
}

/// Panel state machine. No repository and an empty repository are separate
/// zero states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelPhase {
    Loading,
    Ready,
    NoRepository,
    Error(String),
}

/// UI state for the panel.
#[derive(Clone, Debug)]
pub struct PanelState {
    pub phase: PanelPhase,
    pub remotes: Vec<RemoteInfo>,
    pub form: Option<FormState>,
    pub confirm: Option<ConfirmState>,
    pub error: Option<String>,
}

impl PanelState {
    pub fn loading() -> Self {
        Self {
            phase: PanelPhase::Loading,
            remotes: Vec::new(),
            form: None,
            confirm: None,
            error: None,
        }
    }

    pub fn ready(remotes: Vec<RemoteInfo>) -> Self {
        Self {
            phase: PanelPhase::Ready,
            remotes,
            form: None,
            confirm: None,
            error: None,
        }
    }

    pub fn no_repository() -> Self {
        Self {
            phase: PanelPhase::NoRepository,
            remotes: Vec::new(),
            form: None,
            confirm: None,
            error: None,
        }
    }

    pub fn error(message: String) -> Self {
        Self {
            phase: PanelPhase::Error(message),
            remotes: Vec::new(),
            form: None,
            confirm: None,
            error: None,
        }
    }

    pub fn get_remote(&self, name: &str) -> Option<&RemoteInfo> {
        let mut matches = self.remotes.iter().filter(|remote| remote.name == name);
        let row = matches.next()?;
        matches.next().is_none().then_some(row)
    }

    pub fn is_editing(&self, name: &str) -> bool {
        matches!(&self.form, Some(FormState::Edit { name: current, .. }) if current == name)
    }

    pub fn is_adding(&self) -> bool {
        matches!(&self.form, Some(FormState::Add { .. }))
    }
}

/// A builder could not produce a safe typed intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntentError {
    /// No non-empty revision token was available for an existing remote.
    MissingRevision,
    LossyRemoteName,
    PushFallbackUnverified,
}

impl IntentError {
    pub fn message(self) -> &'static str {
        match self {
            Self::MissingRevision => CONFLICT_MESSAGE,
            Self::LossyRemoteName => {
                "This remote name cannot be identified exactly; edit it outside TreeRing."
            }
            Self::PushFallbackUnverified => {
                "Cannot verify the fetch fallback. Keep or replace the push URL."
            }
        }
    }
}

fn require_revision(name: &str, revision: Option<String>) -> Result<String, IntentError> {
    // Core's lossy projection can issue a literal U+FFFD remote's token to a different row.
    if name.contains('\u{fffd}') {
        return Err(IntentError::LossyRemoteName);
    }
    revision
        .filter(|revision| !revision.is_empty())
        .ok_or(IntentError::MissingRevision)
}

impl fmt::Display for IntentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

/// The only production write boundary this slice knows: submit an intent to
/// the action owner. T14 installs that owner; tests use a recording fake.
pub trait ActionOwner {
    fn request(&mut self, intent: ActionIntent) -> Result<(), SubmitError>;
}

/// A typed submission did not reach the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitError(pub String);

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Submit without touching local list state. The owner is the sole writer.
pub fn submit(owner: &mut dyn ActionOwner, intent: ActionIntent) -> Result<(), SubmitError> {
    owner.request(intent)
}

fn intent(
    repo_epoch: u64,
    graph_revision: u64,
    action: Action,
    target: RowTarget,
    description: String,
    needs_dialog: bool,
) -> ActionIntent {
    ActionIntent {
        repo_epoch,
        graph_revision,
        action,
        target,
        description,
        needs_dialog,
    }
}

/// Add exactly one remote and deliberately disable the post-add fetch.
pub fn build_add_remote_intent(
    repo_epoch: u64,
    graph_revision: u64,
    target: RowTarget,
    name: String,
    fetch_url: String,
    push_url: Option<String>,
) -> ActionIntent {
    let action = Action::AddRemote {
        name: name.clone(),
        url: fetch_url,
        push_url,
        fetch: false,
    };
    intent(
        repo_epoch,
        graph_revision,
        action,
        target,
        format!("Add remote '{}'", name),
        false,
    )
}

/// Edit one existing remote's URLs without renaming it.
pub fn build_edit_remote_intent(
    repo_epoch: u64,
    graph_revision: u64,
    target: RowTarget,
    name: String,
    expected_revision: Option<String>,
    fetch_intent: UrlIntent,
    push_intent: UrlIntent,
) -> Result<ActionIntent, IntentError> {
    let expected_revision = require_revision(&name, expected_revision)?;
    // Renderer URLs are withheld, and even a replacement does not prove the
    // effective push resolution. T14 must guarantee fallback at execution.
    if push_intent == UrlIntent::Clear {
        return Err(IntentError::PushFallbackUnverified);
    }
    let action = Action::EditRemote {
        name: name.clone(),
        new_name: name.clone(),
        expected_revision,
        url: fetch_intent.to_core(),
        push_url: push_intent.to_core(),
    };
    Ok(intent(
        repo_epoch,
        graph_revision,
        action,
        target,
        format!("Edit remote '{}'", name),
        false,
    ))
}

/// Delete one existing remote after confirmation.
pub fn build_delete_remote_intent(
    repo_epoch: u64,
    graph_revision: u64,
    target: RowTarget,
    name: String,
    expected_revision: Option<String>,
) -> Result<ActionIntent, IntentError> {
    let expected_revision = require_revision(&name, expected_revision)?;
    let action = Action::DeleteRemote {
        name: name.clone(),
        expected_revision,
    };
    Ok(intent(
        repo_epoch,
        graph_revision,
        action,
        target,
        format!("Delete remote '{}'", name),
        true, // the action owner must confirm before deleting
    ))
}

/// Prune one existing remote after confirmation.
pub fn build_prune_remote_intent(
    repo_epoch: u64,
    graph_revision: u64,
    target: RowTarget,
    name: String,
    expected_revision: Option<String>,
) -> Result<ActionIntent, IntentError> {
    let expected_revision = require_revision(&name, expected_revision)?;
    let action = Action::PruneRemote {
        name: name.clone(),
        expected_revision,
    };
    Ok(intent(
        repo_epoch,
        graph_revision,
        action,
        target,
        format!("Prune remote '{}'", name),
        true, // the action owner must confirm before pruning
    ))
}

/// Map a core action failure to the user-facing explanation. A stale revision
/// is always the exact reload instruction; other failures keep core's reason.
pub fn action_failure_message(error: &treering_core::types::AppError) -> String {
    use treering_core::types::ErrorCode;
    match error.code {
        ErrorCode::StaleRequest => CONFLICT_MESSAGE.to_string(),
        ErrorCode::RepositoryChanged | ErrorCode::StaleSession => {
            "Repository state changed; reload.".to_string()
        }
        _ => error.message.clone(),
    }
}
