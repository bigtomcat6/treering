mod process;
mod repository;
mod project_discovery;
pub mod config;
mod history;
mod paths;
mod details;
mod diff;
mod compare;
mod tags;
pub(crate) mod signature;
mod guards;
mod graph;
mod worktree;
mod untracked;
/// The canonical empty tree object ID for the repository's object format.
pub fn empty_tree(format: crate::types::ObjectFormat) -> &'static str {
    match format {
        crate::types::ObjectFormat::Sha1 => "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        crate::types::ObjectFormat::Sha256 => "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
    }
}
pub(crate) use guards::WorktreeGuard;
pub(crate) use repository::{selection_environment,metadata_validation_failure};
pub(crate) use diff::read_file_diff_origin;
pub(crate) use compare::{WorkingPath,find_working_path,read_blob_text,read_compare,read_compare_diff,read_working_diff};
pub use diff::{read_file_diff,verify_selected_change};
pub use details::{RawSide,NativeChange,DetailData,read_details,parse_raw};
pub(crate) use details::{CommitExtra,read_details_with_extra,read_mailmap_identity};
pub(crate) use worktree::{UncommittedData,existing_reset_destination,read_head_commit,read_index_bytes,read_index_record,read_status_bytes,read_uncommitted,read_worktree_diff,read_worktree_file_state,read_workspace_affected,verify_hard_reset_destination,WorktreeEntryState,WorkspaceEntry,WorkspaceKind};
pub(crate) use worktree::{read_recreated_diff,read_recreated_bytes,verify_untracked};
pub(crate) use untracked::{WorktreeBytes,read_worktree_bytes,untracked_patch,validate_worktree_path};
pub use tags::read_tag_details;
pub(crate) use tags::read_tag_details_with_sig;
pub(crate) use signature::{commit_signature,tag_signature,verify_env};
pub use paths::{display_bytes,display_side,validate_tree_path};
pub use history::{NativeRef,RefSnapshot,HistoryPage,read_refs,history_roots,read_history,parse_log};
pub use graph::{StashRecord,GraphRefs,RootSelection,read_graph_refs,resolve_branch_names,graph_roots,read_graph_log,parse_stash_log,count_status_records,remote_of};
pub(crate) use graph::read_uncommitted_count;
pub use process::{Runner, Budget, ReadCancellation};
pub use project_discovery::{classify_project_root, RootKind};
pub(crate) use project_discovery::{ensure_git_executable_outside, executable_domains};
#[cfg(test)]
pub(crate) use process::ProcessPolicy;
pub(crate) use process::ProcessOutput;
pub(crate) use history::{run as strict_run, failed as strict_failed};
#[cfg(debug_assertions)]
pub(crate) use repository::test_metadata;
pub use repository::{GitExec, Repo, DiscoveryEnv, discover_git, discover_repo, revalidate_repo};
pub(crate) use repository::discover_git_cancellable;
#[cfg(test)]
#[path = "../../tests/common/mod.rs"]
mod test_common;
