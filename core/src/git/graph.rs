use std::collections::HashSet;
use std::ffi::OsString;
use crate::types::{AppError,ErrorCode,TimestampSource,GraphOptions,GraphOrder,ObjectFormat,RefType,Warning,validate_oid};
use super::{Runner,GitExec,Repo,Budget,RefSnapshot,HistoryPage,read_refs,parse_log,WorktreeGuard};
use super::history::{check_objects,failed,run};

const STASH_CAP:usize=8*1024*1024;
const STASH_SECONDS:u64=10;
const REMOTE_CAP:usize=64*1024;
const REMOTE_SECONDS:u64=5;
const GRAPH_LOG_CAP:usize=48*1024*1024;
const GRAPH_LOG_SECONDS:u64=45;
const STATUS_CAP:usize=16*1024*1024;
const STATUS_SECONDS:u64=10;

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct StashRecord {pub index:usize,pub oid:String,pub base:String,pub untracked:Option<String>,pub author:String,pub email:String,pub date:i64,pub subject:String}

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct GraphRefs {pub snapshot:RefSnapshot,pub remotes:Vec<Vec<u8>>,pub stashes:Vec<StashRecord>,pub warnings:Vec<Warning>}

pub enum RootSelection<'a> {All,Head,Branches(&'a [Vec<u8>])}

