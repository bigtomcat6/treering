#![allow(dead_code)] // SP4 Task 5 building blocks are consumed by Task 6.
use std::{collections::HashSet,ffi::{OsStr,OsString},os::unix::ffi::OsStringExt,path::Path};
use crate::{exec::UserEnv,types::{AppError,ErrorCode,SignatureInfo,SignatureStatus,Warning}};
use super::{Budget,GitExec,Repo,Runner,config::{ConfigEntry,parse_config_list},process::ProcessOutput,strict_failed,strict_run};

const CONFIG_CAP:usize=1024*1024;
const CONFIG_SECONDS:u64=5;
const GLOBAL_PATTERN:&str=r"^gpg\.(program|openpgp\.program|x509\.program|ssh\.program|ssh\.allowedsignersfile|ssh\.revocationfile|mintrustlevel)$";
const DATA_PATTERN:&str=r"^gpg\.(ssh\.allowedsignersfile|ssh\.revocationfile|mintrustlevel)$";
const DATA_KEYS:[&str;3]=["gpg.ssh.allowedSignersFile","gpg.ssh.revocationFile","gpg.minTrustLevel"];

#[derive(Debug,PartialEq,Eq)]
pub(crate) struct VerifyEnv {pub(crate) args:Vec<OsString>,pub(crate) path:OsString}

fn malformed(message:&str)->AppError {AppError::new("",ErrorCode::ParseError,message,true)}
fn unknown_signature()->(Option<SignatureInfo>,Vec<Warning>) {
    (None,vec![Warning{code:"signatureUnknown".into(),message:"Git 报告的签名状态未知".into()}])
}
fn signature(status:SignatureStatus,signer:&[u8],key:&[u8])->SignatureInfo {
    SignatureInfo{status,signer:String::from_utf8_lossy(signer).into_owned(),key:String::from_utf8_lossy(key).into_owned()}
}
fn empty_signature(status:SignatureStatus)->SignatureInfo {signature(status,b"",b"")}

pub(crate) fn parse_commit_format(out:&[u8])->(Option<SignatureInfo>,Vec<Warning>) {
    let body=out.strip_suffix(b"\n").unwrap_or(out);
    let fields=body.split(|b|*b==0).collect::<Vec<_>>();
    if fields.len()!=3||fields[0].len()!=1 {return unknown_signature();}
    let status=match fields[0][0] {
        b'G'=>SignatureStatus::G,b'U'=>SignatureStatus::U,b'X'=>SignatureStatus::X,
        b'Y'=>SignatureStatus::Y,b'R'=>SignatureStatus::R,b'E'=>SignatureStatus::E,b'B'=>SignatureStatus::B,
        b'N'=>return (None,Vec::new()),
        _=>return unknown_signature(),
    };
    (Some(signature(status,fields[1],fields[2])),Vec::new())
}

pub(crate) fn parse_ssh_verify(exit_ok:bool,output:&str)->SignatureInfo {
    if output.contains("Could not verify signature") {return empty_signature(SignatureStatus::B);}
    if output.contains("gpg.ssh.allowedSignersFile") {return empty_signature(SignatureStatus::E);}
    let mut signed=None;
    let mut unsigned=None;
    for line in output.lines() {
        let line=line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest)=line.strip_prefix("Good \"git\" signature for ") {
            if let Some((signer,tail))=rest.split_once(" with ") {
                if let Some((algorithm,key))=tail.split_once(" key ") {
                    if !signer.is_empty()&&usable(algorithm)&&usable(key) {signed=Some((signer,key));}
                }
            }
        } else if let Some(rest)=line.strip_prefix("Good \"git\" signature with ") {
            if let Some((algorithm,key))=rest.split_once(" key ") {
                if usable(algorithm)&&usable(key) {unsigned=Some(key);}
            }
        }
    }
    match (signed,unsigned) {
        (Some((signer,key)),_) if exit_ok=>signature(SignatureStatus::G,signer.as_bytes(),key.as_bytes()),
        (Some(_),None)=>empty_signature(SignatureStatus::E),
        (_,Some(key))=>signature(SignatureStatus::U,b"",key.as_bytes()),
        _=>empty_signature(SignatureStatus::E),
    }
}
fn usable(value:&str)->bool {!value.is_empty()&&!value.chars().any(char::is_whitespace)}

