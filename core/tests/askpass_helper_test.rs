use treering_core::{
    askpass::{AskpassBroker, AskpassGrant},
    notice::{Notice, Notifier},
    types::SecretAnswer,
};
use std::{
    ffi::OsString,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

fn env_value(grant: &AskpassGrant, name: &str) -> OsString {
    grant.env().iter().find(|(key, _)| key == name).expect("grant env").1.clone()
}

/// The real broker and the real `treering-askpass` binary: a valid prompt keeps the
/// helper waiting for the manual answer, which may take longer than the 5 s
/// connection/request bound. The wait is bounded by a deadline and polls the
/// child, so it does not assert after a blind fixed sleep.
#[test]
fn real_helper_waits_past_five_seconds_for_manual_answer() {
    let (tx, rx) = mpsc::channel();
    let notifier: Notifier = Arc::new(move |notice| { let _ = tx.send(notice); });
    let broker = AskpassBroker::start(PathBuf::from(env!("CARGO_BIN_EXE_treering-askpass")), Some(notifier)).unwrap();
    let grant = broker.grant("act").unwrap();
    let helper = env_value(&grant, "GIT_ASKPASS");
    let mut child = Command::new(helper)
        .arg("Password for 'https://example.invalid':")
        .env_clear()
        .envs(grant.env().iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Notice::PromptPending(1), "prompt notice");
    let noticed = Instant::now();
    let answer_at = noticed + Duration::from_millis(5_500);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let output = child.wait_with_output().unwrap();
            panic!(
                "helper exited before the manual answer: status={status:?} elapsed since notice={:.3}s stderr={}",
                noticed.elapsed().as_secs_f64(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let now = Instant::now();
        if now >= answer_at { break; }
        std::thread::sleep((answer_at - now).min(Duration::from_millis(25)));
    }
    let pending = broker.pending().expect("prompt is still waiting for its answer");
    assert_eq!(pending.prompt_id, "prompt_1");
    assert!(broker.answer(&pending.prompt_id, Some(SecretAnswer::new("late-secret".into()))).unwrap());
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if child.try_wait().unwrap().is_some() { break; }
        if Instant::now() >= exit_deadline {
            let _ = child.kill();
            panic!("helper did not exit after its late answer");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "helper exit={:?} stderr={}", output.status, String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"late-secret\n");
    assert!(noticed.elapsed() >= Duration::from_millis(5_500), "answer reached the helper after only {:.3}s", noticed.elapsed().as_secs_f64());
    eprintln!("helper answered after {:.3}s", noticed.elapsed().as_secs_f64());
    assert!(broker.pending().is_none());
    drop(grant);
    broker.shutdown();
}
