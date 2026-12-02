//! Read-only detail data for the selected commit.
//!
//! Core owns every Git read. This module only adapts the existing public core
//! results into display rows, a feature-local file tree/list and diff notes.
//! Nothing here writes to the repository or keeps a repository handle after the
//! worker returns.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use treering_core::exec::CancelToken;
use treering_core::git::{
    Budget, DetailData, NativeChange, Repo, Runner, discover_git, discover_repo, display_side,
    read_file_diff, revalidate_repo,
};
use treering_core::types::{
    AppError, ChangeDetailsRequest, ChangeDetailsResult, ChangeDiffRequest, ChangeDiffResult,
    ChangeFileStatus, ChangeStatus, ChangeTarget, Comparison, ComparisonFrom, DiffResult,
    DiffStatus, FileSide, GitCommitDetails, SignatureInfo, SignatureStatus, Warning,
};
use crate::session::CoreSession;

use super::patch::{DiffLine, LineKind, parse_patch};
use crate::data::discovery_environment;

const READ_BUDGET: Duration = Duration::from_secs(120);
const CANCELLED: &str = "Details load cancelled";

/// One loaded commit detail. The panel holds this only for the selection key
/// that requested it; a result for any other key is discarded before display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DetailView {
    pub commit: GitCommitDetails,
    pub comparison: Comparison,
    pub changes: Vec<ChangeView>,
    pub warnings: Vec<Warning>,
    pub signature: Option<SignatureInfo>,
    /// Verifier/config failure. Kept apart from `warnings` and the detail
    /// result so the commit and changed files still render.
    pub signature_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ChangeView {
    pub status: ChangeStatus,
    pub from: Option<FileSide>,
    pub to: Option<FileSide>,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub similarity: Option<u8>,
    /// The exact core identity used by the diff read; never rebuilt from text.
    pub identity: ChangeIdentity,
}

