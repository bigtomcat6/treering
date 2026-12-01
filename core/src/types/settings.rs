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

mod settings_map {
    use super::*;
    fn valid(v: &serde_json::Map<String, serde_json::Value>) -> bool { v.len() <= 77 }
    pub fn serialize<S: Serializer>(v: &serde_json::Map<String, serde_json::Value>, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("at most 77 settings")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<serde_json::Map<String, serde_json::Value>, D::Error> {
        let v = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("at most 77 settings")); }
        Ok(v)
    }
}

/// `SettingsResult.values` carries effective values; both serialization
/// directions validate every present key and value against the SETTINGS table
/// (spec 3.1). Keys absent from the table and values failing their rule are
/// rejected; the table itself is not required to be complete in either
/// direction, so two-key contract samples still round-trip.
mod settings_values {
    use super::*;
    pub fn serialize<S: Serializer>(v: &serde_json::Map<String, serde_json::Value>, s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 77 { return Err(serde::ser::Error::custom("at most 77 settings")); }
        for (key, value) in v {
            if let Err(e) = crate::settings::validate(key, value) { return Err(serde::ser::Error::custom(e.message)); }
        }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<serde_json::Map<String, serde_json::Value>, D::Error> {
        let v = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        if v.len() > 77 { return Err(serde::de::Error::custom("at most 77 settings")); }
        for (key, value) in &v {
            if let Err(e) = crate::settings::validate(key, value) { return Err(serde::de::Error::custom(e.message)); }
        }
        Ok(v)
    }
}

mod explicit_keys {
    use super::*;
    fn valid(v: &[String]) -> bool { v.len() <= 77 && v.windows(2).all(|w| w[0] < w[1]) }
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("explicit keys must be sorted and unique")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("explicit keys must be sorted and unique")); }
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

validated_object!(UiState,UiStateWire,"UiState",{
    pub always_accept_checkout_commit: bool,
    #[serde(deserialize_with = "required_nullable")] pub issue_linking_config: Option<IssueLinkingConfig>,
    pub push_tag_skip_remote_check: bool,
    pub find_case_sensitive: bool,
    pub find_regex: bool,
    pub find_open_commit_details: bool,
});
impl UiState {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}
impl Default for UiState {
    fn default() -> Self {
        Self { always_accept_checkout_commit: false, issue_linking_config: None,
            push_tag_skip_remote_check: false, find_case_sensitive: false, find_regex: false,
            find_open_commit_details: false }
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GetSettingsRequest "GetSettingsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
}
}

validated_object!(SettingsResult,SettingsResultWire,"SettingsResult",{
    #[serde(with = "settings_values")] pub values: serde_json::Map<String, serde_json::Value>,
    #[serde(with = "explicit_keys")] pub explicit: Vec<String>,
    pub ui_state: UiState,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
});
impl SettingsResult {
    fn validate(&self) -> Result<(), &'static str> { Ok(()) }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateSettingsRequest "UpdateSettingsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "settings_map")] pub changes: serde_json::Map<String, serde_json::Value>,
    #[serde(deserialize_with = "required_nullable")] pub ui_state: Option<UiState>,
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
