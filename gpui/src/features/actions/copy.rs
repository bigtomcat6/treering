//! User-visible action copy shared by the context menus, dialogs and progress
//! banner. The strings mirror the Solid frontend's local-action UI so the GPUI
//! construction keeps the same wording for the approved first batch.

use treering_core::types::{ActionStatus, ResetMode, StepStatus};

/// The approved local action kinds. Anything not listed here is hidden from the
/// GPUI context menus in this batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalActionKind {
    CheckoutBranch,
    CheckoutRemoteBranch,
    CreateBranch,
    RenameBranch,
    DeleteBranch,
    Merge,
    Rebase,
    CheckoutCommit,
    CherryPick,
    Revert,
    ResetBranch,
    AddTag,
    DeleteTag,
    DropCommit,
    StashPush,
    StashApply,
    StashPop,
    StashDrop,
    StashBranch,
    ResetUncommitted,
    CleanUntracked,
    ResetFileToRevision,
}

pub(super) fn submit_label(kind: LocalActionKind) -> &'static str {
    match kind {
        LocalActionKind::CheckoutBranch => "检出分支",
        LocalActionKind::CheckoutRemoteBranch => "检出远程分支",
        LocalActionKind::CreateBranch => "创建分支",
        LocalActionKind::RenameBranch => "重命名",
        LocalActionKind::DeleteBranch => "删除分支",
        LocalActionKind::Merge => "合并",
        LocalActionKind::Rebase => "变基",
        LocalActionKind::CheckoutCommit => "检出提交",
        LocalActionKind::CherryPick => "拣选",
        LocalActionKind::Revert => "还原",
        LocalActionKind::ResetBranch => "重置",
        LocalActionKind::AddTag => "添加标签",
        LocalActionKind::DeleteTag => "删除标签",
        LocalActionKind::DropCommit => "丢弃提交",
        LocalActionKind::StashPush => "暂存改动",
        LocalActionKind::StashApply => "应用 stash",
        LocalActionKind::StashPop => "弹出 stash",
        LocalActionKind::StashDrop => "丢弃 stash",
        LocalActionKind::StashBranch => "创建分支",
        LocalActionKind::ResetUncommitted => "重置未提交改动",
        LocalActionKind::CleanUntracked => "清理未跟踪文件",
        LocalActionKind::ResetFileToRevision => "恢复文件",
    }
}

/// A short description of what the operation changes and the risk it carries.
/// These are shown above the form fields, so every mutation is confirmed with
/// readable context instead of a bare "are you sure" prompt.
pub(super) fn risk(kind: LocalActionKind) -> &'static str {
    match kind {
        LocalActionKind::CheckoutBranch => "将检出该本地分支并更新工作区。",
        LocalActionKind::CheckoutRemoteBranch => {
            "将创建本地分支并显式跟踪对应的远程分支；同名本地分支不能被覆盖。"
        }
        // Solid renders no generic risk sentence for this form; its only
        // in-form notes are the collision warning and the checkout toggle.
        LocalActionKind::CreateBranch => "",
        LocalActionKind::RenameBranch => {
            "重命名当前分支时 HEAD 会跟随新名称；不能覆盖已有本地分支。"
        }
        LocalActionKind::DeleteBranch => "将删除本地分支。",
        LocalActionKind::Merge => "冲突时不会自动中止；请在外部工具处理后刷新仓库。",
        LocalActionKind::Rebase => "冲突时不会自动中止；请在外部工具处理后刷新仓库。",
        LocalActionKind::CheckoutCommit => {
            "检出提交会进入分离 HEAD：不在任何分支上，后续提交需要先新建分支才能保留。"
        }
        LocalActionKind::CherryPick => {
            "不创建提交时，改动只应用到工作区与暂存区，之后需要自行提交。"
        }
        LocalActionKind::Revert => "还原会创建新提交；合并提交必须明确主父提交。",
        // Solid shows the exact `HeadState` destination and mode help instead
        // of a generic reset warning.
        LocalActionKind::ResetBranch => "",
        // The tag form's rendered notes are the type/field/message/collision
        // text; there is no generic tag risk sentence in Solid.
        LocalActionKind::AddTag => "",
        LocalActionKind::DeleteTag => "删除标签会永久移除该标签，无法从应用内恢复。",
        LocalActionKind::DropCommit => {
            "丢弃提交会改写当前分支历史：该提交之后的所有提交都会重写；根提交、合并提交或不在 HEAD 祖先链上的提交会被 core 拒绝。"
        }
        LocalActionKind::StashPush => "将暂存区与工作区的改动保存到 stash；可留空消息。",
        LocalActionKind::StashApply => "应用 stash 到当前工作区；可同时恢复暂存区。stash 会保留。",
        LocalActionKind::StashPop => "弹出 stash：应用后从 stash 列表移除。可同时恢复暂存区。",
        LocalActionKind::StashDrop => "丢弃 stash 不可撤回。",
        LocalActionKind::StashBranch => "从 stash 创建一个新分支并检出；stash 会被移除。",
        LocalActionKind::ResetUncommitted => {
            "Mixed 清空暂存区并保留工作区；Hard 同时丢弃工作区改动，无法恢复。"
        }
        LocalActionKind::CleanUntracked => "清理未跟踪文件不可撤回；忽略规则中的文件不会被删除。",
        LocalActionKind::ResetFileToRevision => {
            "只恢复该文件的工作区内容；已暂存的改动会保留。"
        }
    }
}

