use std::{
    ffi::OsString,
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use super::protocol::{zeroize_bytes, BrokerReply, HelperRequest, MAX_LINE, MAX_REPLY_LINE};

const TIMEOUT: Duration = Duration::from_secs(5);

pub fn run(args: impl Iterator<Item = OsString>) -> i32 {
    run_with(args, |name| std::env::var_os(name), &mut std::io::stdout())
}

/// Askpass helper implementation. The socket path and one-shot token come from
/// the environment; the first argument is the prompt Git wants answered. No
/// stdin is read and nothing is logged, because the answer is a secret.
fn run_with(args: impl Iterator<Item = OsString>, env: impl Fn(&str) -> Option<OsString>, out: &mut dyn Write) -> i32 {
    let prompt = args.into_iter().next().map(|arg| arg.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(socket) = env("TREERING_ASKPASS_SOCKET").map(PathBuf::from) else { return 1; };
    let Some(token) = env("TREERING_ASKPASS_TOKEN").and_then(|token| token.into_string().ok()) else { return 1; };
    let Ok(mut request) = serde_json::to_vec(&HelperRequest { token, prompt }) else { return 1; };
    if request.len() >= MAX_LINE { return 1; }
    request.push(b'\n');
    let Some(mut stream) = connect(&socket) else { return 1; };
    if stream.set_write_timeout(Some(TIMEOUT)).is_err() { return 1; }
    if stream.write_all(&request).is_err() { return 1; }
    // A valid prompt can wait indefinitely for the user's answer; the action's
    // 600 s deadline, a revoked grant and broker shutdown terminate that wait.
    // Only the reply size is bounded here, not the wait itself.
    match read_reply(&mut stream) {
        Some(BrokerReply::Answer(answer)) => {
            let wrote = out.write_all(answer.as_str().as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush());
            if wrote.is_err() { 1 } else { 0 }
        }
        _ => 1,
    }
}

/// Read directly into one fixed-capacity allocation so neither buffered reads
/// nor growth leave behind a second wire copy. Drop wipes even partial I/O.
fn read_reply(reader: &mut impl Read) -> Option<BrokerReply> {
    struct ReplyLine(Vec<u8>);
    impl Drop for ReplyLine {
        fn drop(&mut self) { zeroize_bytes(&mut self.0); }
    }
    let mut line = ReplyLine(vec![0; MAX_REPLY_LINE]);
    let mut filled = 0;
    while filled < line.0.len() {
        match reader.read(&mut line.0[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(end) = line.0[filled..filled + n].iter().position(|&byte| byte == b'\n') {
                    filled += end + 1;
                    break;
                }
                filled += n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    BrokerReply::decode(&line.0[..filled])
}

/// A Unix socket connect can block behind a full listen backlog, so it runs on
/// a short-lived thread and the caller keeps the 5 s bound. The thread closes
/// the stream itself when the caller has already given up.
fn connect(path: &Path) -> Option<UnixStream> {
    let path = path.to_owned();
    let (sender, receiver) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("treering-askpass-connect".into())
        .spawn(move || { let _ = sender.send(UnixStream::connect(&path)); })
        .ok()?;
    let result = receiver.recv_timeout(TIMEOUT).ok().and_then(Result::ok);
    // On success the worker has already sent the stream and can be joined
    // immediately; on timeout it is left detached so the caller still returns
    // within the bound.
    if result.is_some() { let _ = thread.join(); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        os::unix::{ffi::OsStringExt, net::UnixListener},
        sync::mpsc,
        time::Duration,
    };
    use crate::test_common::TestRepo;

    fn args(prompt: &str) -> std::vec::IntoIter<OsString> { vec![OsString::from(prompt)].into_iter() }

    fn environment<'a>(socket: &'a std::path::Path, token: &'a str) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| match name {
            "TREERING_ASKPASS_SOCKET" => Some(socket.as_os_str().to_owned()),
            "TREERING_ASKPASS_TOKEN" => Some(OsString::from(token)),
            _ => None,
        }
    }

    #[test]
    fn client_requires_environment() {
        let t = TestRepo::empty();
        let socket = t.root.join("sock");
        let mut out = Vec::new();
        assert_eq!(run_with(args("prompt"), |_| None, &mut out), 1);
        assert!(out.is_empty());
        let mut out = Vec::new();
        assert_eq!(run_with(args("prompt"), |name| (name == "TREERING_ASKPASS_SOCKET").then(|| socket.as_os_str().to_owned()), &mut out), 1);
        assert!(out.is_empty());
        let mut out = Vec::new();
        assert_eq!(run_with(args("prompt"), |name| (name == "TREERING_ASKPASS_TOKEN").then(|| OsString::from("a".repeat(64))), &mut out), 1);
        assert!(out.is_empty());
    }

    #[test]
    fn client_prints_answer() {
        let t = TestRepo::empty();
        let socket = t.root.join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let token = "a".repeat(64);
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut line = Vec::new();
            BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
            tx.send(line).unwrap();
            stream.write_all(b"{\"answer\":\"secret\"}\n").unwrap();
        });
        let mut out = Vec::new();
        assert_eq!(run_with(args("Password for 'https://x':"), environment(&socket, &token), &mut out), 0);
        assert_eq!(out, b"secret\n");
        let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(request["token"], token);
        assert_eq!(request["prompt"], "Password for 'https://x':");
        server.join().unwrap();
    }

    #[test]
    fn client_accepts_worst_case_escaped_answer_and_rejects_arrays() {
        use crate::askpass::protocol::{MAX_REPLY_BYTES, MAX_TEXT};
        let t = TestRepo::empty();
        let token = "f".repeat(64);
        let answer = "\u{1}".repeat(MAX_TEXT);
        let reply = BrokerReply::Answer(crate::types::SecretAnswer::new(answer.clone())).encode().as_slice().to_vec();
        assert!(reply.len() > MAX_LINE, "worst-case reply must exceed the request line limit");
        assert_eq!(reply.len(), MAX_REPLY_BYTES + 1);
        let mut over = reply.clone();
        over.pop();
        over.push(b' ');
        over.push(b'\n');
        assert_eq!(over.len(), MAX_REPLY_BYTES + 2);
        let mut expected = answer.into_bytes();
        expected.push(b'\n');
        let mut crlf = reply.clone();
        crlf.pop();
        crlf.extend_from_slice(b"\r\n");
        let cases: Vec<(Vec<u8>, i32, Vec<u8>)> = vec![
            (crlf, 0, expected.clone()),
            (reply, 0, expected),
            (over, 1, Vec::new()),
            (b"[\"secret\"]\n".to_vec(), 1, Vec::new()),
        ];
        for (index, (reply, code, expected)) in cases.into_iter().enumerate() {
            let socket = t.root.join(format!("escaped{index}"));
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = Vec::new();
                BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
                stream.write_all(&reply).unwrap();
            });
            let mut out = Vec::new();
            assert_eq!(run_with(args("prompt"), environment(&socket, &token), &mut out), code);
            assert_eq!(out, expected);
            server.join().unwrap();
        }
    }

    #[test]
    fn reply_read_discards_partial_data_on_io_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(ErrorKind::ConnectionReset.into())
            }
        }
        let mut input = (&b"{\"answer\":\"fixture\"}"[..]).chain(Broken);
        assert!(read_reply(&mut input).is_none());
        assert!(matches!(read_reply(&mut &b"{\"answer\":\"fixture\"}"[..]), Some(BrokerReply::Answer(_))));
    }

    #[test]
    fn client_cancel_is_failure() {
        let t = TestRepo::empty();
        let socket = t.root.join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let token = "b".repeat(64);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = Vec::new();
            BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
            stream.write_all(b"{\"cancel\":true}\n").unwrap();
        });
        let mut out = Vec::new();
        assert_eq!(run_with(args("prompt"), environment(&socket, &token), &mut out), 1);
        assert!(out.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn client_unreachable_socket_is_failure() {
        let t = TestRepo::empty();
        let token = "c".repeat(64);
        let socket = t.root.join("missing.sock");
        let mut out = Vec::new();
        assert_eq!(run_with(args("prompt"), environment(&socket, &token), &mut out), 1);
        assert!(out.is_empty());
    }

    #[test]
    fn client_reads_first_argument_lossily_and_allows_no_prompt() {
        let t = TestRepo::empty();
        let socket = t.root.join("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let token = "d".repeat(64);
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = Vec::new();
            BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
            tx.send(line).unwrap();
            stream.write_all(b"{\"answer\":\"ok\"}\n").unwrap();
        });
        let prompt = OsString::from_vec(b"bad \xff prompt".to_vec());
        let mut out = Vec::new();
        assert_eq!(run_with(std::iter::once(prompt), environment(&socket, &token), &mut out), 0);
        let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(request["prompt"], "bad \u{fffd} prompt");
        server.join().unwrap();

        let listener = UnixListener::bind(t.root.join("second.sock")).unwrap();
        let socket = t.root.join("second.sock");
        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = Vec::new();
            BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
            tx.send(line).unwrap();
            stream.write_all(b"{\"answer\":\"ok\"}\n").unwrap();
        });
        let mut out = Vec::new();
        assert_eq!(run_with(std::iter::empty(), environment(&socket, &token), &mut out), 0);
        let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(request["prompt"], "");
        server.join().unwrap();
    }

    #[test]
    fn client_rejects_oversized_or_invalid_reply() {
        let t = TestRepo::empty();
        let token = "e".repeat(64);
        let oversized = format!("{{\"answer\":\"{}\"}}\n", "x".repeat(4097)).into_bytes();
        let replies: Vec<Vec<u8>> = vec![
            b"{\"answer\":\"a\\nb\"}\n".to_vec(),
            b"not json\n".to_vec(),
            b"{\"cancel\":false}\n".to_vec(),
            oversized,
        ];
        for (index, reply) in replies.into_iter().enumerate() {
            let socket = t.root.join(format!("sock{index}"));
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = Vec::new();
                BufReader::new(stream.try_clone().unwrap()).read_until(b'\n', &mut line).unwrap();
                stream.write_all(&reply).unwrap();
            });
            let mut out = Vec::new();
            assert_eq!(run_with(args("prompt"), environment(&socket, &token), &mut out), 1);
            assert!(out.is_empty());
            server.join().unwrap();
        }
    }
}
