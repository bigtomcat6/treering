#![allow(dead_code)]
use std::{ffi::OsString, path::PathBuf, process::Command, sync::atomic::{AtomicUsize, Ordering}};
use std::os::unix::ffi::OsStringExt;
use treering_core::{git::{Runner, Budget, GitExec, Repo, discover_repo}, types::ObjectFormat};
static NEXT: AtomicUsize = AtomicUsize::new(0);
static OWNED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// The only test path to an open repository: register -> scan current generation
/// -> take the project-root leaf -> explicit open. Drop/picker never auto-open.
pub fn add_and_scan(service:&treering_core::service::Service,path:&std::path::Path)->Result<(treering_core::types::ProjectSnapshot,String),treering_core::types::AppError> {
    let project_id=match service.add_selected(&service.begin_picker()?,path)? {
        treering_core::types::AddProjectResult::Added {project_id,..}=>project_id,
        treering_core::types::AddProjectResult::Cancelled {}=>return Err(treering_core::types::AppError::new("",treering_core::types::ErrorCode::Cancelled, "picker cancelled", false)),
    };
    let lease=service.begin_project_operation()?;
    let list=service.list_projects(&lease,None)?;
    let project=list.list.projects.iter().find(|project|project.project_id==project_id).expect("project in list");
    let scan=service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
        request_id:"refresh".into(),project_id:project_id.clone(),expected_generation:project.scan.generation,
    })?;
    let snapshot=service.refresh_project_tree(scan)?;
    Ok((snapshot,project_id))
}

pub fn root_leaf(snapshot:&treering_core::types::ProjectSnapshot)->String {
    snapshot.tree.as_ref().expect("project tree").repositories.iter()
        .find(|repository|repository.is_project_root).expect("registered repo root").repository_id.clone()
}

pub fn add_and_open(service:&treering_core::service::Service,path:&std::path::Path)->Result<treering_core::types::RepoInfo,treering_core::types::AppError> {
    let (snapshot,project_id)=add_and_scan(service,path)?;
    let root=root_leaf(&snapshot);
    Ok(service.open_project(&service.begin_open(&project_id,&root)?)?.repo)
}

/// Keep independent application data alive for the real Service, outside every repo snapshot.
pub struct TestService {service:treering_core::service::Service,_data:TestRepo}
impl TestService {
    pub fn list_projects(&self)->Result<treering_core::types::ProjectSnapshot,treering_core::types::AppError> {
        self.service.list_projects(&self.service.begin_project_operation()?,None)
    }
    pub fn remove_project(&self,id:&str)->Result<treering_core::types::ProjectSnapshot,treering_core::types::AppError> {
        self.service.remove_project(&self.service.begin_project_operation()?,id)
    }
    pub fn reorder_projects(&self,order:&[String])->Result<treering_core::types::ProjectSnapshot,treering_core::types::AppError> {
        self.service.reorder_projects(&self.service.begin_project_operation()?,None,order)
    }
    pub fn reorder_repositories(&self,project_id:&str,order:&[String])->Result<treering_core::types::ProjectSnapshot,treering_core::types::AppError> {
        self.service.reorder_projects(&self.service.begin_project_operation()?,Some(project_id),order)
    }
    pub fn refresh(&self,project_id:&str)->treering_core::types::ProjectSnapshot {
        let list=self.list_projects().unwrap();
        let project=list.list.projects.iter().find(|project|project.project_id==project_id).expect("project in list");
        let lease=self.service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
            request_id:"refresh".into(),project_id:project_id.into(),expected_generation:project.scan.generation,
        }).unwrap();
        self.service.refresh_project_tree(lease).unwrap()
    }
    pub fn add_and_open(&self,path:&std::path::Path)->Result<treering_core::types::RepoInfo,treering_core::types::AppError> {
        add_and_open(&self.service,path)
    }
    pub fn new(runner:Runner,environment:treering_core::git::DiscoveryEnv)->Self {
        let data=TestRepo::empty();let service=treering_core::service::Service::new(runner,environment);
        service.bind_project_tree_paths(
            data.root.join("private/project-tree.json"),
            data.root.join("private/projects.json"),
        ).unwrap();Self {service,_data:data}
    }
}
impl std::ops::Deref for TestService {type Target=treering_core::service::Service;fn deref(&self)->&Self::Target {&self.service}}
impl std::ops::DerefMut for TestService {fn deref_mut(&mut self)->&mut Self::Target {&mut self.service}}