pub(crate) const STALE: &str = "仓库已变化，请重新选择操作目标。";
pub(crate) const BLOCKED: &str = "操作进行中，请稍候。";
pub(crate) const FIX_FIELDS: &str = "请修正标出的字段。";
pub(crate) const UNCERTAIN: &str = "操作结果无法确认，请检查仓库后重新打开应用。";
pub(crate) const CANCEL_NOT_MATCHED: &str = "取消请求未匹配当前动作，动作仍在执行。";
pub(crate) const TRUST_WARNING: &str =
    "Git 可能以你的权限运行仓库配置的钩子或辅助程序。";
pub(crate) const TRUST_ONLY_TRUSTED: &str = "仅对信任的仓库继续。";
pub(crate) const TRUST_ACK: &str = "我信任此仓库";
pub(crate) const TRUST_REQUIRED: &str = "请确认仅对信任的仓库执行写操作。";

pub(crate) const MENU_CHECKOUT: &str = "检出分支";
pub(crate) const MENU_CHECKOUT_REMOTE: &str = "检出远程分支";
pub(crate) const MENU_RENAME: &str = "重命名分支";
pub(crate) const MENU_DELETE: &str = "删除分支";
pub(crate) const MENU_MERGE: &str = "合并到当前分支";
pub(crate) const MENU_REBASE: &str = "变基当前分支到此处";
pub(crate) const MENU_CHECKOUT_COMMIT: &str = "检出提交";
pub(crate) const MENU_CREATE_BRANCH: &str = "创建分支";
pub(crate) const MENU_ADD_TAG: &str = "添加标签";
pub(crate) const MENU_CHERRY_PICK: &str = "拣选提交";
pub(crate) const MENU_REVERT: &str = "还原提交";
pub(crate) const MENU_RESET: &str = "重置当前分支";
pub(crate) const MENU_DROP_COMMIT: &str = "丢弃提交…";
pub(crate) const MENU_DELETE_TAG: &str = "删除标签";
pub(crate) const MENU_VIEW_TAG_DETAILS: &str = "查看标签详情";
pub(crate) const MENU_COPY_COMMIT_HASH: &str = "复制提交哈希";
pub(crate) const MENU_COPY_SHORT_HASH: &str = "复制短哈希";
pub(crate) const MENU_COPY_SUBJECT: &str = "复制提交说明";
pub(crate) const MENU_COPY_BRANCH_NAME: &str = "复制分支名称";
pub(crate) const MENU_COPY_TAG_NAME: &str = "复制标签名称";
pub(crate) const MENU_SELECT_IN_FILTER: &str = "在分支筛选中选中";
pub(crate) const MENU_REMOVE_FROM_FILTER: &str = "从分支筛选中取消";
pub(crate) const MENU_STASH_APPLY: &str = "应用 stash…";
pub(crate) const MENU_STASH_POP: &str = "弹出 stash…";
pub(crate) const MENU_STASH_BRANCH: &str = "从 stash 创建分支…";
pub(crate) const MENU_STASH_DROP: &str = "丢弃 stash…";
pub(crate) const MENU_COPY_STASH_NAME: &str = "复制 stash 选择器";
pub(crate) const MENU_COPY_STASH_HASH: &str = "复制 stash 哈希";
pub(crate) const MENU_STASH_CHANGES: &str = "暂存改动…";
pub(crate) const MENU_RESET_UNCOMMITTED: &str = "重置未提交改动…";
pub(crate) const MENU_CLEAN_UNTRACKED: &str = "清理未跟踪文件…";

