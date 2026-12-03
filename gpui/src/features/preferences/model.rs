//! Pure preferences-form model: sections, field identities, sparse patches,
//! per-section defaults and value formatting.
//!
//! This module owns no GPUI state and never writes core settings. The panel
//! converts one user interaction into exactly one `PreferencesPatch`, which
//! preserves every untouched field in the native `preferences-v1.json`.

use treering_core::types::{
    AboutResult, CommitOrder, DateDisplay, DetailsPatch, DiscoveryPatch, FileView, GraphPatch,
    PagingPatch, Preferences, PreferencesPatch, RowsPatch, SearchPatch, TimelinePatch,
    TimestampSource,
};

/// One addressable section of the preferences panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Section {
    Timeline,
    Rows,
    Graph,
    Paging,
    Search,
    Details,
    Discovery,
    About,
}

impl Section {
    pub(crate) const ALL: [Section; 8] = [
        Section::Timeline,
        Section::Rows,
        Section::Graph,
        Section::Paging,
        Section::Search,
        Section::Details,
        Section::Discovery,
        Section::About,
    ];

    pub(crate) fn key(self) -> &'static str {
        match self {
            Section::Timeline => "timeline",
            Section::Rows => "rows",
            Section::Graph => "graph",
            Section::Paging => "paging",
            Section::Search => "search",
            Section::Details => "details",
            Section::Discovery => "discovery",
            Section::About => "about",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Section::Timeline => "Timeline",
            Section::Rows => "Rows",
            Section::Graph => "Graph",
            Section::Paging => "Paging",
            Section::Search => "Search",
            Section::Details => "Details",
            Section::Discovery => "Discovery",
            Section::About => "About",
        }
    }

    /// Whether this section owns a restorable preferences group. About has no
    /// settings, and every other section has a "Restore defaults" action.
    pub(crate) fn has_defaults(self) -> bool {
        !matches!(self, Section::About)
    }
}

/// One boolean preference row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BoolField {
    RowsAuthor,
    RowsDate,
    RowsRemoteBranches,
    RowsTags,
    RowsFirstParent,
    RowsMuteMerge,
    RowsMuteNonAncestors,
    GraphStashes,
    GraphUncommitted,
    GraphUntracked,
    GraphRemoteHeads,
    GraphReflogs,
    GraphMailmap,
    GraphTagOnly,
    PagingAutoLoad,
    SearchCaseSensitive,
    SearchRegex,
    DetailsCompactFolders,
}

impl BoolField {
    pub(crate) const ALL: [BoolField; 18] = [
        BoolField::RowsAuthor,
        BoolField::RowsDate,
        BoolField::RowsRemoteBranches,
        BoolField::RowsTags,
        BoolField::RowsFirstParent,
        BoolField::RowsMuteMerge,
        BoolField::RowsMuteNonAncestors,
        BoolField::GraphStashes,
        BoolField::GraphUncommitted,
        BoolField::GraphUntracked,
        BoolField::GraphRemoteHeads,
        BoolField::GraphReflogs,
        BoolField::GraphMailmap,
        BoolField::GraphTagOnly,
        BoolField::PagingAutoLoad,
        BoolField::SearchCaseSensitive,
        BoolField::SearchRegex,
        BoolField::DetailsCompactFolders,
    ];

