use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const MAX_SAFE_INTEGER: i128 = 9_007_199_254_740_991;
pub const DIAGNOSTIC_BYTES: usize = 4096;

fn required_nullable<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where D: Deserializer<'de>, T: Deserialize<'de> {
    Option::<T>::deserialize(d)
}

// Guard both directions, including signed dates, before JSON reaches JS number.
mod safe_number {
    use super::*;
    fn safe<T: Copy + TryInto<i128>>(value: T) -> bool {
        value.try_into().is_ok_and(|v| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&v))
    }
    pub fn serialize<S: Serializer, T: Serialize + Copy + TryInto<i128>>(v: &T, s: S) -> Result<S::Ok, S::Error> {
        if !safe(*v) { return Err(serde::ser::Error::custom("unsafe JS integer")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de> + Copy + TryInto<i128>>(d: D) -> Result<T, D::Error> {
        let v = T::deserialize(d)?;
        if !safe(v) { return Err(serde::de::Error::custom("unsafe JS integer")); }
        Ok(v)
    }
}

mod nullable_number {
    use super::*;
    pub fn serialize<S: Serializer, T: Serialize + Copy + TryInto<i128>>(v: &Option<T>, s: S) -> Result<S::Ok, S::Error> {
        match v { Some(v) => safe_number::serialize(v, s), None => s.serialize_none() }
    }
    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de> + Copy + TryInto<i128>>(d: D) -> Result<Option<T>, D::Error> {
        let v = Option::<T>::deserialize(d)?;
        if let Some(v) = v {
            let n = v.try_into().map_err(|_| serde::de::Error::custom("unsafe JS integer"))?;
            if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n) {
                return Err(serde::de::Error::custom("unsafe JS integer"));
            }
        }
        Ok(v)
    }
}

mod graph_colours {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if v.len() != 12 { return Err(serde::ser::Error::custom("graphColours requires 12 colours")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if v.len() != 12 { return Err(serde::de::Error::custom("graphColours requires 12 colours")); }
        Ok(v)
    }
}

mod warnings {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[Warning], s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 32 { return Err(serde::ser::Error::custom("at most 32 warnings")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Warning>, D::Error> {
        let v = Vec::<Warning>::deserialize(d)?;
        if v.len() > 32 { return Err(serde::de::Error::custom("at most 32 warnings")); }
        Ok(v)
    }
}

// Private remote derives retain the field/variant codecs without exposing a
// permissive decoder. Pass MapAccess directly, never through JSON Value: duplicate
// keys must still reach serde's duplicate-field checks.
macro_rules! strict_request {
    ($(#[$attr:meta])* $kind:ident $name:ident $remote:literal { $($body:tt)* }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
        $(#[$attr])*
        pub $kind $name { $($body)* }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                #[serde(remote = $remote)]
                $(#[$attr])*
                $kind Wire { $($body)* }
                struct MapOnly;
                impl<'de> serde::de::Visitor<'de> for MapOnly {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("a request object")
                    }
                    fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                        Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    }
                }
                d.deserialize_map(MapOnly)
            }
        }
    };
}

macro_rules! strict_scalar {
    ($(#[$attr:meta])* enum $name:ident $remote:literal { $($body:tt)* }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        $(#[$attr])*
        pub enum $name { $($body)* }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                #[derive(Deserialize)]
                #[serde(remote = $remote)]
                $(#[$attr])*
                enum Wire { $($body)* }
                let value = String::deserialize(d)?;
                Wire::deserialize(serde::de::value::StrDeserializer::<D::Error>::new(&value))
            }
        }
    };
}

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ErrorCode "ErrorCode" {
    GitMissing, GitUnsupported, GitUnavailable, NotRepository, UnsupportedRepo,
    RepoUnavailable, RepositoryChanged, StaleSession, InvalidRequest, InvalidRef,
    InvalidOid, InvalidFile, MissingObject, GitFailed, ParseError, DiffMismatch,
    Busy, Timeout, OutputLimit, StaleRequest, ReadOnly, PermissionDenied, StorageFailed,
    InvalidName, NotConfigured, Cancelled,
}
}
strict_scalar! {
#[serde(rename_all = "lowercase")]
enum ObjectFormat "ObjectFormat" { Sha1, Sha256 }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ObjectKind "ObjectKind" { Blob, Gitlink }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum PathEncoding "PathEncoding" { Utf8, EscapedBytes }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum RefType "RefType" { Head, Tag, Remote }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum BranchType "BranchType" { Head, Remote }
}
strict_scalar! { enum ChangeStatus "ChangeStatus" { A, M, D, R, T } }
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum DiffStatus "DiffStatus" { Text, Binary, TooLarge, UnsupportedEncoding, Submodule }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum HistoryMode "HistoryMode" { Initial, Refresh, More }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum HeadKind "HeadKind" { Attached, Detached, Unborn }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum HistoryState "HistoryState" { Ready, EmptyRepository, EmptySelection }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum GitState "GitState" { Ready, Missing, Unsupported, Error }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum GraphStyle "GraphStyle" { Rounded }
}
strict_scalar! { enum DateFormat "DateFormat" { #[serde(rename = "Date & Time")] DateAndTime } }

pub fn validate_id(value: &str, max: usize) -> Result<(), ErrorCode> {
    if value.is_empty() || value.len() > max || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(ErrorCode::InvalidRequest);
    }
    Ok(())
}

/// Opaque remote-configuration revision tokens are bounded identifiers, not
/// free text: the renderer only copies the token back into `editRemote`.
pub(crate) mod revision_token {
    use super::*;
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        validate_id(v, 128).map_err(|_| serde::ser::Error::custom("invalid remote revision"))?;
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        validate_id(&v, 128).map_err(|_| serde::de::Error::custom("invalid remote revision"))?;
        Ok(v)
    }
}

pub(crate) mod nullable_revision_token {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => {
                validate_id(v, 128).map_err(|_| serde::ser::Error::custom("invalid remote revision"))?;
                v.serialize(s)
            }
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let v = Option::<String>::deserialize(d)?;
        if let Some(v) = v.as_deref() {
            validate_id(v, 128).map_err(|_| serde::de::Error::custom("invalid remote revision"))?;
        }
        Ok(v)
    }
}

