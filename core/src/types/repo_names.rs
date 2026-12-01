use super::*;

const REPO_KEY_BYTES: usize = 8192;
const REPO_NAMES: usize = 200;
const REPO_NAME_BYTES: usize = 255;
pub(crate) const REPO_NAMES_REQUEST_BYTES: usize = 512 * 1024;
pub(crate) const REPO_NAMES_REPLY_BYTES: usize = 1024 * 1024;

fn key_text(value: &str) -> Result<(), &'static str> {
    if value.len() < 2 || value.len() > REPO_KEY_BYTES || value.len() % 2 != 0 {
        return Err("invalid repoKey");
    }
    if !value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("invalid repoKey");
    }
    Ok(())
}

fn name_text(value: &str) -> bool {
    (1..=REPO_NAME_BYTES).contains(&value.len()) && !value.bytes().any(|b| b.is_ascii_control())
}

/// Storage identity of a repository root: the lower-case hex of its raw path
/// bytes. It deliberately has its own 2–8192 byte rule instead of the ordinary
/// 128-byte ID limit.
#[allow(dead_code)] // consumed by Task 4 (get_repo_names)
pub(crate) fn valid_repo_keys(keys: &[RepoKey]) -> bool { keys_valid(keys) }

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoKey(String);

impl RepoKey {
    pub fn new(value: &str) -> Result<Self, ErrorCode> {
        key_text(value).map_err(|_| ErrorCode::InvalidRequest)?;
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str { &self.0 }
}

impl Serialize for RepoKey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        key_text(&self.0).map_err(serde::ser::Error::custom)?;
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for RepoKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = String::deserialize(d)?;
        key_text(&value).map_err(serde::de::Error::custom)?;
        Ok(Self(value))
    }
}

fn keys_valid(keys: &[RepoKey]) -> bool {
    keys.len() <= REPO_NAMES
        && keys.iter().enumerate().all(|(index, key)| keys[..index].iter().all(|other| other != key))
}

mod repo_keys {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<Vec<RepoKey>>, s: S) -> Result<S::Ok, S::Error> {
        if v.as_ref().is_some_and(|keys| !keys_valid(keys)) {
            return Err(serde::ser::Error::custom("invalid repoKeys"));
        }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<RepoKey>>, D::Error> {
        let v = Option::<Vec<RepoKey>>::deserialize(d)?;
        if v.as_ref().is_some_and(|keys| !keys_valid(keys)) {
            return Err(serde::de::Error::custom("invalid repoKeys"));
        }
        Ok(v)
    }
}

mod repo_name_text {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        if v.as_ref().is_some_and(|name| !name_text(name)) {
            return Err(serde::ser::Error::custom("invalid name"));
        }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let v = Option::<String>::deserialize(d)?;
        if v.as_ref().is_some_and(|name| !name_text(name)) {
            return Err(serde::de::Error::custom("invalid name"));
        }
        Ok(v)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetRepoNamesRequest "GetRepoNamesRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "repo_keys")] pub repo_keys: Option<Vec<RepoKey>>,
}
}

pub(crate) fn request_json_bytes(request: &GetRepoNamesRequest) -> Option<usize> {
    serde_json::to_vec(request).ok().map(|bytes| bytes.len())
}

pub(crate) fn reply_json_bytes(request_id: &str, result: &RepoNamesResult) -> Option<usize> {
    serde_json::to_vec(&Reply { request_id: request_id.to_owned(), data: result })
        .ok()
        .map(|bytes| bytes.len())
}

validated_object!(RepoName,RepoNameWire,"RepoName",{
    pub repo_key:RepoKey,
    #[serde(with="repo_name_text")] pub name:Option<String>,
});
impl RepoName {
    fn validate(&self) -> Result<(), &'static str> {
        if self.name.as_ref().is_some_and(|name| !name_text(name)) { return Err("name"); }
        Ok(())
    }
}

validated_object!(RepoNameBinding,RepoNameBindingWire,"RepoNameBinding",{
    #[serde(with="project_id")] pub project_id:String,
    pub repo_key:RepoKey,
});
impl RepoNameBinding {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

validated_object!(RepoNamesResult,RepoNamesResultWire,"RepoNamesResult",{
    #[serde(with="safe_number")] pub project_revision:u64,
    pub bindings:Vec<RepoNameBinding>,
    pub names:Vec<RepoName>,
    #[serde(with="warnings")] pub warnings:Vec<Warning>,
});
impl RepoNamesResult {
    fn validate(&self) -> Result<(), &'static str> {
        if self.names.len() > REPO_NAMES { return Err("too many names"); }
        if self.names.iter().enumerate().any(|(index, name)| {
            index > 0 && self.names[index - 1].repo_key >= name.repo_key
        }) {
            return Err("names must be sorted by repoKey");
        }
        if self.bindings.len() > REPO_NAMES { return Err("too many bindings"); }
        if self.bindings.iter().enumerate().any(|(index, binding)| {
            self.bindings[..index].iter().any(|other| other.project_id == binding.project_id)
        }) {
            return Err("duplicate binding projectId");
        }
        if self.bindings.iter().any(|binding| {
            self.names.binary_search_by(|name| name.repo_key.cmp(&binding.repo_key)).is_err()
        }) {
            return Err("binding repoKey is missing from names");
        }
        if !self.bindings.is_empty() {
            let mut bound = std::collections::BTreeSet::new();
            for binding in &self.bindings {
                bound.insert(&binding.repo_key);
            }
            if bound.len() != self.names.len() {
                return Err("non-empty bindings must cover every names repoKey");
            }
        }
        if self.warnings.iter().any(|warning| warning.message.len() > DIAGNOSTIC_BYTES) {
            return Err("warning too long");
        }
        Ok(())
    }
}