    pub(crate) fn section(self) -> Section {
        match self {
            BoolField::RowsAuthor
            | BoolField::RowsDate
            | BoolField::RowsRemoteBranches
            | BoolField::RowsTags
            | BoolField::RowsFirstParent
            | BoolField::RowsMuteMerge
            | BoolField::RowsMuteNonAncestors => Section::Rows,
            BoolField::GraphStashes
            | BoolField::GraphUncommitted
            | BoolField::GraphUntracked
            | BoolField::GraphRemoteHeads
            | BoolField::GraphReflogs
            | BoolField::GraphMailmap
            | BoolField::GraphTagOnly => Section::Graph,
            BoolField::PagingAutoLoad => Section::Paging,
            BoolField::SearchCaseSensitive | BoolField::SearchRegex => Section::Search,
            BoolField::DetailsCompactFolders => Section::Details,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            BoolField::RowsAuthor => "rows.showAuthor",
            BoolField::RowsDate => "rows.showDate",
            BoolField::RowsRemoteBranches => "rows.showRemoteBranches",
            BoolField::RowsTags => "rows.showTags",
            BoolField::RowsFirstParent => "rows.firstParentOnly",
            BoolField::RowsMuteMerge => "rows.muteMergeCommits",
            BoolField::RowsMuteNonAncestors => "rows.muteNonAncestors",
            BoolField::GraphStashes => "graph.showStashes",
            BoolField::GraphUncommitted => "graph.showUncommitted",
            BoolField::GraphUntracked => "graph.showUntracked",
            BoolField::GraphRemoteHeads => "graph.showRemoteHeads",
            BoolField::GraphReflogs => "graph.includeReflogs",
            BoolField::GraphMailmap => "graph.useMailmap",
            BoolField::GraphTagOnly => "graph.showTagOnlyCommits",
            BoolField::PagingAutoLoad => "paging.autoLoad",
            BoolField::SearchCaseSensitive => "search.caseSensitive",
            BoolField::SearchRegex => "search.regex",
            BoolField::DetailsCompactFolders => "details.compactFolders",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            BoolField::RowsAuthor => "Author",
            BoolField::RowsDate => "Date",
            BoolField::RowsRemoteBranches => "Remote branches",
            BoolField::RowsTags => "Tags",
            BoolField::RowsFirstParent => "First parent only",
            BoolField::RowsMuteMerge => "Mute merge commits",
            BoolField::RowsMuteNonAncestors => "Mute non-ancestors",
            BoolField::GraphStashes => "Stashes",
            BoolField::GraphUncommitted => "Uncommitted changes",
            BoolField::GraphUntracked => "Untracked files",
            BoolField::GraphRemoteHeads => "Remote HEAD",
            BoolField::GraphReflogs => "Include reflogs",
            BoolField::GraphMailmap => "Use mailmap",
            BoolField::GraphTagOnly => "Commits referenced only by tags",
            BoolField::PagingAutoLoad => "Load more automatically",
            BoolField::SearchCaseSensitive => "Case sensitive by default",
            BoolField::SearchRegex => "Regex by default",
            BoolField::DetailsCompactFolders => "Compact folders",
        }
    }

    pub(crate) fn value(self, preferences: &Preferences) -> bool {
        match self {
            BoolField::RowsAuthor => preferences.rows.show_author,
            BoolField::RowsDate => preferences.rows.show_date,
            BoolField::RowsRemoteBranches => preferences.rows.show_remote_branches,
            BoolField::RowsTags => preferences.rows.show_tags,
            BoolField::RowsFirstParent => preferences.rows.first_parent_only,
            BoolField::RowsMuteMerge => preferences.rows.mute_merge_commits,
            BoolField::RowsMuteNonAncestors => preferences.rows.mute_non_ancestors,
            BoolField::GraphStashes => preferences.graph.show_stashes,
            BoolField::GraphUncommitted => preferences.graph.show_uncommitted,
            BoolField::GraphUntracked => preferences.graph.show_untracked,
            BoolField::GraphRemoteHeads => preferences.graph.show_remote_heads,
            BoolField::GraphReflogs => preferences.graph.include_reflogs,
            BoolField::GraphMailmap => preferences.graph.use_mailmap,
            BoolField::GraphTagOnly => preferences.graph.show_tag_only_commits,
            BoolField::PagingAutoLoad => preferences.paging.auto_load,
            BoolField::SearchCaseSensitive => preferences.search.case_sensitive,
            BoolField::SearchRegex => preferences.search.regex,
            BoolField::DetailsCompactFolders => preferences.details.compact_folders,
        }
    }