/// One opened repository plus the isolated user environment write actions need.
/// Opening performs a real history read so every action starts from a snapshot.
pub struct ActionFixture {
    pub service: TestService, pub repo: treering_core::types::RepoInfo,
    pub history: treering_core::types::HistoryResult, pub home: TestRepo, pub global_config: PathBuf,
    pub graph: Option<treering_core::types::GraphResult>,
}
impl ActionFixture {
    fn initial(repo: &treering_core::types::RepoInfo) -> treering_core::types::LoadHistoryRequest {
        treering_core::types::LoadHistoryRequest::Initial {request_id:"history".into(),repo_id:repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}
    }
    pub fn open(t: &TestRepo) -> Self {
        Self::open_with_discovery(t, treering_core::git::DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]})
    }
    pub fn open_with_discovery(t: &TestRepo, discovery: treering_core::git::DiscoveryEnv) -> Self {
        let home = TestRepo::empty();
        let global_config = home.root.join("gitconfig");
        std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
        let service = TestService::new(Runner::new(), discovery);
        service.set_user_env(treering_core::exec::UserEnv::for_test(&home.root,&global_config,&git_binary()));
        assert_eq!(service.bootstrap().unwrap().git, treering_core::types::GitState::Ready);
        let repo = service.add_and_open(&t.root).unwrap();
        let history = service.history(Self::initial(&repo)).unwrap();
        Self {service,repo,history,home,global_config,graph:None}
    }
    pub fn open_graph(t: &TestRepo) -> Self {
        let mut f = Self::open(t);
        f.refresh_graph();
        f
    }
    pub fn refresh_graph(&mut self) {
        self.graph = Some(load_graph(&self.service, &self.repo.repo_id, treering_core::types::GraphSelection::All, graph_options(), 100));
    }
    pub fn stash_id(&self, index: usize) -> String {
        let selector = format!("refs/stash@{{{index}}}");
        self.graph.as_ref().unwrap_or_else(|| panic!("no graph query")).commits.iter()
            .find_map(|c| c.stash.as_ref().filter(|s| s.selector == selector).map(|s| s.stash_id.clone()))
            .unwrap_or_else(|| panic!("missing stash {selector}"))
    }
    pub fn run_on_graph(&self, action: treering_core::types::Action) -> Result<treering_core::types::ActionResult, treering_core::types::AppError> {
        let graph = self.graph.as_ref().expect("no graph query");
        self.service.run_action(treering_core::types::RunActionRequest {
            request_id:"act".into(),repo_id:self.repo.repo_id.clone(),query_id:graph.query_id.clone(),action,
        })
    }
    pub fn refresh(&mut self) {
        self.history = self.service.history(treering_core::types::LoadHistoryRequest::Refresh {
            request_id:"refresh".into(),repo_id:self.repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true,
        }).unwrap();
    }
    pub fn ref_id(&self, name: &str, kind: treering_core::types::RefType) -> String {
        self.history.refs.iter().find(|r|r.name==name&&r.r#type==kind).unwrap_or_else(||panic!("missing ref {name}")).ref_id.clone()
    }
    pub fn run(&self, action: treering_core::types::Action) -> Result<treering_core::types::ActionResult, treering_core::types::AppError> {
        self.service.run_action(treering_core::types::RunActionRequest {
            request_id:"act".into(),repo_id:self.repo.repo_id.clone(),query_id:self.history.query_id.clone(),action,
        })
    }
}

/// A local bare repository exposed as `origin`, plus the opened action fixture.
/// Fixture Git is only ever pushed to this test-owned bare path.
pub struct RemoteFixture { pub actions: ActionFixture, pub bare: TestRepo }
impl RemoteFixture {
    pub fn open(t: &TestRepo) -> Self {
        let bare = TestRepo::empty();
        bare.git(&["init", "--bare", "--initial-branch=main"]);
        t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
        t.git(&["push", "origin", "main"]);
        Self { actions: ActionFixture::open(t), bare }
    }
}

pub fn graph_options() -> treering_core::types::GraphOptions {
    treering_core::types::GraphOptions {
        order: treering_core::types::GraphOrder::Date, first_parent: false, include_reflogs: false,
        show_remote_branches: true, hidden_remotes: Vec::new(), show_remote_heads: true,
        show_tags: true, show_commits_only_referenced_by_tags: true, show_stashes: true,
        show_uncommitted: true, show_untracked: true, use_mailmap: false,
        timestamp_source: treering_core::types::TimestampSource::Author,
    }
}
pub fn load_graph(s: &treering_core::service::Service, repo_id: &str, selection: treering_core::types::GraphSelection, options: treering_core::types::GraphOptions, count: usize) -> treering_core::types::GraphResult {
    s.load_graph(treering_core::types::LoadGraphRequest::Load {
        request_id: "g".into(), repo_id: repo_id.into(), selection, options, count,
    }).unwrap()
}