pub fn validate_oid(value: &str, format: ObjectFormat) -> Result<(), ErrorCode> {
    let width = match format { ObjectFormat::Sha1 => 40, ObjectFormat::Sha256 => 64 };
    if value.len() != width || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ErrorCode::InvalidOid);
    }
    Ok(())
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EmptyRequest "EmptyRequest" { pub request_id: String }
}
strict_request! {
#[serde(tag = "mode", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum LoadHistoryRequest "LoadHistoryRequest" {
    Initial {
        request_id: String, repo_id: String,
        #[serde(deserialize_with = "required_nullable")]
        filter_ref_id: Option<String>, show_remote_branches: bool,
    },
    Refresh {
        request_id: String, repo_id: String,
        #[serde(deserialize_with = "required_nullable")]
        filter_ref_id: Option<String>, show_remote_branches: bool,
    },
    More { request_id: String, repo_id: String, query_id: String },
}
}
strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DetailsRequest "DetailsRequest" { pub request_id: String, pub repo_id: String, pub query_id: String, pub commit_oid: String }
}
strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DiffRequest "DiffRequest" { pub request_id: String, pub repo_id: String, pub query_id: String, pub details_id: String, pub file_id: String }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reply<T> { #[serde(with="request_id")] pub request_id: String, pub data: T }
impl<'de,T:Deserialize<'de>> Deserialize<'de> for Reply<T> {
    fn deserialize<D:Deserializer<'de>>(d:D)->Result<Self,D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all="camelCase",deny_unknown_fields)]
        struct Wire<T> {#[serde(with="request_id")] request_id:String,data:T}
        struct MapOnly<T>(std::marker::PhantomData<T>);
        impl<'de,T:Deserialize<'de>> serde::de::Visitor<'de> for MapOnly<T> {
            type Value=Reply<T>;
            fn expecting(&self,f:&mut std::fmt::Formatter)->std::fmt::Result { f.write_str("a reply object") }
            fn visit_map<M:serde::de::MapAccess<'de>>(self,map:M)->Result<Self::Value,M::Error> {
                let w=Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(Reply {request_id:w.request_id,data:w.data})
            }
        }
        d.deserialize_map(MapOnly(std::marker::PhantomData))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppError {
    pub request_id: String, pub code: ErrorCode, pub message: String,
    pub retryable: bool, pub diagnostic_truncated: bool,
}
impl AppError {
    pub fn new(request_id: &str, code: ErrorCode, message: &str, retryable: bool) -> Self {
        let mut end = message.len().min(DIAGNOSTIC_BYTES);
        while !message.is_char_boundary(end) { end -= 1; }
        Self { request_id: request_id.into(), code, message: message[..end].into(),
            retryable, diagnostic_truncated: message.len() > end }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HeadState {
    pub kind: HeadKind,
    #[serde(deserialize_with = "required_nullable")]
    pub oid: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub branch_name: Option<String>,
}
strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Warning "Warning" { pub code: String, pub message: String }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Defaults {
    #[serde(with = "safe_number")]
    pub initial_load_commits: usize,
    #[serde(with = "safe_number")]
    pub load_more_commits: usize,
    #[serde(with = "safe_number")]
    pub max_commits: usize,
    pub graph_style: GraphStyle,
    #[serde(with = "graph_colours")]
    pub graph_colours: Vec<String>, pub date_format: DateFormat,
    pub fetch_avatars: bool, pub show_current_branch_by_default: bool,
    pub show_remote_branches: bool, pub auto_center_commit_details_view: bool,
}
impl Default for Defaults {
    fn default() -> Self {
        Self { initial_load_commits: 300, load_more_commits: 100, max_commits: 2000,
            graph_style: GraphStyle::Rounded,
            graph_colours: ["#0085d9","#d9008f","#00d90a","#d98500","#a300d9","#ff0000","#00d9cc","#e138e8","#85d900","#dc5b23","#6f24d6","#ffcc00"].map(String::from).to_vec(),
            date_format: DateFormat::DateAndTime, fetch_avatars: false,
            show_current_branch_by_default: false, show_remote_branches: true,
            auto_center_commit_details_view: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bootstrap {
    pub git: GitState,
    #[serde(deserialize_with = "required_nullable")]
    pub git_version: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub display_git_path: Option<String>,
    pub defaults: Defaults, pub active_repo: (),
    #[serde(with = "warnings")]
    pub diagnostics: Vec<Warning>,
}
strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepoInfo "RepoInfo" { #[serde(with="project_id")] pub repo_id: String, pub display_name: String, pub display_path: String, pub object_format: ObjectFormat }
}

mod project_id {
    use super::*;
    pub fn serialize<S:Serializer>(v:&str,s:S)->Result<S::Ok,S::Error> { validate_id(v,128).map_err(|_|serde::ser::Error::custom("invalid ID"))?;v.serialize(s) }
    pub fn deserialize<'de,D:Deserializer<'de>>(d:D)->Result<String,D::Error> { let v=String::deserialize(d)?;validate_id(&v,128).map_err(|_|serde::de::Error::custom("invalid ID"))?;Ok(v) }
}
mod request_id {
    use super::*;
    pub fn serialize<S:Serializer>(v:&str,s:S)->Result<S::Ok,S::Error> { validate_id(v,64).map_err(|_|serde::ser::Error::custom("invalid request ID"))?;v.serialize(s) }
    pub fn deserialize<'de,D:Deserializer<'de>>(d:D)->Result<String,D::Error> { let v=String::deserialize(d)?;validate_id(&v,64).map_err(|_|serde::de::Error::custom("invalid request ID"))?;Ok(v) }
}
// Remote derives preserve raw duplicate checks; the visitor makes nested objects map-only.
macro_rules! validated_object {
    ($name:ident,$wire:ident,$remote:literal,{$($(#[$attr:meta])* pub $field:ident:$ty:ty),* $(,)?}) => {
        #[derive(Debug,Clone,PartialEq,Eq)]
        pub struct $name {$(pub $field:$ty),*}
        #[derive(Serialize,Deserialize)]
        #[serde(remote=$remote,rename_all="camelCase",deny_unknown_fields)]
        struct $wire {$($(#[$attr])* pub $field:$ty),*}
        impl Serialize for $name {
            fn serialize<S:Serializer>(&self,s:S)->Result<S::Ok,S::Error> {
                self.validate().map_err(serde::ser::Error::custom)?; $wire::serialize(self,s)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D:Deserializer<'de>>(d:D)->Result<Self,D::Error> {
                struct MapOnly;
                impl<'de> serde::de::Visitor<'de> for MapOnly {
                    type Value=$name;
                    fn expecting(&self,f:&mut std::fmt::Formatter)->std::fmt::Result {f.write_str("an object")}
                    fn visit_map<M:serde::de::MapAccess<'de>>(self,m:M)->Result<Self::Value,M::Error> {
                        let v=$wire::deserialize(serde::de::value::MapAccessDeserializer::new(m))?;
                        v.validate().map_err(serde::de::Error::custom)?;Ok(v)
                    }
                }
                d.deserialize_map(MapOnly)
            }
        }
    };
}

// The project-tree product wire is the only project protocol. Old flat
// project/drop types are intentionally gone so a second wire cannot compile.

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitRef { pub ref_id: String, pub hash: String, pub name: String, pub r#type: RefType }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogRef {
    pub ref_id: String, pub name: String, pub r#type: RefType,
    #[serde(deserialize_with = "required_nullable")]
    pub commit_oid: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub symbolic_target: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BranchOption { pub ref_id: String, pub name: String, pub r#type: BranchType }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitCommitNode {
    pub hash: String, pub parent_hashes: Vec<String>, pub author: String, pub email: String,
    pub message: String,
    #[serde(with = "safe_number")]
    pub date: i64,
    pub refs: Vec<GitRef>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryResult {
    pub query_id: String, pub head: HeadState, pub refs: Vec<CatalogRef>, pub branch_options: Vec<BranchOption>,
    #[serde(deserialize_with = "required_nullable")]
    pub effective_filter: Option<String>,
    pub commits: Vec<GitCommitNode>,
    #[serde(with = "safe_number")]
    pub requested_count: usize,
    pub more_commits_available: bool, pub limit_reached: bool,
    #[serde(with = "warnings")]
    pub warnings: Vec<Warning>, pub state: HistoryState,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitCommitDetails {
    pub hash: String, pub parents: Vec<String>, pub author: String, pub email: String,
    pub committer: String, pub body: String,
    #[serde(with = "safe_number")]
    pub date: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ComparisonFrom { Commit { oid: String }, EmptyTree }
impl<'de> Deserialize<'de> for ComparisonFrom {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
        enum Wire { Commit { oid: String }, EmptyTree {} }
        Ok(match Wire::deserialize(d)? {
            Wire::Commit { oid } => Self::Commit { oid },
            Wire::EmptyTree {} => Self::EmptyTree,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum ComparisonTo { Commit { oid: String } }

mod parent_index {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<usize>, s: S) -> Result<S::Ok, S::Error> {
        if v.is_some_and(|n| n != 0) { return Err(serde::ser::Error::custom("parentIndex must be 0 or null")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
        let v = Option::<usize>::deserialize(d)?;
        if v.is_some_and(|n| n != 0) { return Err(serde::de::Error::custom("parentIndex must be 0 or null")); }
        Ok(v)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Comparison {
    pub from: ComparisonFrom, pub to: ComparisonTo,
    #[serde(with = "parent_index")]
    pub parent_index: Option<usize>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileSide {
    pub display_path: String, pub display_components: Vec<String>, pub path_encoding: PathEncoding,
    pub mode: String, pub object_kind: ObjectKind, pub object_oid: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileChange {
    pub file_id: String, pub status: ChangeStatus,
    #[serde(deserialize_with = "required_nullable")]
    pub from: Option<FileSide>,
    #[serde(deserialize_with = "required_nullable")]
    pub to: Option<FileSide>,
    #[serde(with = "nullable_number")]
    pub additions: Option<u64>,
    #[serde(with = "nullable_number")]
    pub deletions: Option<u64>,
    #[serde(with = "nullable_number")]
    pub similarity: Option<u64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DetailsResult {
    pub details_id: String, pub commit_details: GitCommitDetails, pub comparison: Comparison,
    pub file_changes: Vec<FileChange>,
    #[serde(with = "warnings")]
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResult {
    pub comparison: Comparison, pub from: Option<FileSide>, pub to: Option<FileSide>,
    pub status: DiffStatus, pub patch: Option<String>, pub warnings: Vec<Warning>,
}
// Remote derive keeps one wire codec while checking the cross-field patch invariant.
#[derive(Serialize, Deserialize)]
#[serde(remote = "DiffResult", rename_all = "camelCase", deny_unknown_fields)]
struct DiffWire {
    comparison: Comparison,
    #[serde(deserialize_with = "required_nullable")]
    from: Option<FileSide>,
    #[serde(deserialize_with = "required_nullable")]
    to: Option<FileSide>,
    status: DiffStatus,
    #[serde(deserialize_with = "required_nullable")]
    patch: Option<String>,
    #[serde(with = "warnings")]
    warnings: Vec<Warning>,
}
impl Serialize for DiffResult {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if (self.status == DiffStatus::Text) != self.patch.is_some() {
            return Err(serde::ser::Error::custom("patch must be text-only"));
        }
        DiffWire::serialize(self, s)
    }
}
impl<'de> Deserialize<'de> for DiffResult {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = DiffWire::deserialize(d)?;
        if (value.status == DiffStatus::Text) != value.patch.is_some() {
            return Err(serde::de::Error::custom("patch must be text-only"));
        }
        Ok(value)
    }
}

mod actions;
pub use actions::*;
mod graph;
pub use graph::*;
mod remote;
pub use remote::*;
mod settings;
pub use settings::*;
mod review;
pub use review::*;
mod repo;
pub use repo::*;
mod native_menu;
pub use native_menu::*;
mod repo_names;
pub use repo_names::*;
// Product project-tree wire. Types are reachable both as `types::project_tree`
// and through the crate-root `types::*` surface used by commands and Service.
pub mod project_tree;
pub use project_tree::*;