    pub(crate) fn patch(self, value: bool) -> PreferencesPatch {
        match self {
            BoolField::RowsAuthor
            | BoolField::RowsDate
            | BoolField::RowsRemoteBranches
            | BoolField::RowsTags
            | BoolField::RowsFirstParent
            | BoolField::RowsMuteMerge
            | BoolField::RowsMuteNonAncestors => {
                let mut rows = RowsPatch::default();
                match self {
                    BoolField::RowsAuthor => rows.show_author = Some(value),
                    BoolField::RowsDate => rows.show_date = Some(value),
                    BoolField::RowsRemoteBranches => rows.show_remote_branches = Some(value),
                    BoolField::RowsTags => rows.show_tags = Some(value),
                    BoolField::RowsFirstParent => rows.first_parent_only = Some(value),
                    BoolField::RowsMuteMerge => rows.mute_merge_commits = Some(value),
                    BoolField::RowsMuteNonAncestors => rows.mute_non_ancestors = Some(value),
                    _ => unreachable!(),
                }
                PreferencesPatch {
                    rows: Some(rows),
                    ..PreferencesPatch::default()
                }
            }
            BoolField::GraphStashes
            | BoolField::GraphUncommitted
            | BoolField::GraphUntracked
            | BoolField::GraphRemoteHeads
            | BoolField::GraphReflogs
            | BoolField::GraphMailmap
            | BoolField::GraphTagOnly => {
                let mut graph = GraphPatch::default();
                match self {
                    BoolField::GraphStashes => graph.show_stashes = Some(value),
                    BoolField::GraphUncommitted => graph.show_uncommitted = Some(value),
                    BoolField::GraphUntracked => graph.show_untracked = Some(value),
                    BoolField::GraphRemoteHeads => graph.show_remote_heads = Some(value),
                    BoolField::GraphReflogs => graph.include_reflogs = Some(value),
                    BoolField::GraphMailmap => graph.use_mailmap = Some(value),
                    BoolField::GraphTagOnly => graph.show_tag_only_commits = Some(value),
                    _ => unreachable!(),
                }
                PreferencesPatch {
                    graph: Some(graph),
                    ..PreferencesPatch::default()
                }
            }
            BoolField::PagingAutoLoad => PreferencesPatch {
                paging: Some(PagingPatch {
                    auto_load: Some(value),
                    ..PagingPatch::default()
                }),
                ..PreferencesPatch::default()
            },
            BoolField::SearchCaseSensitive => PreferencesPatch {
                search: Some(SearchPatch {
                    case_sensitive: Some(value),
                    ..SearchPatch::default()
                }),
                ..PreferencesPatch::default()
            },
            BoolField::SearchRegex => PreferencesPatch {
                search: Some(SearchPatch {
                    regex: Some(value),
                    ..SearchPatch::default()
                }),
                ..PreferencesPatch::default()
            },
            BoolField::DetailsCompactFolders => PreferencesPatch {
                details: Some(DetailsPatch {
                    compact_folders: Some(value),
                    ..DetailsPatch::default()
                }),
                ..PreferencesPatch::default()
            },
        }
    }
}

/// One single-choice preference row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ChoiceField {
    TimelineOrder,
    TimelineSource,
    TimelineDate,
    SearchShortcut,
    DetailsFileView,
}

impl ChoiceField {
    pub(crate) const ALL: [ChoiceField; 5] = [
        ChoiceField::TimelineOrder,
        ChoiceField::TimelineSource,
        ChoiceField::TimelineDate,
        ChoiceField::SearchShortcut,
        ChoiceField::DetailsFileView,
    ];

    pub(crate) fn section(self) -> Section {
        match self {
            ChoiceField::TimelineOrder
            | ChoiceField::TimelineSource
            | ChoiceField::TimelineDate => Section::Timeline,
            ChoiceField::SearchShortcut => Section::Search,
            ChoiceField::DetailsFileView => Section::Details,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            ChoiceField::TimelineOrder => "timeline.commitOrder",
            ChoiceField::TimelineSource => "timeline.timestampSource",
            ChoiceField::TimelineDate => "timeline.dateDisplay",
            ChoiceField::SearchShortcut => "search.findShortcut",
            ChoiceField::DetailsFileView => "details.fileView",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            ChoiceField::TimelineOrder => "Commit order",
            ChoiceField::TimelineSource => "Timestamp source",
            ChoiceField::TimelineDate => "Date display",
            ChoiceField::SearchShortcut => "Find shortcut",
            ChoiceField::DetailsFileView => "File view",
        }
    }

    pub(crate) fn options(self) -> Vec<(&'static str, &'static str)> {
        match self {
            ChoiceField::TimelineOrder => vec![
                ("date", "Date"),
                ("authorDate", "Author date"),
                ("topo", "Topological"),
            ],
            ChoiceField::TimelineSource => {
                vec![("author", "Author date"), ("commit", "Commit date")]
            }
            ChoiceField::TimelineDate => vec![
                ("utcDay", "UTC day"),
                ("utcTimestamp", "UTC timestamp"),
                ("relative", "Relative"),
            ],
            ChoiceField::SearchShortcut => FIND_LETTERS.to_vec(),
            ChoiceField::DetailsFileView => vec![("tree", "Tree"), ("list", "List")],
        }
    }

