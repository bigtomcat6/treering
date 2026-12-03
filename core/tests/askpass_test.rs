mod common;

use common::{git_binary, ActionFixture, TestRepo, TestService};
use treering_core::{
    askpass::{AskpassBroker, PromptView},
    exec::{CancelToken, OpPolicy, OpOutput, OpRunner, UserEnv},
    git::{DiscoveryEnv, Runner},
    notice::{Notice, Notifier},
    types::*,
};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{mpsc, Arc},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);

fn legacy_get(service: &treering_core::service::Service) -> PromptState {
    service.get_prompt(serde_json::from_str(r#"{"requestId":"get"}"#).unwrap()).unwrap()
}

fn legacy_answer(service: &treering_core::service::Service, prompt_id: &str, answer: Option<&str>) -> bool {
    let wire = serde_json::json!({"requestId": "answer", "promptId": prompt_id, "answer": answer});
    service.answer_prompt(serde_json::from_value(wire).unwrap()).unwrap().accepted
}

fn discovery_env() -> DiscoveryEnv {
    DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }
}

fn start_broker() -> (AskpassBroker, mpsc::Receiver<Notice>) {
    let (tx, rx) = mpsc::channel();
    let notifier: Notifier = Arc::new(move |notice| { let _ = tx.send(notice); });
    (AskpassBroker::start(PathBuf::from(env!("CARGO_BIN_EXE_treering-askpass")), Some(notifier)).unwrap(), rx)
}

fn env_value(grant: &treering_core::askpass::AskpassGrant, name: &str) -> OsString {
    grant.env().iter().find(|(key, _)| key == name).expect("grant env").1.clone()
}

fn user_env(home: &TestRepo) -> UserEnv {
    UserEnv::for_test(&home.root, &home.root.join("gitconfig"), &git_binary())
}

fn start_fill(env: UserEnv, cwd: PathBuf) -> JoinHandle<Result<OpOutput, AppError>> {
    let git = git_binary();
    std::thread::spawn(move || {
        OpRunner::new().run(
            &git, &cwd,
            &[OsString::from("credential"), OsString::from("fill")],
            &env,
            b"protocol=https\nhost=example.invalid\n\n",
            OpPolicy::local(),
            &CancelToken::new(),
        )
    })
}

fn wait_prompt(broker: &AskpassBroker) -> PromptView {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(prompt) = broker.pending() { return prompt; }
        assert!(Instant::now() < deadline, "timed out waiting for a broker prompt");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_service_prompt(service: &treering_core::service::Service) -> PromptViewWire {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(prompt) = service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt {
            return prompt;
        }
        assert!(Instant::now() < deadline, "timed out waiting for a service prompt");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn join_with_deadline<T: Send + 'static>(handle: JoinHandle<T>, what: &str) -> T {
    let deadline = Instant::now() + WAIT;
    while !handle.is_finished() {
        assert!(Instant::now() < deadline, "{what} did not finish within {WAIT:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().expect("worker panicked")
}

fn output_text(output: &OpOutput) -> String { String::from_utf8_lossy(&output.stdout).into_owned() }

fn assert_git_failed(result: Result<OpOutput, AppError>, what: &str) {
    match result {
        Ok(output) => assert_ne!(output.status, 0, "{what}: Git succeeded; stderr={}", String::from_utf8_lossy(&output.stderr)),
        Err(error) => panic!("{what}: expected a normal Git failure, got runner error {error:?}"),
    }
}

fn assert_line(text: &str, expected: &str) {
    assert!(text.lines().any(|line| line == expected), "missing {expected:?} in {text:?}");
}

#[test]
fn credential_fill_two_prompts() {
    let home = TestRepo::empty();
    let (broker, rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());

    let first = wait_prompt(&broker);
    let Notice::PromptPending(first_generation) = rx.recv_timeout(WAIT).unwrap() else { panic!("expected prompt notice"); };
    assert_eq!(first.prompt_id, format!("prompt_{first_generation}"));
    assert!(!first.secret, "{first:?}");
    assert!(first.text.contains("Username"), "{first:?}");
    assert!(broker.answer(&first.prompt_id, Some(SecretAnswer::new("u".into()))).unwrap());

    let second = wait_prompt(&broker);
    let Notice::PromptPending(second_generation) = rx.recv_timeout(WAIT).unwrap() else { panic!("expected prompt notice"); };
    assert_eq!(second.prompt_id, format!("prompt_{second_generation}"));
    assert!(second_generation > first_generation);
    assert!(second.secret, "{second:?}");
    assert!(second.text.contains("Password"), "{second:?}");
    assert!(broker.answer(&second.prompt_id, Some(SecretAnswer::new("p".into()))).unwrap());

    let output = join_with_deadline(git, "credential fill").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    let text = output_text(&output);
    assert_line(&text, "username=u");
    assert_line(&text, "password=p");
    assert!(broker.pending().is_none());
    drop(grant);
    broker.shutdown();
}

#[test]
fn cancel_makes_git_fail() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());

    let prompt = wait_prompt(&broker);
    assert!(prompt.text.contains("Username"), "{prompt:?}");
    assert!(broker.answer(&prompt.prompt_id, None).unwrap());
    let result = join_with_deadline(git, "cancelled credential fill");
    assert_git_failed(result, "cancelled credential fill");
    assert!(broker.pending().is_none());
    drop(grant);
    broker.shutdown();
}

#[test]
fn no_grant_means_no_prompt() {
    let home = TestRepo::empty();
    let (broker, rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let token = env_value(&grant, "TREERING_ASKPASS_TOKEN");
    assert_eq!(token.len(), 64);
    // Nobody answers this stale token: the broker must reject it without ever
    // exposing a pending prompt.
    drop(grant);
    let git = start_fill(env, home.root.clone());
    let result = join_with_deadline(git, "unauthorised credential fill");
    assert_git_failed(result, "unauthorised credential fill");
    assert!(broker.pending().is_none());
    assert!(rx.try_recv().is_err(), "an unauthorised request must not notify a prompt");
    broker.shutdown();
}

#[test]
fn non_ascii_answer_roundtrip() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());

    let username = wait_prompt(&broker);
    assert!(!username.secret);
    assert!(broker.answer(&username.prompt_id, Some(SecretAnswer::new("u".into()))).unwrap());
    let password = wait_prompt(&broker);
    assert!(password.secret);
    assert!(broker.answer(&password.prompt_id, Some(SecretAnswer::new("pässwörd".into()))).unwrap());

    let output = join_with_deadline(git, "non-ASCII credential fill").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    assert_line(&output_text(&output), "password=pässwörd");
    assert!(broker.pending().is_none());
    drop(grant);
    broker.shutdown();
}

#[test]
fn service_prompt_endpoints() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());
    let first = wait_prompt(&broker);

    let service = TestService::new(Runner::new(), discovery_env());
    service.set_askpass(broker);
    let got = service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt.expect("prompt after set_askpass");
    assert_eq!(got.prompt_id, first.prompt_id);
    assert_eq!(got.action_request_id, "act");
    assert!(!got.secret);

    let accepted = service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: got.prompt_id.clone(), answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap();
    assert!(accepted.accepted);

    let second = wait_service_prompt(&service);
    assert!(second.secret);
    let accepted = service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: second.prompt_id, answer: Some(SecretAnswer::new("p".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap();
    assert!(accepted.accepted);

    let output = join_with_deadline(git, "service credential fill").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    let text = output_text(&output);
    assert_line(&text, "username=u");
    assert_line(&text, "password=p");

    let stale = service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: got.prompt_id, answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap();
    assert!(!stale.accepted, "an answered prompt must not be answerable twice");
    assert!(service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt.is_none());
    service.shutdown();
    drop(grant);
}

#[test]
fn legacy_cancel_cannot_cross_broker_replacement() {
    let home = TestRepo::empty();
    let service = TestService::new(Runner::new(), discovery_env());
    let start = || {
        let (broker, notices) = start_broker();
        let grant = broker.grant("reused-action").unwrap();
        let git = start_fill(user_env(&home).with_askpass(&grant), home.root.clone());
        assert!(matches!(notices.recv_timeout(WAIT).unwrap(), Notice::PromptPending(_)));
        (broker, grant, git)
    };
    let (broker, _first_grant, first) = start();
    service.set_askpass(broker);
    let stale = legacy_get(&service).prompt.unwrap();
    let (broker, _second_grant, second) = start();
    service.set_askpass(broker);
    let live = legacy_get(&service).prompt.unwrap();
    assert!(!legacy_answer(&service, &stale.prompt_id, Some("obsolete")));
    assert!(!legacy_answer(&service, &stale.prompt_id, None));
    assert_eq!(legacy_get(&service).prompt.unwrap().prompt_id, live.prompt_id);
    assert!(legacy_answer(&service, &live.prompt_id, None));
    assert_git_failed(join_with_deadline(first, "replaced broker"), "replaced broker");
    assert_git_failed(join_with_deadline(second, "legacy cancel"), "legacy cancel");
    service.shutdown();
}

#[test]
fn service_rejects_invalid_prompt_ids_with_and_without_broker() {
    let invalid = [String::new(), "prompt_/bad".to_owned(), "x".repeat(129)];
    let service = TestService::new(Runner::new(), discovery_env());
    for prompt_id in &invalid {
        let error = service.answer_prompt(AnswerPromptRequest {
            request_id: "answer".into(), prompt_id: prompt_id.clone(), answer: None,
            repo_id: None, action_request_id: Some("act".into()),
        }).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "without a broker: {prompt_id:?}");
    }

    let (broker, _rx) = start_broker();
    service.set_askpass(broker);
    for prompt_id in &invalid {
        let error = service.answer_prompt(AnswerPromptRequest {
            request_id: "answer".into(), prompt_id: prompt_id.clone(), answer: None,
            repo_id: None, action_request_id: Some("act".into()),
        }).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "with a broker: {prompt_id:?}");
    }
    service.shutdown();
}

