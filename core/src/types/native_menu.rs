use super::*;

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum NativeMenuAction "NativeMenuAction" {
    About, Settings, AddProject, Refresh, Find, Head,
    StashNext, StashPrevious, RepoSettings, Remotes, Fetch, OpenTerminal,
}
}

impl NativeMenuAction {
    pub fn code(&self) -> u8 {
        match self {
            Self::About => 1,
            Self::Settings => 2,
            Self::AddProject => 3,
            Self::Refresh => 4,
            Self::Find => 5,
            Self::Head => 6,
            Self::StashNext => 7,
            Self::StashPrevious => 8,
            Self::RepoSettings => 9,
            Self::Remotes => 10,
            Self::Fetch => 11,
            Self::OpenTerminal => 12,
        }
    }
}

pub fn valid_enabled(enabled: &[NativeMenuAction]) -> bool {
    enabled.len() <= 12
        && enabled.iter().enumerate().all(|(index, action)| {
            enabled[..index].iter().all(|other| other != action)
        })
}

/// Complete replacement request. `attach` carries no payload at all; `replace`
/// requires a live page ID, a non-zero revision and a unique action subset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeMenuOperation {
    Attach,
    Replace { page_id: u64, revision: u64, enabled: Vec<NativeMenuAction> },
}

impl NativeMenuOperation {
    fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Attach => Ok(()),
            Self::Replace { page_id, revision, enabled } => {
                if !(1..=MAX_SAFE_INTEGER as u64).contains(page_id) { return Err("invalid pageId"); }
                if !(1..=MAX_SAFE_INTEGER as u64).contains(revision) { return Err("invalid revision"); }
                if !valid_enabled(enabled) { return Err("invalid enabled"); }
                Ok(())
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum NativeMenuOperationWire {
    Attach {},
    Replace { page_id: u64, revision: u64, enabled: Vec<NativeMenuAction> },
}

impl Serialize for NativeMenuOperation {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        match self {
            Self::Attach => NativeMenuOperationWire::Attach {}.serialize(s),
            Self::Replace { page_id, revision, enabled } => {
                NativeMenuOperationWire::Replace { page_id: *page_id, revision: *revision, enabled: enabled.clone() }.serialize(s)
            }
        }
    }
}

impl<'de> Deserialize<'de> for NativeMenuOperation {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct MapOnly;
        impl<'de> serde::de::Visitor<'de> for MapOnly {
            type Value = NativeMenuOperation;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("a menu operation object") }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, m: M) -> Result<Self::Value, M::Error> {
                let value = NativeMenuOperationWire::deserialize(serde::de::value::MapAccessDeserializer::new(m))?;
                let value = match value {
                    NativeMenuOperationWire::Attach {} => NativeMenuOperation::Attach,
                    NativeMenuOperationWire::Replace { page_id, revision, enabled } => {
                        NativeMenuOperation::Replace { page_id, revision, enabled }
                    }
                };
                value.validate().map_err(serde::de::Error::custom)?;
                Ok(value)
            }
        }
        d.deserialize_map(MapOnly)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncNativeMenuRequest "SyncNativeMenuRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub operation: NativeMenuOperation,
}
}

validated_object!(NativeMenuSyncResult,NativeMenuSyncResultWire,"NativeMenuSyncResult",{
    #[serde(with = "safe_number")] pub page_id: u64,
    #[serde(with = "safe_number")] pub revision: u64,
});
impl NativeMenuSyncResult {
    fn validate(&self) -> Result<(), &'static str> {
        if !(1..=MAX_SAFE_INTEGER as u64).contains(&self.page_id) { return Err("invalid pageId"); }
        if self.revision > MAX_SAFE_INTEGER as u64 { return Err("invalid revision"); }
        Ok(())
    }
}
