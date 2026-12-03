use super::*;

macro_rules! bounded_text {
    ($name:ident, $limit:expr, $message:literal) => {
        mod $name {
            use super::*;
            fn valid(s: &str) -> bool { s.len() <= $limit }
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
bounded_text!(prompt_text, 4096, "prompt text too long");

/// An owned Git credential answer. The wire shape stays the ordinary nullable
/// string, but the value has no `Clone`, prints only a redacted marker, and
/// overwrites its allocation when dropped. Ownership moves from the GUI
/// through the answer request and into the broker without copying the
/// plaintext; the broker and helper then zeroize their own final copies.
pub struct SecretAnswer(Option<String>);

impl SecretAnswer {
    pub fn new(value: String) -> Self { Self(Some(value)) }
    pub fn as_str(&self) -> &str { self.0.as_deref().unwrap_or("") }
    pub fn is_some(&self) -> bool { self.0.is_some() }
}

impl std::fmt::Debug for SecretAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretAnswer(<redacted>)")
    }
}

impl PartialEq for SecretAnswer {
    fn eq(&self, other: &Self) -> bool { self.0 == other.0 }
}
impl Eq for SecretAnswer {}

impl Drop for SecretAnswer {
    fn drop(&mut self) {
        if let Some(value) = &mut self.0 { zeroize_string(value); }
    }
}

/// Overwrite a retained plaintext allocation with volatile writes and a
/// compiler fence, so a later drop cannot be optimized into a dead store.
fn zeroize_string(value: &mut String) {
    let capacity = value.capacity();
    if capacity > 0 {
        unsafe {
            let bytes = value.as_mut_vec().as_mut_ptr();
            for index in 0..capacity { std::ptr::write_volatile(bytes.add(index), 0u8); }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        value.clear();
    }
}

mod answer_text {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<SecretAnswer>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) if v.as_str().len() <= 4096 => s.serialize_some(&v.as_str()),
            Some(_) => Err(serde::ser::Error::custom("answer too long")),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SecretAnswer>, D::Error> {
        let v = Option::<String>::deserialize(d)?;
        if v.as_ref().is_some_and(|v| v.len() > 4096) { return Err(serde::de::Error::custom("answer too long")); }
        Ok(v.map(SecretAnswer::new))
    }
}

macro_rules! bounded_config {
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
bounded_config!(config_remotes, RemoteConfig, 1000, "at most 1000 remotes");
bounded_config!(config_branches, BranchConfig, 5000, "at most 5000 branches");

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum PushMode "PushMode" { Normal, Force, ForceWithLease }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetPromptRequest "GetPromptRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub repo_id: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PromptViewWire "PromptViewWire" {
    pub prompt_id: String, pub action_request_id: String,
    #[serde(with = "prompt_text")] pub text: String,
    pub secret: bool,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PromptState "PromptState" {
    #[serde(deserialize_with = "required_nullable")] pub prompt: Option<PromptViewWire>,
}
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerPromptRequest {
    #[serde(with = "request_id")] pub request_id: String,
    pub prompt_id: String,
    #[serde(with = "answer_text")] pub answer: Option<SecretAnswer>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub action_request_id: Option<String>,
}

impl std::fmt::Debug for AnswerPromptRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnswerPromptRequest")
            .field("request_id", &self.request_id)
            .field("prompt_id", &self.prompt_id)
            .field("answer", &"<redacted>")
            .field("repo_id", &self.repo_id)
            .field("action_request_id", &self.action_request_id)
            .finish()
    }
}

impl<'de> Deserialize<'de> for AnswerPromptRequest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Wire {
            #[serde(with = "request_id")] request_id: String,
            prompt_id: String,
            #[serde(with = "answer_text")] answer: Option<SecretAnswer>,
            #[serde(default)] repo_id: Option<String>,
            #[serde(default)] action_request_id: Option<String>,
        }
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = AnswerPromptRequest;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a request object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let wire = Wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(AnswerPromptRequest {
                    request_id: wire.request_id,
                    prompt_id: wire.prompt_id,
                    answer: wire.answer,
                    repo_id: wire.repo_id,
                    action_request_id: wire.action_request_id,
                })
            }
        }
        d.deserialize_map(MapOnly)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnswerPromptResult "AnswerPromptResult" { pub accepted: bool }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepoConfigRequest "RepoConfigRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RemoteConfig "RemoteConfig" {
    pub name: String,
    #[serde(with = "nullable_revision_token")] pub revision: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub url: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub push_url: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BranchConfig "BranchConfig" {
    pub name: String,
    #[serde(deserialize_with = "required_nullable")] pub remote: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub push_remote: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScopedValue "ScopedValue" {
    #[serde(deserialize_with = "required_nullable")] pub local: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub global: Option<String>,
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UserConfig "UserConfig" { pub name: ScopedValue, pub email: ScopedValue }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RepoConfig "RepoConfig" {
    #[serde(with = "config_remotes")] pub remotes: Vec<RemoteConfig>,
    #[serde(with = "config_branches")] pub branches: Vec<BranchConfig>,
    #[serde(deserialize_with = "required_nullable")] pub push_default: Option<String>,
    pub user: UserConfig,
    #[serde(deserialize_with = "required_nullable")] pub diff_tool: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub gui_diff_tool: Option<String>,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
}
}