#[test]
fn stale_prompt_id_does_not_consume_a_pending_prompt() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());
    let first = wait_prompt(&broker);

    let service = TestService::new(Runner::new(), discovery_env());
    service.set_askpass(broker);
    let stale = service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: "prompt_stale".into(), answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap();
    assert!(!stale.accepted, "a valid but expired prompt ID must not be accepted");
    let still = service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt
        .expect("a stale answer must not consume the pending prompt");
    assert_eq!(still.prompt_id, first.prompt_id);

    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: still.prompt_id, answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);
    let second = wait_service_prompt(&service);
    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: second.prompt_id, answer: Some(SecretAnswer::new("p".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);

    let output = join_with_deadline(git, "credential fill after a stale prompt ID").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    let text = output_text(&output);
    assert_line(&text, "username=u");
    assert_line(&text, "password=p");
    service.shutdown();
    drop(grant);
}

#[test]
fn mismatched_owner_does_not_consume_the_pending_prompt() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());
    let first = wait_prompt(&broker);

    let service = TestService::new(Runner::new(), discovery_env());
    service.set_askpass(broker);
    let got = wait_service_prompt(&service);
    assert_eq!(got.prompt_id, first.prompt_id);

    // A stale or foreign owner may not answer, cancel, or consume the prompt.
    for (repo_id, action_request_id) in [(None, Some("other")), (Some("repo_other"), None)] {
        let rejected = service.answer_prompt(AnswerPromptRequest {
            request_id: "answer".into(), prompt_id: got.prompt_id.clone(),
            answer: Some(SecretAnswer::new("stolen".into())), repo_id: repo_id.map(str::to_owned),
            action_request_id: action_request_id.map(str::to_owned),
        }).unwrap();
        assert!(!rejected.accepted, "foreign owner {action_request_id:?} was accepted");
    }
    let rejected = service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: got.prompt_id.clone(),
        answer: Some(SecretAnswer::new("stolen".into())), repo_id: Some("repo_other".into()),
        action_request_id: Some("act".into()),
    }).unwrap();
    assert!(!rejected.accepted, "a foreign repository was accepted");
    let still = service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt
        .expect("a foreign answer must not consume the pending prompt");
    assert_eq!(still.prompt_id, first.prompt_id);

    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: still.prompt_id, answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);
    let second = wait_service_prompt(&service);
    assert!(second.secret);
    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: second.prompt_id, answer: Some(SecretAnswer::new("p".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);
    let output = join_with_deadline(git, "credential fill after a mismatched owner").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    let text = output_text(&output);
    assert_line(&text, "username=u");
    assert_line(&text, "password=p");
    service.shutdown();
    drop(grant);
}