pub fn node_binary() -> PathBuf {
    let default = if cfg!(target_os = "linux") { "/usr/bin/node" } else { "/opt/homebrew/bin/node" };
    let p = std::env::var_os("TEST_NODE").map(PathBuf::from).unwrap_or_else(|| default.into());
    assert!(p.is_absolute() && p.is_file(), "TEST_NODE must be an existing absolute executable");
    p
}
pub fn git_binary() -> PathBuf {
    let default = if cfg!(target_os = "linux") { "/usr/bin/git" } else { "/opt/homebrew/bin/git" };
    let p = std::env::var_os("TEST_GIT").map(PathBuf::from).unwrap_or_else(|| default.into());
    assert!(p.is_absolute() && p.is_file(), "TEST_GIT must be an existing absolute executable");
    let out = git_command(&p).arg("--version").current_dir("/").output().unwrap();
    assert!(out.status.success());
    let v = String::from_utf8(out.stdout).unwrap();
    let nums: Vec<u32> = v.trim().strip_prefix("git version ").unwrap().split('.').take(2).map(|n| n.parse().unwrap()).collect();
    assert!(nums.as_slice() >= [2,47].as_slice(), "Git >=2.47 required: {v}");
    std::fs::canonicalize(p).unwrap()
}
fn git_command(p:&std::path::Path)->Command {
    let mut c=Command::new(p);
    for (k,_) in std::env::vars_os() {if k.as_encoded_bytes().starts_with(b"GIT_") {c.env_remove(k);}}
    c.env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL","/dev/null").env("GIT_ATTR_NOSYSTEM","1").env("GIT_TERMINAL_PROMPT","0").env("LC_ALL","C");
    c
}
fn assert_metadata_owned(metadata:&std::path::Path) {
    let metadata=std::fs::canonicalize(metadata).unwrap();
    let owned=OWNED.lock().unwrap().iter().any(|p|metadata.starts_with(p));
    assert!(owned,"fixture Git metadata is not test-owned: {metadata:?}");
    let common=match std::fs::read(metadata.join("commondir")) {
        Ok(bytes)=>{let bytes=bytes.strip_suffix(b"\n").unwrap_or(&bytes);std::fs::canonicalize(metadata.join(OsString::from_vec(bytes.to_vec()))).unwrap()},
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>metadata.clone(),
        Err(e)=>panic!("fixture commondir unavailable: {e}"),
    };
    let owned=OWNED.lock().unwrap().iter().any(|p|common.starts_with(p));
    assert!(owned,"fixture Git common metadata is not test-owned: {common:?}");
}
pub struct TestRepo { pub root: PathBuf, owned: PathBuf }
impl TestRepo {
    /// Exclusive-create one uniquely named owned fixture root. A pre-existing
    /// directory is never adopted or removed: `create_dir` is the only mutating
    /// call, so a collision can only retry with a new id. Returns `AlreadyExists`
    /// unchanged so the caller/loop can decide, and never registers a path it did
    /// not itself create.
    fn try_empty_at(p: PathBuf) -> std::io::Result<Self> {
        match std::fs::create_dir(&p) {
            Ok(()) => { let p=std::fs::canonicalize(p).unwrap(); OWNED.lock().unwrap().push(p.clone());Ok(Self { root:p.clone(), owned:p }) },
            Err(e) => Err(e),
        }
    }
    pub fn empty() -> Self {
        loop {
            // Resolve the trusted OS alias before creating a fixture, not fixture symlinks.
            let p = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("treering-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match Self::try_empty_at(p) {
                Ok(repo)=>return repo,
                Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("fixture create: {e}"),
            }
        }
    }
    pub fn new(format: ObjectFormat) -> Self {
        let t=Self::empty();
        t.git(&["init", match format {ObjectFormat::Sha1=>"--object-format=sha1", ObjectFormat::Sha256=>"--object-format=sha256"}]);
        t
    }
    fn assert_owned(&self) {
        assert!(!self.root.is_symlink());
        assert!(OWNED.lock().unwrap().contains(&self.owned));
        assert_eq!(std::fs::canonicalize(&self.root).unwrap(), self.owned);
        assert!(self.owned.starts_with(std::fs::canonicalize(std::env::temp_dir()).unwrap()));
        assert!(self.owned.file_name().unwrap().to_str().unwrap().starts_with(&format!("treering-test-{}-",std::process::id())));
    }
    fn write_path(&self,path:&[u8])->PathBuf {
        self.assert_owned();
        assert!(!path.starts_with(b"/") && !path.contains(&0));
        let mut p=self.root.clone();
        for part in path.split(|b| *b==b'/') { assert!(!part.is_empty() && part!=b"." && part!=b".."); p.push(OsString::from_vec(part.to_vec())); }
        let mut ancestor=p.parent().unwrap();
        while !ancestor.exists() {ancestor=ancestor.parent().unwrap();}
        assert!(std::fs::canonicalize(ancestor).unwrap().starts_with(&self.owned));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        assert!(std::fs::canonicalize(p.parent().unwrap()).unwrap().starts_with(&self.owned));
        assert!(!p.is_symlink());
        p
    }
    pub fn write(&self, path: &[u8], body: &[u8]) {
        std::fs::write(self.write_path(path),body).unwrap();
    }
    /// Exclusive-create a non-executable scratch file inside the owned root.
    /// `create_new` never adopts or overwrites a pre-existing path.
    fn create_scratch(&self,kind:&str)->(PathBuf,std::fs::File) {
        loop {
            let path=self.write_path(format!(".fixture-{kind}-{}-{}",std::process::id(),NEXT.fetch_add(1,Ordering::Relaxed)).as_bytes());
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file)=>{assert!(std::fs::canonicalize(&path).unwrap().starts_with(&self.owned));return (path,file)}
                Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>continue,
                Err(e)=>panic!("fixture scratch file: {e}"),
            }
        }
    }
    pub fn executable(&self,path:&[u8],body:&[u8])->PathBuf { self.executable_mode(path,body,0o755) }
    pub fn executable_mode(&self,path:&[u8],body:&[u8],mode:u32)->PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command,Stdio};
        let p=self.write_path(path);
        // The test process must never hold the executable's write descriptor:
        // a concurrent fork (a product spawn or another test) inherits it and
        // keeps it open until that child execs, making a later execve of this
        // path fail with ETXTBSY. Atomic rename does not help because the
        // inherited descriptor still refers to the same inode. Only the
        // short-lived writer child opens the target for writing. Its stdin is
        // a plain, non-executable scratch file whose write descriptor the test
        // process closes before spawning: regular-file EOF never depends on
        // any other process's descriptors. A pipe would: macOS (Rust 1.91.1)
        // creates pipes with a non-atomic CLOEXEC fcntl, so a concurrent fork
        // can inherit the write end without CLOEXEC and keep `cat` waiting
        // for EOF after its exec. See process_repository_test::
        // fixture_executable_writes_exact_content_and_mode.
        let (input,input_file)=self.create_scratch("executable-input");
        {let mut input_file=input_file;input_file.write_all(body).unwrap();}
        let (errors,errors_file)=self.create_scratch("executable-stderr");
        let mut writer=Command::new("/bin/sh").arg("-c")
            .arg("if [ -p /dev/stdin ]; then echo 'fixture stdin must be a regular file, not a pipe' >&2; exit 1; fi\n/bin/cat > \"$1\"")
            .arg("fixture-executable").arg(&p)
            .stdin(Stdio::from(std::fs::File::open(&input).unwrap())).stdout(Stdio::null()).stderr(Stdio::from(errors_file)).spawn().unwrap();
        let status=writer.wait().unwrap();
        let stderr=std::fs::read(&errors).unwrap_or_default();
        std::fs::remove_file(&input).unwrap();
        std::fs::remove_file(&errors).unwrap();
        assert!(status.success(),"fixture executable writer failed: {}",String::from_utf8_lossy(&stderr));
        std::fs::set_permissions(&p,std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(std::fs::canonicalize(&p).unwrap().starts_with(&self.owned));
        p
    }
    pub fn git_bytes(&self,args:&[OsString])->Vec<u8> {
        self.git_input(args,&[])
    }
    fn validate_git_args(&self,args:&[OsString]) {
        self.assert_owned();
        let marker=self.root.join(".git");
        if std::fs::symlink_metadata(&marker).is_ok() {
            let metadata=if marker.is_dir() {std::fs::canonicalize(&marker).unwrap()} else {
                let bytes=std::fs::read(&marker).unwrap();let bytes=bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                let target=bytes.strip_prefix(b"gitdir: ").expect("fixture .git file must be a controlled gitdir link");
                std::fs::canonicalize(self.root.join(OsString::from_vec(target.to_vec()))).unwrap()
            };
            assert_metadata_owned(&metadata);
        } else if self.root.join("HEAD").exists() {
            assert_metadata_owned(&self.root);
        } else if args.first().is_some_and(|a|a!="init") {
            // Do not let a plain directory inherit an ancestor repository for a write.
            let out=git_command(&git_binary()).current_dir(&self.root).args(["rev-parse","--absolute-git-dir"]).output().unwrap();
            if out.status.success() {
                let bytes=out.stdout.strip_suffix(b"\n").expect("fixture Git path terminator");
                assert_metadata_owned(&PathBuf::from(OsString::from_vec(bytes.to_vec())));
            }
        }
        assert!(args.first().is_some_and(|a|!a.as_encoded_bytes().starts_with(b"-")),"fixture must start with a builtin verb");
        let mut arguments=args.iter();
        while let Some(a)=arguments.next() {
            if a=="-m"||a=="--message" {arguments.next().expect("fixture message missing");continue;}
            let bytes=a.as_encoded_bytes();
            let option=bytes.split(|b|*b==b'=').next().unwrap();
            for forbidden in [b"--git-dir".as_slice(),b"--work-tree",b"--exec-path",b"--global",b"--system",b"--file",b"--config-env",b"--separate-git-dir",b"--template",b"--output"] {assert!(!(option.len()>2 && forbidden.starts_with(option)),"fixture cannot redirect Git outside owned roots (including abbreviations): {a:?}");}
            for short in [b"-C".as_slice(),b"-c",b"-f",b"-o"] {assert!(!bytes.starts_with(short),"fixture cannot use redirect/config short options: {a:?}");}
            // Git interprets --option=value operands, not the entire token, as paths.
            let operand=if bytes.starts_with(b"--") {bytes.iter().position(|b|*b==b'=').map(|i|&bytes[i+1..]).unwrap_or(bytes)} else {bytes};
            let operand=OsString::from_vec(operand.to_vec());let path=std::path::Path::new(&operand);
            assert!(!path.components().any(|c|c==std::path::Component::ParentDir),"fixture argument cannot traverse outside its root: {a:?}");
            {
                let destination=self.root.join(path);
                let mut ancestor=destination.as_path();
                while !ancestor.exists() {ancestor=ancestor.parent().expect("fixture argument has no existing ancestor");}
                let canonical=std::fs::canonicalize(ancestor).unwrap();
                assert!(OWNED.lock().unwrap().iter().any(|p|canonical.starts_with(p)),"Git path argument is not test-owned: {a:?}");
            }
        }
    }
    fn run_git(&self,args:&[OsString],input:&[u8])->std::process::Output {
        let mut c=git_command(&git_binary());
        let mut child=c.current_dir(&self.root)
            .args(["--no-pager","--no-optional-locks","-c","user.name=Fixture","-c","user.email=fixture@example.invalid","-c","core.fsmonitor=false"])
            .args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        {use std::io::Write;child.stdin.take().unwrap().write_all(input).unwrap();}
        child.wait_with_output().unwrap()
    }
    pub fn git_input(&self,args:&[OsString],input:&[u8])->Vec<u8> {
        self.validate_git_args(args);
        let out=self.run_git(args,input);
        assert!(out.status.success(), "fixture git {args:?}: {}",String::from_utf8_lossy(&out.stderr));
        out.stdout
    }
    /// Runs a fixture read command and returns `(exit_code, stdout)` without
    /// asserting success, for snapshot probes that must observe detached/unborn
    /// states rather than treat them as fixture errors.
    pub fn try_git(&self,args:&[&str])->(i32,Vec<u8>) {
        let owned:Vec<OsString>=args.iter().map(OsString::from).collect();
        self.validate_git_args(&owned);
        let out=self.run_git(&owned,&[]);
        (out.status.code().unwrap_or(-1),out.stdout)
    }
    pub fn git(&self,args:&[&str])->String { String::from_utf8(self.git_bytes(&args.iter().map(OsString::from).collect::<Vec<_>>())).unwrap().trim_end_matches('\n').to_owned() }
    pub fn commit(&self,message:&str)->String { self.git(&["add","--all"]); self.git(&["commit","-m",message]); self.oid("HEAD") }
    pub fn oid(&self,expr:&str)->String { self.git(&["rev-parse",expr]) }
    pub fn repo(&self,r:&Runner,g:&GitExec)->Repo { discover_repo(r,g,&self.root,&Budget::rpc()).unwrap() }
    pub fn plumbing(&self,args:&[&str],input:&[u8])->String {
        String::from_utf8(self.git_input(&args.iter().map(OsString::from).collect::<Vec<_>>(),input)).unwrap().trim_end_matches('\n').into()
    }
    pub fn blob(&self,body:&[u8])->String {self.plumbing(&["hash-object","-w","--stdin"],body)}
    pub fn tree(&self,entries:&[(&[u8],&str,&str)])->String {
        let mut bytes=Vec::new();for (path,mode,id) in entries {
            treering_core::git::validate_tree_path(path).unwrap();assert!(!path.contains(&b'/'));
            assert!([40,64].contains(&id.len())&&id.bytes().all(|b|b.is_ascii_hexdigit()));
            let kind=match *mode {"160000"=>"commit","040000"=>"tree","100644"|"100755"|"120000"=>"blob",_=>panic!("fixture mode")};
            bytes.extend_from_slice(format!("{mode} {kind} {id}\t").as_bytes());bytes.extend_from_slice(path);bytes.push(0);
        }
        self.plumbing(&["mktree","-z","--missing"],&bytes)
    }
    pub fn commit_object(&self,tree:&str,parents:&[&str])->String {
        assert!([40,64].contains(&tree.len())&&tree.bytes().all(|b|b.is_ascii_hexdigit()));
        let mut bytes=format!("tree {tree}\n").into_bytes();for p in parents {
            assert_eq!(p.len(),tree.len());assert!(p.bytes().all(|b|b.is_ascii_hexdigit()));bytes.extend_from_slice(format!("parent {p}\n").as_bytes());
        }
        bytes.extend_from_slice(b"author Fixture <f@example.invalid> 1 +0000\ncommitter Fixture <f@example.invalid> 1 +0000\n\nfixture\n");
        self.plumbing(&["hash-object","-w","-t","commit","--stdin"],&bytes)
    }
    pub fn inventory(&self)->std::collections::BTreeMap<PathBuf,Vec<u8>> {
        self.assert_owned();
        fn collect(base:&std::path::Path,dir:&std::path::Path,out:&mut std::collections::BTreeMap<PathBuf,Vec<u8>>) {
            for item in std::fs::read_dir(dir).unwrap() {
                let p=item.unwrap().path();let metadata=std::fs::symlink_metadata(&p).unwrap();
                if metadata.is_symlink() {out.insert(p.strip_prefix(base).unwrap().into(),std::fs::read_link(&p).unwrap().into_os_string().into_vec());}
                else if metadata.is_dir() {collect(base,&p,out);}else {out.insert(p.strip_prefix(base).unwrap().into(),std::fs::read(p).unwrap());}
            }
        }
        let mut out=std::collections::BTreeMap::new();collect(&self.root,&self.root,&mut out);out
    }
    pub fn remove_loose_object(&self,oid:&str) {
        self.assert_owned();assert_metadata_owned(&self.root.join(".git"));
        assert!([40,64].contains(&oid.len())&&oid.bytes().all(|b|b.is_ascii_hexdigit()));
        let p=self.root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
        assert!(!p.is_symlink());assert!(std::fs::canonicalize(&p).unwrap().starts_with(&self.owned));
        std::fs::remove_file(p).unwrap();
    }
    pub fn replace_metadata_directory(&self) {
        self.assert_owned();let marker=self.root.join(".git");assert_metadata_owned(&marker);
        assert!(marker.is_dir()&&!marker.is_symlink());let saved=self.root.join("owned-old-metadata");assert!(!saved.exists());
        std::fs::rename(&marker,&saved).unwrap();std::fs::create_dir(&marker).unwrap();
        for entry in std::fs::read_dir(&saved).unwrap() {let path=entry.unwrap().path();std::fs::rename(&path,marker.join(path.file_name().unwrap())).unwrap();}
        std::fs::remove_dir(saved).unwrap();
    }
    pub fn move_metadata_entry(&self,name:&str) {
        self.assert_owned();assert!(["objects","refs"].contains(&name));assert_metadata_owned(&self.root.join(".git"));
        let p=self.root.join(".git").join(name);assert!(!p.is_symlink());assert!(std::fs::canonicalize(&p).unwrap().starts_with(&self.owned));
        let saved=self.root.join(format!("owned-saved-{name}"));assert!(!saved.exists());std::fs::rename(p,saved).unwrap();
    }
    pub fn with_metadata_permissions(&self,name:&str,mode:u32,run:impl FnOnce()) {
        use std::os::unix::fs::PermissionsExt;
        self.assert_owned();assert!(["HEAD","objects","refs"].contains(&name));assert_metadata_owned(&self.root.join(".git"));
        let p=self.root.join(".git").join(name);assert!(!p.is_symlink());assert!(std::fs::canonicalize(&p).unwrap().starts_with(&self.owned));
        let old=std::fs::metadata(&p).unwrap().permissions();std::fs::set_permissions(&p,std::fs::Permissions::from_mode(mode)).unwrap();
        let outcome=std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));std::fs::set_permissions(&p,old).unwrap();if let Err(e)=outcome {std::panic::resume_unwind(e);}
    }
    pub fn git_dirs(&self)->(PathBuf,PathBuf) {
        self.assert_owned();
        fn one(t:&TestRepo,args:&[&str])->PathBuf {
            let out=t.git_bytes(&args.iter().map(OsString::from).collect::<Vec<_>>());
            let bytes=out.strip_suffix(b"\n").unwrap_or(&out);
            PathBuf::from(OsString::from_vec(bytes.to_vec()))
        }
        let common=one(self,&["rev-parse","--path-format=absolute","--git-common-dir"]);
        let gitdir=one(self,&["rev-parse","--absolute-git-dir"]);
        (common,gitdir)
    }
    /// Installs a test-only executable helper plus hostile local Git config and
    /// attributes, and returns the sentinel the helper would create. Nothing
    /// here runs during preparation except the fixture's own Git writes.
    pub fn configure_hostile_helpers(&self)->PathBuf {
        self.assert_owned();
        let sentinel=self.root.join("HOSTILE_SENTINEL");
        assert!(!sentinel.exists());
        let body=format!("#!/bin/sh\ntouch \"{}\"\nexit 7\n",sentinel.display());
        let script=self.executable(b"hostile-helper.sh",body.as_bytes()).to_str().unwrap().to_owned();
        for key in ["core.pager","pager.show","gpg.program","gpg.openpgp.program","gpg.x509.program","diff.external","diff.hostile.command","diff.hostile.textconv","core.fsmonitor","core.alternateRefsCommand"] {
            self.git(&["config",key,&script]);
        }
        self.git(&["config","log.showSignature","true"]);
        sentinel
    }
    /// Read-only proof that the named attribute driver is part of the queried
    /// tree (not merely the working directory), resolved at the given OID.
    pub fn attr_at(&self,oid:&str,path:&str,attr:&str)->String {
        self.git(&["check-attr","--source",oid,attr,"--",path])
    }
    /// Creates a raw commit object with a signed-looking `gpgsig` header and
    /// fast-forwards HEAD to it so signature code paths are reachable.
    pub fn commit_signed_looking(&self,tree:&str,signature:&str)->String {
        self.assert_owned();
        let parent=self.oid("HEAD");
        let mut bytes=format!("tree {tree}\nparent {parent}\n").into_bytes();
        bytes.extend_from_slice(b"author Fixture <f@example.invalid> 1 +0000\ncommitter Fixture <f@example.invalid> 1 +0000\n");
        bytes.extend_from_slice(b"gpgsig -----BEGIN PGP SIGNATURE-----\n");
        bytes.extend_from_slice(format!(" {signature}\n").as_bytes());
        bytes.extend_from_slice(b" -----END PGP SIGNATURE-----\n\nfixture signed-looking\n");
        let oid=self.plumbing(&["hash-object","-w","-t","commit","--stdin"],&bytes);
        self.git(&["update-ref","HEAD",&oid]);
        oid
    }
    /// Marks the fixture as a promisor partial clone whose origin is the given
    /// loopback port. This is metadata only; it is never contacted by product code.
    pub fn configure_partial_clone_promisor(&self,port:u16) {
        self.assert_owned();
        for (key,value) in [("extensions.partialClone","origin"),("remote.origin.promisor","true"),("remote.origin.partialclonefilter","blob:none")] {
            self.git(&["config",key,value]);
        }
        self.git(&["config","remote.origin.url",&format!("http://127.0.0.1:{port}/objects")]);
    }
    pub fn clone_shallow_from(&self,source:&Self) {
        self.assert_owned();source.assert_owned();assert_metadata_owned(&source.root.join(".git"));
        assert!(std::fs::read_dir(&self.root).unwrap().next().is_none());
        // Encode the exact canonical byte path; this is not a general URL/path escape.
        let mut url=String::from("file://");
        for byte in source.root.as_os_str().as_encoded_bytes() {
            use std::fmt::Write;
            if byte.is_ascii_alphanumeric()||b"/-._~".contains(byte) {url.push(*byte as char);}else {write!(url,"%{byte:02X}").unwrap();}
        }
        let out=git_command(&git_binary()).current_dir(&self.root)
            .args(["--no-pager","--no-optional-locks","-c","core.fsmonitor=false","clone","--no-checkout","--depth=1",&url])
            .arg(&self.root).output().unwrap();
        assert!(out.status.success(),"shallow fixture: {}",String::from_utf8_lossy(&out.stderr));
        assert_metadata_owned(&self.root.join(".git"));
    }
}
impl Drop for TestRepo { fn drop(&mut self) { self.assert_owned(); std::fs::remove_dir_all(&self.owned).unwrap();OWNED.lock().unwrap().retain(|p|p!=&self.owned); } }