    pub(crate) fn value(self, preferences: &Preferences) -> String {
        match self {
            ChoiceField::TimelineOrder => match preferences.timeline.commit_order {
                CommitOrder::Date => "date",
                CommitOrder::AuthorDate => "authorDate",
                CommitOrder::Topo => "topo",
            },
            ChoiceField::TimelineSource => match preferences.timeline.timestamp_source {
                TimestampSource::Author => "author",
                TimestampSource::Commit => "commit",
            },
            ChoiceField::TimelineDate => match preferences.timeline.date_display {
                DateDisplay::UtcDay => "utcDay",
                DateDisplay::UtcTimestamp => "utcTimestamp",
                DateDisplay::Relative => "relative",
            },
            ChoiceField::SearchShortcut => &preferences.search.find_shortcut,
            ChoiceField::DetailsFileView => match preferences.details.file_view {
                FileView::Tree => "tree",
                FileView::List => "list",
            },
        }
        .to_string()
    }

    pub(crate) fn patch(self, value: &str) -> Option<PreferencesPatch> {
        match self {
            ChoiceField::TimelineOrder => Some(PreferencesPatch {
                timeline: Some(TimelinePatch {
                    commit_order: Some(match value {
                        "date" => CommitOrder::Date,
                        "authorDate" => CommitOrder::AuthorDate,
                        "topo" => CommitOrder::Topo,
                        _ => return None,
                    }),
                    ..TimelinePatch::default()
                }),
                ..PreferencesPatch::default()
            }),
            ChoiceField::TimelineSource => Some(PreferencesPatch {
                timeline: Some(TimelinePatch {
                    timestamp_source: Some(match value {
                        "author" => TimestampSource::Author,
                        "commit" => TimestampSource::Commit,
                        _ => return None,
                    }),
                    ..TimelinePatch::default()
                }),
                ..PreferencesPatch::default()
            }),
            ChoiceField::TimelineDate => Some(PreferencesPatch {
                timeline: Some(TimelinePatch {
                    date_display: Some(match value {
                        "utcDay" => DateDisplay::UtcDay,
                        "utcTimestamp" => DateDisplay::UtcTimestamp,
                        "relative" => DateDisplay::Relative,
                        _ => return None,
                    }),
                    ..TimelinePatch::default()
                }),
                ..PreferencesPatch::default()
            }),
            ChoiceField::SearchShortcut => {
                if !is_find_letter(value) {
                    return None;
                }
                Some(PreferencesPatch {
                    search: Some(SearchPatch {
                        find_shortcut: Some(value.to_string()),
                        ..SearchPatch::default()
                    }),
                    ..PreferencesPatch::default()
                })
            }
            ChoiceField::DetailsFileView => Some(PreferencesPatch {
                details: Some(DetailsPatch {
                    file_view: Some(match value {
                        "tree" => FileView::Tree,
                        "list" => FileView::List,
                        _ => return None,
                    }),
                    ..DetailsPatch::default()
                }),
                ..PreferencesPatch::default()
            }),
        }
    }
}

/// One integer preference row. The stepper bounds match the core validator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum IntField {
    PagingInitial,
    PagingMore,
    DiscoveryDepth,
}

impl IntField {
    pub(crate) const ALL: [IntField; 3] = [
        IntField::PagingInitial,
        IntField::PagingMore,
        IntField::DiscoveryDepth,
    ];

    pub(crate) fn section(self) -> Section {
        match self {
            IntField::PagingInitial | IntField::PagingMore => Section::Paging,
            IntField::DiscoveryDepth => Section::Discovery,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            IntField::PagingInitial => "paging.initialCount",
            IntField::PagingMore => "paging.moreCount",
            IntField::DiscoveryDepth => "discovery.scanDepth",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            IntField::PagingInitial => "Initial commit count",
            IntField::PagingMore => "Additional commit count",
            IntField::DiscoveryDepth => "Project scan depth",
        }
    }

    pub(crate) fn range(self) -> (i64, i64) {
        match self {
            IntField::PagingInitial => (1, 100_000),
            IntField::PagingMore => (1, 5_000),
            IntField::DiscoveryDepth => (0, 16),
        }
    }

    pub(crate) fn value(self, preferences: &Preferences) -> i64 {
        match self {
            IntField::PagingInitial => preferences.paging.initial_count as i64,
            IntField::PagingMore => preferences.paging.more_count as i64,
            IntField::DiscoveryDepth => preferences.discovery.scan_depth as i64,
        }
    }