pub(crate) fn parse_gnupg_status(stderr:&str)->SignatureInfo {
    let mut found=Vec::new();
    let mut undefined=false;
    for line in stderr.lines() {
        let Some(rest)=line.strip_prefix("[GNUPG:] ") else {continue;};
        let mut parts=rest.splitn(3,' ');
        let tag=parts.next().unwrap_or("");
        if tag=="TRUST_UNDEFINED"||tag=="TRUST_NEVER" {undefined=true;continue;}
        let status=match tag {
            "GOODSIG"=>SignatureStatus::G,"BADSIG"=>SignatureStatus::B,"ERRSIG"=>SignatureStatus::E,
            "EXPSIG"=>SignatureStatus::X,"EXPKEYSIG"=>SignatureStatus::Y,"REVKEYSIG"=>SignatureStatus::R,
            _=>continue,
        };
        let key=parts.next().unwrap_or("");
        let signer=if tag=="ERRSIG" {""} else {parts.next().unwrap_or("")};
        found.push((status,key,signer));
    }
    if found.len()!=1 {return empty_signature(SignatureStatus::E);}
    let (mut status,key,signer)=found.pop().unwrap();
    if status==SignatureStatus::G&&undefined {status=SignatureStatus::U;}
    signature(status,signer.as_bytes(),key.as_bytes())
}

fn no_records(o:&ProcessOutput)->bool {o.status==1&&o.stdout.is_empty()&&o.stderr.is_empty()}
fn file_entries(r:&Runner,g:&GitExec,repo:&Repo,path:&Path,b:&Budget)->Result<Vec<ConfigEntry>,AppError> {
    let args=[OsString::from("config"),OsString::from("--file"),path.as_os_str().to_owned(),OsString::from("--includes"),OsString::from("--path"),OsString::from("-z"),OsString::from("--get-regexp"),OsString::from(GLOBAL_PATTERN)];
    let out=strict_run(r,g,repo,&args,&[],CONFIG_CAP,CONFIG_SECONDS,b)?;
    if no_records(&out) {return Ok(Vec::new());}
    if out.status!=0 {return Err(strict_failed(&out));}
    parse_config_list(&out.stdout)
}
fn data_key(entry:&ConfigEntry)->Option<&'static str> {
    if entry.section!=b"gpg" {return None;}
    match (entry.subsection.as_deref(),entry.name.as_slice()) {
        (Some(b"ssh"),b"allowedsignersfile")=>Some("gpg.ssh.allowedSignersFile"),
        (Some(b"ssh"),b"revocationfile")=>Some("gpg.ssh.revocationFile"),
        (None,b"mintrustlevel")=>Some("gpg.minTrustLevel"),
        _=>None,
    }
}
fn repo_data_keys(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<HashSet<&'static str>,AppError> {
    let args=[OsString::from("config"),OsString::from("--includes"),OsString::from("--name-only"),OsString::from("-z"),OsString::from("--get-regexp"),OsString::from(DATA_PATTERN)];
    let out=strict_run(r,g,repo,&args,&[],CONFIG_CAP,CONFIG_SECONDS,b)?;
    if no_records(&out) {return Ok(HashSet::new());}
    if out.status!=0 {return Err(strict_failed(&out));}
    let body=out.stdout.strip_suffix(&[0]).ok_or_else(||malformed("Missing config key NUL"))?;
    let mut keys=HashSet::new();
    if body.is_empty() {return Err(malformed("Empty config record"));}
    for key in body.split(|b|*b==0) {
        if key.is_empty() {return Err(malformed("Empty config key"));}
        let key=if key.eq_ignore_ascii_case(b"gpg.ssh.allowedSignersFile") {"gpg.ssh.allowedSignersFile"}
            else if key.eq_ignore_ascii_case(b"gpg.ssh.revocationFile") {"gpg.ssh.revocationFile"}
            else if key.eq_ignore_ascii_case(b"gpg.minTrustLevel") {"gpg.minTrustLevel"}
            else {return Err(malformed("Unexpected gpg config key"));};
        keys.insert(key);
    }
    Ok(keys)
}
fn assignment(key:&str,value:&[u8])->OsString {
    let mut bytes=Vec::with_capacity(key.len()+1+value.len());
    bytes.extend_from_slice(key.as_bytes());bytes.push(b'=');bytes.extend_from_slice(value);
    OsString::from_vec(bytes)
}