pub(crate) const GRAPH_STALE: &str = "图已过期，正在刷新；写操作暂不可用。";
pub(crate) const READ_ONLY: &str =
    "另一个实例正在使用应用数据目录；读操作可用，写操作已禁用。";
pub(crate) const FILTER_CLEARS_HEAD: &str = "当前为 HEAD 筛选；选择后会改为该分支筛选。";
pub(crate) const FILTER_REPLACES: &str = "选择后会替换当前的分支筛选。";

pub(crate) const CURRENT_BRANCH_CHECKOUT: &str = "当前分支已检出，不能重复检出。";
pub(crate) const CURRENT_BRANCH_DELETE: &str = "不能删除当前检出的分支。";
pub(crate) const CURRENT_BRANCH_MERGE: &str = "不能将当前分支合并到自身。";
pub(crate) const CURRENT_BRANCH_REBASE: &str = "不能将当前分支变基到自身。";

pub(crate) const FIELD_NAME: &str = "分支名称（必填）";
pub(crate) const FIELD_NEW_NAME: &str = "新分支名称（必填）";
pub(crate) const FIELD_BRANCH_NAME: &str = "本地分支名称（必填）";
pub(crate) const FIELD_TAG_NAME: &str = "标签名称（必填）";
pub(crate) const FIELD_TAG_MESSAGE: &str = "标签消息（附注标签必填）";
pub(crate) const FIELD_STASH_MESSAGE: &str = "stash 消息（可留空）";

pub(crate) const STASH_INCLUDE_UNTRACKED: &str = "包含未跟踪文件";
pub(crate) const STASH_REINSTATE_INDEX: &str = "恢复暂存区（--index）";
pub(crate) const CLEAN_DIRECTORIES: &str = "包含未跟踪目录（-d）";
pub(crate) const RESET_UNCOMMITTED_LABEL: &str = "重置模式";
pub(crate) const RESET_UNCOMMITTED_MIXED: &str = "Mixed（保留工作区）";
pub(crate) const RESET_UNCOMMITTED_HARD: &str = "Hard（丢弃改动）";
pub(crate) const RESET_UNCOMMITTED_MIXED_HELP: &str = "清空暂存区，保留工作区改动。";
pub(crate) const RESET_UNCOMMITTED_HARD_HELP: &str =
    "同时丢弃工作区与暂存区的所有未提交改动；阻碍重置写入的未跟踪文件或目录也会被删除。";
pub(crate) const RESET_UNCOMMITTED_HARD_WARNING: &str =
    "Hard 会丢弃所有未提交的工作区与暂存区改动，无法恢复；阻碍重置写入的未跟踪文件或目录也会被删除。请确认没有未保存的内容。";
