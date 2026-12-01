use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path,PathBuf};
use crate::types::{AppError,ErrorCode,Warning};
use super::{Runner,GitExec,Repo,Budget};
use super::process::ProcessOutput;
use super::{strict_run,strict_failed};

const CONFIG_CAP:usize=2*1024*1024;
const CONFIG_SECONDS:u64=5;
const FILTER_PATTERN:&str=r"^filter\.";
const CORE_PATH_PATTERN:&str=r"^core\.excludesfile$";
const CORE_RAW_PATTERN:&str=r"^core\.(autocrlf|eol)$";
const CORE_PATTERN:&str=r"^core\.(excludesfile|autocrlf|eol)$";

#[derive(Debug)]
pub(crate) struct WorktreeGuard {args:Vec<OsString>,warnings:Vec<Warning>}

impl WorktreeGuard {
    pub(crate) fn load(r:&Runner,g:&GitExec,repo:&Repo,global:&[PathBuf],b:&Budget)->Result<Self,AppError> {
        let (names,sources)=filter_config(r,g,repo,b)?;
        reject_nul_sources(&sources,b)?;
        let mut args=Vec::new();
        for name in names {
            for suffix in [b".clean=".as_slice(),b".smudge=",b".process=",b".required=false"] {
                let mut key=Vec::with_capacity(7+name.len()+suffix.len());
                key.extend_from_slice(b"filter.");key.extend_from_slice(&name);key.extend_from_slice(suffix);
                args.push(OsString::from("-c"));args.push(OsString::from_vec(key));
            }
        }
        let defined=local_core_keys(r,g,repo,b)?;
        let mut mirrored:Vec<(&'static str,Vec<u8>)>=Vec::new();
        let mut warnings=Vec::new();
        for path in global {
            if let Err(e)=std::fs::metadata(path) {
                if e.kind()==std::io::ErrorKind::NotFound {continue;}
            }
            for (key,value) in global_core_records(r,g,repo,path,b)? {
                let canonical=core_key(&key).ok_or_else(||malformed("Unexpected core config key"))?;
                if value.contains(&b'\n') {
                    warnings.push(Warning{code:"globalConfigIgnored".into(),message:format!("全局配置 {canonical} 的值含换行，已忽略")});
                    continue;
                }
                if defined.contains(canonical) {continue;}
                if let Some(existing)=mirrored.iter_mut().find(|(k,_)|*k==canonical) {existing.1=value;} else {mirrored.push((canonical,value));}
            }
        }
        for (key,value) in mirrored {
            let mut assignment=Vec::with_capacity(key.len()+1+value.len());
            assignment.extend_from_slice(key.as_bytes());assignment.push(b'=');assignment.extend_from_slice(&value);
            args.push(OsString::from("-c"));args.push(OsString::from_vec(assignment));
        }
        Ok(Self{args,warnings})
    }
    pub(crate) fn warnings(&self)->&[Warning] {&self.warnings}
    #[cfg_attr(not(test),allow(dead_code))] // only the unit tests read the raw guard args directly
    pub(crate) fn args(&self)->&[OsString] {&self.args}
    pub(crate) fn guarded(&self,tail:&[OsString])->Vec<OsString> {
        let mut args=Vec::with_capacity(self.args.len()+tail.len());
        args.extend_from_slice(&self.args);args.extend_from_slice(tail);args
    }
}

fn malformed(message:&str)->AppError {AppError::new("",ErrorCode::ParseError,message,true)}
fn command_args(values:&[&str])->Vec<OsString> {values.iter().map(OsString::from).collect()}
fn config_query(r:&Runner,g:&GitExec,repo:&Repo,args:&[OsString],b:&Budget)->Result<ProcessOutput,AppError> {
    strict_run(r,g,repo,args,&[],CONFIG_CAP,CONFIG_SECONDS,b)
}
fn no_records(o:&ProcessOutput)->bool {o.status==1&&o.stdout.is_empty()&&o.stderr.is_empty()}
fn name_only_keys(bytes:&[u8])->Result<Vec<Vec<u8>>,AppError> {
    if bytes.is_empty() {return Ok(Vec::new());}
    let body=bytes.strip_suffix(&[0]).ok_or_else(||malformed("Missing config key NUL"))?;
    let mut out=Vec::new();
    for key in body.split(|b|*b==0) {
        if key.is_empty() {return Err(malformed("Empty config key"));}
        out.push(key.to_vec());
    }
    Ok(out)
}
fn config_pairs(bytes:&[u8])->Result<Vec<(Vec<u8>,Option<Vec<u8>>)>,AppError> {
    if bytes.is_empty() {return Ok(Vec::new());}
    let body=bytes.strip_suffix(&[0]).ok_or_else(||malformed("Missing config record NUL"))?;
    if body.is_empty() {return Err(malformed("Empty config record"));}
    let mut out=Vec::new();
    for record in body.split(|b|*b==0) {
        if record.is_empty() {return Err(malformed("Empty config record"));}
        match record.iter().position(|b|*b==b'\n') {
            Some(split)=>{
                if split==0 {return Err(malformed("Empty config key"));}
                out.push((record[..split].to_vec(),Some(record[split+1..].to_vec())));
            },
            // A valueless setting (for example a bare boolean) has no newline.
            None=>out.push((record.to_vec(),None)),
        }
    }
    Ok(out)
}
fn origin_names(bytes:&[u8])->Result<Vec<(Vec<u8>,Vec<u8>)>,AppError> {
    if bytes.is_empty() {return Ok(Vec::new());}
    let body=bytes.strip_suffix(&[0]).ok_or_else(||malformed("Missing config origin NUL"))?;
    if body.is_empty() {return Err(malformed("Empty config origin record"));}
    let fields=body.split(|b|*b==0).collect::<Vec<_>>();
    if fields.len()%2!=0 {return Err(malformed("Missing config origin key NUL"));}
    let mut out=Vec::with_capacity(fields.len()/2);
    for pair in fields.chunks_exact(2) {
        if pair[0].is_empty() {return Err(malformed("Empty config origin"));}
        if pair[1].is_empty() {return Err(malformed("Empty config key"));}
        out.push((pair[0].to_vec(),pair[1].to_vec()));
    }
    Ok(out)
}
fn core_key(key:&[u8])->Option<&'static str> {
    if key.eq_ignore_ascii_case(b"core.excludesfile") {Some("core.excludesFile")}
    else if key.eq_ignore_ascii_case(b"core.autocrlf") {Some("core.autocrlf")}
    else if key.eq_ignore_ascii_case(b"core.eol") {Some("core.eol")}
    else {None}
}
fn config_source(repo:&Repo,origin:&[u8])->Result<PathBuf,AppError> {
    let raw=origin.strip_prefix(b"file:").ok_or_else(||AppError::new("",ErrorCode::UnsupportedRepo,"过滤器配置来源不是文件",true))?;
    if raw.is_empty() {return Err(AppError::new("",ErrorCode::UnsupportedRepo,"过滤器配置来源为空",true));}
    let path=PathBuf::from(OsString::from_vec(raw.to_vec()));
    Ok(if path.is_absolute() {path} else {repo.root.join(path)})
}
fn reject_nul_sources(sources:&[PathBuf],b:&Budget)->Result<(),AppError> {
    let mut seen=HashSet::new();
    for source in sources {
        let path=std::fs::canonicalize(source).map_err(|e|AppError::new("",ErrorCode::GitFailed,&format!("无法读取过滤器配置 {}: {e}",source.display()),true))?;
        if !seen.insert(path.clone()) {continue;}
        b.remaining()?;
        let metadata=std::fs::metadata(&path).map_err(|e|AppError::new("",ErrorCode::GitFailed,&format!("无法读取过滤器配置 {}: {e}",path.display()),true))?;
        if !metadata.file_type().is_file() {return Err(AppError::new("",ErrorCode::UnsupportedRepo,&format!("过滤器配置来源不是普通文件 {}",path.display()),true));}
        let file=std::fs::File::open(&path).map_err(|e|AppError::new("",ErrorCode::GitFailed,&format!("无法读取过滤器配置 {}: {e}",path.display()),true))?;
        let mut bytes=Vec::new();
        file.take(CONFIG_CAP as u64+1).read_to_end(&mut bytes).map_err(|e|AppError::new("",ErrorCode::GitFailed,&format!("无法读取过滤器配置 {}: {e}",path.display()),true))?;
        if bytes.len()>CONFIG_CAP {return Err(AppError::new("",ErrorCode::OutputLimit,&format!("过滤器配置 {} 超过 2 MiB，无法检查 NUL",path.display()),true));}
        if bytes.contains(&0) {return Err(AppError::new("",ErrorCode::UnsupportedRepo,&format!("过滤器配置 {} 含 NUL，无法安全处理过滤器名",path.display()),true));}
    }
    Ok(())
}
fn filter_config(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<(Vec<Vec<u8>>,Vec<PathBuf>),AppError> {
    let o=config_query(r,g,repo,&command_args(&["config","--includes","--show-origin","--name-only","-z","--get-regexp",FILTER_PATTERN]),b)?;
    if no_records(&o) {return Ok((Vec::new(),Vec::new()));}
    if o.status!=0 {return Err(strict_failed(&o));}
    let mut names=Vec::new();let mut seen_names=HashSet::new();
    let mut sources=Vec::new();let mut seen_sources=HashSet::new();
    for (origin,key) in origin_names(&o.stdout)? {
        let source=config_source(repo,&origin)?;
        if seen_sources.insert(source.clone()) {sources.push(source);}
        let rest=key.strip_prefix(b"filter.").ok_or_else(||malformed("Unexpected filter config key"))?;
        let Some(end)=rest.iter().rposition(|b|*b==b'.') else {continue;};
        let name=&rest[..end];
        if name.iter().any(|b|matches!(*b,0|b'\n'|b'=')) {return Err(AppError::new("",ErrorCode::UnsupportedRepo,"仓库配置含无法安全处理的过滤器名",true));}
        if seen_names.insert(name.to_vec()) {names.push(name.to_vec());}
    }
    Ok((names,sources))
}
fn local_core_keys(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<HashSet<&'static str>,AppError> {
    let o=config_query(r,g,repo,&command_args(&["config","--includes","--name-only","-z","--get-regexp",CORE_PATTERN]),b)?;
    if no_records(&o) {return Ok(HashSet::new());}
    if o.status!=0 {return Err(strict_failed(&o));}
    let mut keys=HashSet::new();
    for key in name_only_keys(&o.stdout)? {
        keys.insert(core_key(&key).ok_or_else(||malformed("Unexpected core config key"))?);
    }
    Ok(keys)
}
fn file_config_query(r:&Runner,g:&GitExec,repo:&Repo,path:&Path,args:&[&str],b:&Budget)->Result<Vec<(Vec<u8>,Option<Vec<u8>>)>,AppError> {
    let mut full=command_args(&["config","--file"]);
    full.push(path.as_os_str().to_os_string());
    full.extend(command_args(args));
    let o=config_query(r,g,repo,&full,b)?;
    if no_records(&o) {return Ok(Vec::new());}
    if o.status!=0 {return Err(strict_failed(&o));}
    config_pairs(&o.stdout)
}
fn global_core_records(r:&Runner,g:&GitExec,repo:&Repo,path:&Path,b:&Budget)->Result<Vec<(Vec<u8>,Vec<u8>)>,AppError> {
    // `--path` rejects a valueless setting, which is legal for core.autocrlf and
    // core.eol. Read paths with expansion and booleans/strings without it.
    let mut records=file_config_query(r,g,repo,path,&["--includes","--path","-z","--get-regexp",CORE_PATH_PATTERN],b)?
        .into_iter().map(|(key,value)|(key,value.unwrap_or_default())).collect::<Vec<_>>();
    let raw=file_config_query(r,g,repo,path,&["--includes","-z","--get-regexp",CORE_RAW_PATTERN],b)?;
    for (key,value) in raw {
        let canonical=core_key(&key).ok_or_else(||malformed("Unexpected core config key"))?;
        // `--get-regexp -z` keeps a valueless record separate from an explicit
        // empty value. Git reads a valueless autocrlf as true and an explicit
        // empty value as false; `input` and other values stay verbatim.
        let value=match (canonical,value) {
            ("core.autocrlf",None)=>b"true".to_vec(),
            ("core.autocrlf",Some(value)) if value.is_empty()=>b"false".to_vec(),
            (_,Some(value))=>value,
            (_,None)=>Vec::new(),
        };
        records.push((key,value));
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use crate::types::{AppError,ErrorCode,ObjectFormat};
    use super::super::{Runner,GitExec,Repo,Budget};
    use super::super::test_common as common;
    use common::{RepoSnapshot,TestRepo};

    fn os_args(values:&[&str])->Vec<OsString>{values.iter().map(OsString::from).collect()}
    fn context(t:&TestRepo)->(Runner,GitExec,Repo) {
        let r=Runner::new();
        let g=super::super::discover_git(&r,&super::super::DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();
        let repo=t.repo(&r,&g);
        (r,g,repo)
    }
    fn load(t:&TestRepo,global:&[PathBuf])->Result<WorktreeGuard,AppError> {
        let (r,g,repo)=context(t);
        WorktreeGuard::load(&r,&g,&repo,global,&Budget::rpc())
    }
    fn has_config(args:&[OsString],key:&str,value:&str)->bool {
        let wanted=OsString::from(format!("{key}={value}"));let dash=OsString::from("-c");
        args.windows(2).any(|w|w[0]==dash&&w[1]==wanted)
    }
    fn config_count(args:&[OsString],key:&str)->usize {
        let prefix=format!("{key}=");
        args.iter().filter(|a|a.to_string_lossy().starts_with(&prefix)).count()
    }
    fn runtime_value(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,key:&str)->String {
        let out=super::super::strict_run(r,g,repo,&guard.guarded(&os_args(&["config","--get",key])),&[],1024,5,&Budget::rpc()).unwrap();
        assert_eq!(out.status,0,"config --get {key}: {}",String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim_end_matches('\n').to_owned()
    }

    #[test]
    fn filter_names_include_dotted_drivers() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.git(&["config","filter.lfs.clean","x"]);
        t.git(&["config","filter.a.b.smudge","y"]);
        let guard=load(&t,&[]).unwrap();
        for name in ["lfs","a.b"] {
            for (suffix,value) in [(".clean",""),(".smudge",""),(".process",""),(".required","false")] {
                let key=format!("filter.{name}{suffix}");
                assert_eq!(config_count(guard.args(),&key),1,"{key}");
                assert!(has_config(guard.args(),&key,value),"{key}={value}");
            }
        }
        assert_eq!(guard.args().iter().filter(|a|a.to_string_lossy().starts_with("filter.")).count(),8);
        assert!(guard.warnings().is_empty());
    }

    #[test]
    fn no_filters_yields_no_filter_args() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let guard=load(&t,&[]).unwrap();
        assert!(guard.args().iter().all(|a|!a.to_string_lossy().contains("filter.")));
        assert!(guard.warnings().is_empty());
    }

    #[test]
    fn filter_name_with_equals_is_unsupported() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let mut config=std::fs::read(t.root.join(".git/config")).unwrap();
        config.extend_from_slice(b"[filter \"a=b\"]\n\tclean = x\n");
        t.write(b".git/config",&config);
        let e=load(&t,&[]).unwrap_err();
        assert_eq!(e.code,ErrorCode::UnsupportedRepo);
    }

    #[test]
    fn global_data_items_mirrored_in_order() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"g1",b"[core]\n\texcludesFile = /first\n\tautocrlf = true\n");
        home.write(b"g2",b"[core]\n\texcludesFile = /second\n");
        let guard=load(&t,&[home.root.join("g1"),home.root.join("g2"),home.root.join("g3")]).unwrap();
        assert!(has_config(guard.args(),"core.excludesFile","/second"));
        assert!(has_config(guard.args(),"core.autocrlf","true"));
        assert_eq!(config_count(guard.args(),"core.excludesFile"),1);
        assert!(!guard.args().iter().any(|a|a.to_string_lossy().contains("/first")));
        assert!(guard.warnings().is_empty());
    }

    #[test]
    fn global_include_is_followed() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"g1",format!("[include]\n\tpath = {}\n",home.root.join("g2").display()).as_bytes());
        home.write(b"g2",b"[core]\n\teol = lf\n");
        let guard=load(&t,&[home.root.join("g1")]).unwrap();
        assert!(has_config(guard.args(),"core.eol","lf"));
        assert!(guard.warnings().is_empty());
    }

    #[test]
    fn repo_data_keys_are_not_overridden() {
        let global=b"[core]\n\texcludesFile = /global-excludes\n\tautocrlf = true\n\teol = crlf\n";
        for kind in ["config","include","includeIf","worktree"] {
            let t=TestRepo::new(ObjectFormat::Sha1);
            let (excludes,autocrlf,eol)=match kind {
                "config"=>{
                    let excludes=t.root.join("local-excludes").to_str().unwrap().to_owned();
                    t.git(&["config","core.excludesFile",&excludes]);
                    t.git(&["config","core.autocrlf","false"]);
                    t.git(&["config","core.eol","lf"]);
                    (excludes,"false","lf")
                },
                "include"=>{
                    let excludes=t.root.join("inc-excludes").to_str().unwrap().to_owned();
                    t.write(b"local.inc",format!("[core]\n\texcludesFile = {excludes}\n\tautocrlf = false\n\teol = lf\n").as_bytes());
                    let include=t.root.join("local.inc");
                    t.git(&["config","include.path",include.to_str().unwrap()]);
                    (excludes,"false","lf")
                },
                "includeIf"=>{
                    let excludes=t.root.join("if-excludes").to_str().unwrap().to_owned();
                    t.write(b"local-if",format!("[core]\n\texcludesFile = {excludes}\n\tautocrlf = false\n\teol = lf\n").as_bytes());
                    let mut config=std::fs::read(t.root.join(".git/config")).unwrap();
                    config.extend_from_slice(format!("[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",t.root.display(),t.root.join("local-if").display()).as_bytes());
                    t.write(b".git/config",&config);
                    (excludes,"false","lf")
                },
                _=>{
                    let excludes=t.root.join("wt-excludes").to_str().unwrap().to_owned();
                    t.git(&["config","extensions.worktreeConfig","true"]);
                    t.git(&["config","--worktree","core.excludesFile",&excludes]);
                    t.git(&["config","--worktree","core.autocrlf","false"]);
                    t.git(&["config","--worktree","core.eol","lf"]);
                    (excludes,"false","lf")
                },
            };
            let home=TestRepo::empty();
            home.write(b"global",global);
            let (r,g,repo)=context(&t);
            let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
            for key in ["core.excludesFile","core.autocrlf","core.eol"] {
                assert_eq!(config_count(guard.args(),key),0,"{kind} mirrored {key}");
            }
            assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.excludesFile"),excludes,"{kind}");
            assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),autocrlf,"{kind}");
            assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.eol"),eol,"{kind}");
        }

        let t=TestRepo::new(ObjectFormat::Sha1);
        t.git(&["config","core.excludesFile",""]);
        let home=TestRepo::empty();
        home.write(b"global",global);
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert_eq!(config_count(guard.args(),"core.excludesFile"),0,"explicit empty local value was mirrored");
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.excludesFile"),"");
    }

    #[test]
    fn global_implicit_autocrlf_mirrors_true() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\tautocrlf\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.autocrlf","true"));
        assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),"true");
        let out=super::super::strict_run(&r,&g,&repo,&guard.guarded(&os_args(&["status","--porcelain=v1","-z","--untracked-files=all","--ignore-submodules=dirty"])),&[],16*1024*1024,30,&Budget::rpc()).unwrap();
        assert_eq!(out.status,0,"{}",String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn global_empty_autocrlf_mirrors_false() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\tautocrlf =\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.autocrlf","false"));
        assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),"false");
    }

    #[test]
    fn global_autocrlf_input_is_not_treated_as_boolean() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\tautocrlf = input\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.autocrlf","input"));
        assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),"input");
    }

    #[test]
    fn global_duplicate_autocrlf_input_then_empty_mirrors_false() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\tautocrlf = input\n\tautocrlf =\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.autocrlf","false"));
        assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),"false");
    }

    #[test]
    fn global_duplicate_autocrlf_input_then_valueless_mirrors_true() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\tautocrlf = input\n\tautocrlf\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.autocrlf","true"));
        assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),"true");
    }

    #[test]
    fn global_autocrlf_include_uses_last_value() {
        for (main, included, expected) in [
            ("autocrlf = input\n", "autocrlf =\n", "false"),
            ("autocrlf =\n", "autocrlf = input\n", "input"),
        ] {
            let t=TestRepo::new(ObjectFormat::Sha1);
            let home=TestRepo::empty();
            home.write(b"included",format!("[core]\n\t{included}").as_bytes());
            home.write(b"global",format!("[core]\n\t{main}[include]\n\tpath = {}\n",home.root.join("included").display()).as_bytes());
            let (r,g,repo)=context(&t);
            let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
            assert!(has_config(guard.args(),"core.autocrlf",expected),"{main:?} + {included:?}");
            assert_eq!(config_count(guard.args(),"core.autocrlf"),1);
            assert!(guard.warnings().is_empty());
            assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.autocrlf"),expected);
        }
    }

    #[test]
    fn global_implicit_eol_mirrors_empty_value() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\teol\n");
        let (r,g,repo)=context(&t);
        let guard=WorktreeGuard::load(&r,&g,&repo,&[home.root.join("global")],&Budget::rpc()).unwrap();
        assert!(has_config(guard.args(),"core.eol",""));
        assert_eq!(config_count(guard.args(),"core.eol"),1);
        assert!(guard.warnings().is_empty());
        assert_eq!(runtime_value(&r,&g,&repo,&guard,"core.eol"),"");
    }

    #[test]
    fn nul_in_filter_subsection_is_rejected_before_git_truncates() {
        for section in [b"a\0b".as_slice(),b"a.clean\0b"] {
            let t=TestRepo::new(ObjectFormat::Sha1);
            t.write(b".gitattributes",b"* filter=a\n");
            t.write(b"f",b"one\n");
            t.commit("one");
            t.write(b"f",b"two\n");
            let mut config=std::fs::read(t.root.join(".git/config")).unwrap();
            config.extend_from_slice(b"[filter \"");
            config.extend_from_slice(section);
            config.extend_from_slice(b"\"]\n\tclean = /bin/true\n\trequired = true\n");
            assert!(config.contains(&0));
            t.write(b".git/config",&config);
            let keys=t.git_bytes(&[OsString::from("config"),OsString::from("--includes"),OsString::from("--name-only"),OsString::from("-z"),OsString::from("--get-regexp"),OsString::from("^filter\\.")]);
            assert!(!keys.is_empty(),"Git must accept the section and return its truncated key");
            let e=load(&t,&[]).unwrap_err();
            assert_eq!(e.code,ErrorCode::UnsupportedRepo);
        }
    }

    #[test]
    fn nul_in_worktree_filter_config_is_rejected() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.git(&["config","extensions.worktreeConfig","true"]);
        let mut config=std::fs::read(t.root.join(".git/config.worktree")).unwrap_or_default();
        config.extend_from_slice(b"[filter \"worktree\0hidden\"]\n\tclean = /bin/true\n");
        t.write(b".git/config.worktree",&config);
        let e=load(&t,&[]).unwrap_err();
        assert_eq!(e.code,ErrorCode::UnsupportedRepo);
    }

    #[test]
    fn nul_in_disabled_worktree_config_is_not_read() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b".git/config.worktree",b"[filter \"disabled\0hidden\"]\n\tclean = /bin/true\n");
        let guard=load(&t,&[]).unwrap();
        assert!(guard.args().iter().all(|a|!a.to_string_lossy().contains("filter.")));
        assert!(guard.warnings().is_empty());
    }

    #[test]
    fn nul_in_absolute_include_filter_config_is_rejected() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"absolute.inc",b"[filter \"absolute\0hidden\"]\n\tclean = /bin/true\n");
        let include=t.root.join("absolute.inc");
        t.git(&["config","include.path",include.to_str().unwrap()]);
        let e=load(&t,&[]).unwrap_err();
        assert_eq!(e.code,ErrorCode::UnsupportedRepo);
    }

    #[test]
    fn nul_in_relative_include_filter_config_is_rejected() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b".git/relative.inc",b"[filter \"relative\0hidden\"]\n\tclean = /bin/true\n");
        t.git(&["config","include.path","relative.inc"]);
        let e=load(&t,&[]).unwrap_err();
        assert_eq!(e.code,ErrorCode::UnsupportedRepo);
    }

    #[test]
    fn nul_in_nested_matching_includeif_filter_config_is_rejected() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"nested.inc",b"[filter \"nested\0hidden\"]\n\tclean = /bin/true\n");
        let nested=t.root.join("nested.inc");
        t.write(b"includeif.inc",format!("[include]\n\tpath = {}\n",nested.display()).as_bytes());
        let includeif=t.root.join("includeif.inc");
        let mut config=std::fs::read(t.root.join(".git/config")).unwrap();
        config.extend_from_slice(format!("[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",t.root.display(),includeif.display()).as_bytes());
        t.write(b".git/config",&config);
        let e=load(&t,&[]).unwrap_err();
        assert_eq!(e.code,ErrorCode::UnsupportedRepo);
    }

    #[test]
    fn global_value_with_newline_ignored() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        let home=TestRepo::empty();
        home.write(b"global",b"[core]\n\texcludesFile = \"a\\nb\"\n");
        let guard=load(&t,&[home.root.join("global")]).unwrap();
        assert_eq!(config_count(guard.args(),"core.excludesFile"),0);
        assert_eq!(guard.warnings().len(),1);
        assert_eq!(guard.warnings()[0].code,"globalConfigIgnored");
    }

    #[test]
    fn guarded_status_runs_no_helper() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b".gitattributes",b"* filter=hostile diff=hostile\n");
        t.write(b"f",b"one\n");
        t.commit("one");
        let sentinel=t.configure_hostile_helpers();
        t.write(b"f",b"two\n");
        let (r,g,repo)=context(&t);
        let before=RepoSnapshot::capture(&t);
        let config_path=t.root.join(".git/config");
        let base_config=std::fs::read(&config_path).unwrap();
        let helper=t.root.join("hostile-helper.sh");
        let helper=helper.to_str().unwrap();
        for var in ["clean","smudge","process"] {t.git(&["config",&format!("filter.hostile.{var}"),helper]);}
        t.git(&["config","filter.hostile.required","true"]);
        let hostile_config=std::fs::read(&config_path).unwrap();
        let guard=WorktreeGuard::load(&r,&g,&repo,&[],&Budget::rpc()).unwrap();
        let out=super::super::strict_run(&r,&g,&repo,&guard.guarded(&os_args(&["status","--porcelain=v1","-z","--untracked-files=all","--ignore-submodules=dirty"])),&[],16*1024*1024,30,&Budget::rpc()).unwrap();
        assert_eq!(out.status,0,"{}",String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.windows(5).any(|w|w==b" M f\0"),"{}",String::from_utf8_lossy(&out.stdout));
        assert!(!sentinel.exists(),"worktree guard executed a hostile filter");
        assert_eq!(std::fs::read(&config_path).unwrap(),hostile_config,"guard changed repository config");
        std::fs::write(&config_path,base_config).unwrap();
        assert_eq!(before,RepoSnapshot::capture(&t));
    }
}
