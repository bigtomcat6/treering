use std::{collections::{HashMap,HashSet},ffi::OsString,time::Duration};
use std::os::unix::ffi::OsStringExt;
use crate::types::{AppError,ErrorCode,RefType,HeadState,HeadKind,Warning,GitCommitNode,ObjectFormat,validate_oid};
use super::{Runner,GitExec,Repo,Budget};
use super::process::{error,ProcessPolicy,ProcessOutput,GIT_ARGS};
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct NativeRef {pub raw_name:Vec<u8>,pub name:String,pub kind:RefType,pub object_oid:String,pub commit_oid:Option<String>,pub symbolic_target:Option<Vec<u8>>,pub annotated:bool}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct RefSnapshot {pub head:HeadState,pub refs:Vec<NativeRef>,pub shallow:bool,pub warnings:Vec<Warning>}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct HistoryPage {pub commits:Vec<GitCommitNode>,pub requested_count:usize,pub more:bool}
const REFS_LIMIT:usize=5000;
const REFS_CAP:usize=2*1024*1024;
const HISTORY_CAP:usize=8*1024*1024;
const OBJECT_CAP:usize=1024*1024;
const REF_FORMAT:&str="--format=%(refname)%00%(objectname)%00%(objecttype)%00%(*objectname)%00%(*objecttype)%00%(symref)%00";
fn malformed(message:&str)->AppError {error(ErrorCode::ParseError,message)}
fn oid(bytes:&[u8],format:ObjectFormat)->Result<String,AppError> {
    let s=std::str::from_utf8(bytes).map_err(|_|malformed("Non-ASCII object ID"))?;
    validate_oid(s,format).map_err(|_|malformed("Invalid full object ID"))?;
    Ok(s.to_ascii_lowercase())
}
fn kind(bytes:&[u8])->Result<&str,AppError> {
    match bytes {b"commit"=>Ok("commit"),b"tag"=>Ok("tag"),b"tree"=>Ok("tree"),b"blob"=>Ok("blob"),_=>Err(malformed("Invalid Git object type"))}
}
fn decimal(bytes:&[u8])->Result<usize,AppError> {
    if bytes.is_empty()||!bytes.iter().all(u8::is_ascii_digit) {return Err(malformed("Invalid object size"));}
    std::str::from_utf8(bytes).unwrap().parse().map_err(|_|malformed("Object size overflow"))
}
fn terminated(bytes:&[u8])->Result<&[u8],AppError> {
    bytes.strip_suffix(b"\n").filter(|s|!s.is_empty()&&!s.contains(&b'\n')&&!s.contains(&0)).ok_or_else(||malformed("Invalid line framing"))
}
// This executor is private; callers construct only the fixed queries below.
pub(crate) fn run(r:&Runner,g:&GitExec,repo:&Repo,args:&[OsString],input:&[u8],cap:usize,seconds:u64,b:&Budget)->Result<ProcessOutput,AppError> {
    let args=GIT_ARGS.iter().map(OsString::from).chain(args.iter().cloned()).collect::<Vec<_>>();
    r.run(&g.path,&repo.root,&args,input,ProcessPolicy{timeout:Duration::from_secs(seconds),stdout_cap:cap,stderr_cap:64*1024},b)
}
#[allow(dead_code)] // Consumed by SP4 Task 6 signature verification.
pub(super) fn run_verify(r:&Runner,g:&GitExec,repo:&Repo,env:&super::signature::VerifyEnv,args:&[OsString],cap:usize,b:&Budget)->Result<ProcessOutput,AppError> {
    let args=GIT_ARGS.iter().map(OsString::from).chain(env.args.iter().cloned()).chain(args.iter().cloned()).collect::<Vec<_>>();
    r.run_with_path(&g.path,&repo.root,&args,&[],ProcessPolicy{timeout:Duration::from_secs(15),stdout_cap:cap,stderr_cap:64*1024},b,&env.path)
}
fn args(values:&[&str])->Vec<OsString> {values.iter().map(OsString::from).collect()}
pub(crate) fn failed(o:&ProcessOutput)->AppError {
    let s=String::from_utf8_lossy(&o.stderr);
    let code=if s.contains("Permission denied")||s.contains("dubious ownership") {ErrorCode::PermissionDenied}
        else if s.contains("missing object")||s.contains("bad object")||s.contains("could not get object info")||s.contains("unable to read")||s.contains("corrupt")||s.contains("not a valid object") {ErrorCode::MissingObject}
        else {ErrorCode::GitFailed};
    error(code,&format!("Git query failed ({}): {s}",o.status))
}
fn query(r:&Runner,g:&GitExec,repo:&Repo,values:&[&str],input:&[u8],cap:usize,seconds:u64,b:&Budget)->Result<Vec<u8>,AppError> {
    let o=run(r,g,repo,&args(values),input,cap,seconds,b)?;
    if o.status!=0 {return Err(failed(&o));} Ok(o.stdout)
}
#[derive(Debug,PartialEq,Eq)]
struct Captured {refs:Vec<u8>,head:HeadState,symbolic:Option<Vec<u8>>,shallow:bool}
fn capture(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<Captured,AppError> {
    let o=run(r,g,repo,&args(&["for-each-ref","--count=5001",REF_FORMAT,"refs/heads","refs/tags","refs/remotes"]),&[],REFS_CAP,5,b)?;
    // Git can report a broken ref and omit it while exiting zero. Never publish that as empty.
    if o.status!=0||!o.stderr.is_empty() {return Err(failed(&o));}
    let symbolic=run(r,g,repo,&args(&["symbolic-ref","-q","HEAD"]),&[],REFS_CAP,5,b)?;
    let symbolic=match symbolic.status {
        0=>{let raw=terminated(&symbolic.stdout)?.to_vec();if !raw.starts_with(b"refs/heads/")||raw.len()==11 {return Err(malformed("HEAD is not a branch"));}Some(raw)},
        1 if symbolic.stdout.is_empty()&&symbolic.stderr.is_empty()=>None,
        _=>return Err(failed(&symbolic)),
    };
    let verified=run(r,g,repo,&args(&["rev-parse","--verify","HEAD"]),&[],1024,5,b)?;
    let head=if verified.status==0 {
        HeadState{kind:if symbolic.is_some(){HeadKind::Attached}else{HeadKind::Detached},oid:Some(oid(terminated(&verified.stdout)?,repo.format)?),branch_name:symbolic.as_ref().map(|raw|super::display_bytes(&raw[11..]).0)}
    } else if let Some(raw)=&symbolic {
        // An absent symbolic branch, not an arbitrary rev-parse failure, establishes unborn.
        let mut a=args(&["show-ref","--verify","--quiet"]);a.push(OsString::from_vec(raw.clone()));
        let absent=run(r,g,repo,&a,&[],1024,5,b)?;
        if absent.status!=1||!absent.stdout.is_empty()||!absent.stderr.is_empty()||verified.status!=128||verified.stderr!=b"fatal: Needed a single revision\n" {return Err(failed(&verified));}
        HeadState{kind:HeadKind::Unborn,oid:None,branch_name:Some(super::display_bytes(&raw[11..]).0)}
    } else {return Err(failed(&verified));};
    let shallow=query(r,g,repo,&["rev-parse","--is-shallow-repository"],&[],1024,5,b)?;
    let shallow=match shallow.as_slice(){b"true\n"=>true,b"false\n"=>false,_=>return Err(malformed("Invalid shallow flag"))};
    Ok(Captured{refs:o.stdout,head,symbolic,shallow})
}
#[derive(Debug)]
struct RefRecord {raw:Vec<u8>,kind:RefType,object:String,object_type:String,peeled:Option<(String,String)>,symbolic:Option<Vec<u8>>}
fn parse_refs(bytes:&[u8],format:ObjectFormat,limit:usize)->Result<Vec<RefRecord>,AppError> {
    let mut rest=bytes;let mut out=Vec::new();let mut names=HashSet::new();
    while !rest.is_empty() {
        if out.len()>=limit {return Err(error(ErrorCode::OutputLimit,"Ref directory exceeded limit"));}
        let mut fields=Vec::new();
        for _ in 0..6 {
            let n=rest.iter().position(|b|*b==0).ok_or_else(||malformed("Missing ref NUL"))?;
            fields.push(&rest[..n]);rest=&rest[n+1..];
        }
        rest=rest.strip_prefix(b"\n").ok_or_else(||malformed("Missing ref record LF"))?;
        if fields.iter().any(|v|v.contains(&b'\n')) {return Err(malformed("LF inside ref record"));}
        let raw=fields[0].to_vec();
        let kind=if raw.starts_with(b"refs/heads/"){RefType::Head}else if raw.starts_with(b"refs/tags/"){RefType::Tag}else if raw.starts_with(b"refs/remotes/"){RefType::Remote}else{return Err(malformed("Unexpected ref namespace"));};
        let prefix=match kind {RefType::Head=>11,RefType::Tag=>10,RefType::Remote=>13};
        if raw.len()==prefix||!names.insert(raw.clone()) {return Err(malformed("Empty or repeated ref name"));}
        let object=oid(fields[1],format)?;let object_type=kind_type(fields[2])?;
        let peeled=match (fields[3].is_empty(),fields[4].is_empty()) {
            (true,true)=>None,(false,false)=>Some((oid(fields[3],format)?,kind_type(fields[4])?)),_=>return Err(malformed("Incomplete peeled ref")),
        };
        if object_type!="tag"&&peeled.is_some() {return Err(malformed("Non-tag has a peel"));}
        let symbolic=if fields[5].is_empty(){None}else{Some(fields[5].to_vec())};
        out.push(RefRecord{raw,kind,object,object_type,peeled,symbolic});
    }
    Ok(out)
}
fn kind_type(bytes:&[u8])->Result<String,AppError>{Ok(kind(bytes)?.to_owned())}
fn stdin_oids(ids:&[String])->Vec<u8> {ids.iter().flat_map(|s|s.bytes().chain(std::iter::once(b'\n'))).collect()}
// All expected identities are validated before stdin construction, including advertised peels.
pub(super) fn check_objects(r:&Runner,g:&GitExec,repo:&Repo,expected:&[(String,String)],b:&Budget)->Result<(),AppError> {
    let mut unique=Vec::new();let mut types=HashMap::new();
    for (id,t) in expected {
        validate_oid(id,repo.format).map_err(|_|error(ErrorCode::InvalidOid,"Invalid object ID"))?;
        if let Some(old)=types.insert(id.clone(),t.clone()) {if old!=*t{return Err(malformed("Conflicting object types"));}}else{unique.push(id.clone());}
    }
    if unique.is_empty(){b.remaining()?;return Ok(());}
    let bytes=query(r,g,repo,&["cat-file","--batch-check"],&stdin_oids(&unique),REFS_CAP,5,b)?;
    let lines=bytes.strip_suffix(b"\n").ok_or_else(||malformed("Missing batch-check LF"))?.split(|v|*v==b'\n').collect::<Vec<_>>();
    if lines.len()!=unique.len(){return Err(malformed("Batch-check count mismatch"));}
    for (line,id) in lines.iter().zip(&unique) {
        let f=line.split(|v|*v==b' ').collect::<Vec<_>>();
        if f.len()==2&&f[0]==id.as_bytes()&&f[1]==b"missing" {return Err(error(ErrorCode::MissingObject,"Snapshot object is missing"));}
        if f.len()!=3||oid(f[0],repo.format)?!=*id {return Err(malformed("Invalid batch-check identity/framing"));}
        let actual=kind(f[1])?;decimal(f[2])?;
        if actual!=types[id] {return Err(error(ErrorCode::InvalidOid,"Object is not the expected type"));}
    }
    Ok(())
}
fn batch_tag(bytes:&[u8],id:&str,format:ObjectFormat,cap:usize)->Result<(String,String),AppError> {
    let n=bytes.iter().position(|v|*v==b'\n').ok_or_else(||malformed("Missing batch header LF"))?;
    let h=bytes[..n].split(|v|*v==b' ').collect::<Vec<_>>();
    if h.len()==2&&h[0]==id.as_bytes()&&h[1]==b"missing" {
        if bytes.len()!=n+1{return Err(malformed("Trailing missing-object batch data"));}
        return Err(error(ErrorCode::MissingObject,"Tag object is missing"));
    }
    if h.len()!=3||oid(h[0],format)?!=id||h[1]!=b"tag" {return Err(malformed("Invalid tag batch header"));}
    let size=decimal(h[2])?;
    if size>cap {return Err(error(ErrorCode::OutputLimit,"Tag object exceeded limit"));}
    if bytes.len()!=n+1+size+1||bytes.last()!=Some(&b'\n') {return Err(malformed("Invalid tag batch body size/framing"));}
    let mut lines=bytes[n+1..n+1+size].split(|v|*v==b'\n');
    let target=lines.next().and_then(|s|s.strip_prefix(b"object ")).ok_or_else(||malformed("Tag has no target"))?;
    let t=lines.next().and_then(|s|s.strip_prefix(b"type ")).ok_or_else(||malformed("Tag has no target type"))?;
    Ok((oid(target,format)?,kind(t)?.to_owned()))
}
fn peel(r:&Runner,g:&GitExec,repo:&Repo,start:&str,b:&Budget,cache:&mut HashMap<String,Option<String>>)->Result<Option<String>,AppError> {
    let mut current=start.to_owned();let mut seen=HashSet::new();let mut chain=Vec::new();
    let result=loop {
        b.remaining()?;
        if !seen.insert(current.clone()){return Err(malformed("Nested tag object loop"));}
        if let Some(cached)=cache.get(&current){break cached.clone();}
        chain.push(current.clone());
        let bytes=query(r,g,repo,&["cat-file","--batch"],&stdin_oids(&[current.clone()]),OBJECT_CAP+256,5,b)?;
        let (target,t)=batch_tag(&bytes,&current,repo.format,OBJECT_CAP)?;
        check_objects(r,g,repo,&[(target.clone(),t.clone())],b)?;
        match t.as_str(){"tag"=>current=target,"commit"=>break Some(target),_=>break None}
    };
    for id in chain {cache.insert(id,result.clone());} Ok(result)
}
fn consistent(before:&Captured,after:&Captured)->Result<(),AppError> {
    if before!=after {return Err(error(ErrorCode::RepositoryChanged,"Refs or HEAD changed during snapshot; retry"));} Ok(())
}
pub fn read_refs(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<RefSnapshot,AppError> {
    let before=capture(r,g,repo,b)?;
    let records=parse_refs(&before.refs,repo.format,REFS_LIMIT)?;
    let mut expected=Vec::new();
    for record in &records {
        expected.push((record.object.clone(),record.object_type.clone()));
        if let Some(p)=&record.peeled {expected.push(p.clone());}
    }
    if let Some(id)=&before.head.oid {expected.push((id.clone(),"commit".into()));}
    check_objects(r,g,repo,&expected,b)?;
    let mut refs=Vec::new();let mut cache=HashMap::new();let mut noncommit=0;
    for record in records {
        let commit_oid=match record.object_type.as_str() {
            "commit"=>Some(record.object.clone()),
            "tag" if record.kind==RefType::Tag=>match &record.peeled {
                Some((id,t)) if t=="commit"=>Some(id.clone()),
                Some((id,t)) if t=="tag"=>peel(r,g,repo,id,b,&mut cache)?,
                Some(_)=>None,
                None=>peel(r,g,repo,&record.object,b,&mut cache)?,
            },
            _ if record.kind==RefType::Tag=>None,
            _=>return Err(error(ErrorCode::InvalidOid,"Branch does not point to a commit")),
        };
        if commit_oid.is_none(){noncommit+=1;}
        let prefix=match record.kind {RefType::Head=>11,RefType::Tag=>10,RefType::Remote=>13};
        let annotated=record.kind==RefType::Tag&&record.object_type=="tag";
        refs.push(NativeRef{ name:super::display_bytes(&record.raw[prefix..]).0,raw_name:record.raw,kind:record.kind,object_oid:record.object,commit_oid,symbolic_target:record.symbolic,annotated });
    }
    let after=capture(r,g,repo,b)?;consistent(&before,&after)?;
    let mut warnings=Vec::new();
    if noncommit>0 {warnings.push(Warning{code:"nonCommitTags".into(),message:format!("{noncommit} tags do not point to commits")});}
    if before.shallow {warnings.push(Warning{code:"shallow".into(),message:"Shallow repository: some history is unavailable".into()});}
    Ok(RefSnapshot{head:before.head,refs,shallow:before.shallow,warnings})
}
pub fn history_roots(snapshot:&RefSnapshot,filter_raw:Option<&[u8]>,remotes:bool)->Result<Vec<String>,AppError> {
    if let Some(raw)=filter_raw {
        let selected=snapshot.refs.iter().find(|v|v.raw_name==raw&&(v.kind==RefType::Head||(remotes&&v.kind==RefType::Remote&&v.symbolic_target.is_none()))).ok_or_else(||error(ErrorCode::InvalidRef,"Unknown or disabled branch"))?;
        return selected.commit_oid.clone().map(|s|vec![s]).ok_or_else(||error(ErrorCode::InvalidRef,"Branch has no commit"));
    }
    let mut seen=HashSet::new();let mut roots=Vec::new();
    for item in &snapshot.refs {
        if item.kind==RefType::Remote&&(!remotes||item.symbolic_target.is_some()){continue;}
        if let Some(id)=&item.commit_oid {if seen.insert(id.clone()){roots.push(id.clone());}}
    }
    if let Some(id)=&snapshot.head.oid {if seen.insert(id.clone()){roots.push(id.clone());}}
    Ok(roots)
}
pub fn parse_log(bytes:&[u8],format:ObjectFormat)->Result<Vec<GitCommitNode>,AppError> {
    if bytes.is_empty(){return Ok(Vec::new());}
    let fields=bytes.strip_suffix(b"\0").ok_or_else(||malformed("Missing final log NUL"))?.split(|b|*b==0).collect::<Vec<_>>();
    if fields.len()%6!=0 {return Err(malformed("Invalid six-field log framing"));}
    let mut nodes=Vec::new();let mut seen=HashSet::new();
    for f in fields.chunks_exact(6) {
        let hash=oid(f[0],format)?;if !seen.insert(hash.clone()){return Err(malformed("Duplicate log commit"));}
        let parent_hashes=if f[1].is_empty(){Vec::new()}else{f[1].split(|v|*v==b' ').map(|p|oid(p,format)).collect::<Result<Vec<_>,_>>()?};
        let date=std::str::from_utf8(f[4]).ok().filter(|s|!s.is_empty()&&s.strip_prefix('-').unwrap_or(s).bytes().all(|c|c.is_ascii_digit())).and_then(|s|s.parse::<i64>().ok()).filter(|v|v.unsigned_abs()<=8_640_000_000_000).ok_or_else(||malformed("Invalid JavaScript date seconds"))?;
        let raw_subject=f[5];
        let escaped=super::display_bytes(raw_subject).0;
        let exact=std::str::from_utf8(raw_subject).ok().map(|s|s.to_string());
        nodes.push(GitCommitNode{hash,parent_hashes,author:super::display_bytes(f[2]).0,email:super::display_bytes(f[3]).0,message:escaped,subject_utf8:exact,date,refs:Vec::new()});
    }
    Ok(nodes)
}
pub fn read_history(r:&Runner,g:&GitExec,repo:&Repo,roots:&[String],n:usize,b:&Budget)->Result<HistoryPage,AppError> {
    b.remaining()?;
    if n==0||n>2000{return Err(error(ErrorCode::InvalidRequest,"History count outside limits"));}
    let mut ids=Vec::new();let mut seen=HashSet::new();
    for id in roots {
        validate_oid(id,repo.format).map_err(|_|error(ErrorCode::InvalidOid,"Invalid complete history root"))?;
        let id=id.to_ascii_lowercase();if seen.insert(id.clone()){ids.push(id);}
    }
    check_objects(r,g,repo,&ids.iter().map(|s|(s.clone(),"commit".into())).collect::<Vec<_>>(),b)?;
    if ids.is_empty(){return Ok(HistoryPage{commits:Vec::new(),requested_count:n,more:false});}
    let max=format!("--max-count={}",n+1);
    let bytes=query(r,g,repo,&["log","--encoding=UTF-8","--stdin","-z",&max,"--date-order","--no-notes","--no-decorate","--no-show-signature","--no-use-mailmap","--no-patch","--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%s"],&stdin_oids(&ids),HISTORY_CAP,10,b)?;
    let mut commits=parse_log(&bytes,repo.format)?;
    if commits.len()>n+1{return Err(malformed("Git exceeded history sentinel count"));}
    let more=commits.len()>n;commits.truncate(n);
    Ok(HistoryPage{commits,requested_count:n,more})
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::test_common as common;
    #[test]
    fn refs_have_six_fields_one_lf_and_bounded_count() {
        let id="a".repeat(40);
        let record=format!("refs/heads/a\0{id}\0commit\0\0\0\0\n");
        assert_eq!(parse_refs(record.as_bytes(),ObjectFormat::Sha1,1).unwrap().len(),1);
        let other=record.replace("heads/a","heads/b");
        assert_eq!(parse_refs(format!("{record}{other}").as_bytes(),ObjectFormat::Sha1,1).unwrap_err().code,ErrorCode::OutputLimit);
        for bad in [record.trim_end().to_owned(),format!("{record}\n"),record.replace("commit\0\0","commit\0short\0"),format!("{record}{record}"),record.replace("heads/a","heads/a\nb")] {assert!(parse_refs(bad.as_bytes(),ObjectFormat::Sha1,2).is_err());}
    }
    #[test]
    fn tag_batch_size_and_body_newlines_are_exact() {
        let id="a".repeat(40);let target="b".repeat(40);
        let body=format!("object {target}\ntype tag\ntag nested\n\nmessage\nwith\nnewlines\n");
        let batch=format!("{id} tag {}\n{body}\n",body.len());
        assert_eq!(batch_tag(batch.as_bytes(),&id,ObjectFormat::Sha1,1024).unwrap(),(target,"tag".into()));
        assert_eq!(batch_tag(batch.as_bytes(),&id,ObjectFormat::Sha1,4).unwrap_err().code,ErrorCode::OutputLimit);
        for bad in [batch.trim_end().to_owned(),format!("{batch}extra"),batch.replace(" tag "," commit "),batch.replace(&format!("{}\n",body.len()),"999\n")] {assert!(batch_tag(bad.as_bytes(),&id,ObjectFormat::Sha1,1024).is_err());}
    }
    #[test]
    fn missing_batch_record_cannot_hide_trailing_body() {
        let id="a".repeat(40);
        assert_eq!(batch_tag(format!("{id} missing\n").as_bytes(),&id,ObjectFormat::Sha1,1024).unwrap_err().code,ErrorCode::MissingObject);
        assert_eq!(batch_tag(format!("{id} missing\njunk").as_bytes(),&id,ObjectFormat::Sha1,1024).unwrap_err().code,ErrorCode::ParseError);
    }
    #[test]
    fn snapshot_comparison_includes_raw_refs_head_and_shallow() {
        let make=||Captured{refs:b"raw\xff".to_vec(),head:HeadState{kind:HeadKind::Unborn,oid:None,branch_name:Some("main".into())},symbolic:Some(b"refs/heads/main".to_vec()),shallow:false};
        assert!(consistent(&make(),&make()).is_ok());
        for field in 0..5 {
            let before=make();let mut after=make();
            match field {0=>after.refs.push(0),1=>after.symbolic=Some(b"refs/heads/other".to_vec()),2=>after.head.oid=Some("a".repeat(40)),3=>after.head.kind=HeadKind::Detached,_=>after.shallow=true}
            assert_eq!(consistent(&before,&after).unwrap_err().code,ErrorCode::RepositoryChanged);
        }
    }
    #[test]
    fn real_queries_enforce_small_internal_output_and_count_limits() {
        const TEST_REFS:usize=1;
        const TEST_OUTPUT:usize=32;
        const TEST_TAG:usize=64;
        let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let tip=t.commit("a moderately long subject for bounded stdout");
        t.git(&["branch","other"]);
        let r=Runner::new();let g=super::super::discover_git(&r,&super::super::DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);let b=Budget::rpc();
        let c=capture(&r,&g,&repo,&b).unwrap();
        assert_eq!(parse_refs(&c.refs,repo.format,TEST_REFS).unwrap_err().code,ErrorCode::OutputLimit);
        assert_eq!(query(&r,&g,&repo,&["for-each-ref","--count=5001",REF_FORMAT,"refs/heads","refs/tags","refs/remotes"],&[],TEST_OUTPUT,5,&b).unwrap_err().code,ErrorCode::OutputLimit);
        assert_eq!(query(&r,&g,&repo,&["log","--stdin","-z","--max-count=2","--date-order","--no-notes","--no-decorate","--no-show-signature","--no-use-mailmap","--no-patch","--format=%H%x00%P%x00%an%x00%ae%x00%at%x00%s"],&stdin_oids(&[tip]),TEST_OUTPUT,10,&b).unwrap_err().code,ErrorCode::OutputLimit);
        t.git(&["tag","-a","large","-m",&"message\n".repeat(32)]);let tag=t.oid("refs/tags/large");
        let bytes=query(&r,&g,&repo,&["cat-file","--batch"],&stdin_oids(&[tag.clone()]),OBJECT_CAP,5,&b).unwrap();
        assert_eq!(batch_tag(&bytes,&tag,repo.format,TEST_TAG).unwrap_err().code,ErrorCode::OutputLimit);
    }
    #[test]
    fn advertised_peels_and_tag_header_types_are_actually_checked() {
        let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one");let tip=t.commit("root");let tree=t.oid("HEAD^{tree}");
        let r=Runner::new();let g=super::super::discover_git(&r,&super::super::DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);let b=Budget::rpc();
        assert!(check_objects(&r,&g,&repo,&[(tip.clone(),"commit".into())],&b).is_ok());
        assert_eq!(check_objects(&r,&g,&repo,&[(tree.clone(),"commit".into())],&b).unwrap_err().code,ErrorCode::InvalidOid);
        assert_eq!(check_objects(&r,&g,&repo,&[("a".repeat(40),"commit".into())],&b).unwrap_err().code,ErrorCode::MissingObject);
        let body=format!("object {tree}\ntype tag\ntag incorrect\n\nmessage\n");
        let tag=String::from_utf8(t.git_input(&args(&["hash-object","-w","--literally","-t","tag","--stdin"]),body.as_bytes())).unwrap().trim().to_owned();
        assert_eq!(peel(&r,&g,&repo,&tag,&b,&mut HashMap::new()).unwrap_err().code,ErrorCode::InvalidOid);
        assert_eq!(peel(&r,&g,&repo,&tag,&Budget::with_duration(Duration::ZERO),&mut HashMap::new()).unwrap_err().code,ErrorCode::Timeout);
        t.remove_loose_object(&tip);
        assert_eq!(check_objects(&r,&g,&repo,&[(tip,"commit".into())],&b).unwrap_err().code,ErrorCode::MissingObject);
    }
    #[test]
    fn repeated_tag_oid_is_rejected_before_another_query() {
        let t=common::TestRepo::new(ObjectFormat::Sha1);
        let r=Runner::new();let g=super::super::discover_git(&r,&super::super::DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);
        // A content-addressed self-cycle cannot be made with honest Git hashing. This one
        // adversarial process fixture checks the visited-OID guard, not real ref coverage.
        let id="a".repeat(40);let body=format!("object {id}\ntype tag\ntag cycle\n\ncycle\n");
        let script=format!("#!{}\nconst fs=require('node:fs');const a=process.argv.slice(2);const input=fs.readFileSync(0,'utf8');if(input!=={}+'\\n')process.exit(97);if(a.at(-1)==='--batch-check')process.stdout.write({});else if(a.at(-1)==='--batch')process.stdout.write({});else process.exit(98);\n",common::node_binary().display(),serde_json::to_string(&id).unwrap(),serde_json::to_string(&format!("{id} tag {}\n",body.len())).unwrap(),serde_json::to_string(&format!("{id} tag {}\n{body}\n",body.len())).unwrap());
        // Never write an executable fixture from this process: a concurrent fork in
        // another test inherits the write descriptor and the exec fails with ETXTBSY.
        let path=t.executable_mode(b"tag-cycle",script.as_bytes(),0o700);
        let exec=GitExec{path,version:g.version};
        assert_eq!(peel(&r,&exec,&repo,&id,&Budget::rpc(),&mut HashMap::new()).unwrap_err().code,ErrorCode::ParseError);
    }
}