fn malformed(message:&str)->AppError {super::process::error(ErrorCode::ParseError,message)}
fn args(values:&[&str])->Vec<OsString> {values.iter().map(OsString::from).collect()}
fn stdin_oids(ids:&[String])->Vec<u8> {ids.iter().flat_map(|s|s.bytes().chain(std::iter::once(b'\n'))).collect()}
fn seconds(bytes:&[u8])->Result<i64,AppError> {
    std::str::from_utf8(bytes).ok().filter(|s|!s.is_empty()&&s.strip_prefix('-').unwrap_or(s).bytes().all(|c|c.is_ascii_digit())).and_then(|s|s.parse::<i64>().ok()).filter(|v|v.unsigned_abs()<=8_640_000_000_000).ok_or_else(||malformed("Invalid JavaScript date seconds"))
}
fn parse_remotes(bytes:&[u8])->Result<Vec<Vec<u8>>,AppError> {
    if bytes.is_empty() {return Ok(Vec::new());}
    let body=bytes.strip_suffix(b"\n").ok_or_else(||malformed("Missing remote list terminator"))?;
    if body.is_empty(){return Err(malformed("Empty remote list"));}
    let mut out=Vec::new();
    for name in body.split(|b|*b==b'\n') {
        if name.is_empty()||name.contains(&0) {return Err(malformed("Invalid remote name"));}
        if out.len()>=1000 {return Err(super::process::error(ErrorCode::OutputLimit,"Remote list exceeded limit"));}
        out.push(name.to_vec());
    }
    Ok(out)
}
fn read_remotes(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<Vec<Vec<u8>>,AppError> {
    b.remaining()?;
    let o=run(r,g,repo,&args(&["remote"]),&[],REMOTE_CAP,REMOTE_SECONDS,b)?;
    if o.status!=0 {return Err(failed(&o));}
    parse_remotes(&o.stdout)
}
fn read_stashes(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<(Vec<StashRecord>,bool),AppError> {
    b.remaining()?;
    let present=run(r,g,repo,&args(&["for-each-ref","--format=%(objectname)","refs/stash"]),&[],1024,REMOTE_SECONDS,b)?;
    if present.status!=0||!present.stderr.is_empty() {return Err(failed(&present));}
    if present.stdout.is_empty() {return Ok((Vec::new(),false));}
    // A ref exists, so a reflog read is meaningful. `%gD` keeps the full
    // refs/stash@{n} selector; `%gd` would abbreviate it.
    let o=run(r,g,repo,&args(&["log","-g","-z","--max-count=1001","--no-abbrev","--format=%H%x00%P%x00%gD%x00%an%x00%ae%x00%at%x00%s","refs/stash","--"]),&[],STASH_CAP,STASH_SECONDS,b)?;
    if o.status!=0 {return Err(failed(&o));}
    let mut records=parse_stash_log(&o.stdout,repo.format)?;
    if records.len()>1001 {return Err(malformed("Stash log exceeded sentinel count"));}
    let truncated=records.len()>1000;
    records.truncate(1000);
    Ok((records,truncated))
}
pub fn parse_stash_log(bytes:&[u8],format:ObjectFormat)->Result<Vec<StashRecord>,AppError> {
    if bytes.is_empty() {return Ok(Vec::new());}
    let fields=bytes.strip_suffix(b"\0").ok_or_else(||malformed("Missing final stash log NUL"))?.split(|b|*b==0).collect::<Vec<_>>();
    if fields.len()%7!=0 {return Err(malformed("Invalid seven-field stash log framing"));}
    let mut out=Vec::new();
    for f in fields.chunks_exact(7) {
        let oid=oid_field(f[0],format)?;
        let parents=if f[1].is_empty(){Vec::new()}else{f[1].split(|v|*v==b' ').map(|p|oid_field(p,format)).collect::<Result<Vec<_>,_>>()?};
        if parents.len()!=2&&parents.len()!=3 {return Err(malformed("Stash commit must have two or three parents"));}
        let selector=f[2];
        let index=selector.strip_prefix(b"refs/stash@{").and_then(|s|s.strip_suffix(b"}")).filter(|s|!s.is_empty()&&s.iter().all(u8::is_ascii_digit)).and_then(|s|std::str::from_utf8(s).ok()?.parse::<usize>().ok()).ok_or_else(||malformed("Stash selector is not refs/stash@{n}"))?;
        out.push(StashRecord {index,oid,base:parents[0].clone(),untracked:parents.get(2).cloned(),author:super::display_bytes(f[3]).0,email:super::display_bytes(f[4]).0,date:seconds(f[5])?,subject:super::display_bytes(f[6]).0});
    }
    Ok(out)
}
fn oid_field(bytes:&[u8],format:ObjectFormat)->Result<String,AppError> {
    let s=std::str::from_utf8(bytes).map_err(|_|malformed("Non-ASCII object ID"))?;
    validate_oid(s,format).map_err(|_|malformed("Invalid full object ID"))?;
    Ok(s.to_ascii_lowercase())
}
pub fn read_graph_refs(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<GraphRefs,AppError> {
    let snapshot=read_refs(r,g,repo,b)?;
    let remotes=read_remotes(r,g,repo,b)?;
    let (stashes,truncated)=read_stashes(r,g,repo,b)?;
    let mut warnings=Vec::new();
    if truncated {warnings.push(Warning{code:"stashesTruncated".into(),message:"Stash list was truncated to 1000 entries".into()});}
    Ok(GraphRefs{snapshot,remotes,stashes,warnings})
}
pub fn remote_of(remotes:&[Vec<u8>],raw:&[u8])->Option<usize> {
    let rest=raw.strip_prefix(b"refs/remotes/")?;
    let mut best=None;
    for (i,name) in remotes.iter().enumerate() {
        if !name.is_empty()&&rest.len()>name.len()&&rest.starts_with(name)&&rest[name.len()]==b'/'&&best.is_none_or(|(_,len)|name.len()>len) {best=Some((i,name.len()));}
    }
    best.map(|(i,_)|i)
}
pub fn resolve_branch_names(refs:&GraphRefs,raw:&[Vec<u8>],names:&[String])->(Vec<Vec<u8>>,Vec<Warning>) {
    let mut out=Vec::new();let mut seen=HashSet::new();
    for name in raw {
        if refs.snapshot.refs.iter().any(|r|&r.raw_name==name)&&seen.insert(name.clone()) {out.push(name.clone());}
    }
    let mut warnings=Vec::new();
    for name in names {
        let head=format!("refs/heads/{name}").into_bytes();
        let remote=format!("refs/remotes/{name}").into_bytes();
        let found=if refs.snapshot.refs.iter().any(|r|r.raw_name==head){Some(head)}else if refs.snapshot.refs.iter().any(|r|r.raw_name==remote){Some(remote)}else{None};
        match found {Some(raw)=>{if seen.insert(raw.clone()){out.push(raw);}},None=>warnings.push(Warning{code:"unknownBranch".into(),message:format!("分支 {name} 不存在")})}
    }
    (out,warnings)
}
fn hidden_remote(refs:&GraphRefs,options:&GraphOptions,raw:&[u8])->bool {
    if options.hidden_remotes.is_empty() {return false;}
    match remote_of(&refs.remotes,raw) {Some(i)=>options.hidden_remotes.iter().any(|n|n.as_bytes()==refs.remotes[i].as_slice()),None=>false}
}
pub fn graph_roots(refs:&GraphRefs,selection:RootSelection,options:&GraphOptions)->Vec<String> {
    let mut seen=HashSet::new();let mut roots=Vec::new();
    let mut push=|id:&String|{if seen.insert(id.clone()){roots.push(id.clone());}};
    match selection {
        RootSelection::All=>{
            for r in &refs.snapshot.refs {
                match r.kind {
                    RefType::Head=>{if let Some(id)=&r.commit_oid{push(id);}},
                    RefType::Remote=>{
                        if options.show_remote_branches&&r.symbolic_target.is_none()&&!hidden_remote(refs,options,&r.raw_name) {if let Some(id)=&r.commit_oid{push(id);}}
                    },
                    RefType::Tag=>{
                        if options.show_tags&&options.show_commits_only_referenced_by_tags {if let Some(id)=&r.commit_oid{push(id);}}
                    },
                }
            }
            if options.show_stashes {for stash in &refs.stashes{push(&stash.base);}}
            if let Some(id)=&refs.snapshot.head.oid {push(id);}
        },
        RootSelection::Head=>{if let Some(id)=&refs.snapshot.head.oid {push(id);}},
        RootSelection::Branches(selected)=>{
            for raw in selected {
                if let Some(r)=refs.snapshot.refs.iter().find(|r|&r.raw_name==raw) {if let Some(id)=&r.commit_oid{push(id);}}
            }
        },
    }
    roots
}
pub fn read_graph_log(r:&Runner,g:&GitExec,repo:&Repo,roots:&[String],globs:&[String],reflog:bool,options:&GraphOptions,n:usize,b:&Budget)->Result<HistoryPage,AppError> {
    b.remaining()?;
    if n==0||n>100000 {return Err(super::process::error(ErrorCode::InvalidRequest,"Graph count outside limits"));}
    let mut ids=Vec::new();let mut seen=HashSet::new();
    for id in roots {
        validate_oid(id,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid complete graph root"))?;
        let id=id.to_ascii_lowercase();if seen.insert(id.clone()){ids.push(id);}
    }
    check_objects(r,g,repo,&ids.iter().map(|s|(s.clone(),"commit".into())).collect::<Vec<_>>(),b)?;
    if ids.is_empty()&&globs.is_empty()&&!reflog {return Ok(HistoryPage{commits:Vec::new(),requested_count:n,more:false});}
    let max=format!("--max-count={}",n+1);
    let order=match options.order {GraphOrder::Date=>"--date-order",GraphOrder::AuthorDate=>"--author-date-order",GraphOrder::Topo=>"--topo-order"};
    let mut values=vec!["log","--encoding=UTF-8","--stdin","-z",max.as_str(),order];
    if options.first_parent {values.push("--first-parent");}
    if reflog {values.push("--reflog");}
    let glob_args=globs.iter().map(|glob|format!("--glob={glob}")).collect::<Vec<_>>();
    for glob in &glob_args {values.push(glob);}
    values.extend(["--no-notes","--no-decorate","--no-show-signature"]);
    values.push(if options.use_mailmap {"--use-mailmap"}else{"--no-use-mailmap"});
    values.push("--no-patch");
    let name=if options.use_mailmap {"%aN"}else{"%an"};
    let email=if options.use_mailmap {"%aE"}else{"%ae"};
    let date=match options.timestamp_source {TimestampSource::Author=>"%at",TimestampSource::Commit=>"%ct"};
    let format=format!("--format=%H%x00%P%x00{name}%x00{email}%x00{date}%x00%s");
    values.push(&format);
    let o=run(r,g,repo,&args(&values),&stdin_oids(&ids),GRAPH_LOG_CAP,GRAPH_LOG_SECONDS,b)?;
    if o.status!=0 {return Err(failed(&o));}
    let mut commits=parse_log(&o.stdout,repo.format)?;
    if commits.len()>n+1 {return Err(malformed("Git exceeded graph sentinel count"));}
    let more=commits.len()>n;commits.truncate(n);
    Ok(HistoryPage{commits,requested_count:n,more})
}
pub fn count_status_records(bytes:&[u8])->Result<u64,AppError> {
    let mut rest=bytes;let mut count=0u64;
    while !rest.is_empty() {
        let n=rest.iter().position(|b|*b==0).ok_or_else(||malformed("Missing status NUL"))?;
        let record=&rest[..n];rest=&rest[n+1..];
        if record.is_empty() {return Err(malformed("Empty status record"));}
        count=count.checked_add(1).ok_or_else(||malformed("Status record count overflow"))?;
        if matches!(record[0],b'R'|b'C')||matches!(record.get(1),Some(b'R'|b'C')) {
            let n=rest.iter().position(|b|*b==0).ok_or_else(||malformed("Missing rename source NUL"))?;
            rest=&rest[n+1..];
        }
    }
    Ok(count)
}
pub(crate) fn read_uncommitted_count(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,untracked:bool,b:&Budget)->Result<Option<u64>,AppError> {
    let mode=if untracked {"--untracked-files=all"}else{"--untracked-files=no"};
    let tail=args(&["status","--porcelain=v1","-z",mode,"--ignore-submodules=dirty"]);
    let o=match super::strict_run(r,g,repo,&guard.guarded(&tail),&[],STATUS_CAP,STATUS_SECONDS,b) {
        Ok(o)=>o,
        Err(e) if e.code==ErrorCode::OutputLimit&&e.message.starts_with("Git stdout exceeded limit")=>return Ok(None),
        Err(e)=>return Err(e),
    };
    if o.status!=0 {return Err(failed(&o));}
    Ok(Some(count_status_records(&o.stdout)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::NativeRef;
    use super::super::test_common as common;
    use crate::types::{TimestampSource,GraphOptions,GraphOrder,HeadKind,HeadState,ObjectFormat,RefType};
    use common::TestRepo;

    fn options()->GraphOptions {
        GraphOptions {
            order:GraphOrder::Date, first_parent:false, include_reflogs:false, show_remote_branches:true,
            hidden_remotes:Vec::new(), show_remote_heads:true, show_tags:true,
            show_commits_only_referenced_by_tags:true, show_stashes:true, show_uncommitted:true,
            show_untracked:true, use_mailmap:false, timestamp_source:TimestampSource::Author,
        }
    }
    fn context(t:&TestRepo)->(Runner,GitExec,Repo) {
        let r=Runner::new();
        let g=super::super::discover_git(&r,&super::super::DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();
        let repo=t.repo(&r,&g);
        (r,g,repo)
    }
    fn native(raw:&[u8],name:&str,kind:RefType,oid:&str,annotated:bool,symbolic:Option<&[u8]>)->NativeRef {
        NativeRef {raw_name:raw.to_vec(),name:name.into(),kind,object_oid:oid.into(),commit_oid:Some(oid.into()),symbolic_target:symbolic.map(|v|v.to_vec()),annotated}
    }
    fn commit_object(t:&TestRepo,tree:&str,parents:&[&str],author:&str,email:&str,at:i64,ct:i64,message:&str)->String {
        let mut body=format!("tree {tree}\n");
        for p in parents {body.push_str(&format!("parent {p}\n"));}
        body.push_str(&format!("author {author} <{email}> {at} +0000\ncommitter {author} <{email}> {ct} +0000\n\n{message}\n"));
        t.plumbing(&["hash-object","-w","-t","commit","--stdin"],body.as_bytes())
    }

    #[test]
    fn parse_stash_log_fields() {
        let one="1".repeat(40);let base1="2".repeat(40);let idx1="7".repeat(40);let two="3".repeat(40);
        let base2="4".repeat(40);let idx2="5".repeat(40);let untracked2="6".repeat(40);
        let first=format!("{one}\0{base1} {idx1}\0refs/stash@{{0}}\0Author\0a@x\010\0first\0");
        let second=format!("{two}\0{base2} {idx2} {untracked2}\0refs/stash@{{1}}\0Other\0o@x\011\0second\0");
        let records=parse_stash_log(format!("{first}{second}").as_bytes(),ObjectFormat::Sha1).unwrap();
        assert_eq!(records.len(),2);
        assert_eq!(records[0].index,0);assert_eq!(records[0].oid,one);assert_eq!(records[0].base,base1);assert_eq!(records[0].untracked,None);
        assert_eq!(records[1].index,1);assert_eq!(records[1].base,base2);assert_eq!(records[1].untracked,Some(untracked2));assert_eq!(records[1].subject,"second");
        assert_eq!(parse_stash_log(first.replace("refs/stash@","stash@").as_bytes(),ObjectFormat::Sha1).unwrap_err().code,ErrorCode::ParseError);
    }

    #[test]
    fn count_status_records_counts_renames_once() {
        assert_eq!(count_status_records(b" M a\0R  new\0old\0?? u\0").unwrap(),3);
        assert_eq!(count_status_records(b" M a\0 R new\0old\0?? u\0").unwrap(),3);
        assert_eq!(count_status_records(b" C copy\0src\0").unwrap(),1);
    }

    #[test]
    fn count_status_records_matches_real_unstaged_rename() {
        let check=|old:&[u8]| {
            let t=TestRepo::new(ObjectFormat::Sha1);
            t.write(old,b"one\n");t.commit("one");
            std::fs::rename(t.root.join(std::str::from_utf8(old).unwrap()),t.root.join("new")).unwrap();
            t.git(&["add","-N","new"]);
            let status=t.git_bytes(&["status","--porcelain=v1","-z","--untracked-files=all","--ignore-submodules=dirty"].iter().map(OsString::from).collect::<Vec<_>>());
            let mut expected=b" R new\0".to_vec();expected.extend_from_slice(old);expected.push(0);
            assert_eq!(status,expected);
            assert_eq!(count_status_records(&status).unwrap(),1);
            let (r,g,repo)=context(&t);
            let guard=WorktreeGuard::load(&r,&g,&repo,&[],&Budget::rpc()).unwrap();
            assert_eq!(read_uncommitted_count(&r,&g,&repo,&guard,true,&Budget::rpc()).unwrap(),Some(1));
        };
        check(b"README");
        check(b"old");
    }

    #[test]
    fn remote_of_longest_prefix() {
        let remotes=vec![b"origin".to_vec(),b"origin/sub".to_vec()];
        assert_eq!(remote_of(&remotes,b"refs/remotes/origin/sub/x"),Some(1));
        assert_eq!(remote_of(&remotes,b"refs/remotes/origin/x"),Some(0));
        assert_eq!(remote_of(&remotes,b"refs/remotes/other/x"),None);
    }

    #[test]
    fn resolve_branch_names_rules() {
        let main="a".repeat(40);let remote_main="b".repeat(40);let dev="c".repeat(40);let head="d".repeat(40);
        let refs=GraphRefs {snapshot:RefSnapshot {head:HeadState{kind:HeadKind::Attached,oid:Some(head),branch_name:Some("main".into())},refs:vec![
            native(b"refs/heads/main","main",RefType::Head,&main,false,None),
            native(b"refs/remotes/origin/main","origin/main",RefType::Remote,&remote_main,false,None),
            native(b"refs/remotes/origin/dev","origin/dev",RefType::Remote,&dev,false,None),
        ],shallow:false,warnings:vec![]},remotes:vec![b"origin".to_vec()],stashes:vec![],warnings:vec![]};
        let raw=vec![b"refs/heads/main".to_vec(),b"refs/remotes/deleted".to_vec()];
        let names=vec!["main".to_owned(),"origin/dev".to_owned(),"missing".to_owned()];
        let (resolved,warnings)=resolve_branch_names(&refs,&raw,&names);
        assert_eq!(resolved,vec![b"refs/heads/main".to_vec(),b"refs/remotes/origin/dev".to_vec()]);
        assert_eq!(warnings.len(),1);assert_eq!(warnings[0].code,"unknownBranch");assert!(warnings[0].message.contains("missing"));
    }

    #[test]
    fn graph_roots_rules() {
        let main="a".repeat(40);let dev="b".repeat(40);let tag="c".repeat(40);let stash="d".repeat(40);let head="e".repeat(40);
        let refs=GraphRefs {snapshot:RefSnapshot {head:HeadState{kind:HeadKind::Detached,oid:Some(head.clone()),branch_name:None},refs:vec![
            native(b"refs/heads/main","main",RefType::Head,&main,false,None),
            native(b"refs/remotes/origin/dev","origin/dev",RefType::Remote,&dev,false,None),
            native(b"refs/remotes/origin/HEAD","origin/HEAD",RefType::Remote,&dev,false,Some(b"refs/remotes/origin/dev")),
            native(b"refs/tags/t","t",RefType::Tag,&tag,true,None),
        ],shallow:false,warnings:vec![]},remotes:vec![b"origin".to_vec()],stashes:vec![
            StashRecord {index:0,oid:"f".repeat(40),base:stash.clone(),untracked:None,author:"A".into(),email:"a@x".into(),date:1,subject:"stash".into()},
        ],warnings:vec![]};
        let all=graph_roots(&refs,RootSelection::All,&options());
        assert_eq!(all,vec![main.clone(),dev.clone(),tag.clone(),stash.clone(),head.clone()]);
        let mut o=options();o.show_remote_branches=false;
        assert_eq!(graph_roots(&refs,RootSelection::All,&o),vec![main.clone(),tag.clone(),stash.clone(),head.clone()]);
        let mut o=options();o.hidden_remotes=vec!["origin".into()];
        assert_eq!(graph_roots(&refs,RootSelection::All,&o),vec![main.clone(),tag.clone(),stash.clone(),head.clone()]);
        let mut o=options();o.show_commits_only_referenced_by_tags=false;
        assert_eq!(graph_roots(&refs,RootSelection::All,&o),vec![main.clone(),dev.clone(),stash.clone(),head.clone()]);
        let mut o=options();o.show_tags=false;
        assert_eq!(graph_roots(&refs,RootSelection::All,&o),vec![main.clone(),dev.clone(),stash.clone(),head.clone()]);
        let mut o=options();o.show_stashes=false;
        assert_eq!(graph_roots(&refs,RootSelection::All,&o),vec![main.clone(),dev.clone(),tag.clone(),head.clone()]);
        assert_eq!(graph_roots(&refs,RootSelection::Head,&options()),vec![head.clone()]);
        let selected=vec![b"refs/heads/main".to_vec(),b"refs/remotes/origin/dev".to_vec()];
        assert_eq!(graph_roots(&refs,RootSelection::Branches(&selected),&options()),vec![main,dev]);
    }

    #[test]
    fn read_graph_refs_reads_stashes_remotes_and_annotation() {
        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let first=t.commit("first");
        t.write(b"a",b"two\n");t.git(&["stash","push","-m","first stash"]);
        t.write(b"a",b"three\n");t.write(b"u",b"untracked\n");t.git(&["stash","push","-u","-m","second stash"]);
        t.git(&["remote","add","origin","https://example.invalid/r.git"]);
        t.git(&["tag","-a","v1","-m","annotated"]);t.git(&["tag","light"]);
        let (r,g,repo)=context(&t);
        let refs=read_graph_refs(&r,&g,&repo,&Budget::rpc()).unwrap();
        assert_eq!(refs.remotes,vec![b"origin".to_vec()]);
        assert_eq!(refs.stashes.len(),2);
        assert_eq!(refs.stashes[0].index,0);assert_eq!(refs.stashes[1].index,1);
        assert_eq!(refs.stashes[0].base,first);assert_eq!(refs.stashes[1].base,first);
        assert!(refs.stashes[0].subject.contains("second stash"));
        assert_eq!(refs.stashes[0].untracked,Some(t.oid("refs/stash@{0}^3")));
        assert_eq!(refs.stashes[1].untracked,None);
        let annotated=refs.snapshot.refs.iter().find(|v|v.raw_name==b"refs/tags/v1".to_vec()).unwrap();
        let light=refs.snapshot.refs.iter().find(|v|v.raw_name==b"refs/tags/light".to_vec()).unwrap();
        assert!(annotated.annotated);assert!(!light.annotated);
    }

    #[test]
    fn read_graph_log_orders_and_options() {
        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"root\n");let root=t.commit("root");let tree=t.oid("HEAD^{tree}");
        let x=commit_object(&t,&tree,&[&root],"Author","author@example.invalid",100,300,"X");
        let m=commit_object(&t,&tree,&[&root],"Author","author@example.invalid",200,250,"M");
        let merge=commit_object(&t,&tree,&[&x,&m],"Author","author@example.invalid",400,400,"Merge");
        let branch=t.git(&["symbolic-ref","--short","HEAD"]);
        t.git(&["update-ref",&format!("refs/heads/{branch}"),&merge]);
        let (r,g,repo)=context(&t);
        let roots=vec![merge.clone()];
        let date=read_graph_log(&r,&g,&repo,&roots,&[],false,&options(),10,&Budget::rpc()).unwrap();
        let pos=|page:&HistoryPage,id:&str|page.commits.iter().position(|c|c.hash==id).unwrap();
        assert!(pos(&date,&x)<pos(&date,&m),"date order X before M");
        assert!(pos(&date,&merge)<pos(&date,&x));
        let mut o=options();o.order=GraphOrder::AuthorDate;
        let author=read_graph_log(&r,&g,&repo,&roots,&[],false,&o,10,&Budget::rpc()).unwrap();
        assert!(pos(&author,&m)<pos(&author,&x),"author date order M before X");
        let mut o=options();o.order=GraphOrder::Topo;
        let topo=read_graph_log(&r,&g,&repo,&roots,&[],false,&o,10,&Budget::rpc()).unwrap();
        assert!(pos(&topo,&x)<pos(&topo,&root));assert!(pos(&topo,&m)<pos(&topo,&root));
        let mut o=options();o.timestamp_source=TimestampSource::Commit;
        let commit_date=read_graph_log(&r,&g,&repo,&roots,&[],false,&o,10,&Budget::rpc()).unwrap();
        assert_eq!(commit_date.commits.iter().find(|c|c.hash==x).unwrap().date,300);
        let author_date=read_graph_log(&r,&g,&repo,&roots,&[],false,&options(),10,&Budget::rpc()).unwrap();
        assert_eq!(author_date.commits.iter().find(|c|c.hash==x).unwrap().date,100);
        let mut o=options();o.first_parent=true;
        let first=read_graph_log(&r,&g,&repo,&roots,&[],false,&o,10,&Budget::rpc()).unwrap();
        assert!(first.commits.iter().any(|c|c.hash==x));assert!(!first.commits.iter().any(|c|c.hash==m));
        t.write(b".mailmap",b"Mapped Name <mapped@example.invalid> <author@example.invalid>\n");
        let mut o=options();o.use_mailmap=true;
        let mapped=read_graph_log(&r,&g,&repo,&roots,&[],false,&o,10,&Budget::rpc()).unwrap();
        let mapped_x=mapped.commits.iter().find(|c|c.hash==x).unwrap();
        assert_eq!(mapped_x.author,"Mapped Name");assert_eq!(mapped_x.email,"mapped@example.invalid");
        let plain=read_graph_log(&r,&g,&repo,&roots,&[],false,&options(),10,&Budget::rpc()).unwrap();
        let plain_x=plain.commits.iter().find(|c|c.hash==x).unwrap();
        assert_eq!(plain_x.author,"Author");assert_eq!(plain_x.email,"author@example.invalid");
        let q=commit_object(&t,&tree,&[&merge],"Author","author@example.invalid",500,500,"Q-only-reflog");
        t.git(&["update-ref",&format!("refs/heads/{branch}"),&q]);
        t.git(&["update-ref",&format!("refs/heads/{branch}"),&merge]);
        let no_reflog=read_graph_log(&r,&g,&repo,&roots,&[],false,&options(),10,&Budget::rpc()).unwrap();
        assert!(!no_reflog.commits.iter().any(|c|c.hash==q));
        let reflog=read_graph_log(&r,&g,&repo,&roots,&[],true,&options(),10,&Budget::rpc()).unwrap();
        assert!(reflog.commits.iter().any(|c|c.hash==q));
        t.git(&["update-ref","refs/heads/feature/one",&x]);
        let globbed=read_graph_log(&r,&g,&repo,&[],&["heads/feature/*".into()],false,&options(),10,&Budget::rpc()).unwrap();
        assert!(globbed.commits.iter().any(|c|c.hash==x));
        assert!(globbed.commits.iter().all(|c|c.hash==x||c.hash==root));
        let short=read_graph_log(&r,&g,&repo,&roots,&[],false,&options(),2,&Budget::rpc()).unwrap();
        assert_eq!(short.commits.len(),2);assert!(short.more);
    }

    #[test]
    fn uncommitted_count_respects_untracked() {
        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.write(b"b",b"two\n");t.commit("base");
        t.write(b"a",b"changed\n");t.write(b"u",b"new\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[],&Budget::rpc()).unwrap();
        assert_eq!(read_uncommitted_count(&r,&g,&repo,&guard,true,&Budget::rpc()).unwrap(),Some(2));
        assert_eq!(read_uncommitted_count(&r,&g,&repo,&guard,false,&Budget::rpc()).unwrap(),Some(1));
        t.git(&["add","--all"]);t.git(&["commit","-m","settled"]);t.git(&["mv","a","renamed"]);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[],&Budget::rpc()).unwrap();
        assert_eq!(read_uncommitted_count(&r,&g,&repo,&guard,true,&Budget::rpc()).unwrap(),Some(1));
    }

    #[test]
    fn graph_log_empty_roots_and_globs_return_empty_page() {
        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
        let (r,g,repo)=context(&t);
        let page=read_graph_log(&r,&g,&repo,&[],&[],false,&options(),10,&Budget::rpc()).unwrap();
        assert!(page.commits.is_empty());assert_eq!(page.requested_count,10);assert!(!page.more);
    }
}