#[test]
fn answer_request_debug_never_echoes_the_secret() {
    let request = AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: "prompt_1".into(),
        answer: Some(SecretAnswer::new("do-not-print-this".into())),
        repo_id: None, action_request_id: Some("act".into()),
    };
    let debug = format!("{request:?}");
    assert!(!debug.contains("do-not-print-this"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
}

#[test]
fn pending_prompt_survives_invalidate() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());
    let first = wait_prompt(&broker);

    let service = TestService::new(Runner::new(), discovery_env());
    service.set_askpass(broker);
    service.invalidate();
    let got = service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: None }).unwrap().prompt.expect("prompt must survive invalidate");
    assert_eq!(got.prompt_id, first.prompt_id);
    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: got.prompt_id, answer: Some(SecretAnswer::new("u".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);
    let second = wait_service_prompt(&service);
    assert!(service.answer_prompt(AnswerPromptRequest {
        request_id: "answer".into(), prompt_id: second.prompt_id, answer: Some(SecretAnswer::new("p".into())),
        repo_id: None, action_request_id: Some("act".into()),
    }).unwrap().accepted);

    let output = join_with_deadline(git, "credential fill after invalidate").unwrap();
    assert_eq!(output.status, 0, "stderr={}", String::from_utf8_lossy(&output.stderr));
    let text = output_text(&output);
    assert_line(&text, "username=u");
    assert_line(&text, "password=p");
    service.shutdown();
    drop(grant);
}

