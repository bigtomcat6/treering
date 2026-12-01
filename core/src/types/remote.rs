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

mod answer_text {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) if v.len() <= 4096 => v.serialize(s),
            Some(_) => Err(serde::ser::Error::custom("answer too long")),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let v = Option::<String>::deserialize(d)?;
        if v.as_ref().is_some_and(|v| v.len() > 4096) { return Err(serde::de::Error::custom("answer too long")); }
        Ok(v)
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

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnswerPromptRequest "AnswerPromptRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub prompt_id: String,
    #[serde(with = "answer_text")] pub answer: Option<String>,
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
