use super::*;
use super::settings::TimestampSource;

mod load_count {
    use super::*;
    fn valid(n: usize) -> bool { (1..=100_000).contains(&n) }
    pub fn serialize<S: Serializer>(v: &usize, s: S) -> Result<S::Ok, S::Error> {
        if !valid(*v) { return Err(serde::ser::Error::custom("load count must be 1..=100000")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
        let v = usize::deserialize(d)?;
        if !valid(v) { return Err(serde::de::Error::custom("load count must be 1..=100000")); }
        Ok(v)
    }
}

mod more_count {
    use super::*;
    fn valid(n: usize) -> bool { (1..=5_000).contains(&n) }
    pub fn serialize<S: Serializer>(v: &usize, s: S) -> Result<S::Ok, S::Error> {
        if !valid(*v) { return Err(serde::ser::Error::custom("more count must be 1..=5000")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
        let v = usize::deserialize(d)?;
        if !valid(v) { return Err(serde::de::Error::custom("more count must be 1..=5000")); }
        Ok(v)
    }
}

macro_rules! bounded_strings {
    ($name:ident, $limit:expr, $message:literal) => {
        mod $name {
            use super::*;
            pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
                if v.len() > $limit { return Err(serde::ser::Error::custom($message)); }
                v.serialize(s)
            }
            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
                let v = Vec::<String>::deserialize(d)?;
                if v.len() > $limit { return Err(serde::de::Error::custom($message)); }
                Ok(v)
            }
        }
    };
}
bounded_strings!(string_list_64, 64, "at most 64 items");
bounded_strings!(string_list_128, 128, "at most 128 items");
bounded_strings!(string_list_16, 16, "at most 16 items");
bounded_strings!(graph_remotes, 1000, "at most 1000 remotes");

macro_rules! bounded_vec {
    ($name:ident, $ty:ty, $limit:expr, $message:literal) => {
        mod $name {
            use super::*;
            pub fn serialize<S: Serializer>(v: &[$ty], s: S) -> Result<S::Ok, S::Error> {
                if v.len() > $limit { return Err(serde::ser::Error::custom($message)); }
                v.serialize(s)
            }
            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<$ty>, D::Error> {
                let v = Vec::<$ty>::deserialize(d)?;
                if v.len() > $limit { return Err(serde::de::Error::custom($message)); }
                Ok(v)
            }
        }
    };
}
bounded_vec!(graph_refs, GraphRef, 5000, "at most 5000 refs");
bounded_vec!(graph_commits, GraphCommit, 101_000, "at most 101000 commits");
bounded_vec!(graph_labels, GraphLabel, 5000, "at most 5000 labels");
bounded_vec!(change_files, ChangeFile, 10_000, "at most 10000 files");

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum GraphOrder "GraphOrder" { Date, AuthorDate, Topo }
}

strict_scalar! { enum ChangeFileStatus "ChangeFileStatus" { A, M, D, R, T, U } }
strict_scalar! {
enum UncommittedResetMode "UncommittedResetMode" {
    #[serde(rename = "mixed")] Mixed,
    #[serde(rename = "hard")] Hard,
}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum GraphSelection {
    All,
    Head,
    Branches {
        #[serde(with = "string_list_64")] ref_ids: Vec<String>,
        #[serde(with = "string_list_64")] names: Vec<String>,
        #[serde(with = "string_list_16")] globs: Vec<String>,
    },
}
impl<'de> Deserialize<'de> for GraphSelection {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
        enum Wire {
            All {},
            Head {},
            Branches {
                #[serde(with = "string_list_64")] ref_ids: Vec<String>,
                #[serde(with = "string_list_64")] names: Vec<String>,
                #[serde(with = "string_list_16")] globs: Vec<String>,
            },
        }
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = GraphSelection;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a request object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                Ok(match Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))? {
                    Wire::All {} => GraphSelection::All,
                    Wire::Head {} => GraphSelection::Head,
                    Wire::Branches { ref_ids, names, globs } => GraphSelection::Branches { ref_ids, names, globs },
                })
            }
        }
        d.deserialize_map(MapOnly)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphOptions "GraphOptions" {
    pub order: GraphOrder,
    pub first_parent: bool,
    pub include_reflogs: bool,
    pub show_remote_branches: bool,
    #[serde(with = "string_list_64")] pub hidden_remotes: Vec<String>,
    pub show_remote_heads: bool,
    pub show_tags: bool,
    pub show_commits_only_referenced_by_tags: bool,
    pub show_stashes: bool,
    pub show_uncommitted: bool,
    pub show_untracked: bool,
    pub use_mailmap: bool,
    pub timestamp_source: TimestampSource,
}
}