    pub(crate) fn patch(self, value: i64) -> PreferencesPatch {
        match self {
            IntField::PagingInitial => PreferencesPatch {
                paging: Some(PagingPatch {
                    initial_count: Some(value as usize),
                    ..PagingPatch::default()
                }),
                ..PreferencesPatch::default()
            },
            IntField::PagingMore => PreferencesPatch {
                paging: Some(PagingPatch {
                    more_count: Some(value as usize),
                    ..PagingPatch::default()
                }),
                ..PreferencesPatch::default()
            },
            IntField::DiscoveryDepth => PreferencesPatch {
                discovery: Some(DiscoveryPatch {
                    scan_depth: Some(value as u8),
                    ..DiscoveryPatch::default()
                }),
                ..PreferencesPatch::default()
            },
        }
    }
}

/// One field or section a failed write can be attributed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum FieldKey {
    Bool(BoolField),
    Choice(ChoiceField),
    Int(IntField),
    Section(Section),
}

impl FieldKey {
    pub(crate) fn section(self) -> Section {
        match self {
            FieldKey::Bool(field) => field.section(),
            FieldKey::Choice(field) => field.section(),
            FieldKey::Int(field) => field.section(),
            FieldKey::Section(section) => section,
        }
    }

    pub(crate) fn label(self) -> String {
        match self {
            FieldKey::Bool(field) => field.key().to_string(),
            FieldKey::Choice(field) => field.key().to_string(),
            FieldKey::Int(field) => field.key().to_string(),
            FieldKey::Section(section) => section.label().to_string(),
        }
    }
}

/// Sparse patch that restores one section to the confirmed model defaults.
/// A single write carries every field in the section and leaves other groups
/// untouched.
pub(crate) fn section_defaults(section: Section) -> PreferencesPatch {
    let defaults = Preferences::default();
    match section {
        Section::Timeline => PreferencesPatch {
            timeline: Some(TimelinePatch {
                commit_order: Some(defaults.timeline.commit_order),
                timestamp_source: Some(defaults.timeline.timestamp_source),
                date_display: Some(defaults.timeline.date_display),
            }),
            ..PreferencesPatch::default()
        },
        Section::Rows => PreferencesPatch {
            rows: Some(RowsPatch {
                show_author: Some(defaults.rows.show_author),
                show_date: Some(defaults.rows.show_date),
                show_remote_branches: Some(defaults.rows.show_remote_branches),
                show_tags: Some(defaults.rows.show_tags),
                first_parent_only: Some(defaults.rows.first_parent_only),
                mute_merge_commits: Some(defaults.rows.mute_merge_commits),
                mute_non_ancestors: Some(defaults.rows.mute_non_ancestors),
            }),
            ..PreferencesPatch::default()
        },
        Section::Graph => PreferencesPatch {
            graph: Some(GraphPatch {
                show_stashes: Some(defaults.graph.show_stashes),
                show_uncommitted: Some(defaults.graph.show_uncommitted),
                show_untracked: Some(defaults.graph.show_untracked),
                show_remote_heads: Some(defaults.graph.show_remote_heads),
                include_reflogs: Some(defaults.graph.include_reflogs),
                use_mailmap: Some(defaults.graph.use_mailmap),
                show_tag_only_commits: Some(defaults.graph.show_tag_only_commits),
            }),
            ..PreferencesPatch::default()
        },
        Section::Paging => PreferencesPatch {
            paging: Some(PagingPatch {
                initial_count: Some(defaults.paging.initial_count),
                more_count: Some(defaults.paging.more_count),
                auto_load: Some(defaults.paging.auto_load),
            }),
            ..PreferencesPatch::default()
        },
        Section::Search => PreferencesPatch {
            search: Some(SearchPatch {
                find_shortcut: Some(defaults.search.find_shortcut.clone()),
                case_sensitive: Some(defaults.search.case_sensitive),
                regex: Some(defaults.search.regex),
            }),
            ..PreferencesPatch::default()
        },
        Section::Details => PreferencesPatch {
            details: Some(DetailsPatch {
                file_view: Some(defaults.details.file_view),
                compact_folders: Some(defaults.details.compact_folders),
            }),
            ..PreferencesPatch::default()
        },
        Section::Discovery => PreferencesPatch {
            discovery: Some(DiscoveryPatch {
                scan_depth: Some(defaults.discovery.scan_depth),
            }),
            ..PreferencesPatch::default()
        },
        Section::About => PreferencesPatch::default(),
    }
}

pub(crate) fn is_find_letter(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_uppercase()) && bytes.next().is_none()
}

