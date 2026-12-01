use super::*;

fn clean(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && !s.bytes().any(|b| b.is_ascii_control())
}

const VIEW_BYTES: usize = 16 * 1024;
const VIEW_DEPTH: usize = 4;
const VIEW_KEY_BYTES: usize = 64;
const VIEW_STRING_BYTES: usize = 1024;
const VIEW_ARRAY_ITEMS: usize = 64;

strict_scalar! {
#[serde(rename_all = "lowercase")]
enum Override "Override" { Default, Enabled, Disabled }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum RepoCommitOrdering "RepoCommitOrdering" { Default, Date, AuthorDate, Topo }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum FileViewType "FileViewType" { Default, Tree, List }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum PullRequestProvider "PullRequestProvider" { Bitbucket, Custom, Github, Gitlab }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum ConfigLocation "ConfigLocation" { Global, Local }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum DirDiffMode "DirDiffMode" { Gui, Terminal }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum LaunchStatus "LaunchStatus" { Launched, Failed }
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum ArchiveStatus "ArchiveStatus" { Created, Cancelled, Failed }
}

/// Front-end view state. The backend owns only the shape limits; the keys and
/// values are otherwise opaque so the layout can evolve with the front end.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewState(pub serde_json::Map<String, serde_json::Value>);

fn view_key(key: &str) -> bool {
    (1..=VIEW_KEY_BYTES).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn view_number(number: &serde_json::Number) -> bool {
    let max = MAX_SAFE_INTEGER as u64;
    if let Some(value) = number.as_u64() { return value <= max; }
    if let Some(value) = number.as_i64() { return value.unsigned_abs() <= max; }
    false
}

fn view_value(value: &serde_json::Value, depth: usize) -> Result<(), &'static str> {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) => Ok(()),
        serde_json::Value::Number(number) => {
            if view_number(number) { Ok(()) } else { Err("view 数字必须是安全整数") }
        }
        serde_json::Value::String(text) => {
            if text.len() > VIEW_STRING_BYTES || text.bytes().any(|b| b.is_ascii_control()) {
                return Err("view 字符串不合法");
            }
            Ok(())
        }
        serde_json::Value::Array(items) => {
            if depth >= VIEW_DEPTH { return Err("view 嵌套过深"); }
            if items.len() > VIEW_ARRAY_ITEMS { return Err("view 数组过长"); }
            items.iter().try_for_each(|item| view_value(item, depth + 1))
        }
        serde_json::Value::Object(map) => {
            if depth >= VIEW_DEPTH { return Err("view 嵌套过深"); }
            for (key, item) in map {
                if !view_key(key) { return Err("view 键不合法"); }
                view_value(item, depth + 1)?;
            }
            Ok(())
        }
    }
}

impl ViewState {
    fn validate(&self) -> Result<(), &'static str> {
        for (key, value) in &self.0 {
            if !view_key(key) { return Err("view 键不合法"); }
            view_value(value, 1)?;
        }
        let bytes = serde_json::to_vec(&self.0).map_err(|_| "view 无法序列化")?;
        if bytes.len() > VIEW_BYTES { return Err("view 超过 16 KiB"); }
        Ok(())
    }
}

impl Serialize for ViewState {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for ViewState {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        let view = Self(map);
        view.validate().map_err(serde::de::Error::custom)?;
        Ok(view)
    }
}

validated_object!(CustomPullRequestTemplate,CustomPullRequestTemplateWire,"CustomPullRequestTemplate",{
    pub name:String, pub template_url:String,
});
impl CustomPullRequestTemplate {
    fn validate(&self) -> Result<(), &'static str> {
        if !clean(&self.name, 1, 64) { return Err("name"); }
        if !clean(&self.template_url, 1, 2048) { return Err("templateUrl"); }
        Ok(())
    }
}

mod host_root_url {
    use super::*;
    fn valid(s: &str) -> bool {
        (1..=1024).contains(&s.len())
            && !s.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            && (s.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
                || s.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")))
    }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("hostRootUrl")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("hostRootUrl")); }
        Ok(v)
    }
}

validated_object!(PullRequestConfig,PullRequestConfigWire,"PullRequestConfig",{
    pub provider:PullRequestProvider,
    #[serde(deserialize_with="required_nullable")] pub custom:Option<CustomPullRequestTemplate>,
    #[serde(with="host_root_url")] pub host_root_url:String,
    pub source_remote:String, pub source_owner:String, pub source_repo:String,
    #[serde(deserialize_with="required_nullable")] pub dest_remote:Option<String>,
    pub dest_owner:String, pub dest_repo:String, pub dest_project_id:String, pub dest_branch:String,
});
impl PullRequestConfig {
    fn validate(&self) -> Result<(), &'static str> {
        if self.custom.is_some() != (self.provider == PullRequestProvider::Custom) { return Err("custom"); }
        if self.dest_remote.as_ref().is_some_and(|r| !clean(r, 1, 255)) { return Err("destRemote"); }
        for (name, value) in [
            ("sourceRemote", &self.source_remote), ("sourceOwner", &self.source_owner),
            ("sourceRepo", &self.source_repo), ("destOwner", &self.dest_owner),
            ("destRepo", &self.dest_repo), ("destProjectId", &self.dest_project_id),
            ("destBranch", &self.dest_branch),
        ] {
            if !clean(value, 0, 255) { return Err(name); }
        }
        Ok(())
    }
}