strict_request! {
#[serde(tag = "mode", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum LoadGraphRequest "LoadGraphRequest" {
    Load {
        request_id: String, repo_id: String,
        selection: GraphSelection, options: GraphOptions,
        #[serde(with = "load_count")] count: usize,
    },
    More {
        request_id: String, repo_id: String, query_id: String,
        #[serde(with = "more_count")] count: usize,
    },
}
}
impl LoadGraphRequest {
    pub fn request_id(&self) -> &str { match self { Self::Load { request_id, .. } | Self::More { request_id, .. } => request_id } }
    pub fn repo_id(&self) -> &str { match self { Self::Load { repo_id, .. } | Self::More { repo_id, .. } => repo_id } }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphRef "GraphRef" {
    pub ref_id: String, pub name: String, pub r#type: RefType,
    #[serde(deserialize_with = "required_nullable")] pub commit_oid: Option<String>,
    /// The ref's stored object, unpeeled. For an annotated tag this is the tag
    /// object OID; a same-commit re-annotation must be distinguishable from the
    /// commit alone, so this field is required on the wire.
    pub object_oid: String,
    #[serde(deserialize_with = "required_nullable")] pub symbolic_target: Option<String>,
    pub annotated: bool,
    #[serde(deserialize_with = "required_nullable")] pub remote: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphLabel "GraphLabel" {
    pub ref_id: String, pub kind: RefType, pub name: String, pub annotated: bool,
    #[serde(deserialize_with = "required_nullable")] pub remote: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphStash "GraphStash" {
    pub stash_id: String, pub selector: String, pub base_oid: String,
    #[serde(deserialize_with = "required_nullable")] pub untracked_oid: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UncommittedSummary "UncommittedSummary" {
    pub parent_oid: String,
    #[serde(with = "nullable_number")] pub change_count: Option<u64>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphCommit "GraphCommit" {
    pub hash: String, pub parents: Vec<String>, pub author: String, pub email: String,
    #[serde(with = "safe_number")] pub date: i64, pub message: String,
    /// Exact UTF-8 first line of the commit message, when valid UTF-8.
    /// `#[serde(skip)]` keeps the existing graph wire shape unchanged (the
    /// escaped display `message` remains the public text); the actions menu
    /// reads this only from a locally produced graph.
    #[serde(skip)]
    pub subject_utf8: Option<String>,
    #[serde(with = "graph_labels")] pub labels: Vec<GraphLabel>,
    #[serde(deserialize_with = "required_nullable")] pub stash: Option<GraphStash>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphResult "GraphResult" {
    pub query_id: String, pub head: HeadState,
    #[serde(with = "graph_refs")] pub refs: Vec<GraphRef>,
    pub branch_options: Vec<BranchOption>,
    #[serde(with = "graph_remotes")] pub remotes: Vec<String>,
    pub selection: EffectiveSelection,
    #[serde(with = "graph_commits")] pub commits: Vec<GraphCommit>,
    #[serde(deserialize_with = "required_nullable")] pub uncommitted: Option<UncommittedSummary>,
    #[serde(with = "safe_number")] pub requested_count: usize,
    pub more_commits_available: bool, pub limit_reached: bool,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
    pub state: HistoryState,
}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum EffectiveSelection {
    All,
    Head,
    Branches {
        #[serde(with = "string_list_128")] ref_ids: Vec<String>,
        #[serde(with = "string_list_16")] globs: Vec<String>,
    },
}
impl<'de> Deserialize<'de> for EffectiveSelection {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
        enum Wire {
            All {},
            Head {},
            Branches {
                #[serde(with = "string_list_128")] ref_ids: Vec<String>,
                #[serde(with = "string_list_16")] globs: Vec<String>,
            },
        }
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = EffectiveSelection;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a request object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                Ok(match Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))? {
                    Wire::All {} => EffectiveSelection::All,
                    Wire::Head {} => EffectiveSelection::Head,
                    Wire::Branches { ref_ids, globs } => EffectiveSelection::Branches { ref_ids, globs },
                })
            }
        }
        d.deserialize_map(MapOnly)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum ChangeTarget {
    Commit { oid: String },
    Stash { stash_id: String },
    Uncommitted,
    Compare { from: CompareEnd, to: CompareEnd },
}
impl<'de> Deserialize<'de> for ChangeTarget {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
        enum Wire {
            Commit { oid: String },
            Stash { stash_id: String },
            Uncommitted {},
            Compare { from: CompareEnd, to: CompareEnd },
        }
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = ChangeTarget;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a request object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                Ok(match Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))? {
                    Wire::Commit { oid } => ChangeTarget::Commit { oid },
                    Wire::Stash { stash_id } => ChangeTarget::Stash { stash_id },
                    Wire::Uncommitted {} => ChangeTarget::Uncommitted,
                    Wire::Compare { from, to } => ChangeTarget::Compare { from, to },
                })
            }
        }
        d.deserialize_map(MapOnly)
    }
}

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum ResolvedChangeTarget "ResolvedChangeTarget" {
    Commit { oid: String },
    Stash {
        stash_id: String, selector: String, oid: String, base_oid: String,
        #[serde(deserialize_with = "required_nullable")] untracked_oid: Option<String>,
    },
    Uncommitted { head_oid: String },
    Compare { from: CompareEnd, to: CompareEnd },
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeDetailsRequest "ChangeDetailsRequest" {
    pub request_id: String, pub repo_id: String, pub query_id: String,
    pub target: ChangeTarget,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeCommitInfo "ChangeCommitInfo" {
    pub hash: String, pub parents: Vec<String>,
    pub author: String, pub author_email: String,
    #[serde(with = "safe_number")] pub author_date: i64,
    pub committer: String, pub committer_email: String,
    #[serde(with = "safe_number")] pub committer_date: i64,
    pub body: String,
    #[serde(deserialize_with = "required_nullable")] pub signature: Option<SignatureInfo>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeSide "ChangeSide" {
    pub display_path: String, pub display_components: Vec<String>,
    pub path_encoding: PathEncoding, pub mode: String, pub object_kind: ObjectKind,
    #[serde(deserialize_with = "required_nullable")] pub object_oid: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeFile "ChangeFile" {
    pub file_id: String, pub status: ChangeFileStatus,
    #[serde(deserialize_with = "required_nullable")] pub from: Option<ChangeSide>,
    #[serde(deserialize_with = "required_nullable")] pub to: Option<ChangeSide>,
    #[serde(with = "nullable_number")] pub additions: Option<u64>,
    #[serde(with = "nullable_number")] pub deletions: Option<u64>,
    #[serde(with = "nullable_number")] pub similarity: Option<u64>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeDetailsResult "ChangeDetailsResult" {
    pub details_id: String, pub target: ResolvedChangeTarget,
    #[serde(deserialize_with = "required_nullable")] pub commit: Option<ChangeCommitInfo>,
    #[serde(with = "change_files")] pub files: Vec<ChangeFile>,
    #[serde(deserialize_with = "required_nullable")] pub code_review: Option<CodeReviewState>,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ChangeDiffRequest "ChangeDiffRequest" {
    pub request_id: String, pub repo_id: String, pub query_id: String,
    pub details_id: String, pub file_id: String,
}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeDiffResult {
    pub from: Option<ChangeSide>, pub to: Option<ChangeSide>,
    pub status: DiffStatus, pub patch: Option<String>, pub warnings: Vec<Warning>,
}
#[derive(Serialize, Deserialize)]
#[serde(remote = "ChangeDiffResult", rename_all = "camelCase", deny_unknown_fields)]
struct ChangeDiffWire {
    #[serde(deserialize_with = "required_nullable")] from: Option<ChangeSide>,
    #[serde(deserialize_with = "required_nullable")] to: Option<ChangeSide>,
    status: DiffStatus,
    #[serde(deserialize_with = "required_nullable")] patch: Option<String>,
    #[serde(with = "warnings")] warnings: Vec<Warning>,
}
impl Serialize for ChangeDiffResult {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if (self.status == DiffStatus::Text) != self.patch.is_some() {
            return Err(serde::ser::Error::custom("patch must be text-only"));
        }
        ChangeDiffWire::serialize(self, s)
    }
}
impl<'de> Deserialize<'de> for ChangeDiffResult {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = ChangeDiffWire::deserialize(d)?;
        if (value.status == DiffStatus::Text) != value.patch.is_some() {
            return Err(serde::de::Error::custom("patch must be text-only"));
        }
        Ok(value)
    }
}