pub(crate) const CLEAN_WARNING: &str = "清理不可撤回；忽略规则中的文件不会被删除。";
pub(crate) const STASH_DROP_WARNING: &str = "丢弃 stash 不可撤回。";
pub(crate) const STASH_EMPTY_NOTE: &str = "工作区没有可暂存的改动时，Git 会成功但不创建 stash。";
pub(crate) const DROP_COMMIT_WARNING: &str =
    "丢弃提交会改写历史；core 会拒绝根提交、合并提交和非 HEAD 祖先。";
pub(crate) const RESET_FILE_PREFIX: &str = "Overwrite ";
pub(crate) const RESET_FILE_MIDDLE: &str = " in the working tree with the version from ";
pub(crate) const RESET_FILE_SUFFIX: &str = "? Local changes to this file will be lost.";

pub(crate) const CREATE_CHECKOUT: &str = "创建后检出";
pub(crate) const CREATE_FORCE: &str = "我确认强制替换同名分支";
pub(crate) const TAG_FORCE: &str = "我确认强制替换同名标签";
pub(crate) const DELETE_FORCE: &str = "强制删除（即使分支尚未完全合并）";
pub(crate) const MERGE_NO_FF: &str = "不快进（始终创建合并提交）";
pub(crate) const MERGE_SQUASH: &str = "压缩提交";
pub(crate) const MERGE_NO_COMMIT: &str = "不创建提交";
pub(crate) const MERGE_SQUASH_NOTE: &str = "压缩提交已启用，不快进不是另一个生效选项。";
pub(crate) const REBASE_IGNORE_DATE: &str = "使用当前时间（忽略作者日期）";
pub(crate) const CHERRY_PICK_RECORD_ORIGIN: &str = "记录来源（-x）";
pub(crate) const CHERRY_PICK_NO_COMMIT: &str = "不创建提交";
pub(crate) const CHERRY_PICK_NO_COMMIT_NOTE: &str =
    "不创建提交时，改动只应用到工作区与暂存区，之后需要自行提交。";
pub(crate) const REVERT_NOTE: &str = "还原会创建新提交；合并提交必须明确主父提交。";
pub(crate) const ADD_TAG_ANNOTATED: &str = "附注标签";
pub(crate) const ADD_TAG_LIGHTWEIGHT: &str = "轻量标签";
pub(crate) const ADD_TAG_MESSAGE_NOTE: &str =
    "附注标签必须填写消息；Enter 在消息内换行，不会提交表单。";
pub(crate) const DELETE_TAG_NOTE: &str = "删除标签会永久移除该标签，无法从应用内恢复。";

pub(crate) const PARENT_INDEX_LABEL: &str = "父提交（合并提交必选）";
pub(crate) const PARENT_INDEX_NOTE: &str = "索引从 1 开始，对应所选合并提交的父提交顺序。";
pub(crate) const PARENT_INDEX_NONE_NOTE: &str = "该提交不是合并提交，将发送 parentIndex:null。";
pub(crate) const PARENT_INDEX_REQUIRED: &str = "合并提交必须选择一个父提交。";

pub(crate) const RESET_MODE_LABEL: &str = "重置模式";
pub(crate) const RESET_SOFT: &str = "Soft（保留暂存）";
pub(crate) const RESET_MIXED: &str = "Mixed（保留工作区）";
pub(crate) const RESET_HARD: &str = "Hard（丢弃改动）";
pub(crate) const RESET_SOFT_HELP: &str = "移动 HEAD，保留暂存区与工作区的改动。";
pub(crate) const RESET_MIXED_HELP: &str = "移动 HEAD 并重置暂存区，保留工作区改动。";
pub(crate) const RESET_HARD_HELP: &str =
    "移动 HEAD，并丢弃受影响的工作区与暂存区改动；阻碍重置写入的未跟踪文件或目录也会被删除。";
pub(crate) const RESET_HARD_WARNING: &str = "Hard 会丢弃受影响的工作区与暂存区改动，无法恢复；阻碍重置写入的未跟踪文件或目录也会被删除。请确认没有未保存的内容。";

