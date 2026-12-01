use super::*;

// reviewId is either one full OID or two same-width OIDs joined by '-'.
// Deliberately not routed through `validate_id`: SHA-256 comparisons are 129
// characters long, beyond the generic opaque-ID limit.
mod review_id {
    use super::*;
    fn oid(part: &str) -> bool {
        matches!(part.len(), 40 | 64) && part.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
    fn valid(value: &str) -> bool {
        match value.split_once('-') { Some((from, to)) => oid(from) && oid(to) && from.len() == to.len(), None => oid(value) }
    }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("invalid review ID")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("invalid review ID")); }
        Ok(v)
    }
}

mod remaining_paths {
    use super::*;
    fn valid(v: &[String]) -> bool { v.len() <= 10_000 }
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("at most 10000 review paths")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("at most 10000 review paths")); }
        Ok(v)
    }
}

mod mark_paths {
    use super::*;
    fn valid(v: &[String]) -> bool { (1..=10_000).contains(&v.len()) }
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("paths must be 1..=10000 items")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("paths must be 1..=10000 items")); }
        Ok(v)
    }
}

mod review_summaries {
    use super::*;
    fn valid(v: &[CodeReviewSummary]) -> bool { v.len() <= 1000 }
    pub fn serialize<S: Serializer>(v: &[CodeReviewSummary], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("at most 1000 reviews")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<CodeReviewSummary>, D::Error> {
        let v = Vec::<CodeReviewSummary>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("at most 1000 reviews")); }
        Ok(v)
    }
}

// Raw UTF-8 paths keep backslashes, newlines and tabs literal; only length is
// constrained here so JSON transports the path byte-for-byte after escaping.
mod path_text {
    use super::*;
    fn valid(v: &str) -> bool { !v.is_empty() && v.len() <= 4096 }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("invalid file path")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("invalid file path")); }
        Ok(v)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum CompareEnd {
    Commit { oid: String },
    Uncommitted,
}
// Wire `Uncommitted {}` keeps the public unit variant while still rejecting
// payload fields on the empty endpoint.
impl<'de> Deserialize<'de> for CompareEnd {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
        enum Wire { Commit { oid: String }, Uncommitted {} }
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = CompareEnd;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a compare endpoint") }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                Ok(match Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))? {
                    Wire::Commit { oid } => CompareEnd::Commit { oid },
                    Wire::Uncommitted {} => CompareEnd::Uncommitted,
                })
            }
        }
        d.deserialize_map(MapOnly)
    }
}

validated_object!(CodeReviewState,CodeReviewStateWire,"CodeReviewState",{
    #[serde(with = "review_id")] pub review_id: String,
    #[serde(with = "safe_number")] pub last_active: u64,
    #[serde(deserialize_with = "required_nullable")] pub last_viewed_file: Option<String>,
    #[serde(with = "remaining_paths")] pub remaining_files: Vec<String>,
});
impl CodeReviewState {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum CodeReviewOp "CodeReviewOp" {
    Start { details_id: String },
    Mark {
        #[serde(with = "review_id")] review_id: String,
        #[serde(with = "mark_paths")] paths: Vec<String>,
        reviewed: bool,
    },
    SetLastViewed {
        #[serde(with = "review_id")] review_id: String,
        #[serde(deserialize_with = "required_nullable")] path: Option<String>,
    },
    End { #[serde(with = "review_id")] review_id: String },
    EndAll {},
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateCodeReviewRequest "UpdateCodeReviewRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub op: CodeReviewOp,
}
}

validated_object!(CodeReviewResult,CodeReviewResultWire,"CodeReviewResult",{
    #[serde(deserialize_with = "required_nullable")] pub review: Option<CodeReviewState>,
});
impl CodeReviewResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListCodeReviewsRequest "ListCodeReviewsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
}
}

validated_object!(CodeReviewSummary,CodeReviewSummaryWire,"CodeReviewSummary",{
    #[serde(with = "review_id")] pub review_id: String,
    #[serde(with = "safe_number")] pub last_active: u64,
    #[serde(with = "safe_number")] pub remaining: u64,
});
impl CodeReviewSummary {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

validated_object!(CodeReviewList,CodeReviewListWire,"CodeReviewList",{
    #[serde(with = "review_summaries")] pub reviews: Vec<CodeReviewSummary>,
});
impl CodeReviewList {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_scalar! {
#[serde(rename_all = "lowercase")]
enum FileSideKind "FileSideKind" { From, To }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileContentRequest "FileContentRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub details_id: String, pub file_id: String,
    pub side: FileSideKind,
}
}

validated_object!(FileContentResult,FileContentResultWire,"FileContentResult",{
    pub status: DiffStatus,
    #[serde(deserialize_with = "required_nullable")] pub content: Option<String>,
    pub display_path: String,
    #[serde(deserialize_with = "required_nullable")] pub object_oid: Option<String>,
});
impl FileContentResult {
    fn validate(&self) -> Result<(), &'static str> {
        if (self.status == DiffStatus::Text) != self.content.is_some() { return Err("content must be text-only"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkingFileDiffRequest "WorkingFileDiffRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub details_id: String, pub file_id: String,
}
}

strict_scalar! {
#[serde(rename_all = "lowercase")]
enum WorkingFileState "WorkingFileState" { Modified, Renamed, Deleted, Unchanged }
}

validated_object!(WorkingFileDiffResult,WorkingFileDiffResultWire,"WorkingFileDiffResult",{
    pub state: WorkingFileState,
    #[serde(deserialize_with = "required_nullable")] pub working_path: Option<String>,
    pub status: DiffStatus,
    #[serde(deserialize_with = "required_nullable")] pub patch: Option<String>,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
});
impl WorkingFileDiffResult {
    fn validate(&self) -> Result<(), &'static str> {
        if (self.status == DiffStatus::Text) != self.patch.is_some() { return Err("patch must be text-only"); }
        if (self.state == WorkingFileState::Deleted) != self.working_path.is_none() { return Err("workingPath must be null exactly when deleted"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenFileRequest "OpenFileRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub details_id: String, pub file_id: String,
}
}

validated_object!(OpenedResult,OpenedResultWire,"OpenedResult",{ pub opened: bool });
impl OpenedResult {
    fn validate(&self) -> Result<(), &'static str> {
        if !self.opened { return Err("opened must be true"); }
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FilePathRequest "FilePathRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub details_id: String, pub file_id: String,
    pub absolute: bool,
}
}

validated_object!(FilePathResult,FilePathResultWire,"FilePathResult",{
    #[serde(with = "path_text")] pub path: String,
    pub path_encoding: PathEncoding,
});
impl FilePathResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}
