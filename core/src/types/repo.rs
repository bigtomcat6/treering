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

/// The per-repository view fields owned by the desktop view-state feature.
/// These are runtime projections of the existing `RepoState` shape, not a new
/// wire schema: they are stored in the existing typed fields and the opaque
/// `view` map.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SavedFilterMode {
    #[default]
    All,
    Head,
    Branches,
}

/// A branch filter saved losslessly. `refs` are full raw ref names as bytes;
/// the store encodes them as hex so non-UTF-8 Git refs round-trip exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedBranchFilter {
    pub mode: SavedFilterMode,
    pub refs: Vec<Vec<u8>>,
    pub globs: Vec<String>,
}

/// Graph column widths in points, stored as safe integers in the view map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewColumnWidths {
    pub author: u16,
    pub date: u16,
    pub hash: u16,
}

impl Default for ViewColumnWidths {
    fn default() -> Self {
        Self { author: 150, date: 118, hash: 90 }
    }
}

/// The complete T16-owned view projection of one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedRepoView {
    pub branch_filter: SavedBranchFilter,
    pub columns: ViewColumnWidths,
    pub file_view: FileViewType,
    pub show_remote_branches: Override,
    pub show_tags: Override,
    pub show_stashes: Override,
    pub only_follow_first_parent: Override,
    pub commit_ordering: RepoCommitOrdering,
    pub hidden_remotes: Vec<String>,
}

impl Default for SavedRepoView {
    fn default() -> Self {
        Self {
            branch_filter: SavedBranchFilter::default(),
            columns: ViewColumnWidths::default(),
            file_view: FileViewType::Default,
            show_remote_branches: Override::Default,
            show_tags: Override::Default,
            show_stashes: Override::Default,
            only_follow_first_parent: Override::Default,
            commit_ordering: RepoCommitOrdering::Default,
            hidden_remotes: Vec::new(),
        }
    }
}

/// One sparse save of only T16-owned fields. Every `None` field is left exactly
/// as the latest stored record has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewStatePatch {
    pub branch_filter: Option<SavedBranchFilter>,
    pub columns: Option<ViewColumnWidths>,
    pub file_view: Option<FileViewType>,
    pub show_remote_branches: Option<Override>,
    pub show_tags: Option<Override>,
    pub show_stashes: Option<Override>,
    pub only_follow_first_parent: Option<Override>,
    pub commit_ordering: Option<RepoCommitOrdering>,
    pub hidden_remotes: Option<Vec<String>>,
}

impl ViewStatePatch {
    /// Merge a newer patch over this one. Later edits to the same field win.
    pub fn merge(&mut self, other: ViewStatePatch) {
        if other.branch_filter.is_some() { self.branch_filter = other.branch_filter; }
        if other.columns.is_some() { self.columns = other.columns; }
        if other.file_view.is_some() { self.file_view = other.file_view; }
        if other.show_remote_branches.is_some() { self.show_remote_branches = other.show_remote_branches; }
        if other.show_tags.is_some() { self.show_tags = other.show_tags; }
        if other.show_stashes.is_some() { self.show_stashes = other.show_stashes; }
        if other.only_follow_first_parent.is_some() { self.only_follow_first_parent = other.only_follow_first_parent; }
        if other.commit_ordering.is_some() { self.commit_ordering = other.commit_ordering; }
        if other.hidden_remotes.is_some() { self.hidden_remotes = other.hidden_remotes; }
    }

    pub fn is_empty(&self) -> bool {
        self.branch_filter.is_none() && self.columns.is_none() && self.file_view.is_none()
            && self.show_remote_branches.is_none() && self.show_tags.is_none()
            && self.show_stashes.is_none() && self.only_follow_first_parent.is_none()
            && self.commit_ordering.is_none() && self.hidden_remotes.is_none()
    }

    /// Drop every field that `newer` also sets. A failed save uses this to
    /// retry only the fields no later edit replaced, so an older value can
    /// never overwrite a newer one.
    pub fn remove_fields_set_by(&mut self, newer: &ViewStatePatch) {
        if newer.branch_filter.is_some() { self.branch_filter = None; }
        if newer.columns.is_some() { self.columns = None; }
        if newer.file_view.is_some() { self.file_view = None; }
        if newer.show_remote_branches.is_some() { self.show_remote_branches = None; }
        if newer.show_tags.is_some() { self.show_tags = None; }
        if newer.show_stashes.is_some() { self.show_stashes = None; }
        if newer.only_follow_first_parent.is_some() { self.only_follow_first_parent = None; }
        if newer.commit_ordering.is_some() { self.commit_ordering = None; }
        if newer.hidden_remotes.is_some() { self.hidden_remotes = None; }
    }
}