#[test]
fn shutdown_cancels_pending_prompt_quickly() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let env = user_env(&home).with_askpass(&grant);
    let git = start_fill(env, home.root.clone());
    let _prompt = wait_prompt(&broker);
    let dir = broker.socket_dir().to_path_buf();

    let service = TestService::new(Runner::new(), discovery_env());
    service.set_askpass(broker);
    let started = Instant::now();
    service.shutdown();
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "Service::shutdown took {elapsed:?}");
    let result = join_with_deadline(git, "credential fill after shutdown");
    assert_git_failed(result, "credential fill after shutdown");
    assert!(!dir.exists(), "shutdown must remove the askpass socket directory");
    drop(grant);
}

#[test]
fn network_action_gets_askpass_env() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    let marker = t.root.join("askpass-marker");
    let script = t.executable(
        b"askpass-ssh.sh",
        format!("#!/bin/sh\n\"$SSH_ASKPASS\" \"Password for test:\" > '{}'\nexit 1\n", marker.display()).as_bytes(),
    );
    t.git(&["config", "core.sshCommand", script.to_str().unwrap()]);
    t.git(&["remote", "add", "origin", "ssh://example.invalid/r.git"]);

    let (broker, _rx) = start_broker();
    let f = Arc::new(ActionFixture::open(&t));
    f.service.set_askpass(broker);
    let repo_id = f.repo.repo_id.clone();
    let worker_repo_id = repo_id.clone();
    let query_id = f.history.query_id.clone();
    let worker = {
        let f = Arc::clone(&f);
        std::thread::spawn(move || f.service.run_action(RunActionRequest {
            request_id: "fetch-act".into(), repo_id: worker_repo_id, query_id,
            action: Action::Fetch { remote: Some("origin".into()), prune: false, prune_tags: false },
        }))
    };

    let deadline = Instant::now() + WAIT;
    let mut answered = 0;
    loop {
        if worker.is_finished() { break; }
        match f.service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: Some(repo_id.clone()) }).unwrap().prompt {
            Some(prompt) => {
                // Git 2.47 probes `ssh -G` before the real connection, so the
                // local stand-in legitimately prompts once per invocation.
                assert!(prompt.secret, "{prompt:?}");
                assert_eq!(prompt.action_request_id, "fetch-act");
                assert_eq!(prompt.text, "Password for test:");
                assert_eq!(legacy_get(&f.service).prompt.as_ref(), Some(&prompt));
                assert!(legacy_answer(&f.service, &prompt.prompt_id, Some("p")));
                answered += 1;
                assert!(answered <= 4, "the ssh stand-in produced an unexpected prompt loop");
            }
            None => {
                assert!(!worker.is_finished(), "fetch finished before asking for credentials");
                assert!(Instant::now() < deadline, "timed out waiting for the fetch credential prompt");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
    assert!(answered >= 1, "the fetch never used the askpass environment");

    let result = join_with_deadline(worker, "fetch action").unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh, "the fetch process started, so the view must refresh");
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Fetch);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert_eq!(std::fs::read(&marker).unwrap(), b"p\n", "the helper answer did not reach the ssh command");
    assert!(f.service.get_prompt(GetPromptRequest { request_id: "get".into(), repo_id: Some(repo_id) }).unwrap().prompt.is_none(), "the grant must be released with the action");
    f.service.shutdown();
}

#[test]
fn with_askpass_adds_exactly_the_grant_environment() {
    let home = TestRepo::empty();
    let (broker, _rx) = start_broker();
    let grant = broker.grant("act").unwrap();
    let base = user_env(&home);
    let env = base.with_askpass(&grant);
    for (name, value) in grant.env() {
        assert_eq!(env.var(name.to_str().unwrap()), Some(value.as_os_str()), "{name:?}");
    }
    assert_eq!(env.var("GIT_TERMINAL_PROMPT"), Some(std::ffi::OsStr::new("0")));
    assert_eq!(env.var("TREERING_ASKPASS"), Some(std::ffi::OsStr::new("1")));
    assert_eq!(env.vars().len(), base.vars().len() + grant.env().len());
    drop(grant);
    broker.shutdown();
}
