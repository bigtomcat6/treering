# Git Graph parity contract

TreeRing tracks the user-visible context-menu actions of the Git Graph
extension (behaviour baseline v1.30.0, including the v1.31.0-beta.3 changes).
Only user-visible behaviour is aligned: Git Graph releases after v1.4.6 are not
MIT-licensed, and no code or text from them is included. The parts derived from
the MIT-licensed v1.4.6 are listed in `NOTICE`. The action table below records
the user-visible inventory this product tracks.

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

## 2. TreeRing-native preferences

TreeRing does not mirror Git Graph's settings inventory, file format or
repository-file import channel. The upstream settings table, the legacy
`.vscode` repository configuration-file read/export/import path and the derived
settings DTOs are intentionally removed; no compatibility reader is retained.
The native preferences document is `preferences-v1.json` in the existing
TreeRing application-data directory (and separately in the find directory), and
it contains only the preferences the GPUI application actually uses:

| Group | Fields |
| --- | --- |
| `timeline` | `commitOrder` (`date`, `authorDate`, `topo`), `timestampSource` (`author`, `commit`), `dateDisplay` (`utcDay`, `utcTimestamp`, `relative`) |
| `rows` | `showAuthor`, `showDate`, `showRemoteBranches`, `showTags`, `firstParentOnly` |
| `search` | `findShortcut`, `caseSensitive`, `regex` |
| `discovery` | `scanDepth` |

The defaults are date order, author timestamps, the UTC calendar day as the
visible date, the `F` find shortcut and a scan depth of 3. The full timestamp
remains selectable. Signing and squash-message behavior are operation defaults,
not stored preferences. Graph lane colours are chosen by the GPUI painter for
both nodes and lines and are not a preference.

The legacy `settings.json` is never opened, quarantined, migrated or rewritten
by TreeRing. Native repository states and real Git configuration behavior are
unchanged; the removed import channel's obsolete `lastImportAt` field is ignored
when reading native state.