fn override_value(value: Override, base: bool) -> bool {
    match value { Override::Default => base, Override::Enabled => true, Override::Disabled => false }
}

impl SavedRepoView {
    /// The effective graph options for this repository over the global
    /// preferences, exactly like `settings::graph_options` but without
    /// rebuilding a `RepoState`.
    pub fn graph_options(&self, preferences: &Preferences) -> GraphOptions {
        let mut options = preferences.graph_options();
        options.order = match self.commit_ordering {
            RepoCommitOrdering::Default => options.order,
            RepoCommitOrdering::Date => GraphOrder::Date,
            RepoCommitOrdering::AuthorDate => GraphOrder::AuthorDate,
            RepoCommitOrdering::Topo => GraphOrder::Topo,
        };
        options.first_parent = override_value(self.only_follow_first_parent, options.first_parent);
        options.show_remote_branches = override_value(self.show_remote_branches, options.show_remote_branches);
        options.show_tags = override_value(self.show_tags, options.show_tags);
        options.show_stashes = override_value(self.show_stashes, options.show_stashes);
        options.hidden_remotes.clone_from(&self.hidden_remotes);
        options
    }

    /// Apply the repository's stored overrides onto already-resolved base
    /// options. This is the same precedence `settings::graph_options` uses: an
    /// explicit repository override wins over the global preference.
    pub fn apply_to_options(&self, options: &mut GraphOptions) {
        options.order = match self.commit_ordering {
            RepoCommitOrdering::Default => options.order,
            RepoCommitOrdering::Date => GraphOrder::Date,
            RepoCommitOrdering::AuthorDate => GraphOrder::AuthorDate,
            RepoCommitOrdering::Topo => GraphOrder::Topo,
        };
        options.first_parent = override_value(self.only_follow_first_parent, options.first_parent);
        options.show_remote_branches = override_value(self.show_remote_branches, options.show_remote_branches);
        options.show_tags = override_value(self.show_tags, options.show_tags);
        options.show_stashes = override_value(self.show_stashes, options.show_stashes);
        options.hidden_remotes.clone_from(&self.hidden_remotes);
    }

    /// Apply a pending edit over a restored view. Every absent patch field
    /// keeps the restored value, so a reopen never reverts another field.
    pub fn apply_patch(&mut self, patch: &ViewStatePatch) {
        if let Some(filter) = &patch.branch_filter { self.branch_filter = filter.clone(); }
        if let Some(columns) = patch.columns { self.columns = columns; }
        if let Some(file_view) = patch.file_view { self.file_view = file_view; }
        if let Some(value) = patch.show_remote_branches { self.show_remote_branches = value; }
        if let Some(value) = patch.show_tags { self.show_tags = value; }
        if let Some(value) = patch.show_stashes { self.show_stashes = value; }
        if let Some(value) = patch.only_follow_first_parent { self.only_follow_first_parent = value; }
        if let Some(value) = patch.commit_ordering { self.commit_ordering = value; }
        if let Some(value) = &patch.hidden_remotes { self.hidden_remotes = value.clone(); }
    }
}

/// An opaque, T16-only save capability captured by one live view restore. The
/// caller cannot choose a key, path or repository: the handle binds the
/// originating service instance, the exact data-directory store and the raw
/// root identity read at capture time. It may finish a pending view-only save
/// after the page switched to another repository, but only while the same
/// service still owns the writer lease and the captured root is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoViewSaveHandle {
    pub(crate) service: u64,
    pub(crate) store: std::path::PathBuf,
    pub(crate) root: std::path::PathBuf,
    pub(crate) key: String,
    pub(crate) identity: (u64, u64),
}

impl RepoViewSaveHandle {
    /// Opaque identity with inert values, for tests that exercise the view
    /// controller without a live core service. Production cannot construct a
    /// usable handle from these fields.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test() -> Self {
        Self {
            service: 0,
            store: std::path::PathBuf::new(),
            root: std::path::PathBuf::new(),
            key: String::new(),
            identity: (0, 0),
        }
    }
}

/// One restore reply: the saved view projection, decode warnings and, in a
/// writable window, the opaque handle future saves must use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoViewResult {
    pub view: SavedRepoView,
    pub warnings: Vec<Warning>,
    pub handle: Option<RepoViewSaveHandle>,
}

/// One sparse save of T16-owned fields through a captured handle. Every absent
/// patch field keeps its latest stored value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRepoViewRequest {
    pub request_id: String,
    pub handle: RepoViewSaveHandle,
    pub patch: ViewStatePatch,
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

validated_object!(RepoStateResult,RepoStateResultWire,"RepoStateResult",{
    pub state:RepoState,
    #[serde(with="warnings")] pub warnings:Vec<Warning>,
});
impl RepoStateResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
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