/// The exact identity of one changed file. Session-backed rows use the core
/// `detailsId`/`fileId` pair; fixture rows keep the native change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ChangeIdentity {
    Native(NativeChange),
    Bound { details_id: String, file_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffData {
    pub result: DiffResult,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum FileView {
    #[default]
    Tree,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FileRow {
    Folder {
        key: String,
        name: String,
        depth: usize,
        open: bool,
    },
    File {
        index: usize,
        name: String,
        depth: usize,
    },
}

pub(super) type DetailLoader =
    Arc<dyn Fn(&Path, &str, CancelToken) -> Result<DetailView, String> + Send + Sync>;
pub(super) type DiffLoader = Arc<
    dyn Fn(&Path, &Comparison, &NativeChange, CancelToken) -> Result<DiffData, String>
        + Send
        + Sync,
>;

pub(super) fn default_detail_loader() -> DetailLoader {
    Arc::new(load_details)
}

pub(super) fn default_diff_loader() -> DiffLoader {
    Arc::new(load_diff)
}

struct OpenRepo {
    runner: Runner,
    git: treering_core::git::GitExec,
    repo: Repo,
    budget: Budget,
}

fn message(error: AppError) -> String {
    error.message
}

fn open(path: &Path, cancel: &CancelToken) -> Result<OpenRepo, String> {
    let environment = discovery_environment(path)?;
    let budget = Budget::with_duration(READ_BUDGET);
    let runner = Runner::for_cancellable_read(cancel.clone());
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let git = discover_git(&runner, &environment, &budget).map_err(message)?;
    let repo = discover_repo(&runner, &git, path, &budget).map_err(message)?;
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    Ok(OpenRepo {
        runner,
        git,
        repo,
        budget,
    })
}

fn change_view(change: &NativeChange) -> Result<ChangeView, String> {
    Ok(ChangeView {
        status: change.status.clone(),
        from: change
            .from
            .as_ref()
            .map(display_side)
            .transpose()
            .map_err(message)?,
        to: change
            .to
            .as_ref()
            .map(display_side)
            .transpose()
            .map_err(message)?,
        additions: change.additions,
        deletions: change.deletions,
        similarity: change.similarity,
        identity: ChangeIdentity::Native(change.clone()),
    })
}

pub(super) fn load_details(
    path: &Path,
    oid: &str,
    cancel: CancelToken,
) -> Result<DetailView, String> {
    let open = open(path, &cancel)?;
    revalidate_repo(&open.runner, &open.git, &open.repo, &open.budget).map_err(message)?;
    let (details, signature) =
        DetailData::read_with_signature(&open.runner, &open.git, &open.repo, oid, &open.budget)
            .map_err(message)?;
    revalidate_repo(&open.runner, &open.git, &open.repo, &open.budget).map_err(message)?;
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let changes = details
        .changes
        .iter()
        .map(change_view)
        .collect::<Result<Vec<_>, _>>()?;
    let mut warnings = details.warnings;
    let (signature, signature_error) = match signature {
        Ok((signature, signature_warnings)) => {
            warnings.extend(signature_warnings);
            (signature, None)
        }
        Err(error) => (None, Some(error.message)),
    };
    Ok(DetailView {
        commit: details.commit,
        comparison: details.comparison,
        changes,
        warnings,
        signature,
        signature_error,
    })
}

pub(super) fn load_diff(
    path: &Path,
    comparison: &Comparison,
    change: &NativeChange,
    cancel: CancelToken,
) -> Result<DiffData, String> {
    let open = open(path, &cancel)?;
    let result = read_file_diff(
        &open.runner,
        &open.git,
        &open.repo,
        comparison,
        change,
        &open.budget,
    )
    .map_err(message)?;
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    let lines = result.patch.as_deref().map(parse_patch).unwrap_or_default();
    Ok(DiffData { result, lines })
}

/// Read one commit's details through the retained core query. The signature is
/// part of the core result; no repo is reopened here.
pub(super) fn load_session_details(
    session: &CoreSession,
    repo_id: &str,
    query_id: &str,
    oid: &str,
    cancel: CancelToken,
) -> Result<DetailView, String> {
    let result = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "detail-load".into(),
                repo_id: repo_id.into(),
                query_id: query_id.into(),
                target: ChangeTarget::Commit { oid: oid.into() },
            },
            cancel,
        )
        .map_err(|error| error.message)?;
    detail_view_from_core(result)
}

fn detail_view_from_core(result: ChangeDetailsResult) -> Result<DetailView, String> {
    let commit = result
        .commit
        .ok_or_else(|| "Details result has no commit".to_string())?;
    let git_commit = GitCommitDetails {
        hash: commit.hash.clone(),
        parents: commit.parents.clone(),
        author: commit.author.clone(),
        email: commit.author_email.clone(),
        committer: commit.committer.clone(),
        body: commit.body.clone(),
        date: commit.author_date,
    };
    let comparison = Comparison {
        from: commit.parents.first().map_or(ComparisonFrom::EmptyTree, |parent| {
            ComparisonFrom::Commit { oid: parent.clone() }
        }),
        to: treering_core::types::ComparisonTo::Commit { oid: commit.hash.clone() },
        parent_index: None,
    };
    let changes = result
        .files
        .iter()
        .map(|change| {
            let status = match change.status {
                ChangeFileStatus::A => ChangeStatus::A,
                ChangeFileStatus::M => ChangeStatus::M,
                ChangeFileStatus::D => ChangeStatus::D,
                ChangeFileStatus::R => ChangeStatus::R,
                ChangeFileStatus::T => ChangeStatus::T,
                ChangeFileStatus::U => ChangeStatus::M,
            };
            Ok(ChangeView {
                status,
                from: change.from.as_ref().map(core_side_to_file_side).transpose()?,
                to: change.to.as_ref().map(core_side_to_file_side).transpose()?,
                additions: change.additions,
                deletions: change.deletions,
                similarity: change.similarity.map(|value| value.min(u8::MAX as u64) as u8),
                identity: ChangeIdentity::Bound {
                    details_id: result.details_id.clone(),
                    file_id: change.file_id.clone(),
                },
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut warnings = result.warnings;
    let signature_error = warnings
        .iter()
        .find(|warning| warning.code == "signatureError")
        .map(|warning| warning.message.clone());
    if signature_error.is_some() {
        warnings.retain(|warning| warning.code != "signatureError");
    }
    Ok(DetailView {
        commit: git_commit,
        comparison,
        changes,
        warnings,
        signature: commit.signature.clone(),
        signature_error,
    })
}

fn core_side_to_file_side(side: &treering_core::types::ChangeSide) -> Result<FileSide, String> {
    Ok(FileSide {
        display_path: side.display_path.clone(),
        display_components: side.display_components.clone(),
        path_encoding: side.path_encoding,
        mode: side.mode.clone(),
        object_kind: side.object_kind,
        object_oid: side.object_oid.clone().unwrap_or_default(),
    })
}

pub(super) fn load_session_diff(
    session: &CoreSession,
    repo_id: &str,
    query_id: &str,
    details_id: &str,
    file_id: &str,
    comparison: &Comparison,
    cancel: CancelToken,
) -> Result<DiffData, String> {
    let result = session
        .change_diff(
            ChangeDiffRequest {
                request_id: "diff-load".into(),
                repo_id: repo_id.into(),
                query_id: query_id.into(),
                details_id: details_id.into(),
                file_id: file_id.into(),
            },
            cancel,
        )
        .map_err(|error| error.message)?;
    diff_data_from_core(result, comparison)
}

fn diff_data_from_core(
    result: ChangeDiffResult,
    comparison: &Comparison,
) -> Result<DiffData, String> {
    let lines = result.patch.as_deref().map(parse_patch).unwrap_or_default();
    Ok(DiffData {
        result: DiffResult {
            comparison: comparison.clone(),
            from: result.from.as_ref().map(core_side_to_file_side).transpose()?,
            to: result.to.as_ref().map(core_side_to_file_side).transpose()?,
            status: result.status,
            patch: result.patch,
            warnings: result.warnings,
        },
        lines,
    })
}

pub(super) fn short_oid(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

pub(super) fn comparison_text(comparison: &Comparison) -> String {
    match &comparison.from {
        ComparisonFrom::Commit { oid } => format!("Relative to first parent {}", short_oid(oid)),
        ComparisonFrom::EmptyTree => "Root commit, compared with the empty tree".to_string(),
    }
}

pub(super) fn split_message(message: &str) -> (String, String) {
    let Some((title, body)) = message.split_once('\n') else {
        return (message.trim_end().to_string(), String::new());
    };
    // Remove only leading blank lines; the first content line keeps its own
    // indentation (Solid's `/^(?:[ \t]*\r?\n)+/` behavior).
    let mut body = body;
    loop {
        if body.is_empty() {
            break;
        }
        let line_end = body.find('\n').unwrap_or(body.len());
        if body[..line_end].trim().is_empty() {
            body = &body[(line_end + 1).min(body.len())..];
        } else {
            break;
        }
    }
    (title.trim_end().to_string(), body.trim_end().to_string())
}

pub(super) fn status_letter(status: &ChangeStatus) -> &'static str {
    match status {
        ChangeStatus::A => "A",
        ChangeStatus::M => "M",
        ChangeStatus::D => "D",
        ChangeStatus::R => "R",
        ChangeStatus::T => "T",
    }
}

pub(super) fn change_side(change: &ChangeView) -> Option<&FileSide> {
    if change.status == ChangeStatus::D {
        change.from.as_ref()
    } else {
        change.to.as_ref().or(change.from.as_ref())
    }
}

pub(super) fn change_path(change: &ChangeView) -> &str {
    change_side(change)
        .map(|side| side.display_path.as_str())
        .unwrap_or("")
}

pub(super) fn row_label(change: &ChangeView, name: &str) -> String {
    if change.status != ChangeStatus::R {
        return name.to_string();
    }
    let from = change
        .from
        .as_ref()
        .map(|side| side.display_path.as_str())
        .unwrap_or("");
    let to = change
        .to
        .as_ref()
        .map(|side| side.display_path.as_str())
        .unwrap_or("");
    let similarity = change
        .similarity
        .map(|score| format!(" ({score}% similar)"))
        .unwrap_or_default();
    format!("{from} → {to}{similarity}")
}

fn side_components(change: &ChangeView) -> Vec<String> {
    change_side(change)
        .map(|side| side.display_components.clone())
        .unwrap_or_default()
}

#[derive(Default)]
struct Folder {
    name: String,
    key: String,
    folders: BTreeMap<String, Folder>,
    files: Vec<usize>,
}

fn folder<'a>(root: &'a mut Folder, components: &[String]) -> &'a mut Folder {
    let mut node = root;
    let mut path = Vec::new();
    for component in components {
        path.push(component.clone());
        let key = path.join("/");
        let child = node
            .folders
            .entry(component.clone())
            .or_insert_with(|| Folder {
                name: component.clone(),
                key,
                ..Folder::default()
            });
        node = child;
    }
    node
}

pub(super) fn file_rows(
    view: &DetailView,
    file_view: FileView,
    closed: &BTreeSet<String>,
) -> Vec<FileRow> {
    if file_view == FileView::List {
        return view
            .changes
            .iter()
            .enumerate()
            .map(|(index, change)| FileRow::File {
                index,
                name: change_path(change).to_string(),
                depth: 0,
            })
            .collect();
    }

    let mut root = Folder::default();
    for (index, change) in view.changes.iter().enumerate() {
        let components = side_components(change);
        let folders = &components[..components.len().saturating_sub(1)];
        folder(&mut root, folders).files.push(index);
    }

    fn walk(folder: &Folder, closed: &BTreeSet<String>, depth: usize, rows: &mut Vec<FileRow>) {
        for child in folder.folders.values() {
            let open = !closed.contains(&child.key);
            rows.push(FileRow::Folder {
                key: child.key.clone(),
                name: child.name.clone(),
                depth,
                open,
            });
            if open {
                walk(child, closed, depth + 1, rows);
            }
        }
        for index in &folder.files {
            rows.push(FileRow::File {
                index: *index,
                name: folder.name.clone(),
                depth,
            });
        }
    }

    let mut rows = Vec::new();
    walk(&root, closed, 0, &mut rows);
    // Leaf file names come from the change itself; folder rows above keep their
    // own name.
    for row in &mut rows {
        if let FileRow::File { index, name, .. } = row {
            if let Some(change) = view.changes.get(*index) {
                let components = side_components(change);
                *name = components
                    .last()
                    .cloned()
                    .unwrap_or_else(|| change_path(change).to_string());
            }
        }
    }
    rows
}

pub(super) struct SignatureView {
    pub tone: SignatureTone,
    pub label: &'static str,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SignatureTone {
    Good,
    Warning,
    Danger,
    Muted,
}

pub(super) fn signature_view(signature: Option<&SignatureInfo>) -> SignatureView {
    let Some(signature) = signature else {
        return SignatureView {
            tone: SignatureTone::Muted,
            label: "No signature status",
            description:
                "No signature status was provided; this does not mean the commit is valid.".into(),
        };
    };
    let (tone, label, description) = match signature.status {
        SignatureStatus::G => (SignatureTone::Good, "Valid", "Signature is valid."),
        SignatureStatus::U => (
            SignatureTone::Warning,
            "Unknown trust",
            "Signature is valid, but the signer's trust is unknown.",
        ),
        SignatureStatus::X => (
            SignatureTone::Danger,
            "Expired signature",
            "Signature has expired.",
        ),
        SignatureStatus::Y => (
            SignatureTone::Danger,
            "Expired key",
            "Signature key has expired.",
        ),
        SignatureStatus::R => (
            SignatureTone::Danger,
            "Revoked key",
            "Signature key has been revoked.",
        ),
        SignatureStatus::E => (
            SignatureTone::Warning,
            "Cannot verify",
            "Signature cannot be verified.",
        ),
        SignatureStatus::B => (
            SignatureTone::Danger,
            "Bad signature",
            "Signature is invalid.",
        ),
    };
    let mut details = Vec::new();
    if !signature.signer.is_empty() {
        details.push(format!("signer {}", signature.signer));
    }
    if !signature.key.is_empty() {
        details.push(format!("key {}", signature.key));
    }
    let description = if details.is_empty() {
        description.to_string()
    } else {
        format!("{description} {}", details.join("; "))
    };
    SignatureView {
        tone,
        label,
        description,
    }
}

pub(super) fn signature_status_key(signature: Option<&SignatureInfo>) -> String {
    signature
        .map(|signature| match signature.status {
            SignatureStatus::G => "G",
            SignatureStatus::U => "U",
            SignatureStatus::X => "X",
            SignatureStatus::Y => "Y",
            SignatureStatus::R => "R",
            SignatureStatus::E => "E",
            SignatureStatus::B => "B",
        })
        .unwrap_or("none")
        .to_string()
}

pub(super) struct DiffNote {
    pub key: &'static str,
    pub text: &'static str,
}

pub(super) fn diff_note(diff: &DiffData) -> Option<DiffNote> {
    match diff.result.status {
        DiffStatus::Binary => Some(DiffNote {
            key: "binary",
            text: "Binary file; no text diff is shown.",
        }),
        DiffStatus::TooLarge => Some(DiffNote {
            key: "tooLarge",
            text: "Patch exceeds the safety limit; it is not truncated.",
        }),
        DiffStatus::UnsupportedEncoding => Some(DiffNote {
            key: "unsupportedEncoding",
            text: "Patch is not UTF-8; the text cannot be shown.",
        }),
        DiffStatus::Submodule => Some(DiffNote {
            key: "submodule",
            text: "Submodules are not expanded.",
        }),
        DiffStatus::Text => {
            // A mode-only change or pure rename can still produce a metadata
            // patch (`old mode`/`rename from`/...). Only content lines prove a
            // text diff exists.
            let has_content = diff.lines.iter().any(|line| {
                matches!(
                    line.kind,
                    LineKind::Context | LineKind::Add | LineKind::Del | LineKind::NoNewline
                )
            });
            if diff.result.patch.as_deref() == Some("") || !has_content {
                Some(DiffNote {
                    key: "empty",
                    text: "No content change (mode-only or pure rename).",
                })
            } else {
                None
            }
        }
    }
}

pub(super) fn side_meta(side: &FileSide) -> String {
    let kind = match side.object_kind {
        treering_core::types::ObjectKind::Blob => "blob",
        treering_core::types::ObjectKind::Gitlink => "gitlink",
    };
    format!("mode {} · {kind} {}", side.mode, side.object_oid)
}
