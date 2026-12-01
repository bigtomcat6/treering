use super::*;

mod action_parent_index {
    use super::*;
    pub fn serialize<S: Serializer>(v: &Option<u8>, s: S) -> Result<S::Ok, S::Error> {
        if v.is_some_and(|n| n == 0) { return Err(serde::ser::Error::custom("parentIndex must be 1..=255 or null")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
        let v = Option::<u8>::deserialize(d)?;
        if v.is_some_and(|n| n == 0) { return Err(serde::de::Error::custom("parentIndex must be 1..=255 or null")); }
        Ok(v)
    }
}

mod delete_on_remotes {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 16 { return Err(serde::ser::Error::custom("at most 16 remote branches")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if v.len() > 16 { return Err(serde::de::Error::custom("at most 16 remote branches")); }
        Ok(v)
    }
}

mod remote_list {
    use super::*;
    fn valid(v: &[String]) -> bool { (1..=16).contains(&v.len()) }
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("remotes must be 1..=16")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("remotes must be 1..=16")); }
        Ok(v)
    }
}

mod confirmation_remotes {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[String], s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 16 { return Err(serde::ser::Error::custom("at most 16 remotes")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        let v = Vec::<String>::deserialize(d)?;
        if v.len() > 16 { return Err(serde::de::Error::custom("at most 16 remotes")); }
        Ok(v)
    }
}

mod tag_message {
    use super::*;
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 65_536 { return Err(serde::ser::Error::custom("tag message too long")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if v.len() > 65_536 { return Err(serde::de::Error::custom("tag message too long")); }
        Ok(v)
    }
}

mod stash_message {
    use super::*;
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 65_536 || v.contains('\0') { return Err(serde::ser::Error::custom("invalid stash message")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if v.len() > 65_536 || v.contains('\0') { return Err(serde::de::Error::custom("invalid stash message")); }
        Ok(v)
    }
}

mod user_identity {
    use super::*;
    fn valid(s: &str) -> bool {
        (1..=255).contains(&s.len()) && !s.bytes().any(|b| b.is_ascii_control())
    }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("invalid user identity")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("invalid user identity")); }
        Ok(v)
    }
}