pub(crate) const FORCE_DELETE_PROMPT: &str = "分支“";
pub(crate) const FORCE_DELETE_PROMPT_SUFFIX: &str = "”尚未完全合并，仍要强制删除吗？";
pub(crate) const FORCE_DELETE_NOTE: &str = "确认后会发送一个新的强制删除请求；不会复用上一次动作。";
pub(crate) const KEEP_BRANCH: &str = "保留分支";
pub(crate) const CONFIRM_FORCE_DELETE: &str = "确认强制删除";

pub(crate) const PROGRESS_RUNNING: &str = "正在执行…";
pub(crate) const PROGRESS_CANCELLING: &str = "正在取消，等待操作结束…";
pub(crate) const CANCEL_ACTION: &str = "取消操作";
pub(crate) const DISMISS: &str = "关闭";

pub(super) fn action_summary(result: &treering_core::types::ActionResult) -> &'static str {
    if result.status == ActionStatus::Failed
        && result
            .steps
            .iter()
            .any(|step| step.status == StepStatus::Succeeded)
    {
        return "操作部分完成，部分步骤失败。";
    }
    match result.status {
        ActionStatus::Succeeded => "操作已完成。",
        ActionStatus::Failed => "操作失败。",
        ActionStatus::Cancelled => "操作已取消。",
        ActionStatus::ConfirmationRequired => "需要确认后才能继续。",
    }
}

pub(super) fn step_status(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Succeeded => "成功",
        StepStatus::Failed => "失败",
        StepStatus::Cancelled => "已取消",
        StepStatus::Skipped => "已跳过",
    }
}

pub(super) fn reset_mode_label(mode: ResetMode) -> &'static str {
    match mode {
        ResetMode::Soft => RESET_SOFT,
        ResetMode::Mixed => RESET_MIXED,
        ResetMode::Hard => RESET_HARD,
    }
}

pub(super) fn reset_mode_help(mode: ResetMode) -> &'static str {
    match mode {
        ResetMode::Soft => RESET_SOFT_HELP,
        ResetMode::Mixed => RESET_MIXED_HELP,
        ResetMode::Hard => RESET_HARD_HELP,
    }
}

