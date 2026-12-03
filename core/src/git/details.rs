use std::{collections::HashSet,ffi::{OsStr,OsString},path::{Path,PathBuf}};
use crate::exec::UserEnv;
use crate::types::{AppError,ErrorCode,ObjectFormat,ObjectKind,ChangeStatus,GitCommitDetails,Comparison,ComparisonFrom,ComparisonTo,SignatureInfo,Warning,validate_oid};
use super::{Runner,GitExec,Repo,Budget};
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct RawSide {pub path:Vec<u8>,pub mode:String,pub oid:String,pub kind:ObjectKind}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct NativeChange {pub status:ChangeStatus,pub from:Option<RawSide>,pub to:Option<RawSide>,pub additions:Option<u64>,pub deletions:Option<u64>,pub similarity:Option<u8>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct DetailData {pub commit:GitCommitDetails,pub comparison:Comparison,pub changes:Vec<NativeChange>,pub warnings:Vec<Warning>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub(crate) struct CommitExtra {pub(crate) committer_email:String,pub(crate) committer_date:i64}
pub fn read_details(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<DetailData,AppError> {
    Ok(read_details_with_extra(r,g,repo,oid,b)?.0)
}
impl DetailData {
    /// Reads one commit's details and its read-only signature status.
    ///
    /// The signature result is deliberately separate: a verifier or
    /// configuration failure must not suppress the commit and changed files.
    /// Verification composes the existing policy and budget, uses the
    /// validated full OID returned by `read_details`. Only fixed verifier
    /// installations outside the checkout and its metadata can be used.
    pub fn read_with_signature(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<(DetailData,Result<(Option<SignatureInfo>,Vec<Warning>),AppError>),AppError> {
        let details=read_details(r,g,repo,oid,b)?;
        let signature=read_signature(r,g,repo,&details.commit.hash,b);
        Ok((details,signature))
    }
}
fn executable(path:&Path)->bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|metadata|metadata.is_file()&&metadata.permissions().mode()&0o111!=0)
}
fn resolve_program(value:&OsStr,names:&[&str],formula:&str,excluded:&[&Path])->Result<PathBuf,AppError> {
    let rejected=||super::process::error(ErrorCode::GitUnavailable,"Signature verifier is not a trusted installation");
    let path=Path::new(value);
    let Some(name)=path.file_name().and_then(|name|names.iter().find(|allowed|name==**allowed)) else {return Err(rejected());};
    let bare=value==*name;
    if !bare&&!path.is_absolute() {return Err(rejected());}
    for (bin,cellar) in [("/opt/homebrew/bin",Some("/opt/homebrew/Cellar")),("/usr/local/bin",Some("/usr/local/Cellar")),("/usr/bin",None)] {
        let entry=Path::new(bin).join(name);
        let Ok(real)=entry.canonicalize() else {continue;};
        if !bare&&path!=entry&&path!=real {continue;}
        let parent=Path::new(bin).canonicalize().map_err(|_|rejected())?;
        // Homebrew's fixed bin entries may resolve into their own formula's keg.
        let keg=cellar.is_some_and(|root| {
            let formula=Path::new(root).join(formula);
            real.parent().is_some_and(|bin|bin.ends_with("bin")&&bin.parent().and_then(Path::parent)==Some(formula.as_path()))
                &&real.file_name()==Some(OsStr::new(name))
        });
        if parent!=Path::new(bin)||(!keg&&real!=entry)||!executable(&real)
            ||excluded.iter().any(|dir|parent.starts_with(dir)||real.starts_with(dir)) {
            if !bare {return Err(rejected());}
            continue;
        }
        return Ok(real);
    }
    if !bare {return Err(rejected());}
    // A missing verifier for one format must not disable another format or
    // fall back to an executable search inside Git. This path is not executable.
    Ok(PathBuf::from("/dev/null"))
}
fn resolve_verifier(mut env:crate::git::signature::VerifyEnv,excluded:&[&Path])->Result<crate::git::signature::VerifyEnv,AppError> {
    use std::os::unix::ffi::{OsStrExt,OsStringExt};
    for argument in &mut env.args {
        let Some((key,names,formula))=[
            (b"gpg.program=".as_slice(),&["gpg","gpg2"][..],"gnupg"),
            (b"gpg.openpgp.program=",&["gpg","gpg2"],"gnupg"),
            (b"gpg.x509.program=",&["gpgsm"],"gnupg"),
            (b"gpg.ssh.program=",&["ssh-keygen"],"openssh"),
        ].into_iter().find(|(key,_,_)|argument.as_bytes().starts_with(key)) else {continue};
        let value=OsStr::from_bytes(&argument.as_bytes()[key.len()..]);
        let resolved=resolve_program(value,names,formula,excluded)?;
        let resolved=resolved.as_os_str();
        let mut bytes=Vec::with_capacity(key.len()+resolved.as_bytes().len());
        bytes.extend_from_slice(key);bytes.extend_from_slice(resolved.as_bytes());
        *argument=OsString::from_vec(bytes);
    }
    env.path="/usr/bin:/bin".into();
    Ok(env)
}
fn read_signature(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<(Option<SignatureInfo>,Vec<Warning>),AppError> {
    let user=UserEnv::from_process(&[]);
    // Repo's three directories are canonical (including external linked metadata).
    let env=resolve_verifier(super::signature::verify_env(r,g,repo,&user,b)?,&[&repo.root,&repo.git_dir,&repo.common_dir])?;
    super::signature::commit_signature(r,g,repo,&env,oid,b)
}
pub(crate) fn read_details_with_extra(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<(DetailData,CommitExtra),AppError> {
    b.remaining()?;validate_oid(oid,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid details commit ID"))?;
    let oid=oid.to_ascii_lowercase();
    super::history::check_objects(r,g,repo,&[(oid.clone(),"commit".into())],b)?;
    let args=["cat-file","commit",&oid].iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
    let output=super::history::run(r,g,repo,&args,&[],METADATA_CAP,10,b)?;
    if output.status!=0||!output.stderr.is_empty() {return Err(super::history::failed(&output));}
    let header=raw_commit(&output.stdout,&oid,repo.format)?;
    let mut expected=vec![(header.tree,"tree".into())];
    if let Some(parent)=header.commit.parents.first() {expected.push((parent.clone(),"commit".into()));}
    super::history::check_objects(r,g,repo,&expected,b)?;
    let comparison=Comparison{from:header.commit.parents.first().map(|p|ComparisonFrom::Commit{oid:p.clone()}).unwrap_or(ComparisonFrom::EmptyTree),to:ComparisonTo::Commit{oid:oid.clone()},parent_index:if header.commit.parents.is_empty(){None}else{Some(0)}};
    let mut warnings=header.warnings;
    let raw=diff_list(r,g,repo,&comparison,true,b,&mut warnings)?;
    let mut changes=parse_raw(&raw,repo.format)?;
    // Validate blob availability from raw identities before the numstat pass,
    // whose output for a partial-clone missing blob is a stderr warning rather
    // than a nonzero exit; a missing local object must remain missingObject.
    let blobs=changes.iter().flat_map(|c|[&c.from,&c.to]).flatten().filter(|s|s.kind==ObjectKind::Blob).map(|s|(s.oid.clone(),"blob".into())).collect::<Vec<_>>();
    super::history::check_objects(r,g,repo,&blobs,b)?;
    let stats=diff_list(r,g,repo,&comparison,false,b,&mut warnings)?;
    pair_numstat(&stats,&mut changes)?;
    Ok((DetailData{commit:header.commit,comparison,changes,warnings},header.extra))
}
pub(crate) fn read_mailmap_identity(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<[String;4],AppError> {
    b.remaining()?;
    validate_oid(oid,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid details commit ID"))?;
    let oid=oid.to_ascii_lowercase();
    super::history::check_objects(r,g,repo,&[(oid.clone(),"commit".into())],b)?;
    let args=["log","-1","--no-walk","--use-mailmap","--no-show-signature","--format=%aN%x00%aE%x00%cN%x00%cE",&oid,"--"].iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
    let output=super::history::run(r,g,repo,&args,&[],METADATA_CAP,10,b)?;
    if output.status!=0||!output.stderr.is_empty() {return Err(super::history::failed(&output));}
    let body=output.stdout.strip_suffix(b"\n").ok_or_else(||malformed("Mailmap identity is missing its terminator"))?;
    let fields=body.split(|b|*b==0).collect::<Vec<_>>();
    if fields.len()!=4||fields.iter().any(|f|f.contains(&b'\n')) {return Err(malformed("Invalid mailmap identity framing"));}
    let mut identity=[String::new(),String::new(),String::new(),String::new()];
    for (out,field) in identity.iter_mut().zip(fields) {*out=std::str::from_utf8(field).map_err(|_|malformed("Invalid mailmap identity encoding"))?.to_owned();}
    Ok(identity)
}
pub(super) struct RawCommitHeader {pub(super) tree:String,pub(super) commit:GitCommitDetails,pub(super) extra:CommitExtra,pub(super) warnings:Vec<Warning>}
pub(super) fn raw_commit(bytes:&[u8],oid:&str,format:ObjectFormat)->Result<RawCommitHeader,AppError> {
    if bytes.len()>METADATA_CAP {return Err(super::process::error(ErrorCode::OutputLimit,"Commit metadata exceeded byte limit"));}
    let n=bytes.windows(2).position(|w|w==b"\n\n").ok_or_else(||malformed("Commit has no header/body boundary"))?;
    let mut tree=None;let mut parents=Vec::new();let mut author=None;let mut committer=None;let mut last_key=Vec::new();
    for (i,line) in bytes[..n].split(|b|*b==b'\n').enumerate() {
        if line.contains(&0) {return Err(malformed("NUL in commit header"));}
        if line.starts_with(b" ") {
            if last_key.is_empty()||[b"tree".as_slice(),b"parent",b"author",b"committer"].contains(&last_key.as_slice()) {return Err(malformed("Invalid commit header continuation"));}
            continue;
        }
        let split=line.iter().position(|b|*b==b' ').ok_or_else(||malformed("Invalid commit header field"))?;
        let key=&line[..split];let value=&line[split+1..];
        if key.is_empty()||!key.iter().all(|b|b.is_ascii_alphanumeric()||*b==b'-')||value.is_empty() {return Err(malformed("Invalid commit header key/value"));}
        if i==0&&key!=b"tree" {return Err(malformed("Commit first header is not tree"));}
        match key {
            b"tree"=>{if tree.is_some() {return Err(malformed("Duplicate tree header"));}tree=Some(full_oid(value,format)?);},
            b"parent"=>{if author.is_some()||committer.is_some() {return Err(malformed("Parent after identity header"));}parents.push(full_oid(value,format)?);},
            b"author"=>{if author.is_some()||committer.is_some() {return Err(malformed("Duplicate or misplaced author"));}author=Some(identity(value)?);},
            b"committer"=>{if author.is_none()||committer.is_some() {return Err(malformed("Duplicate or misplaced committer"));}committer=Some(identity(value)?);},
            _=>{},
        }
        last_key=key.to_vec();
    }
    let (a,email,date)=author.ok_or_else(||malformed("Missing author"))?;
    let (c,c_email,c_date)=committer.ok_or_else(||malformed("Missing committer"))?;
    let mut warnings=Vec::new();let mut replaced=false;
    fn metadata(bytes:&[u8],replaced:&mut bool)->String {
        match std::str::from_utf8(bytes) {Ok(s)=>s.into(),Err(_)=>{*replaced=true;String::from_utf8_lossy(bytes).into_owned()}}
    }
    let author=metadata(a,&mut replaced);let email=metadata(email,&mut replaced);let committer=metadata(c,&mut replaced);let committer_email=metadata(c_email,&mut replaced);let body=metadata(&bytes[n+2..],&mut replaced);
    if replaced {warnings.push(Warning{code:"metadataEncoding".into(),message:"Commit metadata contains non-UTF-8 bytes; replacement characters are shown".into()});}
    Ok(RawCommitHeader{tree:tree.ok_or_else(||malformed("Missing tree"))?,commit:GitCommitDetails{hash:oid.into(),parents,author,email,committer,body,date},extra:CommitExtra{committer_email,committer_date:c_date},warnings})
}
fn identity(value:&[u8])->Result<(&[u8],&[u8],i64),AppError> {
    let end=value.iter().rposition(|b|*b==b'>').ok_or_else(||malformed("Identity has no email end"))?;
    let start=value[..end].iter().rposition(|b|*b==b'<').ok_or_else(||malformed("Identity has no email start"))?;
    if start==0||value[start-1]!=b' '||value.get(end+1)!=Some(&b' ') {return Err(malformed("Invalid identity delimiters"));}
    let time=value[end+2..].split(|b|*b==b' ').collect::<Vec<_>>();
    if time.len()!=2 {return Err(malformed("Invalid timestamp/timezone framing"));}
    let ts=std::str::from_utf8(time[0]).ok().filter(|s|!s.is_empty()&&!s.strip_prefix('-').unwrap_or(s).is_empty()&&s.strip_prefix('-').unwrap_or(s).bytes().all(|b|b.is_ascii_digit())).and_then(|s|s.parse::<i64>().ok()).filter(|v|v.unsigned_abs()<=8_640_000_000_000).ok_or_else(||malformed("Invalid commit timestamp"))?;
    let zone=time[1];
    if zone.len()!=5||!matches!(zone[0],b'+'|b'-')||!zone[1..].iter().all(u8::is_ascii_digit)||&zone[1..3]>b"23".as_slice()||&zone[3..]>b"59".as_slice() {return Err(malformed("Invalid commit timezone"));}
    Ok((&value[..start-1],&value[start+1..end],ts))
}
pub(super) fn diff_args(comparison:&Comparison,raw:bool)->Vec<std::ffi::OsString> {
    let ComparisonTo::Commit{oid}= &comparison.to;
    let mut values=vec![format!("--attr-source={oid}"),"diff-tree".into(),"--no-commit-id".into(),"-r".into(),"--no-ext-diff".into(),"--no-textconv".into(),"--find-renames=50%".into(),"-l200".into(),"--no-color".into(),"--no-relative".into(),"--ignore-submodules=none".into(),"--submodule=short".into()];
    values.push(if raw {"--raw"}else{"--numstat"}.into());values.push("-z".into());
    if raw {values.push("--no-abbrev".into());}
    match &comparison.from {ComparisonFrom::EmptyTree=>values.push("--root".into()),ComparisonFrom::Commit{oid}=>values.push(oid.clone())};
    values.push(oid.clone());values.push("--".into());values.into_iter().map(std::ffi::OsString::from).collect()
}
fn diff_list(r:&Runner,g:&GitExec,repo:&Repo,comparison:&Comparison,raw:bool,b:&Budget,warnings:&mut Vec<Warning>)->Result<Vec<u8>,AppError> {
    let output=super::history::run(r,g,repo,&diff_args(comparison,raw),&[],LIST_CAP,10,b)?;
    accept_diff_output(&output,warnings)?;
    Ok(output.stdout)
}
pub(super) fn accept_diff_output(output:&super::process::ProcessOutput,warnings:&mut Vec<Warning>)->Result<(),AppError> {
    if output.status!=0 {return Err(super::history::failed(output));}
    if !output.stderr.is_empty() {
        let text=std::str::from_utf8(&output.stderr).map_err(|_|malformed("Invalid diff diagnostic encoding"))?;
        if text.lines().all(|l|l.starts_with("warning: exhaustive rename detection was skipped")||l.starts_with("warning: inexact rename detection was skipped")||l.starts_with("warning: you may want to set your diff.renameLimit")) {
            if !warnings.iter().any(|w|w.code=="renameLimit") {warnings.push(Warning{code:"renameLimit".into(),message:"Rename detection was limited (50% similarity, exhaustive limit 200)".into()});}
        }else {return Err(super::history::failed(output));}
    }
    Ok(())
}
const CHANGES_LIMIT:usize=10000;
const LIST_CAP:usize=8*1024*1024;
const METADATA_CAP:usize=1024*1024;
fn malformed(message:&str)->AppError {super::process::error(ErrorCode::ParseError,message)}
fn nul<'a>(rest:&mut &'a [u8])->Result<&'a [u8],AppError> {
    let n=rest.iter().position(|b|*b==0).ok_or_else(||malformed("Missing NUL framing"))?;
    let field=&rest[..n];*rest=&rest[n+1..];Ok(field)
}
fn full_oid(bytes:&[u8],format:ObjectFormat)->Result<String,AppError> {
    let s=std::str::from_utf8(bytes).map_err(|_|malformed("Non-ASCII object ID"))?;
    validate_oid(s,format).map_err(|_|malformed("Invalid complete object ID"))?;Ok(s.to_ascii_lowercase())
}
fn side(path:&[u8],mode:&[u8],id:&[u8],format:ObjectFormat)->Result<Option<RawSide>,AppError> {
    super::validate_tree_path(path)?;
    let oid=full_oid(id,format)?;
    if mode.len()!=6||!mode.iter().all(|b|(b'0'..=b'7').contains(b)) {return Err(malformed("Invalid six-octal mode"));}
    let zero=oid.bytes().all(|b|b==b'0');
    if mode==b"000000" {return if zero {Ok(None)}else{Err(malformed("Absent mode has nonzero object"))};}
    if zero {return Err(malformed("Present mode has zero object"));}
    let kind=if mode==b"160000" {ObjectKind::Gitlink}else if mode==b"120000"||mode.starts_with(b"100") {ObjectKind::Blob}else {return Err(malformed("Unsupported tree entry mode"));};
    Ok(Some(RawSide{path:path.to_vec(),mode:std::str::from_utf8(mode).unwrap().into(),oid,kind}))
}
type Pair=(Option<Vec<u8>>,Option<Vec<u8>>);
fn pair(change:&NativeChange)->Pair {(change.from.as_ref().map(|s|s.path.clone()),change.to.as_ref().map(|s|s.path.clone()))}
pub fn parse_raw(bytes:&[u8],format:ObjectFormat)->Result<Vec<NativeChange>,AppError> {parse_raw_limit(bytes,format,CHANGES_LIMIT)}
pub(super) fn pair_numstat(bytes:&[u8],changes:&mut [NativeChange])->Result<(),AppError> {
    if bytes.len()>LIST_CAP {return Err(super::process::error(ErrorCode::OutputLimit,"Numstat list exceeded byte limit"));}
    let mut identities=std::collections::HashMap::new();
    for (i,c) in changes.iter().enumerate() {
        let key=if c.status==ChangeStatus::R {pair(c)}else {
            let path=c.to.as_ref().or(c.from.as_ref()).ok_or_else(||malformed("Change has no sides"))?.path.clone();
            // Ordinary numstat paths have no old/new distinction; bind to the raw status first.
            (Some(path.clone()),Some(path))
        };
        if identities.insert(key,i).is_some() {return Err(malformed("Ambiguous raw/numstat identities"));}
    }
    let mut rest=bytes;let mut matched=HashSet::new();let mut stats=Vec::new();
    while !rest.is_empty() {
        let record=nul(&mut rest)?;
        let mut fields=record.splitn(3,|b|*b==b'\t');
        let a=fields.next().unwrap();let d=fields.next().ok_or_else(||malformed("Missing numstat deletion count"))?;
        let path=fields.next().ok_or_else(||malformed("Missing numstat path"))?;
        let key=if path.is_empty() {
            let old=nul(&mut rest)?;let new=nul(&mut rest)?;super::validate_tree_path(old)?;super::validate_tree_path(new)?;
            (Some(old.to_vec()),Some(new.to_vec()))
        }else {super::validate_tree_path(path)?;(Some(path.to_vec()),Some(path.to_vec()))};
        let i=*identities.get(&key).ok_or_else(||malformed("Numstat raw-side pair mismatch"))?;
        if path.is_empty()!=(changes[i].status==ChangeStatus::R)||!matched.insert(i) {return Err(malformed("Duplicate or mismatched numstat framing"));}
        let counts=if a==b"-"&&d==b"-" {(None,None)}else{(Some(count(a)?),Some(count(d)?))};
        stats.push((i,counts));
    }
    if matched.len()!=changes.len() {return Err(malformed("Missing numstat raw-side pair"));}
    // Validate the entire response before updating any record.
    for (i,(a,d)) in stats {changes[i].additions=a;changes[i].deletions=d;}Ok(())
}
pub(super) fn count(bytes:&[u8])->Result<u64,AppError> {
    if bytes.is_empty()||!bytes.iter().all(u8::is_ascii_digit) {return Err(malformed("Invalid numstat count"));}
    std::str::from_utf8(bytes).unwrap().parse::<u64>().ok().filter(|n|*n<=9_007_199_254_740_991).ok_or_else(||malformed("Numstat count overflow"))
}
fn parse_raw_limit(bytes:&[u8],format:ObjectFormat,limit:usize)->Result<Vec<NativeChange>,AppError> {
    if bytes.len()>LIST_CAP {return Err(super::process::error(ErrorCode::OutputLimit,"Raw list exceeded byte limit"));}
    let mut rest=bytes;let mut changes=Vec::new();let mut seen=HashSet::new();
    while !rest.is_empty() {
        if changes.len()>=limit {return Err(super::process::error(ErrorCode::OutputLimit,"Change list exceeded item limit"));}
        let header=nul(&mut rest)?.strip_prefix(b":").ok_or_else(||malformed("Invalid raw prefix"))?;
        let h=header.split(|b|*b==b' ').collect::<Vec<_>>();
        if h.len()!=5||h.iter().any(|v|v.is_empty()||!v.is_ascii()) {return Err(malformed("Invalid raw header"));}
        let (status,similarity)=match h[4] {
            b"A"=>(ChangeStatus::A,None),b"M"=>(ChangeStatus::M,None),b"D"=>(ChangeStatus::D,None),b"T"=>(ChangeStatus::T,None),
            s if s.starts_with(b"R")=>{
                let score=&s[1..];if score.is_empty()||!score.iter().all(u8::is_ascii_digit) {return Err(malformed("Invalid rename score"));}
                let score=std::str::from_utf8(score).unwrap().parse::<u8>().ok().filter(|s|*s<=100).ok_or_else(||malformed("Rename score out of range"))?;
                (ChangeStatus::R,Some(score))
            },_=>return Err(malformed("Unknown raw status or score")),
        };
        let old=nul(&mut rest)?;let new=if status==ChangeStatus::R {nul(&mut rest)?}else{old};
        let from=side(old,h[0],h[2],format)?;let to=side(new,h[1],h[3],format)?;
        let valid=match status {ChangeStatus::A=>from.is_none()&&to.is_some(),ChangeStatus::D=>from.is_some()&&to.is_none(),ChangeStatus::M|ChangeStatus::T|ChangeStatus::R=>from.is_some()&&to.is_some()};
        if !valid {return Err(malformed("Raw status/null sides disagree"));}
        if let (Some(a),Some(b))=(&from,&to) {
            if status==ChangeStatus::R&&a.path==b.path {return Err(malformed("Rename repeats the same path"));}
            if (status==ChangeStatus::T)==(a.mode[..3]==b.mode[..3])&&status!=ChangeStatus::R {return Err(malformed("Raw type-change status disagrees with modes"));}
        }
        let change=NativeChange{status,from,to,similarity,additions:None,deletions:None};
        if !seen.insert(pair(&change)) {return Err(malformed("Duplicate raw change"));}changes.push(change);
    }
    Ok(changes)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn raw(status:&str,old:&str,new:&str,paths:&[u8])->Vec<u8> {
        let mut bytes=format!(":{old} {new} {} {} {status}\0",if old=="000000" {"0".repeat(40)}else{"a".repeat(40)},if new=="000000" {"0".repeat(40)}else{"b".repeat(40)}).into_bytes();bytes.extend_from_slice(paths);bytes
    }
    #[test]
    fn numstat_pairs_both_raw_sides_without_display_or_tab_splitting() {
        let bytes=raw("R100","100644","100644",b"old\t\xff\0new\n\\\0");let mut changes=parse_raw(&bytes,ObjectFormat::Sha1).unwrap();
        pair_numstat(b"0\t0\t\0old\t\xff\0new\n\\\0",&mut changes).unwrap();assert_eq!(changes[0].additions,Some(0));
        for wrong in [b"0\t0\tnew\n\\\0".as_slice(),b"0\t0\t\0WRONG\0new\n\\\0",b"0\t0\t\0old\t\xff\0new\n\\",b"-\t0\t\0old\t\xff\0new\n\\\0",b"9007199254740992\t0\t\0old\t\xff\0new\n\\\0",b""] {
            assert_eq!(pair_numstat(wrong,&mut changes).unwrap_err().code,ErrorCode::ParseError);
        }
    }
    #[test]
    fn numstat_delete_null_side_binary_duplicates_and_missing_reject_whole_item() {
        let mut bytes=raw("D","100644","000000",b"deleted\tpath\0");bytes.extend(raw("A","000000","100644",b"binary\0"));
        let mut changes=parse_raw(&bytes,ObjectFormat::Sha1).unwrap();pair_numstat(b"0\t2\tdeleted\tpath\0-\t-\tbinary\0",&mut changes).unwrap();assert_eq!(changes[0].deletions,Some(2));assert_eq!(changes[1].additions,None);
        let before=changes.clone();
        for bad in [b"0\t2\tdeleted\tpath\0".as_slice(),b"0\t2\tdeleted\tpath\0-\t-\tunknown\0",b"0\t2\tdeleted\tpath\0-\t-\tbinary\0-\t-\tbinary\0"] {assert!(pair_numstat(bad,&mut changes).is_err());assert_eq!(before,changes);}
    }
    #[test]
    fn raw_cap_is_internal_and_rejects_instead_of_truncating() {
        let mut bytes=raw("A","000000","100644",b"one\0");bytes.extend(raw("A","000000","100644",b"two\0"));
        assert_eq!(parse_raw_limit(&bytes,ObjectFormat::Sha1,1).unwrap_err().code,ErrorCode::OutputLimit);
    }
    #[test]
    fn raw_commit_headers_timestamps_and_continuations_are_strict() {
        let id="a".repeat(40);let valid=format!("tree {id}\nauthor A <a> 1 +0000\ncommitter C <c> 2 -0700\ngpgsig ignored\n continued\n\nbody\n\nparent {id}\n");
        assert_eq!(raw_commit(valid.as_bytes(),&id,ObjectFormat::Sha1).unwrap().commit.body,format!("body\n\nparent {id}\n"));
        for bad in [valid.replace("tree ",&"tree X"),valid.replace("author A","bad\nauthor A"),valid.replace("committer C <c> 2 -0700","committer C <c> nope -0700"),valid.replace("+0000","+2460"),valid.replace("gpgsig ignored"," continuation"),valid.replace("author A <a> 1 +0000","author A <a> 1 +0000\n extra"),valid.replace("\n\nbody","\nbody"),valid.replace("committer C <c> 2 -0700\n","")] {
            assert_eq!(raw_commit(bad.as_bytes(),&id,ObjectFormat::Sha1).err().unwrap().code,ErrorCode::ParseError,"{bad:?}");
        }
    }
    #[test]
    fn query_args_have_target_attribute_baseline_and_no_combined_diff() {
        let oid="a".repeat(40);let c=Comparison{from:ComparisonFrom::EmptyTree,to:ComparisonTo::Commit{oid:oid.clone()},parent_index:None};let args=diff_args(&c,true);
        assert_eq!(args[0],std::ffi::OsString::from(format!("--attr-source={oid}")));assert_eq!(args[1],"diff-tree");
        for required in ["--root","--raw","-z","--no-abbrev","--no-ext-diff","--no-textconv","--find-renames=50%","-l200"] {assert!(args.iter().any(|a|a==required));}
        for forbidden in ["-m","--cc","--remerge-diff","--textconv","--ext-diff"] {assert!(!args.iter().any(|a|a==forbidden));}
    }
    #[test]
    fn list_byte_caps_are_enforced_even_for_direct_parsers() {
        let over=vec![b'x';LIST_CAP+1];assert_eq!(parse_raw(&over,ObjectFormat::Sha1).unwrap_err().code,ErrorCode::OutputLimit);assert_eq!(pair_numstat(&over,&mut []).unwrap_err().code,ErrorCode::OutputLimit);
    }
    #[test]
    fn signature_verifier_does_not_accept_an_executable_from_a_fixture_directory() {
        let fixture=crate::git::test_common::TestRepo::empty();
        let path=fixture.root.join("ssh-keygen");
        std::os::unix::fs::symlink("/usr/bin/ssh-keygen",&path).unwrap();
        let resolve=|value:&OsStr|super::resolve_program(value,&["ssh-keygen"],"openssh",&[]);
        assert!(resolve(path.as_os_str()).is_err());
        assert!(!resolve(OsStr::new("ssh-keygen")).unwrap().starts_with(&fixture.root));
    }
    #[test]
    fn signature_verifier_resolution_keeps_only_trusted_absolute_programs() {
        let env=|program:&str|crate::git::signature::VerifyEnv{args:vec!["-c".into(),format!("gpg.ssh.program={program}").into()],path:"/ignored/user/path".into()};
        let resolved=super::resolve_verifier(env("/usr/bin/ssh-keygen"),&[]).unwrap();
        assert_eq!(resolved.args[1],"gpg.ssh.program=/usr/bin/ssh-keygen");
        assert_eq!(resolved.path,"/usr/bin:/bin");
        for program in ["bin/ssh-keygen","/definitely/missing/ssh-keygen","true"] {
            assert_eq!(super::resolve_verifier(env(program),&[]).unwrap_err().code,ErrorCode::GitUnavailable,"{program}");
        }
        // An installation path is still forbidden if it lies in any repo domain.
        let excluded=[Path::new("/not-the-worktree"),Path::new("/not-the-git-dir"),Path::new("/usr/bin")];
        assert!(super::resolve_verifier(env("/usr/bin/ssh-keygen"),&excluded).is_err());
    }
}