/// Static choices for the find shortcut. A reserved platform shortcut is still
/// a legal stored letter; the find toolbar itself refuses to dispatch it, so
/// it is not offered here.
pub(super) const FIND_LETTERS: [(&str, &str); 17] = [
    ("B", "B"),
    ("D", "D"),
    ("E", "E"),
    ("F", "F"),
    ("G", "G"),
    ("I", "I"),
    ("J", "J"),
    ("K", "K"),
    ("L", "L"),
    ("N", "N"),
    ("O", "O"),
    ("P", "P"),
    ("R", "R"),
    ("S", "S"),
    ("T", "T"),
    ("U", "U"),
    ("Y", "Y"),
];

/// About rows. Values come from `get_about`; startup bootstrap owns the Git
/// fields it exposes. A missing value is reported as `Unknown` and never
/// rebuilt from another source.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct AboutInfo {
    pub(crate) app_version: Option<String>,
    pub(crate) platform: Option<String>,
    pub(crate) git_path: Option<String>,
    pub(crate) git_version: Option<String>,
    pub(crate) error: Option<String>,
}

impl AboutInfo {
    pub(crate) fn unknown() -> Self {
        Self::default()
    }

    pub(crate) fn failed(message: String) -> Self {
        Self {
            error: Some(message),
            ..Self::default()
        }
    }

    pub(crate) fn from_result(result: AboutResult) -> Self {
        Self {
            app_version: required_value(result.app_version),
            platform: required_value(result.platform),
            git_path: result
                .display_git_path
                .filter(|value| !value.trim().is_empty()),
            git_version: result.git_version.filter(|value| !value.trim().is_empty()),
            error: None,
        }
    }

    pub(crate) fn app_version(&self) -> &str {
        display_value(self.app_version.as_deref())
    }

    pub(crate) fn platform(&self) -> &str {
        display_value(self.platform.as_deref())
    }

    pub(crate) fn git_path(&self) -> &str {
        display_value(self.git_path.as_deref())
    }

    pub(crate) fn git_version(&self) -> &str {
        display_value(self.git_version.as_deref())
    }
}

fn required_value(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

pub(crate) fn display_value(value: Option<&str>) -> &str {
    match value {
        Some(value) if !value.trim().is_empty() => value,
        _ => "Unknown",
    }
}

/// The display formatter for a Timeline date choice. Relative time uses the
/// same presentation rules as the existing find toolbar so the graph text does
/// not change meaning when this panel owns the setting.
pub(crate) fn date_formatter(display: DateDisplay) -> fn(i64) -> String {
    match display {
        DateDisplay::UtcDay => crate::data::format_date_only,
        DateDisplay::UtcTimestamp => crate::data::format_date,
        DateDisplay::Relative => relative_date,
    }
}

fn relative_date(seconds: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    relative_at(seconds, now)
}

fn relative_at(seconds: i64, now: i64) -> String {
    let delta = now.saturating_sub(seconds);
    if delta < 0 {
        return crate::data::format_date(seconds);
    }
    if delta < 60 {
        return "刚刚".to_string();
    }
    let minutes = delta / 60;
    if minutes < 60 {
        return format!("{minutes} 分钟前");
    }
    let day = |value: i64| value.div_euclid(86_400);
    if day(now) == day(seconds) {
        return format!("{} 小时前", delta / 3_600);
    }
    if day(now).saturating_sub(day(seconds)) == 1 {
        let text = crate::data::format_date(seconds);
        return format!("昨天 {}", text.get(11..16).unwrap_or(""));
    }
    let days = day(now).saturating_sub(day(seconds));
    if days < 7 {
        return format!("{days} 天前");
    }
    let (year, month, date) = date_parts(seconds);
    if year == date_parts(now).0 {
        return format!("{month}月{date}日");
    }
    crate::data::format_date_only(seconds)
}

fn date_parts(seconds: i64) -> (i64, u32, u32) {
    let text = crate::data::format_date(seconds);
    let year = text
        .get(0..4)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1970);
    let month = text
        .get(5..7)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1);
    let date = text
        .get(8..10)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1);
    (year, month, date)
}

// Test-facing names used by the feature's integration target through
// `preferences/mod.rs`; the production panel calls the underlying functions
// directly, so these aliases exist only for the test build.
#[cfg(test)]
pub(crate) use date_formatter as format_for_date_display;
#[cfg(test)]
pub(crate) use section_defaults as defaults_for_section;
