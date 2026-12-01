# Git Graph parity contract

TreeRing tracks the user-visible context-menu actions and settings of the
Git Graph extension (behaviour baseline v1.30.0, including the
v1.31.0-beta.3 changes). Only user-visible behaviour is aligned: Git Graph
releases after v1.4.6 are not MIT-licensed, and no code or text from them is
included. The parts derived from the MIT-licensed v1.4.6 are listed in
`NOTICE`. The tests in `core/src/settings.rs` enforce both
tables below: every listed action and setting key must exist, and no unlisted
one may be added.

## 1. Context menu actions (58)

### branch (12)

| Action |
| --- |
| `menu:branch.checkout` |
| `menu:branch.rename` |
| `menu:branch.delete` |
| `menu:branch.merge` |
| `menu:branch.rebase` |
| `menu:branch.push` |
| `menu:branch.viewIssue` |
| `menu:branch.createPullRequest` |
| `menu:branch.createArchive` |
| `menu:branch.selectInBranchesDropdown` |
| `menu:branch.unselectInBranchesDropdown` |
| `menu:branch.copyName` |

### commit (11)

| Action |
| --- |
| `menu:commit.addTag` |
| `menu:commit.createBranch` |
| `menu:commit.checkout` |
| `menu:commit.cherrypick` |
| `menu:commit.revert` |
| `menu:commit.drop` |
| `menu:commit.merge` |
| `menu:commit.rebase` |
| `menu:commit.reset` |
| `menu:commit.copyHash` |
| `menu:commit.copySubject` |

### commitDetailsViewFile (9)

| Action |
| --- |
| `menu:commitDetailsViewFile.viewDiff` |
| `menu:commitDetailsViewFile.viewFileAtThisRevision` |
| `menu:commitDetailsViewFile.viewDiffWithWorkingFile` |
| `menu:commitDetailsViewFile.openFile` |
| `menu:commitDetailsViewFile.markAsReviewed` |
| `menu:commitDetailsViewFile.markAsNotReviewed` |
| `menu:commitDetailsViewFile.resetFileToThisRevision` |
| `menu:commitDetailsViewFile.copyAbsoluteFilePath` |
| `menu:commitDetailsViewFile.copyRelativeFilePath` |

### remoteBranch (11)

| Action |
| --- |
| `menu:remoteBranch.checkout` |
| `menu:remoteBranch.delete` |
| `menu:remoteBranch.fetch` |
| `menu:remoteBranch.merge` |
| `menu:remoteBranch.pull` |
| `menu:remoteBranch.viewIssue` |
| `menu:remoteBranch.createPullRequest` |
| `menu:remoteBranch.createArchive` |
| `menu:remoteBranch.selectInBranchesDropdown` |
| `menu:remoteBranch.unselectInBranchesDropdown` |
| `menu:remoteBranch.copyName` |

### stash (6)

| Action |
| --- |
| `menu:stash.apply` |
| `menu:stash.createBranch` |
| `menu:stash.pop` |
| `menu:stash.drop` |
| `menu:stash.copyName` |
| `menu:stash.copyHash` |

### tag (5)

| Action |
| --- |
| `menu:tag.viewDetails` |
| `menu:tag.delete` |
| `menu:tag.push` |
| `menu:tag.createArchive` |
| `menu:tag.copyName` |

### uncommittedChanges (4)

| Action |
| --- |
| `menu:uncommittedChanges.stash` |
| `menu:uncommittedChanges.reset` |
| `menu:uncommittedChanges.clean` |
| `menu:uncommittedChanges.openSourceControlView` |

## 2. Settings

### 2.1 Implemented settings (76)

| Setting |
| --- |
| `set:commitDetailsView.autoCenter` |
| `set:commitDetailsView.fileView.fileTree.compactFolders` |
| `set:commitDetailsView.fileView.type` |
| `set:commitDetailsView.location` |
| `set:contextMenuActionsVisibility` |
| `set:customBranchGlobPatterns` |
| `set:customEmojiShortcodeMappings` |
| `set:customPullRequestProviders` |
| `set:date.format` |
| `set:date.type` |
| `set:defaultColumnVisibility` |
| `set:dialog.addTag.pushToRemote` |
| `set:dialog.addTag.type` |
| `set:dialog.applyStash.reinstateIndex` |
| `set:dialog.cherryPick.noCommit` |
| `set:dialog.cherryPick.recordOrigin` |
| `set:dialog.createBranch.checkOut` |
| `set:dialog.deleteBranch.forceDelete` |
| `set:dialog.fetchIntoLocalBranch.forceFetch` |
| `set:dialog.fetchRemote.prune` |
| `set:dialog.fetchRemote.pruneTags` |
| `set:dialog.general.referenceInputSpaceSubstitution` |
| `set:dialog.merge.noCommit` |
| `set:dialog.merge.noFastForward` |
| `set:dialog.merge.squashCommits` |
| `set:dialog.merge.squashMessageFormat` |
| `set:dialog.popStash.reinstateIndex` |
| `set:dialog.pullBranch.noFastForward` |
| `set:dialog.pullBranch.squashCommits` |
| `set:dialog.pullBranch.squashMessageFormat` |
| `set:dialog.rebase.ignoreDate` |
| `set:dialog.rebase.launchInteractiveRebase` |
| `set:dialog.resetCurrentBranchToCommit.mode` |
| `set:dialog.resetUncommittedChanges.mode` |
| `set:dialog.stashUncommittedChanges.includeUntracked` |
| `set:enhancedAccessibility` |
| `set:fileEncoding` |
| `set:graph.colours` |
| `set:graph.style` |
| `set:graph.uncommittedChanges` |
| `set:keyboardShortcut.find` |
| `set:keyboardShortcut.refresh` |
| `set:keyboardShortcut.scrollToHead` |
| `set:keyboardShortcut.scrollToStash` |
| `set:markdown` |
| `set:referenceLabels.alignment` |
| `set:referenceLabels.combineLocalAndRemoteBranchLabels` |
| `set:repository.commits.fetchAvatars` |
| `set:repository.commits.initialLoad` |
| `set:repository.commits.loadMore` |
| `set:repository.commits.loadMoreAutomatically` |
| `set:repository.commits.mute.commitsThatAreNotAncestorsOfHead` |
| `set:repository.commits.mute.mergeCommits` |
| `set:repository.commits.order` |
| `set:repository.commits.showSignatureStatus` |
| `set:repository.fetchAndPrune` |
| `set:repository.fetchAndPruneTags` |
| `set:repository.includeCommitsMentionedByReflogs` |
| `set:repository.onLoad.scrollToHead` |
| `set:repository.onLoad.showCheckedOutBranch` |
| `set:repository.onLoad.showSpecificBranches` |
| `set:repository.onlyFollowFirstParent` |
| `set:repository.showCommitsOnlyReferencedByTags` |
| `set:repository.showRemoteBranches` |
| `set:repository.showRemoteHeads` |
| `set:repository.showStashes` |
| `set:repository.showTags` |
| `set:repository.showUncommittedChanges` |
| `set:repository.showUntrackedFiles` |
| `set:repository.sign.commits` |
| `set:repository.sign.tags` |
| `set:repository.useMailmap` |
| `set:repositoryDropdownOrder` |
| `set:integrations.terminalApp` |
| `set:integrations.openFileApp` |
| `set:git.extraPath` |

### 2.2 Desktop discovery setting (1)

| Setting |
| --- |
| `set:maxDepthOfRepoSearch` |

### 2.3 Deprecated upstream settings

The 29 settings deprecated upstream are not migrated. Unknown keys in the
settings file are ignored with a warning.