validated_object!(RepoState,RepoStateWire,"RepoState",{
    #[serde(deserialize_with="required_nullable")] pub name:Option<String>,
    pub commit_ordering:RepoCommitOrdering,
    pub file_view_type:FileViewType,
    pub hide_remotes:Vec<String>,
    pub include_commits_mentioned_by_reflogs:Override,
    pub only_follow_first_parent:Override,
    pub on_repo_load_show_checked_out_branch:Override,
    #[serde(deserialize_with="required_nullable")] pub on_repo_load_show_specific_branches:Option<Vec<String>>,
    pub show_remote_branches:Override,
    pub show_stashes:Override,
    pub show_tags:Override,
    #[serde(deserialize_with="required_nullable")] pub issue_linking_config:Option<IssueLinkingConfig>,
    #[serde(deserialize_with="required_nullable")] pub pull_request_config:Option<PullRequestConfig>,
    pub view:ViewState,
});
impl RepoState {
    fn validate(&self) -> Result<(), &'static str> {
        if self.name.as_ref().is_some_and(|n| !clean(n, 1, 255)) { return Err("name"); }
        if self.hide_remotes.len() > 64 || self.hide_remotes.iter().any(|r| !clean(r, 1, 255)) { return Err("hideRemotes"); }
        if self.on_repo_load_show_specific_branches.as_ref().is_some_and(|names| {
            names.len() > 64 || names.iter().any(|r| !clean(r, 1, 255))
        }) { return Err("onRepoLoadShowSpecificBranches"); }
        Ok(())
    }
}
impl Default for RepoState {
    fn default() -> Self {
        Self {
            name: None,
            commit_ordering: RepoCommitOrdering::Default,
            file_view_type: FileViewType::Default,
            hide_remotes: Vec::new(),
            include_commits_mentioned_by_reflogs: Override::Default,
            only_follow_first_parent: Override::Default,
            on_repo_load_show_checked_out_branch: Override::Default,
            on_repo_load_show_specific_branches: None,
            show_remote_branches: Override::Default,
            show_stashes: Override::Default,
            show_tags: Override::Default,
            issue_linking_config: None,
            pull_request_config: None,
            view: ViewState::default(),
        }
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetRepoStateRequest "GetRepoStateRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateRepoStateRequest "UpdateRepoStateRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub state: RepoState,
}
}

validated_object!(PendingImport,PendingImportWire,"PendingImport",{
    #[serde(with="safe_number")] pub exported_at:u64,
    #[serde(deserialize_with="required_nullable")] pub invalid_field:Option<String>,
});
impl PendingImport {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

validated_object!(RepoStateResult,RepoStateResultWire,"RepoStateResult",{
    pub state:RepoState,
    #[serde(with="safe_number")] pub last_import_at:u64,
    #[serde(deserialize_with="required_nullable")] pub pending_import:Option<PendingImport>,
    #[serde(with="warnings")] pub warnings:Vec<Warning>,
});
impl RepoStateResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExportRepoConfigRequest "ExportRepoConfigRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
}
}

validated_object!(ExportRepoConfigResult,ExportRepoConfigResultWire,"ExportRepoConfigResult",{
    pub path:String, pub path_encoding:PathEncoding,
    #[serde(with="safe_number")] pub exported_at:u64,
});
impl ExportRepoConfigResult {
    fn validate(&self) -> Result<(), &'static str> {
        if self.path.is_empty() || self.path.len() > 4096 { return Err("path"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApplyRepoConfigImportRequest "ApplyRepoConfigImportRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
    #[serde(with = "safe_number")] pub exported_at: u64,
    pub apply: bool,
}
}

mod url_text {
    use super::*;
    fn valid(s: &str) -> bool { (1..=2048).contains(&s.len()) }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("url")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("url")); }
        Ok(v)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenUrlRequest "OpenUrlRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "url_text")] pub url: String,
}
}

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum TerminalCommand "TerminalCommand" {
    RebaseInteractive { query_id: String, target: ActionTarget },
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenTerminalRequest "OpenTerminalRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
    #[serde(deserialize_with = "required_nullable")] pub command: Option<TerminalCommand>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenDirDiffRequest "OpenDirDiffRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub details_id: String,
}
}

validated_object!(DirDiffResult,DirDiffResultWire,"DirDiffResult",{
    pub mode:DirDiffMode, pub status:LaunchStatus,
    #[serde(deserialize_with="required_nullable")] pub message:Option<String>,
});
impl DirDiffResult {
    fn validate(&self) -> Result<(), &'static str> {
        if self.status == LaunchStatus::Failed && self.message.is_none() { return Err("message"); }
        if self.status == LaunchStatus::Launched && self.message.is_some() { return Err("message"); }
        if self.message.as_ref().is_some_and(|m| m.len() > DIAGNOSTIC_BYTES) { return Err("message"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateArchiveRequest "CreateArchiveRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub ref_id: String,
}
}

validated_object!(ArchiveResult,ArchiveResultWire,"ArchiveResult",{
    pub status:ArchiveStatus,
    #[serde(deserialize_with="required_nullable")] pub path:Option<String>,
    #[serde(deserialize_with="required_nullable")] pub path_encoding:Option<PathEncoding>,
    #[serde(deserialize_with="required_nullable")] pub message:Option<String>,
});
impl ArchiveResult {
    fn validate(&self) -> Result<(), &'static str> {
        let created = self.status == ArchiveStatus::Created;
        if created != self.path.is_some() { return Err("path"); }
        if created != self.path_encoding.is_some() { return Err("pathEncoding"); }
        if self.path.as_ref().is_some_and(|p| p.is_empty() || p.len() > 4096) { return Err("path"); }
        if (self.status == ArchiveStatus::Failed) != self.message.is_some() { return Err("message"); }
        if self.message.as_ref().is_some_and(|m| m.len() > DIAGNOSTIC_BYTES) { return Err("message"); }
        Ok(())
    }
}