const SIGNATURE_CAP:usize=64*1024;

pub(crate) fn commit_signature(r:&Runner,g:&GitExec,repo:&Repo,env:&VerifyEnv,oid:&str,b:&Budget)->Result<(Option<SignatureInfo>,Vec<Warning>),AppError> {
    let args=[OsString::from("log"),OsString::from("-1"),OsString::from("--no-walk"),OsString::from("--no-show-signature"),OsString::from("--format=%G?%x00%GS%x00%GK"),OsString::from(oid),OsString::from("--")];
    let out=super::history::run_verify(r,g,repo,env,&args,SIGNATURE_CAP,b)?;
    if out.status!=0 {return Err(strict_failed(&out));}
    // Signature diagnostics (missing principal list or executable) are expected
    // on stderr while %G? still reports N/E; only a failed object read is an error.
    Ok(parse_commit_format(&out.stdout))
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum SigKind {Ssh,Other}

pub(crate) fn tag_signature(r:&Runner,g:&GitExec,repo:&Repo,env:&VerifyEnv,tag_oid:&str,kind:SigKind,b:&Budget)->Result<SignatureInfo,AppError> {
    let args=[OsString::from("verify-tag"),OsString::from("--raw"),OsString::from(tag_oid)];
    let out=super::history::run_verify(r,g,repo,env,&args,SIGNATURE_CAP,b)?;
    // A nonzero verifier exit is data (unknown principal, tampered signature,
    // missing program), not a failed details read.
    let mut output=String::from_utf8_lossy(&out.stdout).into_owned();
    if !output.is_empty()&&!output.ends_with('\n') {output.push('\n');}
    output.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(match kind {
        SigKind::Ssh=>parse_ssh_verify(out.status==0,&output),
        SigKind::Other=>parse_gnupg_status(&output),
    })
}

pub(crate) fn verify_env(r:&Runner,g:&GitExec,repo:&Repo,user:&UserEnv,b:&Budget)->Result<VerifyEnv,AppError> {
    let defined=repo_data_keys(r,g,repo,b)?;
    let mut program=None;
    let mut x509=None;
    let mut ssh=None;
    let mut mirrored:Vec<(&'static str,Vec<u8>)>=Vec::new();
    for path in user.global_config_files() {
        match std::fs::metadata(&path) {
            Ok(_)=>{},
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>continue,
            Err(e)=>return Err(AppError::new("",ErrorCode::RepoUnavailable,&format!("无法读取全局 Git 配置：{e}"),true)),
        }
        for entry in file_entries(r,g,repo,&path,b)? {
            let value=entry.value.as_deref();
            if value.is_some_and(|value|value.contains(&b'\n')) {continue;}
            if let Some(key)=data_key(&entry) {
                if defined.contains(key) {continue;}
                let value=value.unwrap_or_default().to_vec();
                if let Some(existing)=mirrored.iter_mut().find(|(name,_)|*name==key) {existing.1=value;} else {mirrored.push((key,value));}
                continue;
            }
            if entry.section!=b"gpg" {continue;}
            let slot=match (entry.subsection.as_deref(),entry.name.as_slice()) {
                (None,b"program")|(Some(b"openpgp"),b"program")=>&mut program,
                (Some(b"x509"),b"program")=>&mut x509,
                (Some(b"ssh"),b"program")=>&mut ssh,
                _=>continue,
            };
            if let Some(value)=value {*slot=Some(value.to_vec());}
        }
    }
    let mut args=Vec::new();
    let program=program.unwrap_or_else(||b"gpg".to_vec());
    let x509=x509.unwrap_or_else(||b"gpgsm".to_vec());
    let ssh=ssh.unwrap_or_else(||b"ssh-keygen".to_vec());
    for (key,value) in [("gpg.program",&program),("gpg.openpgp.program",&program),("gpg.x509.program",&x509),("gpg.ssh.program",&ssh)] {
        args.push(OsString::from("-c"));args.push(assignment(key,value));
    }
    for key in DATA_KEYS {
        if let Some((_,value))=mirrored.iter().find(|(name,_)|*name==key) {
            args.push(OsString::from("-c"));args.push(assignment(key,value));
        }
    }
    let path=user.var("PATH").filter(|value|!value.is_empty()).map(OsStr::to_owned).unwrap_or_else(||OsString::from("/usr/bin:/bin"));
    Ok(VerifyEnv{args,path})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use crate::{exec::UserEnv,types::{ObjectFormat,SignatureInfo,SignatureStatus}};
    use super::super::{Budget,GitExec,Repo,Runner,discover_git,DiscoveryEnv};
    use super::super::process::GIT_ARGS;
    use super::super::test_common as common;

    fn context()->(common::TestRepo,Runner,GitExec,Repo) {
        let t=common::TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        let r=Runner::new();
        let g=discover_git(&r,&DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();
        let repo=t.repo(&r,&g);
        (t,r,g,repo)
    }
    fn single_global(home:&common::TestRepo,body:&[u8])->UserEnv {
        let path=home.root.join("gitconfig");
        std::fs::write(&path,body).unwrap();
        UserEnv::for_test(&home.root,&path,&common::git_binary())
    }
    fn two_globals(home:&common::TestRepo,first:&[u8],second:&[u8])->UserEnv {
        home.write(b"xdg/git/config",first);
        home.write(b".gitconfig",second);
        let vars=vec![
            (OsString::from("HOME"),home.root.as_os_str().to_owned()),
            (OsString::from("XDG_CONFIG_HOME"),home.root.join("xdg").into_os_string()),
            (OsString::from("PATH"),OsString::from("/fixture/bin:/usr/bin:/bin")),
        ];
        UserEnv::from_vars(vars,&[])
    }
    fn args(env:&VerifyEnv)->Vec<String> { env.args.iter().map(|v|v.to_string_lossy().into_owned()).collect() }
    fn has_config(env:&VerifyEnv,key:&str,value:&str)->bool {
        let wanted=OsString::from(format!("{key}={value}"));let dash=OsString::from("-c");
        env.args.windows(2).any(|w|w[0]==dash&&w[1]==wanted)
    }
    fn config_count(env:&VerifyEnv,key:&str)->usize {
        let prefix=format!("{key}=");
        env.args.iter().filter(|a|a.to_string_lossy().starts_with(&prefix)).count()
    }
    fn append_config(t:&common::TestRepo,body:&str) {
        let path=t.root.join(".git/config");
        let mut config=std::fs::read(&path).unwrap();
        config.extend_from_slice(body.as_bytes());
        t.write(b".git/config",&config);
    }
    fn setup_repo_key(t:&common::TestRepo,kind:&str) {
        match kind {
            "local"=>{
                t.git(&["config","gpg.ssh.allowedSignersFile","local-as"]);
                t.git(&["config","gpg.ssh.revocationFile",""]);
                t.git(&["config","gpg.program","local-gpg"]);
                t.git(&["config","gpg.openpgp.program","local-openpgp"]);
                t.git(&["config","gpg.ssh.program","local-ssh"]);
            },
            "include"=>{
                t.write(b"included",b"[gpg \"ssh\"]\n\tallowedSignersFile = local-as\n\trevocationFile =\n[gpg]\n\tprogram = local-gpg\n[gpg \"ssh\"]\n\tprogram = local-ssh\n");
                append_config(t,&format!("[include]\n\tpath = {}\n",t.root.join("included").display()));
            },
            "includeIf"=>{
                t.write(b"included-if",b"[gpg \"ssh\"]\n\tallowedSignersFile = local-as\n\trevocationFile =\n[gpg]\n\tprogram = local-gpg\n[gpg \"ssh\"]\n\tprogram = local-ssh\n");
                append_config(t,&format!("[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",t.root.display(),t.root.join("included-if").display()));
            },
            "worktree"=>{
                t.git(&["config","extensions.worktreeConfig","true"]);
                t.git(&["config","--worktree","gpg.ssh.allowedSignersFile","local-as"]);
                t.git(&["config","--worktree","gpg.ssh.revocationFile",""]);
                t.git(&["config","--worktree","gpg.program","local-gpg"]);
                t.git(&["config","--worktree","gpg.openpgp.program","local-openpgp"]);
                t.git(&["config","--worktree","gpg.ssh.program","local-ssh"]);
            },
            _=>unreachable!(),
        }
    }

    #[test]
    fn gnupg_status_mapping() {
        let good=parse_gnupg_status("[GNUPG:] GOODSIG ABCD Alice <a@x>\n");
        assert_eq!(good.status,SignatureStatus::G);
        assert_eq!(good.key,"ABCD");
        assert_eq!(good.signer,"Alice <a@x>");
        for trust in ["TRUST_UNDEFINED","TRUST_NEVER"] {
            let output=format!("[GNUPG:] GOODSIG ABCD Alice <a@x>\n[GNUPG:] {trust}\n");
            let info=parse_gnupg_status(&output);
            assert_eq!(info.status,SignatureStatus::U,"{trust}");
            assert_eq!(info.key,"ABCD");
            assert_eq!(info.signer,"Alice <a@x>");
        }
        assert_eq!(parse_gnupg_status("[GNUPG:] GOODSIG ABCD Alice <a@x>\n[GNUPG:] TRUST_FULLY\n").status,SignatureStatus::G);
        assert_eq!(parse_gnupg_status("[GNUPG:] BADSIG K S\n").status,SignatureStatus::B);
        let errors=parse_gnupg_status("[GNUPG:] ERRSIG K 1 8 00 1700000000 9\n");
        assert_eq!(errors.status,SignatureStatus::E);
        assert_eq!(errors.key,"K");
        assert_eq!(errors.signer,"");
        assert_eq!(parse_gnupg_status("[GNUPG:] EXPSIG K S\n").status,SignatureStatus::X);
        assert_eq!(parse_gnupg_status("[GNUPG:] EXPKEYSIG K S\n").status,SignatureStatus::Y);
        assert_eq!(parse_gnupg_status("[GNUPG:] REVKEYSIG K S\n").status,SignatureStatus::R);
        assert_eq!(parse_gnupg_status("[GNUPG:] GOODSIG A One\n[GNUPG:] BADSIG B Two\n").status,SignatureStatus::E);
        assert_eq!(parse_gnupg_status("[GNUPG:] GOODSIG A One\n[GNUPG:] GOODSIG B Two\n").status,SignatureStatus::E);
        let none=parse_gnupg_status("garbage\nnot [GNUPG:] BADSIG K S\n");
        assert_eq!(none.status,SignatureStatus::E);
        assert_eq!(none.key,"");
        assert_eq!(none.signer,"");
    }

    #[test]
    fn ssh_verify_mapping() {
        let good=parse_ssh_verify(true,"Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc\n");
        assert_eq!(good.status,SignatureStatus::G);
        assert_eq!(good.signer,"alice@example.invalid");
        assert_eq!(good.key,"SHA256:abc");
        let unknown=parse_ssh_verify(true,"Good \"git\" signature with ED25519 key SHA256:abc\n");
        assert_eq!(unknown.status,SignatureStatus::U);
        assert_eq!(unknown.signer,"");
        assert_eq!(unknown.key,"SHA256:abc");
        let principal=parse_ssh_verify(false,"Good \"git\" signature with ED25519 key SHA256:abc\nNo principal matched.\n");
        assert_eq!(principal.status,SignatureStatus::U);
        assert_eq!(principal.signer,"");
        assert_eq!(principal.key,"SHA256:abc");
        let unconfigured=parse_ssh_verify(false,"fatal: gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification\n");
        assert_eq!(unconfigured.status,SignatureStatus::E);
        let bad=parse_ssh_verify(true,"Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc\nCould not verify signature\ngpg.ssh.allowedSignersFile\n");
        assert_eq!(bad.status,SignatureStatus::B);
        let signer_failed=parse_ssh_verify(false,"Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc\n");
        assert_eq!(signer_failed.status,SignatureStatus::E);
        assert_eq!(parse_ssh_verify(false,"").status,SignatureStatus::E);
        assert_eq!(parse_ssh_verify(true,"Verified something else\n").status,SignatureStatus::E);
    }

    #[test]
    fn commit_format_mapping() {
        assert_eq!(parse_commit_format(b"G\0Alice\0K"),(Some(SignatureInfo{status:SignatureStatus::G,signer:"Alice".into(),key:"K".into()}),Vec::new()));
        assert_eq!(parse_commit_format(b"G\0Alice\0K\n").0.unwrap().status,SignatureStatus::G);
        let (none,warnings)=parse_commit_format(b"N\0\0");
        assert!(none.is_none());
        assert!(warnings.is_empty());
        for bad in [b"Q\0\0".as_slice(),b"G\0Alice".as_slice(),b"G\0Alice\0K\0extra"] {
            let (none,warnings)=parse_commit_format(bad);
            assert!(none.is_none(),"{:?}",String::from_utf8_lossy(bad));
            assert_eq!(warnings.iter().map(|w|w.code.as_str()).collect::<Vec<_>>(),vec!["signatureUnknown"],"{:?}",String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn verify_env_programs() {
        let (_t,r,g,repo)=context();
        let home=common::TestRepo::empty();
        let user=UserEnv::for_test(&home.root,&home.root.join("missing"),&common::git_binary());
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert_eq!(args(&env),vec![
            "-c","gpg.program=gpg","-c","gpg.openpgp.program=gpg","-c","gpg.x509.program=gpgsm","-c","gpg.ssh.program=ssh-keygen",
        ]);
        assert_eq!(env.path,user.var("PATH").unwrap().to_owned());

        let home=common::TestRepo::empty();
        let user=two_globals(&home,b"[gpg]\n\tprogram = /a/gpg\n",b"[gpg \"openpgp\"]\n\tprogram = /b/gpg\n[gpg \"ssh\"]\n\tprogram = /b/ssh-keygen\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.program","/b/gpg"));
        assert!(has_config(&env,"gpg.openpgp.program","/b/gpg"));
        assert!(has_config(&env,"gpg.x509.program","gpgsm"));
        assert!(has_config(&env,"gpg.ssh.program","/b/ssh-keygen"));
        assert_eq!(env.path,user.var("PATH").unwrap().to_owned());

        let home=common::TestRepo::empty();
        home.write(b"included",b"[gpg \"openpgp\"]\n\tprogram = /included/gpg\n");
        let user=single_global(&home,format!("[gpg]\n\tprogram = /first/gpg\n[include]\n\tpath = {}\n",home.root.join("included").display()).as_bytes());
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.program","/included/gpg"));

        let home=common::TestRepo::empty();
        let user=single_global(&home,b"[gpg \"openpgp\"]\n\tprogram = /second/gpg\n[gpg]\n\tprogram = /last/gpg\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.program","/last/gpg"));
    }

    #[test]
    fn verify_env_mirrors_data_keys() {
        let (t,r,g,repo)=context();
        let home=common::TestRepo::empty();
        let body=b"[gpg \"ssh\"]\n\tallowedSignersFile = ~/allowed\n\trevocationFile = /global/revoked\n[gpg]\n\tminTrustLevel = marginal\n";
        let user=single_global(&home,body);
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(env.args.iter().any(|a|a.to_string_lossy().ends_with("/allowed")),"tilde in a global path must be expanded");
        assert!(has_config(&env,"gpg.ssh.revocationFile","/global/revoked"));
        assert!(has_config(&env,"gpg.minTrustLevel","marginal"));

        let home=common::TestRepo::empty();
        let user=two_globals(&home,b"[gpg \"ssh\"]\n\tallowedSignersFile = /first\n",b"[gpg \"ssh\"]\n\tallowedSignersFile = /second\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.ssh.allowedSignersFile","/second"));
        assert_eq!(config_count(&env,"gpg.ssh.allowedSignersFile"),1);

        t.git(&["config","gpg.ssh.allowedSignersFile","local-as"]);
        let user=single_global(&home,body);
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert_eq!(config_count(&env,"gpg.ssh.allowedSignersFile"),0);
        assert_eq!(config_count(&env,"gpg.ssh.revocationFile"),1);
        assert_eq!(config_count(&env,"gpg.minTrustLevel"),1);
    }

    #[test]
    fn verify_env_respects_repo_local_include_includeif_and_worktree() {
        let global=b"[gpg]\n\tprogram = /global/gpg\n\tminTrustLevel = marginal\n[gpg \"ssh\"]\n\tprogram = /global/ssh-keygen\n\tallowedSignersFile = /global/allowed\n\trevocationFile = /global/revoked\n";
        for kind in ["local","include","includeIf","worktree"] {
            let (t,r,g,repo)=context();
            setup_repo_key(&t,kind);
            let home=common::TestRepo::empty();
            let user=single_global(&home,global);
            let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
            assert_eq!(config_count(&env,"gpg.ssh.allowedSignersFile"),0,"{kind}");
            assert_eq!(config_count(&env,"gpg.ssh.revocationFile"),0,"{kind}");
            assert_eq!(config_count(&env,"gpg.minTrustLevel"),1,"{kind}");
            assert!(has_config(&env,"gpg.minTrustLevel","marginal"),"{kind}");
            assert!(has_config(&env,"gpg.program","/global/gpg"),"{kind}");
            assert!(has_config(&env,"gpg.ssh.program","/global/ssh-keygen"),"{kind}");
            assert!(!env.args.iter().any(|a|a.to_string_lossy().contains("local-")),"{kind} used a repository program");
        }
    }

    #[test]
    fn verify_env_global_data_ignores_newline_values() {
        let (_t,r,g,repo)=context();
        let home=common::TestRepo::empty();
        let user=single_global(&home,b"[gpg \"ssh\"]\n\tallowedSignersFile = \"first\\nsecond\"\n[gpg]\n\tminTrustLevel = marginal\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert_eq!(config_count(&env,"gpg.ssh.allowedSignersFile"),0);
        assert_eq!(config_count(&env,"gpg.minTrustLevel"),1);
    }

    #[test]
    fn verify_env_global_programs_ignore_newline_values() {
        let (_t,r,g,repo)=context();
        for (body,key,expected) in [
            (&b"[gpg]\n\tprogram = /good/gpg\n\tprogram = \"bad\\ngpg\"\n"[..],"gpg.program","/good/gpg"),
            (&b"[gpg \"openpgp\"]\n\tprogram = /good/openpgp\n\tprogram = \"bad\\nopenpgp\"\n"[..],"gpg.openpgp.program","/good/openpgp"),
            (&b"[gpg \"x509\"]\n\tprogram = /good/gpgsm\n\tprogram = \"bad\\ngpgsm\"\n"[..],"gpg.x509.program","/good/gpgsm"),
            (&b"[gpg \"ssh\"]\n\tprogram = /good/ssh-keygen\n\tprogram = \"bad\\nssh-keygen\"\n"[..],"gpg.ssh.program","/good/ssh-keygen"),
        ] {
            let home=common::TestRepo::empty();
            let user=single_global(&home,body);
            let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
            assert!(has_config(&env,key,expected),"{key}");
            assert!(!env.args.iter().any(|a|a.to_string_lossy().contains("bad")),"{key} kept a newline value");
        }

        let home=common::TestRepo::empty();
        let user=single_global(&home,b"[gpg \"ssh\"]\n\tallowedSignersFile = /good/allowed\n\tallowedSignersFile = \"bad\\nallowed\"\n\trevocationFile = /good/revoked\n\trevocationFile = \"bad\\nrevoked\"\n[gpg]\n\tminTrustLevel = marginal\n\tminTrustLevel = \"bad\\nmarginal\"\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.ssh.allowedSignersFile","/good/allowed"));
        assert!(has_config(&env,"gpg.ssh.revocationFile","/good/revoked"));
        assert!(has_config(&env,"gpg.minTrustLevel","marginal"));
        assert_eq!(config_count(&env,"gpg.ssh.allowedSignersFile"),1);
        assert_eq!(config_count(&env,"gpg.ssh.revocationFile"),1);
        assert_eq!(config_count(&env,"gpg.minTrustLevel"),1);

        let home=common::TestRepo::empty();
        let user=two_globals(&home,
            b"[gpg]\n\tprogram = /first/gpg\n[gpg \"x509\"]\n\tprogram = /first/gpgsm\n[gpg \"ssh\"]\n\tprogram = /first/ssh-keygen\n",
            b"[gpg]\n\tprogram = \"bad\\ngpg\"\n[gpg \"openpgp\"]\n\tprogram = \"bad\\nopenpgp\"\n[gpg \"x509\"]\n\tprogram = \"bad\\ngpgsm\"\n[gpg \"ssh\"]\n\tprogram = \"bad\\nssh-keygen\"\n");
        let env=verify_env(&r,&g,&repo,&user,&Budget::rpc()).unwrap();
        assert!(has_config(&env,"gpg.program","/first/gpg"));
        assert!(has_config(&env,"gpg.openpgp.program","/first/gpg"));
        assert!(has_config(&env,"gpg.x509.program","/first/gpgsm"));
        assert!(has_config(&env,"gpg.ssh.program","/first/ssh-keygen"));
        assert!(!env.args.iter().any(|a|a.to_string_lossy().contains("bad")),"a later global file must not override with a newline value");
    }

    #[test]
    fn run_verify_uses_user_path_and_keeps_strict_read_environment() {
        let t=common::TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        let r=Runner::new();
        let real=discover_git(&r,&DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();
        let repo=t.repo(&r,&real);
        let script=t.executable(b"inspect-git",b"#!/bin/sh\nprintf 'PATH=%s\\n' \"$PATH\"\nprintf 'GIT_CONFIG_GLOBAL=%s\\n' \"$GIT_CONFIG_GLOBAL\"\nprintf 'GIT_CONFIG_NOSYSTEM=%s\\n' \"$GIT_CONFIG_NOSYSTEM\"\nprintf 'GIT_ATTR_NOSYSTEM=%s\\n' \"$GIT_ATTR_NOSYSTEM\"\nprintf 'GIT_TERMINAL_PROMPT=%s\\n' \"$GIT_TERMINAL_PROMPT\"\nprintf 'LC_ALL=%s\\n' \"$LC_ALL\"\nfor arg do printf 'ARG=%s\\n' \"$arg\"; done\n");
        let fake=GitExec{path:script,version:"fixture".into()};
        let home=common::TestRepo::empty();
        let user=single_global(&home,b"");
        let env=verify_env(&r,&real,&repo,&user,&Budget::rpc()).unwrap();
        let out=super::super::history::run_verify(&r,&fake,&repo,&env,&[OsString::from("status")],64*1024,&Budget::rpc()).unwrap();
        assert_eq!(out.status,0);
        let text=String::from_utf8(out.stdout).unwrap();
        let lines=text.lines().collect::<Vec<_>>();
        let value=|key:&str|lines.iter().find_map(|line|line.strip_prefix(&format!("{key}="))).unwrap();
        assert_eq!(value("PATH"),env.path.to_string_lossy());
        assert_eq!(value("GIT_CONFIG_GLOBAL"),"/dev/null");
        assert_eq!(value("GIT_CONFIG_NOSYSTEM"),"1");
        assert_eq!(value("GIT_ATTR_NOSYSTEM"),"1");
        assert_eq!(value("GIT_TERMINAL_PROMPT"),"0");
        assert_eq!(value("LC_ALL"),"C");
        let actual=lines.iter().filter_map(|line|line.strip_prefix("ARG=")).collect::<Vec<_>>();
        let mut expected=GIT_ARGS.iter().map(|v|v.to_string()).collect::<Vec<_>>();
        expected.extend(args(&env));
        expected.push("status".into());
        assert_eq!(actual,expected.iter().map(String::as_str).collect::<Vec<_>>());
    }
}
