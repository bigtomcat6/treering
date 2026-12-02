use super::*;

mod clean_text {
    pub fn valid(s: &str, min: usize, max: usize) -> bool {
        (min..=max).contains(&s.len()) && !s.bytes().any(|b| b.is_ascii_control())
    }
}

macro_rules! bounded_clean_text {
    ($name:ident, $min:expr, $max:expr, $message:literal) => {
        mod $name {
            use super::*;
            fn valid(s: &str) -> bool { clean_text::valid(s, $min, $max) }
            pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
                if !valid(v) { return Err(serde::ser::Error::custom($message)); }
                v.serialize(s)
            }
            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
                let v = String::deserialize(d)?;
                if !valid(&v) { return Err(serde::de::Error::custom($message)); }
                Ok(v)
            }
        }
    };
}
bounded_clean_text!(issue_text, 1, 1024, "invalid issue");
bounded_clean_text!(issue_url, 1, 2048, "invalid issue url");

mod avatar_emails {
    use super::*;
    fn valid_email(s: &str) -> bool { clean_text::valid(s, 1, 320) }
    fn valid(v: &[String]) -> bool { (1..=200).contains(&v.len()) && v.iter().all(|s| valid_email(s)) }
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("emails must be 1..=200 clean addresses")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("emails must be 1..=200 clean addresses")); }
        Ok(v)
    }
}

mod avatar_data_url {
    use super::*;
    fn valid(s: &str) -> bool { s.starts_with("data:image/") && s.len() <= 1_048_576 }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("invalid avatar data URL")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("invalid avatar data URL")); }
        Ok(v)
    }
}

validated_object!(IssueLinkingConfig,IssueLinkingConfigWire,"IssueLinkingConfig",{
    #[serde(with = "issue_text")] pub issue: String,
    #[serde(with = "issue_url")] pub url: String,
});
impl IssueLinkingConfig {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum CommitOrder "CommitOrder" { Date, AuthorDate, Topo }
}
impl Default for CommitOrder {
    fn default() -> Self { Self::Date }
}

strict_scalar! {
#[serde(rename_all = "lowercase")]
enum TimestampSource "TimestampSource" { Author, Commit }
}
impl Default for TimestampSource {
    fn default() -> Self { Self::Author }
}

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum DateDisplay "DateDisplay" { UtcDay, UtcTimestamp, Relative }
}
impl Default for DateDisplay {
    fn default() -> Self { Self::UtcDay }
}

/// The four TreeRing-native preference groups. Missing fields load as their
/// defaults; unknown fields are rejected at the contract boundary.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct TimelinePreferences {
    pub commit_order: CommitOrder,
    pub timestamp_source: TimestampSource,
    pub date_display: DateDisplay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RowsPreferences {
    pub show_author: bool,
    pub show_date: bool,
    pub show_remote_branches: bool,
    pub show_tags: bool,
    pub first_parent_only: bool,
    pub mute_merge_commits: bool,
    pub mute_non_ancestors: bool,
}

