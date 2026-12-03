pub(crate) mod protocol;
pub mod client;

use std::{
    collections::HashMap,
    ffi::OsString,
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic::{AtomicU64, Ordering}},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    exec::CancelToken,
    notice::{Notice, Notifier},
    sys,
    types::{AppError, ErrorCode, MAX_SAFE_INTEGER, SecretAnswer},
};

use protocol::{is_secret, tokens_equal, validate_answer, BrokerReply, HelperRequest, MAX_LINE, MAX_TEXT};

const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_STOP_TIMEOUT: Duration = Duration::from_millis(500);
const SOCKET_PATH_LIMIT: usize = 100;
const DIR_PREFIX: &str = "treering-askpass-";
// Notices and legacy answers carry only a prompt ID, even across broker replacement.
static NEXT_PROMPT: AtomicU64 = AtomicU64::new(1);

pub struct AskpassBroker { inner: Arc<Inner> }
pub struct AskpassGrant { inner: Arc<Inner>, token: String, env: Vec<(OsString, OsString)> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptView {
    pub prompt_id: String,
    pub action_request_id: String,
    pub text: String,
    pub secret: bool,
}

/// The exact owner identity recorded when an askpass grant is issued. The
/// broker checks it on every answer so a prompt id alone can never authorize
/// a different action or repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptOwner {
    pub action_request_id: String,
    pub scope: Option<ActionScope>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActionScope {
    pub repo_id: String,
    pub epoch: u64,
    pub slot: u64,
}

impl PromptOwner {
    pub(crate) fn repo_id(&self) -> Option<&str> { self.scope.as_ref().map(|scope| scope.repo_id.as_str()) }
}

/// One authorized action. Only the newest grant can be active; dropping it
/// revokes the token and cancels whatever prompt that token is waiting on.
struct Active { token: String, owner: PromptOwner }

struct Pending {
    prompt_id: String,
    owner: PromptOwner,
    token: String,
    text: String,
    secret: bool,
}

struct State {
    closed: bool,
    active: Option<Active>,
    pending: Option<Pending>,
    replies: HashMap<String, BrokerReply>,
}

impl State {
    fn live_prompt(&self) -> Option<&Pending> {
        let pending = self.pending.as_ref()?;
        let active = self.active.as_ref()?;
        (!self.closed && active.owner == pending.owner && tokens_equal(&active.token, &pending.token)).then_some(pending)
    }
}

struct Inner {
    dir: PathBuf,
    socket: PathBuf,
    helper: PathBuf,
    notifier: Option<Notifier>,
    state: Mutex<State>,
    wake: Condvar,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(|p| p.into_inner()) }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.wake.wait(state).unwrap_or_else(|p| p.into_inner())
    }

    /// Accepts helper connections and hands each to its own thread, so a
    /// waiting prompt cannot block later cancellations. `shutdown` wakes the
    /// blocked accept with one self-connection.
    fn accept_loop(self: Arc<Self>, listener: UnixListener) {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if self.lock().closed { break; }
                    let inner = Arc::clone(&self);
                    let _ = std::thread::Builder::new().name("treering-askpass-conn".into()).spawn(move || inner.handle(stream));
                }
                Err(_) if self.lock().closed => break,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn handle(self: Arc<Self>, mut stream: UnixStream) {
        if sys::peer_uid(&stream).ok() != Some(sys::current_uid()) { return; }
        if stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_err() { return; }
        let Some(request) = read_request(&stream) else {
            reply(&mut stream, BrokerReply::Cancel);
            return;
        };
        let Some((prompt_id, number)) = self.begin_prompt(&request) else {
            reply(&mut stream, BrokerReply::Cancel);
            return;
        };
        if let Some(notifier) = self.notifier.clone() { notifier(Notice::PromptPending(number)); }
        let response = self.wait_reply(&prompt_id);
        self.finish(&prompt_id);
        reply(&mut stream, response);
    }

    /// Registers a prompt only for an active token, at most one at a time.
    /// Every rejection path leaves state untouched and is answered with cancel.
    fn begin_prompt(&self, request: &HelperRequest) -> Option<(String, u64)> {
        if request.prompt.len() > MAX_TEXT { return None; }
        let mut state = self.lock();
        if state.closed || state.pending.is_some() { return None; }
        let active = state.active.as_ref()?;
        if !tokens_equal(&active.token, &request.token) { return None; }
        let token = active.token.clone();
        let owner = active.owner.clone();
        let number = NEXT_PROMPT.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |number| (number <= MAX_SAFE_INTEGER as u64).then(|| number + 1)).ok()?;
        let prompt_id = format!("prompt_{number}");
        state.pending = Some(Pending {
            prompt_id: prompt_id.clone(),
            owner,
            token,
            text: request.prompt.clone(),
            secret: is_secret(&request.prompt),
        });
        Some((prompt_id, number))
    }

    fn wait_reply(&self, prompt_id: &str) -> BrokerReply {
        let mut state = self.lock();
        loop {
            if let Some(response) = state.replies.remove(prompt_id) { return response; }
            if state.closed { return BrokerReply::Cancel; }
            state = self.wait(state);
        }
    }

    fn finish(&self, prompt_id: &str) {
        let mut state = self.lock();
        if state.pending.as_ref().is_some_and(|pending| pending.prompt_id == prompt_id) { state.pending = None; }
    }

    fn revoke(&self, token: &str) {
        let mut state = self.lock();
        self.revoke_if(&mut state, |active| tokens_equal(&active.token, token));
    }

    fn revoke_if(&self, state: &mut State, matches: impl FnOnce(&Active) -> bool) -> bool {
        let Some(active) = state.active.take_if(|active| matches(active)) else { return false; };
        if let Some(pending) = state.pending.take_if(|pending| tokens_equal(&pending.token, &active.token)) {
            state.replies.insert(pending.prompt_id, BrokerReply::Cancel);
            self.wake.notify_all();
            return true;
        }
        false
    }

    fn shutdown(&self) {
        {
            let mut state = self.lock();
            if state.closed {
                // The first shutdown owns the accept thread and the directory
                // removal; a second call (including `Drop`) must not remove a
                // path another process could have recreated in the meantime.
                return;
            }
            state.closed = true;
            state.active = None;
            state.pending = None;
            // A reply not yet collected by its handler holds an answer; do not
            // retain it past shutdown.
            state.replies.clear();
            self.wake.notify_all();
        }
        // Wake the blocked accept with one self-connection. The connect runs
        // on a helper thread so shutdown itself never blocks, even if the
        // listen backlog is full.
        let socket = self.socket.clone();
        let _ = std::thread::Builder::new().name("treering-askpass-wake".into()).spawn(move || { let _ = UnixStream::connect(&socket); });
        let accept = self.accept.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(handle) = accept {
            let deadline = std::time::Instant::now() + ACCEPT_STOP_TIMEOUT;
            while !handle.is_finished() && std::time::Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
            if handle.is_finished() { let _ = handle.join(); }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reads at most one request line. The whole line must arrive within one
/// absolute 5 s deadline; each read is bounded by the time left, so a helper
/// that drips bytes cannot extend the deadline read-by-read. Anything over
/// `MAX_LINE` bytes, missing its newline, or not a strict JSON object is a
/// rejection.
fn read_request(stream: &UnixStream) -> Option<HelperRequest> {
    let mut reader = stream.try_clone().ok()?;
    let deadline = Instant::now() + REQUEST_READ_DEADLINE;
    let mut line = Vec::with_capacity(1024);
    loop {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        // A zero `SO_RCVTIMEO` means "wait forever", and it also would spin.
        // Treat the last millisecond as expired, so every read is bounded by
        // the time actually left in the absolute deadline.
        if remaining < Duration::from_millis(1) { return None; }
        reader.set_read_timeout(Some(remaining)).ok()?;
        let mut chunk = [0u8; 1024];
        let read = match reader.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if read == 0 { return None; }
        line.extend_from_slice(&chunk[..read]);
        if let Some(newline) = line.iter().position(|byte| *byte == b'\n') {
            line.truncate(newline + 1);
            break;
        }
        if line.len() > MAX_LINE { return None; }
    }
    if line.len() > MAX_LINE || !line.ends_with(b"\n") { return None; }
    serde_json::from_slice(&line).ok()
}

/// Writes one protocol reply. The encoded wire buffer is required to carry the
/// answer once; it is overwritten as soon as the write finishes, and the owned
/// reply then drops its zeroizing copy.
fn reply(stream: &mut UnixStream, response: BrokerReply) {
    let mut bytes = response.encode();
    let _ = stream.write_all(&bytes);
    protocol::zeroize_bytes(&mut bytes);
    let _ = stream.flush();
}

impl AskpassBroker {
    pub fn start(helper: PathBuf, notifier: Option<Notifier>) -> Result<Self, AppError> {
        Self::start_in(&std::env::temp_dir(), helper, notifier)
    }

    pub(crate) fn start_in(base: &Path, helper: PathBuf, notifier: Option<Notifier>) -> Result<Self, AppError> {
        let (dir, socket) = create_socket_dir(base)?;
        let listener = match UnixListener::bind(&socket) {
            Ok(listener) => listener,
            Err(_) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(unavailable());
            }
        };
        let inner = Arc::new(Inner {
            dir,
            socket,
            helper,
            notifier,
            state: Mutex::new(State { closed: false, active: None, pending: None, replies: HashMap::new() }),
            wake: Condvar::new(),
            accept: Mutex::new(None),
        });
        let cleanup = inner.dir.clone();
        let worker = {
            let inner = Arc::clone(&inner);
            match std::thread::Builder::new().name("treering-askpass-accept".into()).spawn(move || inner.accept_loop(listener)) {
                Ok(worker) => worker,
                Err(_) => {
                    let _ = std::fs::remove_dir_all(&cleanup);
                    return Err(unavailable());
                }
            }
        };
        *inner.accept.lock().unwrap_or_else(|p| p.into_inner()) = Some(worker);
        Ok(Self { inner })
    }

    pub fn grant(&self, action_request_id: &str) -> Result<AskpassGrant, AppError> {
        self.grant_inner(action_request_id, None)
    }

    /// Grant bound to the exact repository and session epoch that owns the
    /// action. The broker keeps this identity and requires it on every answer.
    pub(crate) fn grant_scoped(&self, action_request_id: &str, repo_id: &str, epoch: u64, slot: u64) -> Result<AskpassGrant, AppError> {
        self.grant_inner(action_request_id, Some(ActionScope { repo_id: repo_id.to_owned(), epoch, slot }))
    }

    fn grant_inner(&self, action_request_id: &str, scope: Option<ActionScope>) -> Result<AskpassGrant, AppError> {
        let token = sys::random_hex(32).map_err(|_| unavailable())?;
        {
            let mut state = self.inner.lock();
            if state.closed { return Err(unavailable()); }
            if state.active.is_some() { return Err(AppError::new("", ErrorCode::Busy, "已有凭据提示正在进行", false)); }
            state.active = Some(Active {
                token: token.clone(),
                owner: PromptOwner { action_request_id: action_request_id.to_owned(), scope },
            });
        }
        let helper = self.inner.helper.as_os_str().to_owned();
        let env = vec![
            (OsString::from("GIT_ASKPASS"), helper.clone()),
            (OsString::from("SSH_ASKPASS"), helper),
            (OsString::from("SSH_ASKPASS_REQUIRE"), OsString::from("force")),
            (OsString::from("TREERING_ASKPASS"), OsString::from("1")),
            (OsString::from("TREERING_ASKPASS_SOCKET"), self.inner.socket.as_os_str().to_owned()),
            (OsString::from("TREERING_ASKPASS_TOKEN"), OsString::from(&token)),
        ];
        Ok(AskpassGrant { inner: Arc::clone(&self.inner), token, env })
    }

    pub fn pending(&self) -> Option<PromptView> {
        self.pending_if(|_| true)
    }

    pub(crate) fn pending_if(&self, check: impl FnOnce(&PromptOwner) -> bool) -> Option<PromptView> {
        let state = self.inner.lock();
        state.live_prompt().filter(|pending| check(&pending.owner)).map(|pending| PromptView {
            prompt_id: pending.prompt_id.clone(),
            action_request_id: pending.owner.action_request_id.clone(),
            text: pending.text.clone(),
            secret: pending.secret,
        })
    }

    /// Answer by prompt id alone, for direct broker callers and tests. Service
    /// callers use [`Self::answer_checked`] with the recorded owner identity.
    pub fn answer(&self, prompt_id: &str, answer: Option<SecretAnswer>) -> Result<bool, AppError> {
        self.answer_if(prompt_id, answer, None, |_| true)
    }

    /// Accept only when the prompt id, owning action and repository all match
    /// the pending prompt. A rejected answer is dropped (and zeroized) without
    /// touching the pending prompt.
    pub fn answer_checked(&self, prompt_id: &str, action_request_id: &str, repo_id: Option<&str>, answer: Option<SecretAnswer>) -> Result<bool, AppError> {
        self.answer_if(prompt_id, answer, None, |owner| owner.action_request_id == action_request_id && owner.repo_id() == repo_id)
    }

    pub(crate) fn answer_if(&self, prompt_id: &str, answer: Option<SecretAnswer>, cancel: Option<&CancelToken>, check: impl FnOnce(&PromptOwner) -> bool) -> Result<bool, AppError> {
        if let Some(answer) = answer.as_ref() { validate_answer(answer.as_str())?; }
        let mut state = self.inner.lock();
        if !state.live_prompt().is_some_and(|pending| pending.prompt_id == prompt_id && check(&pending.owner)) { return Ok(false); }
        // Acceptance linearizes here under the broker lock. A worker cancellation
        // ordered before this load vetoes the answer; after it, the answer may be sent.
        if cancel.is_some_and(CancelToken::is_cancelled) { return Ok(false); }
        let pending = state.pending.take().expect("checked pending");
        let response = match answer { Some(answer) => BrokerReply::Answer(answer), None => BrokerReply::Cancel };
        state.replies.insert(pending.prompt_id, response);
        self.inner.wake.notify_all();
        Ok(true)
    }

    pub(crate) fn cancel_for_slot(&self, slot: u64) -> bool {
        self.inner.revoke_if(&mut self.inner.lock(), |active| active.owner.scope.as_ref().is_some_and(|scope| scope.slot == slot))
    }

    pub fn socket_dir(&self) -> &Path { &self.inner.dir }

    pub fn shutdown(&self) { self.inner.shutdown(); }
}

impl Drop for AskpassBroker {
    fn drop(&mut self) { self.inner.shutdown(); }
}

impl AskpassGrant {
    pub fn env(&self) -> &[(OsString, OsString)] { &self.env }
}

impl Drop for AskpassGrant {
    fn drop(&mut self) { self.inner.revoke(&self.token); }
}

fn unavailable() -> AppError { AppError::new("", ErrorCode::NotConfigured, "凭据提示不可用", false) }

/// Creates a fresh 0700 directory with a random name. `$TMPDIR` paths can
/// exceed the socket address limit, so such a name is retried under `/tmp`.
fn create_socket_dir(base: &Path) -> Result<(PathBuf, PathBuf), AppError> {
    for _ in 0..16 {
        let name = match sys::random_hex(8) { Ok(name) => name, Err(_) => return Err(unavailable()) };
        let candidate = base.join(format!("{DIR_PREFIX}{name}"));
        let dir = if candidate.join("s").as_os_str().len() > SOCKET_PATH_LIMIT { Path::new("/tmp").join(format!("{DIR_PREFIX}{name}")) } else { candidate };
        if dir.join("s").as_os_str().len() > SOCKET_PATH_LIMIT { continue; }
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            // `mode` is filtered by the process umask; set the exact mode so a
            // restrictive umask cannot leave the socket directory unreachable.
            Ok(()) => {
                if std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).is_err() {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(unavailable());
                }
                return Ok((dir.clone(), dir.join("s")));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(unavailable()),
        }
    }
    Err(unavailable())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::protocol::{BrokerReply, HelperRequest, MAX_LINE, MAX_TEXT};
    use crate::{notice::Notice, test_common::TestRepo, types::ErrorCode};
    use std::{
        ffi::{OsStr, OsString},
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, net::UnixStream},
        sync::{mpsc::{self, Receiver}, Arc},
        time::{Duration, Instant},
    };

    const WAIT: Duration = Duration::from_secs(5);

    fn helper() -> PathBuf { PathBuf::from("/usr/bin/true") }

    fn start(t: &TestRepo) -> (AskpassBroker, Receiver<Notice>) {
        let (tx, rx) = mpsc::channel();
        let notifier: Notifier = Arc::new(move |notice| { let _ = tx.send(notice); });
        (AskpassBroker::start_in(&t.root, helper(), Some(notifier)).unwrap(), rx)
    }

    fn env_value(grant: &AskpassGrant, name: &str) -> OsString {
        grant.env().iter().find(|(key, _)| key.to_str() == Some(name)).unwrap().1.clone()
    }

    fn token_of(grant: &AskpassGrant) -> String { env_value(grant, "TREERING_ASKPASS_TOKEN").into_string().unwrap() }

    fn socket(broker: &AskpassBroker) -> PathBuf { broker.socket_dir().join("s") }

    fn connect(broker: &AskpassBroker) -> UnixStream {
        let stream = UnixStream::connect(socket(broker)).unwrap();
        // macOS rejects setting timeouts on a disconnected socket, so install
        // them while the broker is still connected.
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream
    }

    fn send(stream: &mut UnixStream, token: &str, prompt: &str) {
        let mut bytes = serde_json::to_vec(&HelperRequest { token: token.into(), prompt: prompt.into() }).unwrap();
        bytes.push(b'\n');
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream.write_all(&bytes).unwrap();
    }

    fn send_bytes(stream: &mut UnixStream, bytes: &[u8]) {
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream.write_all(bytes).unwrap();
    }

    fn reply(stream: &mut UnixStream) -> BrokerReply {
        let mut line = Vec::new();
        BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
        BrokerReply::decode(&line).expect("broker reply")
    }

    fn prompt_notice(rx: &Receiver<Notice>) -> String {
        match rx.recv_timeout(WAIT).unwrap() {
            Notice::PromptPending(n) => format!("prompt_{n}"),
            other => panic!("expected prompt notice, got {other:?}"),
        }
    }

    fn socket_name(broker: &AskpassBroker) -> String {
        broker.socket_dir().file_name().unwrap().to_str().unwrap().to_owned()
    }

    fn assert_generated_name(broker: &AskpassBroker) {
        let name = socket_name(broker);
        let hex = name.strip_prefix("treering-askpass-").expect("socket directory prefix");
        assert_eq!(hex.len(), 16, "{name}");
        assert!(hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{name}");
    }

    fn assert_hex_token(token: &str) {
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{token}");
    }

    #[test]
    fn prompt_flow_with_notice() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut first = connect(&broker);
        send(&mut first, &token, "Password for 'https://x':");
        let first_id = prompt_notice(&rx);
        let view = broker.pending().expect("pending prompt");
        assert_eq!(view.prompt_id, first_id);
        assert_eq!(view.action_request_id, "act");
        assert_eq!(view.text, "Password for 'https://x':");
        assert!(view.secret);
        assert!(broker.answer(&first_id, Some(SecretAnswer::new("x".into()))).unwrap());
        assert_eq!(reply(&mut first), BrokerReply::Answer(SecretAnswer::new("x".into())));
        assert!(broker.pending().is_none());

        let mut second = connect(&broker);
        send(&mut second, &token, "Username for 'https://x':");
        let second_id = prompt_notice(&rx);
        let view = broker.pending().expect("second pending prompt");
        assert_ne!(first_id, second_id);
        assert_eq!(view.prompt_id, second_id);
        assert_eq!(view.action_request_id, "act");
        assert!(!view.secret);
        assert!(broker.answer(&second_id, Some(SecretAnswer::new("u".into()))).unwrap());
        assert_eq!(reply(&mut second), BrokerReply::Answer(SecretAnswer::new("u".into())));
        assert!(broker.pending().is_none());
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn cancel_answer() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let id = prompt_notice(&rx);
        assert!(broker.answer(&id, None).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Cancel);
        assert!(broker.pending().is_none());
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn rejections_reply_cancel() {
        let t = TestRepo::empty();
        {
            let (broker, rx) = start(&t);
            let mut stream = connect(&broker);
            send(&mut stream, &"a".repeat(64), "Password:");
            assert_eq!(reply(&mut stream), BrokerReply::Cancel);
            assert!(broker.pending().is_none());
            assert!(rx.try_recv().is_err());
            broker.shutdown();
        }
        {
            let (broker, rx) = start(&t);
            let grant = broker.grant("act").unwrap();
            let mut stream = connect(&broker);
            send(&mut stream, &"b".repeat(64), "Password:");
            assert_eq!(reply(&mut stream), BrokerReply::Cancel);
            assert!(broker.pending().is_none());
            assert!(rx.try_recv().is_err());
            drop(grant);
            broker.shutdown();
        }
        {
            let (broker, rx) = start(&t);
            let grant = broker.grant("act").unwrap();
            let token = token_of(&grant);
            let mut stream = connect(&broker);
            send(&mut stream, &token, &"x".repeat(MAX_TEXT + 1));
            assert_eq!(reply(&mut stream), BrokerReply::Cancel);
            assert!(broker.pending().is_none());
            assert!(rx.try_recv().is_err());
            drop(grant);
            broker.shutdown();
        }
        {
            let (broker, rx) = start(&t);
            let grant = broker.grant("act").unwrap();
            let token = token_of(&grant);
            let empty = serde_json::to_vec(&HelperRequest { token: token.clone(), prompt: String::new() }).unwrap();
            let prompt = "x".repeat(MAX_LINE - empty.len());
            let mut bytes = serde_json::to_vec(&HelperRequest { token, prompt }).unwrap();
            bytes.push(b'\n');
            assert_eq!(bytes.len(), MAX_LINE + 1);
            let mut stream = connect(&broker);
            send_bytes(&mut stream, &bytes);
            assert_eq!(reply(&mut stream), BrokerReply::Cancel);
            assert!(broker.pending().is_none());
            assert!(rx.try_recv().is_err());
            drop(grant);
            broker.shutdown();
        }
        {
            let (broker, rx) = start(&t);
            let grant = broker.grant("act").unwrap();
            let token = token_of(&grant);
            let mut first = connect(&broker);
            send(&mut first, &token, "Password:");
            let id = prompt_notice(&rx);
            let mut second = connect(&broker);
            send(&mut second, &token, "Password again:");
            assert_eq!(reply(&mut second), BrokerReply::Cancel);
            assert_eq!(broker.pending().unwrap().prompt_id, id);
            assert!(rx.try_recv().is_err());
            assert!(broker.answer(&id, None).unwrap());
            assert_eq!(reply(&mut first), BrokerReply::Cancel);
            assert!(broker.pending().is_none());
            drop(grant);
            broker.shutdown();
        }
    }

    #[test]
    fn prompt_text_limit_boundary() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let text = "x".repeat(MAX_TEXT);
        let mut stream = connect(&broker);
        send(&mut stream, &token, &text);
        let id = prompt_notice(&rx);
        let view = broker.pending().expect("maximum-size prompt");
        assert_eq!(view.text.len(), MAX_TEXT);
        assert!(broker.answer(&id, None).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Cancel);
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn grant_drop_cancels_pending() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant_scoped("act", "repo_9", 7, 1).unwrap();
        let token = token_of(&grant);
        let mut first = connect(&broker);
        send(&mut first, &token, "Password:");
        let first_id = prompt_notice(&rx);
        drop(grant);
        assert_eq!(reply(&mut first), BrokerReply::Cancel);
        assert!(broker.pending().is_none());

        let grant = broker.grant_scoped("act", "repo_9", 7, 2).unwrap();
        let token = token_of(&grant);
        let mut second = connect(&broker);
        send(&mut second, &token, "Password:");
        let second_id = prompt_notice(&rx);
        assert!(!broker.cancel_for_slot(1), "an old slot cannot revoke a reused action ID");
        assert!(!broker.answer_checked(&first_id, "act", Some("repo_9"), None).unwrap());
        assert_eq!(broker.pending().unwrap().prompt_id, second_id);
        assert!(broker.cancel_for_slot(2));
        assert_eq!(reply(&mut second), BrokerReply::Cancel);
        assert!(broker.pending().is_none());
        assert!(!broker.cancel_for_slot(2));
        // Cancelling the action revokes its grant, so a helper that prompts
        // again after cancellation cannot re-open a prompt.
        let mut third = connect(&broker);
        send(&mut third, &token, "Password:");
        assert_eq!(reply(&mut third), BrokerReply::Cancel);
        assert!(broker.pending().is_none());
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn answer_checked_rejects_a_foreign_action_without_consuming() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let id = prompt_notice(&rx);
        assert!(!broker.answer_checked(
            &id, "other", None, Some(SecretAnswer::new("stolen".into())),
        ).unwrap());
        assert!(broker.pending().is_some(), "a foreign answer must not consume the prompt");
        assert!(broker.answer_checked(
            &id, "act", None, Some(SecretAnswer::new("ok".into())),
        ).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Answer(SecretAnswer::new("ok".into())));
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn cancellation_during_owner_validation_vetoes_acceptance() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let mut stream = connect(&broker);
        send(&mut stream, &token_of(&grant), "Password:");
        let id = prompt_notice(&rx);
        let cancel = CancelToken::new();
        assert!(!broker.answer_if(&id, Some(SecretAnswer::new("fixture".into())), Some(&cancel), |_| {
            cancel.cancel();
            true
        }).unwrap());
        assert_eq!(broker.pending().unwrap().prompt_id, id);
        assert!(broker.answer(&id, None).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Cancel);
    }

    #[test]
    fn scoped_owner_requires_the_exact_repository() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant_scoped("act", "repo_9", 7, 1).unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let id = prompt_notice(&rx);
        assert!(broker.pending_if(|owner| owner.repo_id() == Some("repo_9")).is_some());
        assert!(!broker.answer_checked(
            &id, "act", Some("repo_other"), Some(SecretAnswer::new("stolen".into())),
        ).unwrap());
        assert!(broker.pending().is_some(), "a foreign repository must not consume the prompt");
        assert!(broker.answer_checked(
            &id, "act", Some("repo_9"), Some(SecretAnswer::new("ok".into())),
        ).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Answer(SecretAnswer::new("ok".into())));
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn answer_validation_and_stale_id() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let id = prompt_notice(&rx);
        for bad in ["\0", "\r", "\n", "a\nb"] {
            assert_eq!(broker.answer(&id, Some(SecretAnswer::new(bad.into()))).unwrap_err().code, ErrorCode::InvalidRequest, "{bad:?}");
        }
        assert_eq!(broker.answer(&id, Some(SecretAnswer::new("x".repeat(MAX_TEXT + 1)))).unwrap_err().code, ErrorCode::InvalidRequest);
        assert!(broker.pending().is_some());
        assert!(!broker.answer("prompt_stale", Some(SecretAnswer::new("x".into()))).unwrap());
        assert!(!broker.answer("prompt_stale", None).unwrap());
        assert!(broker.pending().is_some());
        assert!(broker.answer(&id, Some(SecretAnswer::new("ok".into()))).unwrap());
        assert_eq!(reply(&mut stream), BrokerReply::Answer(SecretAnswer::new("ok".into())));
        assert!(broker.pending().is_none());
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn second_grant_is_busy() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let first = broker.grant("first").unwrap();
        let first_token = token_of(&first);
        match broker.grant("second") {
            Ok(_) => panic!("a second grant must be rejected"),
            Err(error) => assert_eq!(error.code, ErrorCode::Busy),
        }
        drop(first);
        let second = broker.grant("second").unwrap();
        let second_token = token_of(&second);
        assert_ne!(first_token, second_token);
        assert_hex_token(&first_token);
        assert_hex_token(&second_token);

        let mut old = connect(&broker);
        send(&mut old, &first_token, "Password:");
        assert_eq!(reply(&mut old), BrokerReply::Cancel);
        assert!(broker.pending().is_none());
        assert!(rx.try_recv().is_err());

        let mut fresh = connect(&broker);
        send(&mut fresh, &second_token, "Password:");
        let id = prompt_notice(&rx);
        assert_eq!(broker.pending().unwrap().action_request_id, "second");
        assert!(broker.answer(&id, None).unwrap());
        assert_eq!(reply(&mut fresh), BrokerReply::Cancel);
        drop(second);
        broker.shutdown();
    }

    #[test]
    fn socket_dir_mode_and_cleanup() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let dir = broker.socket_dir().to_path_buf();
        assert_generated_name(&broker);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(socket(&broker).exists());
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let _ = prompt_notice(&rx);
        let started = Instant::now();
        broker.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2), "shutdown must not wait for blocked handlers");
        assert_eq!(reply(&mut stream), BrokerReply::Cancel);
        assert!(broker.pending().is_none());
        assert!(!dir.exists());
        drop(grant);
    }

    #[test]
    fn silent_helper_does_not_block_shutdown() {
        let t = TestRepo::empty();
        let (broker, _rx) = start(&t);
        let dir = broker.socket_dir().to_path_buf();
        let mut silent = connect(&broker);
        // A partial line leaves the handler blocked in its bounded read;
        // shutdown must still return promptly and remove the socket directory.
        silent.write_all(b"{").unwrap();
        let started = Instant::now();
        broker.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2), "shutdown waited for a silent helper");
        assert!(!dir.exists());
        drop(silent);
    }

    #[test]
    fn long_base_path_falls_back_to_tmp() {
        let t = TestRepo::empty();
        let long = t.root.join("a".repeat(60)).join("b".repeat(60));
        std::fs::create_dir_all(&long).unwrap();
        assert!(long.as_os_str().len() > 100);
        let broker = AskpassBroker::start_in(&long, helper(), None).unwrap();
        assert!(broker.socket_dir().starts_with("/tmp"));
        assert_generated_name(&broker);
        assert!(socket(&broker).exists());
        let dir = broker.socket_dir().to_path_buf();
        broker.shutdown();
        assert!(!dir.exists());
    }

    #[test]
    fn broker_and_grant_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AskpassBroker>();
        assert_send_sync::<AskpassGrant>();
        assert_send_sync::<PromptView>();
    }

    #[test]
    fn answered_and_revoked_states_release_immediately() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let token = token_of(&grant);
        let mut stream = connect(&broker);
        send(&mut stream, &token, "Password:");
        let id = prompt_notice(&rx);
        assert!(broker.answer(&id, None).unwrap());
        assert!(!broker.answer(&id, None).unwrap(), "an answered prompt is stale");
        assert_eq!(reply(&mut stream), BrokerReply::Cancel);
        drop(grant);
        broker.shutdown();
        assert!(broker.grant("late").is_err(), "shutdown must reject new grants");
        assert!(broker.pending().is_none());
    }

    #[test]
    fn fragmented_request_is_rejected_at_absolute_deadline() {
        let t = TestRepo::empty();
        let (broker, rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let mut line = serde_json::to_vec(&HelperRequest { token: token_of(&grant), prompt: "Password:".into() }).unwrap();
        line.push(b'\n');
        let stream = connect(&broker);
        stream.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
        let mut writer = stream.try_clone().unwrap();
        let started = Instant::now();
        let drip = std::thread::spawn(move || {
            let _ = writer.write_all(&line[..1]);
            std::thread::sleep(Duration::from_secs(3));
            let _ = writer.write_all(&line[1..2]);
            std::thread::sleep(Duration::from_secs(3));
            let _ = writer.write_all(&line[2..]);
        });
        let mut response = Vec::new();
        let read = BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut response);
        let elapsed = started.elapsed();
        assert!(read.is_ok(), "fragmented request was not answered at the absolute 5 s deadline; elapsed {:.3}s", elapsed.as_secs_f64());
        assert_eq!(BrokerReply::decode(&response), Some(BrokerReply::Cancel), "fragmented request after {:.3}s", elapsed.as_secs_f64());
        assert!(elapsed >= Duration::from_secs(5), "fragmented request answered before its 5 s deadline: {:.3}s", elapsed.as_secs_f64());
        assert!(broker.pending().is_none());
        assert!(rx.try_recv().is_err());
        drip.join().unwrap();
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn grant_env_shape() {
        let t = TestRepo::empty();
        let (broker, _rx) = start(&t);
        let grant = broker.grant("act").unwrap();
        let env = grant.env();
        assert_eq!(env.len(), 6);
        let names: Vec<String> = env.iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["GIT_ASKPASS", "SSH_ASKPASS", "SSH_ASKPASS_REQUIRE", "TREERING_ASKPASS", "TREERING_ASKPASS_SOCKET", "TREERING_ASKPASS_TOKEN"]);
        assert_eq!(env_value(&grant, "GIT_ASKPASS").as_os_str(), helper().as_os_str());
        assert_eq!(env_value(&grant, "SSH_ASKPASS").as_os_str(), helper().as_os_str());
        assert_eq!(env_value(&grant, "SSH_ASKPASS_REQUIRE").as_os_str(), OsStr::new("force"));
        assert_eq!(env_value(&grant, "TREERING_ASKPASS").as_os_str(), OsStr::new("1"));
        assert_eq!(env_value(&grant, "TREERING_ASKPASS_SOCKET").as_os_str(), socket(&broker).as_os_str());
        assert_hex_token(&token_of(&grant));
        drop(grant);
        broker.shutdown();
    }
}