mod action_steps {
    use super::*;
    pub fn serialize<S: Serializer>(v: &[ActionStep], s: S) -> Result<S::Ok, S::Error> {
        if v.len() > 33 { return Err(serde::ser::Error::custom("at most 33 steps")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ActionStep>, D::Error> {
        let v = Vec::<ActionStep>::deserialize(d)?;
        if v.len() > 33 { return Err(serde::de::Error::custom("at most 33 steps")); }
        Ok(v)
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PullAfterwards "PullAfterwards" {
    pub remote_ref_id: String, pub no_fast_forward: bool, pub squash: bool,
}
}

mod remote_url_value {
    use super::*;
    fn valid(value: &str) -> bool {
        !value.is_empty() && value.len() <= 2048 && !value.starts_with('-')
            && !value.bytes().any(|b| b.is_ascii_control())
    }
    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        if !valid(v) { return Err(serde::ser::Error::custom("invalid remote URL")); }
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = String::deserialize(d)?;
        if !valid(&v) { return Err(serde::de::Error::custom("invalid remote URL")); }
        Ok(v)
    }
}

strict_request! {
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum UrlIntent "UrlIntent" {
    Unchanged {},
    Replace { #[serde(with = "remote_url_value")] value: String },
    Clear {},
}
}

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum ActionTarget "ActionTarget" {
    Ref { ref_id: String },
    Commit { oid: String },
}
}

strict_scalar! {
enum ResetMode "ResetMode" { #[serde(rename = "soft")] Soft, #[serde(rename = "mixed")] Mixed, #[serde(rename = "hard")] Hard }
}
strict_scalar! {
enum TagType "TagType" { #[serde(rename = "annotated")] Annotated, #[serde(rename = "lightweight")] Lightweight }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum StepKind "StepKind" {
    Checkout, CreateBranch, RenameBranch, DeleteBranch, Merge, CommitSquash, Rebase,
    CherryPick, Revert, DropCommit, Reset, AddTag, DeleteTag,
    Stash, StashApply, StashPop, StashDrop, StashBranch, Clean, ResetFile,
    Fetch, FetchIntoLocalBranch, Pull, PushBranch, PushTag, DeleteRemoteBranch,
    DeleteTrackingBranch, DeleteRemoteTag, AddRemote, SetUrl, SetPushUrl,
    RenameRemote, DeleteRemote, PruneRemote,
    SetConfig, UnsetConfig, OpenUrl,
}
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum StepStatus "StepStatus" { Succeeded, Failed, Cancelled, Skipped }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ActionStatus "ActionStatus" { Succeeded, Failed, Cancelled, ConfirmationRequired }
}
strict_scalar! { enum SignatureStatus "SignatureStatus" { G, U, X, Y, R, E, B } }

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum Action "Action" {
    CheckoutBranch {
        ref_id: String,
        #[serde(deserialize_with = "required_nullable")]
        pull_afterwards: Option<PullAfterwards>,
    },
    CheckoutRemoteBranch { ref_id: String, branch_name: String },
    CreateBranch { name: String, target_oid: String, checkout: bool, force: bool },
    RenameBranch { ref_id: String, new_name: String },
    DeleteBranch {
        ref_id: String, force: bool,
        #[serde(with = "delete_on_remotes")]
        delete_on_remotes: Vec<String>,
    },
    Merge { target: ActionTarget, no_fast_forward: bool, squash: bool, no_commit: bool },
    Rebase { target: ActionTarget, ignore_date: bool },
    CheckoutCommit { oid: String },
    CherryPick {
        oid: String,
        #[serde(with = "action_parent_index")]
        parent_index: Option<u8>,
        record_origin: bool, no_commit: bool,
    },
    Revert {
        oid: String,
        #[serde(with = "action_parent_index")]
        parent_index: Option<u8>,
    },
    DropCommit { oid: String },
    ResetBranch { oid: String, mode: ResetMode },
    AddTag {
        name: String, target_oid: String, tag_type: TagType,
        #[serde(with = "tag_message")]
        message: String,
        force: bool,
        #[serde(deserialize_with = "required_nullable")]
        push_to_remote: Option<String>,
        skip_remote_check: bool,
    },
    DeleteTag {
        ref_id: String,
        #[serde(deserialize_with = "required_nullable")]
        delete_on_remote: Option<String>,
    },
    StashPush {
        #[serde(with = "stash_message")] message: String,
        include_untracked: bool,
    },
    StashApply { stash_id: String, reinstate_index: bool },
    StashPop { stash_id: String, reinstate_index: bool },
    StashDrop { stash_id: String },
    StashBranch { stash_id: String, branch_name: String },
    ResetUncommitted { mode: UncommittedResetMode },
    CleanUntracked { directories: bool },
    ResetFileToRevision { details_id: String, file_id: String },
    Fetch {
        #[serde(deserialize_with = "required_nullable")]
        remote: Option<String>,
        prune: bool, prune_tags: bool,
    },
    FetchIntoLocalBranch { remote_ref_id: String, local_branch_name: String, force: bool },
    Pull { remote_ref_id: String, no_fast_forward: bool, squash: bool },
    PushBranch {
        ref_id: String,
        #[serde(with = "remote_list")] remotes: Vec<String>,
        set_upstream: bool, mode: PushMode,
    },
    PushTag {
        ref_id: String,
        #[serde(with = "remote_list")] remotes: Vec<String>,
        skip_remote_check: bool,
    },
    DeleteRemoteBranch { remote_ref_id: String },
    AddRemote {
        name: String, url: String,
        #[serde(deserialize_with = "required_nullable")]
        push_url: Option<String>,
        fetch: bool,
    },
    EditRemote {
        name: String, new_name: String,
        #[serde(with = "revision_token")] expected_revision: String,
        url: UrlIntent,
        push_url: UrlIntent,
    },
    DeleteRemote {
        name: String,
        #[serde(with = "revision_token")] expected_revision: String,
    },
    PruneRemote {
        name: String,
        #[serde(with = "revision_token")] expected_revision: String,
    },
    SetUserDetails {
        location: ConfigLocation,
        #[serde(with = "user_identity")] name: String,
        #[serde(with = "user_identity")] email: String,
        delete_local_override: bool,
    },
    UnsetUserDetails { location: ConfigLocation, name: bool, email: bool },
    CreatePullRequest { ref_id: String, push: bool },
}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunActionRequest "RunActionRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub action: Action,
}
}

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum Confirmation "Confirmation" {
    ForceDeleteBranch { branch: String },
    PushTagCommitNotOnRemote {
        tag: String,
        #[serde(with = "confirmation_remotes")] remotes: Vec<String>,
        /// Immutable tag/commit object the continuation must still match.
        object_oid: String,
    },
}
}

validated_object!(ActionStep,ActionStepWire,"ActionStep",{
    pub step:StepKind,
    #[serde(deserialize_with="required_nullable")] pub target:Option<String>,
    pub status:StepStatus,
    #[serde(deserialize_with="required_nullable")] pub message:Option<String>,
});
impl ActionStep {
    fn validate(&self)->Result<(),&'static str> {
        if self.message.as_ref().is_some_and(|m|m.len()>DIAGNOSTIC_BYTES) {return Err("step message too long");}
        Ok(())
    }
}

validated_object!(ActionResult,ActionResultWire,"ActionResult",{
    pub status:ActionStatus,
    #[serde(with="action_steps")] pub steps:Vec<ActionStep>,
    #[serde(deserialize_with="required_nullable")] pub confirmation:Option<Confirmation>,
    #[serde(with="warnings")] pub notices:Vec<Warning>,
    pub refresh:bool,
});
impl ActionResult {
    fn validate(&self)->Result<(),&'static str> {
        if self.confirmation.is_some() != (self.status==ActionStatus::ConfirmationRequired) {return Err("confirmation must match status");}
        Ok(())
    }
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelActionRequest "CancelActionRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub action_request_id: String,
}
}

validated_object!(CancelActionResult,CancelActionResultWire,"CancelActionResult",{pub cancelled:bool});
impl CancelActionResult {
    fn validate(&self)->Result<(),&'static str> {Ok(())}
}

validated_object!(SignatureInfo,SignatureInfoWire,"SignatureInfo",{
    pub status:SignatureStatus, pub signer:String, pub key:String,
});
impl SignatureInfo {
    fn validate(&self)->Result<(),&'static str> {Ok(())}
}

strict_request! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TagDetailsRequest "TagDetailsRequest" {
    #[serde(with = "request_id")] pub request_id: String,
    pub repo_id: String, pub query_id: String, pub ref_id: String,
}
}

validated_object!(TagDetails,TagDetailsWire,"TagDetails",{
    pub name:String, pub tag_oid:String, pub commit_oid:String,
    pub tagger:String, pub tagger_email:String,
    #[serde(with="safe_number")] pub tagger_date:i64,
    #[serde(with="tag_message")] pub message:String,
    pub signed:bool,
    #[serde(deserialize_with="required_nullable")] pub signature:Option<SignatureInfo>,
    #[serde(with="warnings")] pub warnings:Vec<Warning>,
});
impl TagDetails {
    fn validate(&self)->Result<(),&'static str> {Ok(())}
}
