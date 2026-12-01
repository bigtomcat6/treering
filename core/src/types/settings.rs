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
}

impl Default for RowsPreferences {
    fn default() -> Self {
        Self {
            show_author: true,
            show_date: true,
            show_remote_branches: true,
            show_tags: true,
            first_parent_only: false,
        }
    }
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
        }
        if let Some(search) = &patch.search {
            if let Some(value) = &search.find_shortcut { self.search.find_shortcut.clone_from(value); }
            if let Some(value) = search.case_sensitive { self.search.case_sensitive = value; }
            if let Some(value) = search.regex { self.search.regex = value; }
        }
        if let Some(discovery) = &patch.discovery {
            if let Some(value) = discovery.scan_depth { self.discovery.scan_depth = value; }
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
pub struct PreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")] pub timeline: Option<TimelinePatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub rows: Option<RowsPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub search: Option<SearchPatch>,
    #[serde(skip_serializing_if = "Option::is_none")] pub discovery: Option<DiscoveryPatch>,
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