impl Default for RowsPreferences {
    fn default() -> Self {
        Self {
            show_author: true,
            show_date: true,
            show_remote_branches: true,
            show_tags: true,
            first_parent_only: false,
            mute_merge_commits: false,
            mute_non_ancestors: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct GraphPreferences {
    pub show_stashes: bool,
    pub show_uncommitted: bool,
    pub show_untracked: bool,
    pub show_remote_heads: bool,
    pub include_reflogs: bool,
    pub use_mailmap: bool,
    pub show_tag_only_commits: bool,
}

impl Default for GraphPreferences {
    fn default() -> Self {
        Self {
            show_stashes: true,
            show_uncommitted: true,
            show_untracked: true,
            show_remote_heads: true,
            include_reflogs: false,
            use_mailmap: false,
            show_tag_only_commits: true,
        }
    }
}

mod paging_initial_count {
    use super::*;
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
        let value = i64::deserialize(d)?;
        usize::try_from(value)
            .map_err(|_| serde::de::Error::custom("invalid paging.initialCount"))
    }
}

mod paging_more_count {
    use super::*;
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
        let value = i64::deserialize(d)?;
        usize::try_from(value)
            .map_err(|_| serde::de::Error::custom("invalid paging.moreCount"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PagingPreferences {
    #[serde(deserialize_with = "paging_initial_count::deserialize")]
    pub initial_count: usize,
    #[serde(deserialize_with = "paging_more_count::deserialize")]
    pub more_count: usize,
    pub auto_load: bool,
}

impl Default for PagingPreferences {
    fn default() -> Self { Self { initial_count: 2_000, more_count: 2_000, auto_load: true } }
}

strict_scalar! {
#[serde(rename_all = "lowercase")]
enum FileView "FileView" { Tree, List }
}
impl Default for FileView {
    fn default() -> Self { Self::Tree }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DetailsPreferences {
    pub file_view: FileView,
    pub compact_folders: bool,
}

impl Default for DetailsPreferences {
    fn default() -> Self { Self { file_view: FileView::Tree, compact_folders: true } }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct SearchPreferences {
    pub find_shortcut: String,
    pub case_sensitive: bool,
    pub regex: bool,
}

impl Default for SearchPreferences {
    fn default() -> Self {
        Self { find_shortcut: "F".into(), case_sensitive: false, regex: false }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DiscoveryPreferences {
    pub scan_depth: u8,
}

impl Default for DiscoveryPreferences {
    fn default() -> Self { Self { scan_depth: 3 } }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Preferences {
    pub timeline: TimelinePreferences,
    pub rows: RowsPreferences,
    pub search: SearchPreferences,
    pub discovery: DiscoveryPreferences,
    pub graph: GraphPreferences,
    pub paging: PagingPreferences,
    pub details: DetailsPreferences,
}

impl Preferences {
    /// Apply only the fields present in a patch, preserving every other value.
    pub fn apply_patch(&mut self, patch: &PreferencesPatch) {
        if let Some(timeline) = &patch.timeline {
            if let Some(value) = timeline.commit_order { self.timeline.commit_order = value; }
            if let Some(value) = timeline.timestamp_source { self.timeline.timestamp_source = value; }
            if let Some(value) = timeline.date_display { self.timeline.date_display = value; }
        }
        if let Some(rows) = &patch.rows {
            if let Some(value) = rows.show_author { self.rows.show_author = value; }
            if let Some(value) = rows.show_date { self.rows.show_date = value; }
            if let Some(value) = rows.show_remote_branches { self.rows.show_remote_branches = value; }
            if let Some(value) = rows.show_tags { self.rows.show_tags = value; }
            if let Some(value) = rows.first_parent_only { self.rows.first_parent_only = value; }
            if let Some(value) = rows.mute_merge_commits { self.rows.mute_merge_commits = value; }
            if let Some(value) = rows.mute_non_ancestors { self.rows.mute_non_ancestors = value; }
        }
        if let Some(search) = &patch.search {
            if let Some(value) = &search.find_shortcut { self.search.find_shortcut.clone_from(value); }
            if let Some(value) = search.case_sensitive { self.search.case_sensitive = value; }
            if let Some(value) = search.regex { self.search.regex = value; }
        }
        if let Some(discovery) = &patch.discovery {
            if let Some(value) = discovery.scan_depth { self.discovery.scan_depth = value; }
        }
        if let Some(graph) = &patch.graph {
            if let Some(value) = graph.show_stashes { self.graph.show_stashes = value; }
            if let Some(value) = graph.show_uncommitted { self.graph.show_uncommitted = value; }
            if let Some(value) = graph.show_untracked { self.graph.show_untracked = value; }
            if let Some(value) = graph.show_remote_heads { self.graph.show_remote_heads = value; }
            if let Some(value) = graph.include_reflogs { self.graph.include_reflogs = value; }
            if let Some(value) = graph.use_mailmap { self.graph.use_mailmap = value; }
            if let Some(value) = graph.show_tag_only_commits { self.graph.show_tag_only_commits = value; }
        }
        if let Some(paging) = &patch.paging {
            if let Some(value) = paging.initial_count { self.paging.initial_count = value; }
            if let Some(value) = paging.more_count { self.paging.more_count = value; }
            if let Some(value) = paging.auto_load { self.paging.auto_load = value; }
        }
        if let Some(details) = &patch.details {
            if let Some(value) = details.file_view { self.details.file_view = value; }
            if let Some(value) = details.compact_folders { self.details.compact_folders = value; }
        }
    }

    /// The graph request options owned by preferences alone. Repository
    /// overrides and the toolbar's remote toggle are applied by
    /// `crate::settings::graph_options`.
    pub fn graph_options(&self) -> GraphOptions {
        GraphOptions {
            order: match self.timeline.commit_order {
                CommitOrder::Date => GraphOrder::Date,
                CommitOrder::AuthorDate => GraphOrder::AuthorDate,
                CommitOrder::Topo => GraphOrder::Topo,
            },
            first_parent: self.rows.first_parent_only,
            include_reflogs: self.graph.include_reflogs,
            show_remote_branches: self.rows.show_remote_branches,
            hidden_remotes: Vec::new(),
            show_remote_heads: self.graph.show_remote_heads,
            show_tags: self.rows.show_tags,
            show_commits_only_referenced_by_tags: self.graph.show_tag_only_commits,
            show_stashes: self.graph.show_stashes,
            show_uncommitted: self.graph.show_uncommitted,
            show_untracked: self.graph.show_untracked,
            use_mailmap: self.graph.use_mailmap,
            timestamp_source: self.timeline.timestamp_source,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct TimelinePatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub commit_order: Option<CommitOrder>,
    #[serde(skip_serializing_if = "Option::is_none")] pub timestamp_source: Option<TimestampSource>,
    #[serde(skip_serializing_if = "Option::is_none")] pub date_display: Option<DateDisplay>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct RowsPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub show_author: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_date: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_remote_branches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_tags: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub first_parent_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub mute_merge_commits: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub mute_non_ancestors: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct SearchPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub find_shortcut: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub case_sensitive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub regex: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DiscoveryPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub scan_depth: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct GraphPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub show_stashes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_uncommitted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_untracked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_remote_heads: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub include_reflogs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub use_mailmap: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")] pub show_tag_only_commits: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PagingPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub initial_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")] pub more_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")] pub auto_load: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct DetailsPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub file_view: Option<FileView>,
    #[serde(skip_serializing_if = "Option::is_none")] pub compact_folders: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct PreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub timeline: Option<TimelinePatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub rows: Option<RowsPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub search: Option<SearchPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub discovery: Option<DiscoveryPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub graph: Option<GraphPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub paging: Option<PagingPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub details: Option<DetailsPatch>,
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetSettingsRequest "GetSettingsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsResult {
    pub preferences: Preferences,
    #[serde(with = "warnings")]
    pub warnings: Vec<Warning>,
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateSettingsRequest "UpdateSettingsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub changes: PreferencesPatch,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AvatarsRequest "AvatarsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String,
    #[serde(with = "avatar_emails")] pub emails: Vec<String>,
}
}

validated_object!(AvatarEntry,AvatarEntryWire,"AvatarEntry",{
    pub email: String,
    #[serde(with = "avatar_data_url")] pub data_url: String,
});
impl AvatarEntry {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

validated_object!(AvatarsResult,AvatarsResultWire,"AvatarsResult",{
    pub enabled: bool,
    pub avatars: Vec<AvatarEntry>,
    #[serde(with = "safe_number")] pub pending: usize,
});
impl AvatarsResult {
    fn validate(&self) -> Result<(), &'static str> {
        if self.avatars.len() > 1000 { return Err("at most 1000 avatars"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClearAvatarCacheRequest "ClearAvatarCacheRequest" {
    #[serde(with = "request_id")] pub request_id: String,
}
}

validated_object!(ClearAvatarCacheResult,ClearAvatarCacheResultWire,"ClearAvatarCacheResult",{
    #[serde(with = "safe_number")] pub removed: u64,
});
impl ClearAvatarCacheResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AboutRequest "AboutRequest" {
    #[serde(with = "request_id")] pub request_id: String,
}
}

validated_object!(AboutResult,AboutResultWire,"AboutResult",{
    pub app_version: String,
    #[serde(deserialize_with = "required_nullable")] pub git_version: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub display_git_path: Option<String>,
    pub platform: String,
});
impl AboutResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}