/// Per-entry worktree/metadata record that never follows symbolic links.
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum FileRecord {File{mode:u32,bytes:Vec<u8>},Symlink{target:Vec<u8>}}

/// Byte-exact snapshot of everything a read query must not modify: HEAD,
/// refs, index, the worktree, an optional porcelain probe and the Git
/// common/worktree metadata trees (objects/refs/reflogs/locks included).
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct RepoSnapshot {
    pub head_raw: Vec<u8>,
    pub head_symbolic: Option<Vec<u8>>,
    pub head_oid: Option<Vec<u8>>,
    pub refs_raw: Vec<u8>,
    pub packed_refs: Option<Vec<u8>>,
    pub index: Option<Vec<u8>>,
    pub worktree: std::collections::BTreeMap<Vec<u8>,FileRecord>,
    pub status: Option<Vec<u8>>,
    pub metadata: std::collections::BTreeMap<Vec<u8>,FileRecord>,
}
fn read_optional(p:&std::path::Path)->Option<Vec<u8>> {
    match std::fs::symlink_metadata(p) {Ok(m) if m.is_file()=>Some(std::fs::read(p).unwrap()),_=>None}
}
fn trim_lf(mut v:Vec<u8>)->Vec<u8> {if v.last()==Some(&b'\n'){v.pop();}v}
/// Inserts one record, rejecting a repeated key instead of silently overwriting
/// (a collision would otherwise hide a file from before/after comparisons).
fn record(out:&mut std::collections::BTreeMap<Vec<u8>,FileRecord>,key:Vec<u8>,p:&std::path::Path) {
    assert!(!out.contains_key(&key),"duplicate snapshot path key: {}",String::from_utf8_lossy(&key));
    let m=std::fs::symlink_metadata(p).unwrap();
    if m.is_symlink() {out.insert(key,FileRecord::Symlink{target:std::fs::read_link(p).unwrap().into_os_string().into_vec()});}
    else {use std::os::unix::fs::PermissionsExt;out.insert(key,FileRecord::File{mode:m.permissions().mode(),bytes:std::fs::read(p).unwrap()});}
}
/// Walks `dir` while keeping `root` fixed, so each key is the full relative path
/// (e.g. `common/d1/same` vs `common/d2/same`). Never follows symbolic links.
fn walk_metadata(root:&std::path::Path,dir:&std::path::Path,prefix:&str,out:&mut std::collections::BTreeMap<Vec<u8>,FileRecord>) {
    for item in std::fs::read_dir(dir).unwrap() {
        let p=item.unwrap().path();let rel=p.strip_prefix(root).unwrap().as_os_str().as_encoded_bytes().to_vec();
        let mut key=Vec::new();if !prefix.is_empty(){key.extend_from_slice(prefix.as_bytes());key.push(b'/');}key.extend_from_slice(&rel);
        if std::fs::symlink_metadata(&p).unwrap().is_dir() {walk_metadata(root,&p,prefix,out);}else {record(out,key,&p);}
    }
}
/// Walks the worktree with the capture `root` kept fixed, so each key is the full
/// relative path (e.g. `a/file` vs `b/file`). Recursing with the nested directory
/// as the base would collapse same-basename files and hide a move. Only the
/// worktree root's own `.git` metadata is excluded (it is snapshotted separately
/// in `RepoSnapshot.metadata`); any nested/path/.git entry is ordinary worktree
/// content and is captured so a nested repo/config change is observed. Never
/// follows symbolic links (a symlink is recorded as a link, even at a dir).
fn walk_worktree(root:&std::path::Path,base:&std::path::Path,out:&mut std::collections::BTreeMap<Vec<u8>,FileRecord>) {
    let at_root=base==root;
    for item in std::fs::read_dir(base).unwrap() {
        let p=item.unwrap().path();let name=p.file_name().unwrap().as_encoded_bytes();
        if at_root && name==b".git" {continue;}
        let m=std::fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {walk_worktree(root,&p,out);}
        else {record(out,p.strip_prefix(root).unwrap().as_os_str().as_encoded_bytes().to_vec(),&p);}
    }
}
impl RepoSnapshot {
    pub fn capture(t:&TestRepo)->Self {Self::capture_inner(t,true)}
    /// Snapshot without the porcelain/index probe, for promisor fixtures where
    /// a status refresh could attempt a lazy fetch.
    pub fn capture_without_status(t:&TestRepo)->Self {Self::capture_inner(t,false)}
    fn capture_inner(t:&TestRepo,with_status:bool)->Self {
        t.assert_owned();
        let (common,gitdir)=t.git_dirs();
        let head_raw=read_optional(&gitdir.join("HEAD")).or_else(||read_optional(&common.join("HEAD"))).unwrap_or_default();
        let (sym_status,sym_out)=t.try_git(&["symbolic-ref","-q","HEAD"]);
        let head_symbolic=if sym_status==0 {Some(trim_lf(sym_out))} else {None};
        let (oid_status,oid_out)=t.try_git(&["rev-parse","--verify","--quiet","HEAD"]);
        let head_oid=if oid_status==0 {Some(trim_lf(oid_out))} else {None};
        let refs_raw=t.git_bytes(&[OsString::from("for-each-ref"),OsString::from("--format=%(refname)%00%(objectname)%00%(objecttype)")]);
        let packed_refs=read_optional(&common.join("packed-refs"));
        let index=read_optional(&gitdir.join("index")).or_else(||read_optional(&common.join("index")));
        let mut worktree=std::collections::BTreeMap::new();walk_worktree(&t.root,&t.root,&mut worktree);
        let status=if with_status {Some(t.git_bytes(&[OsString::from("status"),OsString::from("--porcelain=v1"),OsString::from("-z"),OsString::from("--untracked-files=all")]))} else {None};
        // The porcelain probe must itself be side-effect free: reading the index
        // bytes (presence included) before and after must be identical.
        if with_status {
            let after_index=read_optional(&gitdir.join("index")).or_else(||read_optional(&common.join("index")));
            assert_eq!(index,after_index,"status probe modified the index");
        }
        let mut metadata=std::collections::BTreeMap::new();walk_metadata(&common,&common,"common",&mut metadata);
        if gitdir!=common {walk_metadata(&gitdir,&gitdir,"gitdir",&mut metadata);}
        RepoSnapshot{head_raw,head_symbolic,head_oid,refs_raw,packed_refs,index,worktree,status,metadata}
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    #[test]
    fn snapshot_keeps_nested_same_basename_metadata_paths_distinct() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        let (common,_)=t.git_dirs();
        std::fs::create_dir_all(common.join("owned-d1")).unwrap();
        std::fs::create_dir_all(common.join("owned-d2")).unwrap();
        std::fs::write(common.join("owned-d1/same"),b"first").unwrap();
        std::fs::write(common.join("owned-d2/same"),b"second").unwrap();
        let before=RepoSnapshot::capture(&t);
        assert!(before.metadata.contains_key(b"common/owned-d1/same".as_slice()),"deep d1 key missing");
        assert!(before.metadata.contains_key(b"common/owned-d2/same".as_slice()),"deep d2 key missing");
        std::fs::write(common.join("owned-d1/same"),b"changed").unwrap();
        let after=RepoSnapshot::capture(&t);
        assert_ne!(before,after,"mutation in a nested same-basename metadata file was not observed");
    }
    #[test]
    fn fixture_rejects_unregistered_common_dir_before_writes() {
        let t=TestRepo::new(ObjectFormat::Sha1);let other=TestRepo::new(ObjectFormat::Sha1);
        other.write(b"sentinel",b"unchanged");
        t.write(b".git/commondir",format!("{}\n",other.root.join(".git").display()).as_bytes());
        // Still a uniquely test-owned cleanup root, but deliberately not an allowed Git destination.
        OWNED.lock().unwrap().retain(|p|p!=&other.owned);
        let rejected=std::panic::catch_unwind(||t.git(&["config","guard.redirected","true"])).is_err();
        OWNED.lock().unwrap().push(other.owned.clone());
        assert_eq!(std::fs::read(other.root.join("sentinel")).unwrap(),b"unchanged");
        assert!(!std::fs::read_to_string(other.root.join(".git/config")).unwrap().contains("redirected"),"guard allowed common-dir config writes");
        assert!(rejected);
    }
    #[test]
    fn fixture_guards_keep_root_metadata_and_operand_escape_protection() {
        use std::os::unix::fs::symlink;
        let mut t=TestRepo::new(ObjectFormat::Sha1);let other=TestRepo::new(ObjectFormat::Sha1);
        other.write(b"sentinel",b"unchanged");
        OWNED.lock().unwrap().retain(|p|p!=&other.owned);
        let results=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for option in ["--separate-git-dir","--separate-git-dir=../escape","--git-dir=x","--work-tree=x","--exec-path=x","--global","--system","--file=x","--config-env=x","-C../escape","-ccore.hooksPath=x"] {
                assert!(std::panic::catch_unwind(||t.git(&["init",option])).is_err(),"{option}");
            }
            let equals=format!("--initial-branch={}",other.root.join("branch").display());
            assert!(std::panic::catch_unwind(||t.git(&["init",&equals])).is_err());
            assert!(std::panic::catch_unwind(||t.git(&["init","../escape"])).is_err());
            symlink(&other.root,t.root.join("escape")).unwrap();
            assert!(std::panic::catch_unwind(||t.git(&["init","escape/new"])).is_err());
            std::fs::rename(t.root.join(".git"),t.root.join("saved-git")).unwrap();
            symlink(other.root.join(".git"),t.root.join(".git")).unwrap();
            assert!(std::panic::catch_unwind(||t.git(&["config","guard.redirected","true"])).is_err());
            std::fs::remove_file(t.root.join(".git")).unwrap();std::fs::rename(t.root.join("saved-git"),t.root.join(".git")).unwrap();
            let original=t.root.clone();t.root=t.root.join("escape");
            let rejected=std::panic::catch_unwind(||t.git(&["init"])).is_err();t.root=original;assert!(rejected);
        }));
        OWNED.lock().unwrap().push(other.owned.clone());
        assert_eq!(std::fs::read(other.root.join("sentinel")).unwrap(),b"unchanged");
        assert!(!other.root.join("new").exists());
        assert!(!std::fs::read_to_string(other.root.join(".git/config")).unwrap().contains("redirected"));
        results.unwrap();
    }
    #[test]
    fn snapshot_keeps_nested_same_basename_worktree_paths_distinct() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a/file",b"one\n");
        t.write(b"b/file",b"two\n");
        let before=RepoSnapshot::capture(&t);
        assert!(before.worktree.contains_key(b"a/file".as_slice()),"a/file key missing");
        assert!(before.worktree.contains_key(b"b/file".as_slice()),"b/file key missing");
        std::fs::write(t.root.join("a/file"),b"changed\n").unwrap();
        let after=RepoSnapshot::capture(&t);
        assert_ne!(before,after,"mutation in a nested same-basename worktree file was not observed");
    }
    #[test]
    fn snapshot_detects_worktree_move_between_directories() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a/file",b"one\n");
        let before=RepoSnapshot::capture(&t);
        std::fs::create_dir_all(t.root.join("b")).unwrap();
        std::fs::rename(t.root.join("a/file"),t.root.join("b/file")).unwrap();
        let after=RepoSnapshot::capture(&t);
        assert!(after.worktree.contains_key(b"b/file".as_slice()),"moved key missing");
        assert!(!after.worktree.contains_key(b"a/file".as_slice()),"stale source key survived the move");
        assert_ne!(before,after,"a directory move was not detected as a snapshot change");
    }
    #[test]
    fn snapshot_captures_nested_git_metadata_and_detects_mutation() {
        // Only the worktree root's own `.git` is separate metadata; a nested
        // `.git` directory is worktree content and a change to it must register.
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"nested/.git/config",b"[core]\n\tbare = false\n");
        let before=RepoSnapshot::capture_without_status(&t);
        assert!(before.worktree.contains_key(b"nested/.git/config".as_slice()),"nested .git content missing from worktree snapshot");
        assert!(!before.worktree.contains_key(b".git/config".as_slice()),"root .git must stay in the separate metadata snapshot");
        std::fs::write(t.root.join("nested/.git/config"),b"[core]\n\tbare = true\n").unwrap();
        let after=RepoSnapshot::capture_without_status(&t);
        assert_ne!(before,after,"a nested .git mutation was not observed");
    }
    #[test]
    fn snapshot_does_not_follow_symlinked_worktree_directory() {
        use std::os::unix::fs::symlink;
        let t=TestRepo::new(ObjectFormat::Sha1);
        let outside=TestRepo::empty();
        outside.write(b"secret",b"outside\n");
        symlink(&outside.root,t.root.join("link")).unwrap();
        let snap=RepoSnapshot::capture(&t);
        assert!(matches!(snap.worktree.get(b"link".as_slice()),Some(FileRecord::Symlink{..})),"symlinked directory must be recorded as a link, not traversed");
        assert!(!snap.worktree.contains_key(b"link/secret".as_slice()),"snapshot followed a symlinked directory");
    }
    #[test]
    fn exclusive_root_creation_never_deletes_or_adopts_preexisting_path() {
        // A second registered root with an existing marker path must survive an
        // attempted reuse of its concrete path.
        let victim=TestRepo::empty();
        victim.write(b"marker",b"survive");
        let err=match TestRepo::try_empty_at(victim.root.clone()) {Ok(_)=>panic!("exclusive create adopted a preexisting path"),Err(e)=>e};
        assert_eq!(err.kind(),std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(victim.root.join("marker")).unwrap(),b"survive","exclusive create deleted a preexisting directory");
        assert!(OWNED.lock().unwrap().contains(&victim.owned));
    }
}