pub(super) fn step_kind_label(kind: treering_core::types::StepKind) -> &'static str {
    match kind {
        treering_core::types::StepKind::Checkout => "checkout",
        treering_core::types::StepKind::CreateBranch => "createBranch",
        treering_core::types::StepKind::RenameBranch => "renameBranch",
        treering_core::types::StepKind::DeleteBranch => "deleteBranch",
        treering_core::types::StepKind::Merge => "merge",
        treering_core::types::StepKind::CommitSquash => "commitSquash",
        treering_core::types::StepKind::Rebase => "rebase",
        treering_core::types::StepKind::CherryPick => "cherryPick",
        treering_core::types::StepKind::Revert => "revert",
        treering_core::types::StepKind::DropCommit => "dropCommit",
        treering_core::types::StepKind::Reset => "reset",
        treering_core::types::StepKind::AddTag => "addTag",
        treering_core::types::StepKind::DeleteTag => "deleteTag",
        treering_core::types::StepKind::Stash => "stash",
        treering_core::types::StepKind::StashApply => "stashApply",
        treering_core::types::StepKind::StashPop => "stashPop",
        treering_core::types::StepKind::StashDrop => "stashDrop",
        treering_core::types::StepKind::StashBranch => "stashBranch",
        treering_core::types::StepKind::Clean => "clean",
        treering_core::types::StepKind::ResetFile => "resetFile",
        other => {
            // The first GPUI batch never sends remote, stash, workspace or
            // repository-setting steps; this fallback keeps a returned step
            // readable if a fixture unexpectedly produces one.
            let _ = other;
            "action"
        }
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;

    #[test]
    fn solid_menu_titles_match_the_rendered_context_menu() {
        assert_eq!(MENU_CHECKOUT, "检出分支");
        assert_eq!(MENU_CHECKOUT_REMOTE, "检出远程分支");
        assert_eq!(MENU_RENAME, "重命名分支");
        assert_eq!(MENU_DELETE, "删除分支");
        assert_eq!(MENU_MERGE, "合并到当前分支");
        assert_eq!(MENU_REBASE, "变基当前分支到此处");
        assert_eq!(MENU_CHECKOUT_COMMIT, "检出提交");
        assert_eq!(MENU_CREATE_BRANCH, "创建分支");
        assert_eq!(MENU_ADD_TAG, "添加标签");
        assert_eq!(MENU_CHERRY_PICK, "拣选提交");
        assert_eq!(MENU_REVERT, "还原提交");
        assert_eq!(MENU_RESET, "重置当前分支");
        assert_eq!(MENU_DELETE_TAG, "删除标签");
    }

    #[test]
    fn solid_confirmation_copy_is_stable() {
        assert_eq!(submit_label(LocalActionKind::CreateBranch), "创建分支");
        assert_eq!(
            risk(LocalActionKind::CheckoutCommit),
            "检出提交会进入分离 HEAD：不在任何分支上，后续提交需要先新建分支才能保留。"
        );
        assert_eq!(
            risk(LocalActionKind::Merge),
            "冲突时不会自动中止；请在外部工具处理后刷新仓库。"
        );
        assert_eq!(
            risk(LocalActionKind::CherryPick),
            "不创建提交时，改动只应用到工作区与暂存区，之后需要自行提交。"
        );
        assert_eq!(risk(LocalActionKind::CreateBranch), "");
        assert_eq!(risk(LocalActionKind::ResetBranch), "");
        assert_eq!(risk(LocalActionKind::AddTag), "");
        assert_eq!(
            TRUST_WARNING.to_owned() + " " + TRUST_ONLY_TRUSTED,
            "Git 可能以你的权限运行仓库配置的钩子或辅助程序。 仅对信任的仓库继续。"
        );
        assert_eq!(
            FORCE_DELETE_PROMPT.to_owned() + "topic" + FORCE_DELETE_PROMPT_SUFFIX,
            "分支“topic”尚未完全合并，仍要强制删除吗？"
        );
        assert_eq!(
            FORCE_DELETE_NOTE,
            "确认后会发送一个新的强制删除请求；不会复用上一次动作。"
        );
        assert_eq!(
            action_summary(&failed_with_success()),
            "操作部分完成，部分步骤失败。"
        );
        assert_eq!(step_status(StepStatus::Succeeded), "成功");
        assert_eq!(reset_mode_label(ResetMode::Hard), "Hard（丢弃改动）");
        assert_eq!(CANCEL_NOT_MATCHED, "取消请求未匹配当前动作，动作仍在执行。");
    }

    #[test]
    fn reset_file_confirmation_is_the_approved_sentence() {
        assert_eq!(
            format!(
                "{}README.md{}abc1234{}",
                RESET_FILE_PREFIX, RESET_FILE_MIDDLE, RESET_FILE_SUFFIX
            ),
            "Overwrite README.md in the working tree with the version from abc1234? Local changes to this file will be lost."
        );
    }

    fn failed_with_success() -> treering_core::types::ActionResult {
        use treering_core::types::{ActionResult, ActionStep, Warning};
        ActionResult {
            status: ActionStatus::Failed,
            steps: vec![
                ActionStep {
                    step: treering_core::types::StepKind::Merge,
                    target: None,
                    status: StepStatus::Succeeded,
                    message: None,
                },
                ActionStep {
                    step: treering_core::types::StepKind::CommitSquash,
                    target: None,
                    status: StepStatus::Failed,
                    message: Some("fixture".into()),
                },
            ],
            confirmation: None,
            notices: Vec::<Warning>::new(),
            refresh: true,
        }
    }
}
