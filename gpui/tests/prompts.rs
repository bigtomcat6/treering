//! Credential prompt feature coverage.
//!
//! The end-to-end cases start the real `treering-askpass` helper process and
//! feed a real `AskpassBroker` installed on a fresh `CoreSession`. Git's
//! calling convention is simulated by passing the prompt as the helper's first
//! argument and the broker's socket/token environment variables. The answer is
//! asserted on the helper's stdout. One further case renders the real
//! `WindowView` with the production `mounts.rs` registration: a scoped grant
//! from a live core action drives the helper through a local SSH stand-in, and
//! the mounted prompt is checked above an open Preferences overlay, including
//! cancelled and answered routing and focus restoration.
//!
//! All fixtures live under the process temporary directory with a fresh HOME
//! and data directory, and no saved application data is present before startup.
//! Run with DISPLAY and WAYLAND_DISPLAY unset.

pub use treering::{app_state, data, jobs, session, view, widgets};

#[path = "../src/features/prompts/mod.rs"]
mod prompts;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use gpui::{
    Entity, IntoElement, Modifiers, Render, Subscription, TestAppContext, VisualTestContext, div,
    point, prelude::*,
};
use treering_core::askpass::{AskpassBroker, AskpassGrant};
use treering_core::exec::UserEnv;
use treering_core::notice::{Notice, Notifier};
use treering_core::service::Service;
use treering_core::types::{
    Action, AnswerPromptRequest, GraphSelection, GetPromptRequest, LoadGraphRequest, Preferences,
    RunActionRequest,
};

use treering::app_state::AppState;
use treering::data::{LoadedGraph, repo_graph_from_result};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering::view::WindowView;

use prompts::{MAX_PROMPT_CHARS, PromptController};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const WAIT: Duration = Duration::from_secs(20);
const ANSWER_SECRET: &str = "fixture-secret";

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
    tmp: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::named(&format!(
            "treering-prompts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    /// A disposable root whose path contains spaces, used to prove the
    /// shell-parsed `core.sshCommand` invocation quotes the fixture path.
    fn new_with_spaces() -> Self {
        Self::named(&format!(
            "treering prompts {}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn named(name: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let root = base.join(name);
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let data = root.join("data");
        let tmp = root.join("tmp");
        for path in [&home, &data, &tmp] {
            std::fs::create_dir_all(path).expect("create fixture directory");
        }
        Self {
            root,
            home,
            data,
            tmp,
        }
    }

    fn fresh_data_directory(&self) -> bool {
        std::fs::read_dir(&self.data)
            .expect("read data dir")
            .next()
            .is_none()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct PromptHost {
    state: Entity<AppState>,
    prompt: Entity<PromptController>,
    original: Entity<widgets::TextInput>,
    _prompt_observer: Subscription,
}

impl Render for PromptHost {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .child(self.original.clone())
            .child(self.prompt.clone())
    }
}

fn helper_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TREERING_ASKPASS_BIN") {
        let path = PathBuf::from(path);
        assert!(path.is_file(), "TREERING_ASKPASS_BIN must name a file");
        return path;
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("treering-askpass"));
            if let Some(target) = dir.parent() {
                candidates.push(target.join("treering-askpass"));
            }
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("debug")
            .join("treering-askpass"),
    );
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or_else(|| {
            panic!(
                "treering-askpass is not built; run `cargo build --workspace --locked` before this test"
            )
        })
}

fn prompt_session(fixture: &Fixture) -> (Arc<CoreSession>, AskpassGrant, Receiver<Notice>) {
    let session = CoreSession::open_in(fixture.data.clone()).expect("open fresh session");
    assert_eq!(
        session.preferences(),
        Preferences::default(),
        "a fresh data directory must expose default preferences"
    );
    let (sender, receiver) = mpsc::channel();
    let notifier: Notifier = Arc::new(move |notice| {
        let _ = sender.send(notice);
    });
    let broker = AskpassBroker::start(helper_path(), Some(notifier)).expect("start askpass broker");
    let grant = broker.grant("fixture-action").expect("grant askpass");
    session.service().set_askpass(broker);
    (session, grant, receiver)
}

fn open_window(
    cx: &mut TestAppContext,
    session: Arc<CoreSession>,
) -> (Entity<PromptHost>, &mut VisualTestContext) {
    cx.add_window_view(|_window, cx| {
        let state = cx.new(|cx| {
            AppState::new_launch_with_session(None, session.clone(), Jobs::default(), cx)
        });
        let prompt = match prompts::mount(state.clone(), _window, cx).downcast::<PromptController>()
        {
            Ok(prompt) => prompt,
            Err(_) => panic!("the prompt mount must return the credential prompt overlay"),
        };
        let original = cx.new(|cx| {
            widgets::TextInput::with_selector("", "Original control", "treering-test-original", cx)
        });
        let _prompt_observer = cx.observe(&prompt, |_, _, cx| cx.notify());
        PromptHost {
            state,
            prompt,
            original,
            _prompt_observer,
        }
    })
}

fn run_helper(fixture: &Fixture, grant: &AskpassGrant, prompt: &str) -> Child {
    let mut command = Command::new(helper_path());
    command
        .arg(prompt)
        .env_clear()
        .env("HOME", &fixture.home)
        .env("TMPDIR", &fixture.tmp)
        .envs(
            grant
                .env()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.spawn().expect("spawn treering-askpass")
}

struct HelperOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

fn wait_child(child: &mut Child, cx: &mut VisualTestContext) -> HelperOutput {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if let Some(status) = child.try_wait().expect("wait for askpass helper") {
            let mut out = Vec::new();
            let mut err = Vec::new();
            if let Some(mut stdout) = child.stdout.take() {
                stdout.read_to_end(&mut out).expect("read helper stdout");
            }
            if let Some(mut stderr) = child.stderr.take() {
                stderr.read_to_end(&mut err).expect("read helper stderr");
            }
            return HelperOutput {
                status,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            };
        }
        assert!(
            Instant::now() < deadline,
            "treering-askpass did not finish before the deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait for a child without advancing the GPUI executor, so a worker result
/// that is ready stays queued for teardown-race coverage. The caller pumps
/// later when it wants delivery.
fn wait_child_queued(child: &mut Child) -> HelperOutput {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("wait for askpass helper") {
            let mut out = Vec::new();
            let mut err = Vec::new();
            if let Some(mut stdout) = child.stdout.take() {
                stdout.read_to_end(&mut out).expect("read helper stdout");
            }
            if let Some(mut stderr) = child.stderr.take() {
                stderr.read_to_end(&mut err).expect("read helper stderr");
            }
            return HelperOutput {
                status,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            };
        }
        assert!(
            Instant::now() < deadline,
            "treering-askpass did not finish before the deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_child_without_window(child: &mut Child, cx: &mut VisualTestContext) -> HelperOutput {
    let deadline = Instant::now() + WAIT;
    loop {
        cx.cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if let Some(status) = child.try_wait().expect("wait for askpass helper") {
            let mut out = Vec::new();
            let mut err = Vec::new();
            if let Some(mut stdout) = child.stdout.take() {
                stdout.read_to_end(&mut out).expect("read helper stdout");
            }
            if let Some(mut stderr) = child.stderr.take() {
                stderr.read_to_end(&mut err).expect("read helper stderr");
            }
            return HelperOutput {
                status,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            };
        }
        assert!(
            Instant::now() < deadline,
            "treering-askpass did not finish before the deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pump(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(5));
}

fn wait_for(cx: &mut VisualTestContext, selector: &'static str) {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "selector {selector} did not render before the deadline"
        );
    }
}

fn wait_for_prompt_clear(prompt: &Entity<PromptController>, cx: &mut VisualTestContext) {
    // GPUI's rendered-frame debug-bounds map retains an element's last bounds
    // after it stops rendering, so absence must come from the feature state.
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if prompt.read_with(cx, |prompt, _| prompt.prompt_id().is_none()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the credential prompt did not clear"
        );
    }
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    pump(cx);
}

/// Click without pumping the GPUI executor, so a worker result that is ready
/// stays queued and a teardown can be tested against an in-flight answer.
fn click_without_pump(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
}

fn feed(state: &Entity<AppState>, cx: &mut VisualTestContext, notice: Notice) {
    state.update(cx, |state, cx| state.deliver_notice_for_test(notice, cx));
    pump(cx);
}

fn next_prompt_notice(receiver: &Receiver<Notice>) -> Notice {
    receiver
        .recv_timeout(WAIT)
        .expect("askpass broker prompt notice")
}

fn wait_for_status(state: &Entity<AppState>, cx: &mut VisualTestContext, needle: &str) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if let Some(status) = state.read_with(cx, |state, _| state.status().map(|s| s.text.clone()))
        {
            if status.contains(needle) {
                return status;
            }
        }
        assert!(
            Instant::now() < deadline,
            "status containing {needle:?} never appeared"
        );
    }
}

#[test]
fn prompt_text_is_inert_bounded_display_data() {
    let raw = "\u{1b}[31mPassword for 'https://example.invalid':\u{7}\u{202E}";
    let rendered = prompts::prompt_display_text(raw);
    assert!(!rendered.chars().any(|ch| ch.is_control()));
    assert!(!rendered.contains('\u{202E}'));
    assert!(rendered.contains("Password for 'https://example.invalid':"));
    assert!(rendered.contains("[31m"));

    let long = "a".repeat(MAX_PROMPT_CHARS + 40);
    let truncated = prompts::prompt_display_text(&long);
    assert_eq!(truncated.chars().count(), MAX_PROMPT_CHARS + 1);
    assert!(truncated.ends_with('…'));
}

#[gpui::test]
fn helper_prompt_shows_and_answer_reaches_helper_stdout(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    assert!(
        fixture.fresh_data_directory(),
        "the end-to-end fixture must start with no saved data"
    );
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());

    let mut child = run_helper(&fixture, &grant, "Username for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    assert!(matches!(notice, Notice::PromptPending(_)));
    feed(&state, cx, notice);
    wait_for(cx, "treering-prompt-dialog");

    assert_eq!(
        prompt.read_with(cx, |prompt, _| prompt.display_text().map(str::to_string)),
        Some("Username for 'https://example.invalid': ".to_string())
    );
    assert!(!prompt.read_with(cx, |prompt, _| prompt.is_secret()));
    assert_eq!(
        prompt.read_with(cx, |prompt, _| prompt
            .action_request_id()
            .map(str::to_string)),
        Some("fixture-action".to_string()),
        "the wire prompt must stay bound to the action that requested it"
    );
    assert!(cx.debug_bounds("treering-prompt-plain-input").is_some());
    assert!(cx.debug_bounds("treering-prompt-secret-input").is_none());

    click(cx, "treering-prompt-plain-input");
    cx.simulate_input("fixture-user");
    cx.simulate_keystrokes("enter");
    wait_for_prompt_clear(&prompt, cx);
    assert_eq!(
        prompt.read_with(cx, |prompt, _| prompt
            .action_request_id()
            .map(str::to_string)),
        None
    );

    let output = wait_child(&mut child, cx);
    assert!(output.status.success(), "helper failed: {}", output.stderr);
    assert_eq!(output.stdout, "fixture-user\n", "stderr={}", output.stderr);

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn cancel_answers_none_and_makes_the_helper_fail(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());

    let mut child = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    feed(&state, cx, notice);
    wait_for(cx, "treering-prompt-dialog");
    assert!(cx.debug_bounds("treering-prompt-secret-input").is_some());
    cx.simulate_keystrokes("escape");
    wait_for_prompt_clear(&prompt, cx);
    wait_for_status(&state, cx, "cancelled");

    let output = wait_child(&mut child, cx);
    assert!(!output.status.success(), "a cancelled helper must fail");
    assert_eq!(output.stdout, "");

    // The same controller can show the next prompt after a cancel.
    let mut next = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let next_notice = next_prompt_notice(&notices);
    feed(&state, cx, next_notice);
    wait_for(cx, "treering-prompt-dialog");
    assert!(prompt.read_with(cx, |prompt, _| prompt.is_secret()));
    drop(next.kill());
    let _ = next.wait();

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn stale_prompt_id_closes_the_dialog_and_reports_expiry(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());

    let mut child = run_helper(&fixture, &grant, "Username for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    feed(&state, cx, notice);
    wait_for(cx, "treering-prompt-dialog");

    // Another consumer answers the prompt before this dialog submits. Core
    // now rejects the old prompt id as stale.
    let pending = session
        .service()
        .get_prompt(GetPromptRequest {
            request_id: "outside-read".into(),
            repo_id: None,
        })
        .expect("read pending prompt")
        .prompt
        .expect("a prompt is pending");
    let outside = session
        .service()
        .answer_prompt(AnswerPromptRequest {
            request_id: "outside-answer".into(),
            prompt_id: pending.prompt_id,
            answer: None,
            repo_id: None,
            action_request_id: Some(pending.action_request_id),
        })
        .expect("outside answer");
    assert!(outside.accepted);
    wait_child(&mut child, cx);

    click(cx, "treering-prompt-plain-input");
    cx.simulate_input("late-answer");
    click(cx, "treering-prompt-ok");
    wait_for_prompt_clear(&prompt, cx);
    wait_for_status(&state, cx, "expired");
    assert_eq!(
        prompt.read_with(cx, |prompt, _| prompt.prompt_id()),
        None
    );

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn two_consecutive_prompts_are_sequential(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());

    let mut first = run_helper(&fixture, &grant, "Username for 'https://example.invalid': ");
    let first_notice = next_prompt_notice(&notices);
    feed(&state, cx, first_notice);
    wait_for(cx, "treering-prompt-dialog");
    click(cx, "treering-prompt-plain-input");
    cx.simulate_input("first-user");
    click(cx, "treering-prompt-ok");
    wait_for_prompt_clear(&prompt, cx);
    let first_output = wait_child(&mut first, cx);
    assert!(first_output.status.success());
    assert_eq!(first_output.stdout, "first-user\n");

    let mut second = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let second_notice = next_prompt_notice(&notices);
    feed(&state, cx, second_notice);
    wait_for(cx, "treering-prompt-dialog");
    assert!(prompt.read_with(cx, |prompt, _| prompt.is_secret()));
    assert!(cx.debug_bounds("treering-prompt-secret-input").is_some());
    click(cx, "treering-prompt-secret-input");
    cx.simulate_input(ANSWER_SECRET);
    let debug = prompt
        .read_with(cx, |prompt, cx| prompt.field_debug(cx))
        .expect("secret field debug");
    assert_eq!(debug, "SecretInput(<redacted>)");
    assert!(!debug.contains(ANSWER_SECRET));
    assert!(
        !format!("{prompt:?}").contains(ANSWER_SECRET),
        "the controller debug output must not expose the secret"
    );
    click(cx, "treering-prompt-ok");
    wait_for_prompt_clear(&prompt, cx);
    assert_eq!(
        prompt.read_with(cx, |prompt, _| prompt.last_secret_zeroed()),
        Some(true)
    );

    let second_output = wait_child(&mut second, cx);
    assert!(second_output.status.success());
    assert_eq!(second_output.stdout, format!("{ANSWER_SECRET}\n"));
    let status = state.read_with(cx, |state, _| state.status().map(|s| s.text.clone()));
    assert!(
        status
            .as_deref()
            .is_none_or(|text| !text.contains(ANSWER_SECRET)),
        "status leaked the secret: {status:?}"
    );

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn closing_the_window_cancels_the_pending_prompt(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());

    let mut child = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    let state = host.read_with(cx, |host, _| host.state.clone());
    feed(&state, cx, notice);
    wait_for(cx, "treering-prompt-dialog");

    // Release the test's strong handle first; the window then owns the only
    // remaining reference to the prompt overlay.
    drop(host);
    cx.update(|window, _| window.remove_window());
    cx.cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    let output = wait_child_without_window(&mut child, cx);
    assert!(!output.status.success(), "closing must cancel the helper");
    assert_eq!(output.stdout, "");

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn tab_traps_focus_and_keyboard_cancel_restores_the_original_control(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());
    let original = host.read_with(cx, |host, cx| host.original.read(cx).focus_handle());
    cx.update(|window, _| window.focus(&original));
    pump(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(original.clone()),
        "the test control starts focused"
    );

    let mut child = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    feed(&state, cx, notice);
    wait_for(cx, "treering-prompt-dialog");

    let (field, cancel, ok) = prompt
        .read_with(cx, |prompt, cx| prompt.focus_handles(cx))
        .expect("the dialog exposes its focus order");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(field.clone()),
        "the dialog takes focus on its answer field"
    );

    for (keystroke, expected, what) in [
        ("tab", cancel.clone(), "Tab leaves the field for Cancel"),
        ("tab", ok.clone(), "Tab leaves Cancel for OK"),
        ("tab", field.clone(), "Tab wraps from OK to the field"),
        ("shift-tab", ok.clone(), "Shift-Tab wraps from the field to OK"),
        ("shift-tab", cancel.clone(), "Shift-Tab leaves OK for Cancel"),
        ("shift-tab", field.clone(), "Shift-Tab wraps from Cancel to the field"),
    ] {
        cx.simulate_keystrokes(keystroke);
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(expected),
            "{what}"
        );
    }

    // Keyboard Cancel: focus the Cancel button and press Enter. Focus returns
    // to the control that showed the prompt.
    cx.simulate_keystrokes("tab");
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(cancel.clone()));
    cx.simulate_keystrokes("enter");
    wait_for_prompt_clear(&prompt, cx);
    wait_for_status(&state, cx, "cancelled");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(original),
        "cancel restores the original control"
    );
    let output = wait_child(&mut child, cx);
    assert!(!output.status.success(), "keyboard cancel must cancel the helper");
    assert_eq!(output.stdout, "");

    drop(grant);
    session.shutdown();
}

#[gpui::test]
fn closing_before_the_fetch_delivers_settles_the_exact_prompt(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());

    let mut child = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let notice = next_prompt_notice(&notices);
    let state = host.read_with(cx, |host, _| host.state.clone());
    // Deliver the notice and close before the GPUI executor can deliver the
    // fetch result. Drop still owns the captured session stamp and must settle
    // the one pending prompt for it.
    state.update(cx, |state, cx| state.deliver_notice_for_test(notice, cx));
    drop(host);
    cx.update(|window, _| window.remove_window());
    cx.cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();

    let output = wait_child_without_window(&mut child, cx);
    assert!(!output.status.success(), "a prompt fetched after close must be cancelled");
    assert_eq!(output.stdout, "");

    drop(grant);
    session.shutdown();
}

fn worker_gate() -> (Box<dyn FnOnce() + Send>, Receiver<()>, mpsc::Sender<()>) {
    let (entered, waiting) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    (Box::new(move || { entered.send(()).unwrap(); let _ = proceed.recv(); }), waiting, release)
}

#[gpui::test]
fn close_settles_newer_notice_even_with_the_first_fetch_blocked(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let (state, prompt) = host.read_with(cx, |host, _| (host.state.clone(), host.prompt.clone()));
    let (gate, waiting, release) = worker_gate();
    prompt.update(cx, |prompt, _| prompt.before_fetch = Some(gate));
    drop(prompt);
    let mut first = run_helper(&fixture, &grant, "Password for first:");
    let notice = next_prompt_notice(&notices);
    feed(&state, cx, notice);
    waiting.recv_timeout(WAIT).unwrap();

    let first_prompt = session.service().get_prompt(GetPromptRequest {
        request_id: "fixture-get".into(), repo_id: None,
    }).unwrap().prompt.unwrap();
    assert!(session.service().answer_prompt(AnswerPromptRequest {
        request_id: "fixture-cancel".into(), prompt_id: first_prompt.prompt_id,
        action_request_id: Some(first_prompt.action_request_id), repo_id: None, answer: None,
    }).unwrap().accepted);
    assert!(!wait_child_queued(&mut first).status.success());
    let mut second = run_helper(&fixture, &grant, "Password for second:");
    feed(&state, cx, next_prompt_notice(&notices));
    drop(host);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    let output = wait_child_without_window(&mut second, cx);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    release.send(()).unwrap();
    session.shutdown();
}

#[gpui::test]
fn close_settles_submitted_prompt_while_its_answer_worker_is_blocked(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let (state, prompt) = host.read_with(cx, |host, _| (host.state.clone(), host.prompt.clone()));
    let (gate, waiting, release) = worker_gate();
    prompt.update(cx, |prompt, _| prompt.before_answer = Some(gate));
    drop(prompt);
    let mut child = run_helper(&fixture, &grant, "Password for test:");
    feed(&state, cx, next_prompt_notice(&notices));
    wait_for(cx, "treering-prompt-dialog");
    cx.simulate_input(ANSWER_SECRET);
    click_without_pump(cx, "treering-prompt-ok");
    waiting.recv_timeout(WAIT).unwrap();

    // Keep the controller alive: closing the window must signal promptly,
    // not wait for the last entity handle to drop.
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    let output = wait_child_without_window(&mut child, cx);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    release.send(()).unwrap();
    drop(host);
    session.shutdown();
}

#[gpui::test]
fn notice_queued_during_answer_delivery_is_settled_on_close(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let (session, grant, notices) = prompt_session(&fixture);
    let (host, cx) = open_window(cx, session.clone());
    let prompt = host.read_with(cx, |host, _| host.prompt.clone());
    let state = host.read_with(cx, |host, _| host.state.clone());

    let mut first = run_helper(&fixture, &grant, "Username for 'https://example.invalid': ");
    let first_notice = next_prompt_notice(&notices);
    feed(&state, cx, first_notice);
    wait_for(cx, "treering-prompt-dialog");
    click(cx, "treering-prompt-plain-input");
    cx.simulate_input("first-user");
    click_without_pump(cx, "treering-prompt-ok");
    // The first answer reaches the broker on its worker thread; wait for the
    // helper to consume it without pumping the UI, so the answer delivery to
    // the controller remains queued.
    let first_output = wait_child_queued(&mut first);
    assert!(first_output.status.success(), "stderr={}", first_output.stderr);
    assert_eq!(first_output.stdout, "first-user\n");

    // Keep the queued notice from starting a fetch, so teardown must settle it
    // from the captured notice identity rather than a completed fetch.
    prompt.update(cx, |prompt, _| prompt.hold_fetch_for_test());
    // The window drops its own strong handle on removal; release the test's
    // handle too so teardown actually runs before the helper deadline.
    drop(prompt);

    let mut second = run_helper(&fixture, &grant, "Password for 'https://example.invalid': ");
    let second_notice = next_prompt_notice(&notices);
    // The answer delivery is still pending in the GPUI executor; queue the
    // next notice behind it and close. The queued prompt must not strand.
    state.update(cx, |state, cx| state.deliver_notice_for_test(second_notice, cx));
    // Flush pending entity events without advancing the background executor,
    // so the subscription records the notice before the window is dropped.
    cx.update(|_, _| {});
    drop(host);
    cx.update(|window, _| window.remove_window());
    cx.cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();

    let second_output = wait_child_without_window(&mut second, cx);
    assert!(!second_output.status.success(), "the queued prompt must be cancelled on close");
    assert_eq!(second_output.stdout, "");

    drop(grant);
    session.shutdown();
}

fn fixture_git_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TEST_GIT") {
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute() && path.is_file(),
            "TEST_GIT must be an absolute file"
        );
        return std::fs::canonicalize(path).expect("canonical TEST_GIT");
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join("git");
        if candidate.is_file() {
            return std::fs::canonicalize(candidate).expect("canonical git");
        }
    }
    panic!("git executable not found");
}

fn fixture_git(home: &Path, global: &Path, git: &Path, repo: &Path, args: &[&str]) -> String {
    let path = std::env::join_paths(
        git.parent()
            .into_iter()
            .chain([
                Path::new("/usr/bin"),
                Path::new("/bin"),
                Path::new("/usr/sbin"),
                Path::new("/sbin"),
            ])
            .map(Path::to_path_buf),
    )
    .expect("fixture PATH");
    let output = Command::new(git)
        .current_dir(repo)
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", path)
        .env("GIT_CONFIG_GLOBAL", global)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "fixture git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Register, scan and open one fixture repository through the public registry.
fn open_mounted_repo(
    service: &Service,
    root: &Path,
) -> Result<treering_core::types::RepoInfo, treering_core::types::AppError> {
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => {
            panic!("fixture picker cancelled")
        }
    };
    let project = {
        let lease = service.begin_project_operation()?;
        let list = service.list_projects(&lease, None)?;
        list.list
            .projects
            .into_iter()
            .find(|project| project.project_id == project_id)
            .expect("registered project")
    };
    let scan = service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
        request_id: "mounted-scan".into(),
        project_id: project_id.clone(),
        expected_generation: project.scan.generation,
    })?;
    let snapshot = service.refresh_project_tree(scan)?;
    let repository_id = snapshot
        .tree
        .as_ref()
        .expect("project tree")
        .repositories
        .iter()
        .find(|repository| repository.is_project_root)
        .expect("project root")
        .repository_id
        .clone();
    Ok(service
        .open_project(&service.begin_open(&project_id, &repository_id)?)?
        .repo)
}

fn wait_for_focus(cx: &mut VisualTestContext, expected: &gpui::FocusHandle, what: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if cx.update(|window, cx| window.focused(cx)).as_ref() == Some(expected) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: focus did not settle");
    }
}

fn wait_for_focus_change(
    cx: &mut VisualTestContext,
    excluded: &gpui::FocusHandle,
    what: &str,
) -> gpui::FocusHandle {
    let deadline = Instant::now() + WAIT;
    loop {
        pump(cx);
        if let Some(focused) = cx.update(|window, cx| window.focused(cx)) {
            if &focused != excluded {
                return focused;
            }
        }
        assert!(Instant::now() < deadline, "{what}: focus did not move");
    }
}

/// Run one real core Fetch action against a local SSH stand-in. Git invokes the
/// real `treering-askpass` helper through `$SSH_ASKPASS` and blocks until the
/// mounted prompt answers it. The stand-in exits non-zero either way, so the
/// action fails after the credential exchange, never touching a live remote.
fn start_mounted_fetch(
    service: Arc<Service>,
    repo_id: String,
    query_id: String,
    request_id: &str,
) -> std::thread::JoinHandle<
    Result<treering_core::types::ActionResult, treering_core::types::AppError>,
> {
    let request_id = request_id.to_string();
    std::thread::spawn(move || {
        service.run_action(RunActionRequest {
            request_id,
            repo_id,
            query_id,
            action: Action::Fetch {
                remote: Some("origin".into()),
                prune: false,
                prune_tags: false,
            },
        })
    })
}

fn wait_for_action(
    handle: std::thread::JoinHandle<
        Result<treering_core::types::ActionResult, treering_core::types::AppError>,
    >,
    cx: &mut VisualTestContext,
) -> Result<treering_core::types::ActionResult, treering_core::types::AppError> {
    let deadline = Instant::now() + WAIT;
    while !handle.is_finished() {
        assert!(
            Instant::now() < deadline,
            "the mounted fetch action did not finish"
        );
        pump(cx);
    }
    handle.join().expect("fetch worker panicked")
}

/// Real mounted window + production registration smoke.
///
/// The app session owns a real local helper and a live scoped grant from the
/// core action slot. A local `core.sshCommand` stand-in makes Git call the real
/// helper exactly like an unresponsive remote would; the broker notice enters
/// through the production session receiver, `AppState` emits `PromptPending`,
/// and the mounted topmost prompt fetches over the same session.
#[gpui::test]
fn mounted_window_prompt_sits_above_preferences_and_routes_cancel_and_answer(
    cx: &mut TestAppContext,
) {
    // The whole disposable root, including the stand-in's own path, contains
    // spaces. The shell-parsed `core.sshCommand` value must therefore quote it;
    // Git passes it to the shell with the host and command appended.
    let fixture = Fixture::new_with_spaces();
    let repo = fixture.root.join("repo");
    let global = fixture.home.join("gitconfig");
    std::fs::create_dir_all(&repo).expect("fixture repo");
    std::fs::write(
        &global,
        b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n",
    )
    .expect("fixture global config");
    let git = fixture_git_binary();
    fixture_git(
        &fixture.home,
        &global,
        &git,
        &repo,
        &["init", "-q", "-b", "main"],
    );
    std::fs::write(repo.join("f0.txt"), b"one\n").expect("fixture file");
    fixture_git(&fixture.home, &global, &git, &repo, &["add", "-A"]);
    fixture_git(
        &fixture.home,
        &global,
        &git,
        &repo,
        &["commit", "-q", "-m", "fixture one"],
    );

    // The local stand-in is Git's `core.sshCommand`. It forwards Git's prompt
    // to the real helper and captures its answer; it never opens a connection.
    let answer_file = fixture.home.join("askpass-answer");
    let standin = fixture.home.join("ssh-standin.sh");
    std::fs::write(
        &standin,
        b"#!/bin/sh\nif [ \"$1\" = \"-G\" ]; then exit 1; fi\n\"$SSH_ASKPASS\" \"Password for 'https://example.invalid':\" > \"$HOME/askpass-answer\"\nexit 1\n",
    )
    .expect("write ssh stand-in");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&standin, std::fs::Permissions::from_mode(0o755))
            .expect("stand-in executable");
    }
    fixture_git(
        &fixture.home,
        &global,
        &git,
        &repo,
        &["config", "remote.origin.url", "ssh://example.invalid/r.git"],
    );
    // Git executes `core.sshCommand` through a shell, so a path containing
    // spaces must be quoted exactly as a user would have to write it.
    let standin_command = format!("'{}'", standin.display());
    fixture_git(
        &fixture.home,
        &global,
        &git,
        &repo,
        &["config", "core.sshCommand", &standin_command],
    );

    let session = CoreSession::open_in(fixture.data.clone()).expect("fresh session");
    assert_eq!(session.preferences(), Preferences::default());
    session
        .service()
        .set_user_env(UserEnv::for_test(&fixture.home, &global, &git));
    let repo_info = open_mounted_repo(session.service(), &repo).expect("open fixture repo");
    let repo_id = repo_info.repo_id.clone();
    let options = Preferences::default().graph_options();
    let result = session
        .service()
        .load_graph(LoadGraphRequest::Load {
            request_id: "mounted-graph".into(),
            repo_id: repo_id.clone(),
            selection: GraphSelection::All,
            options,
            count: 100,
        })
        .expect("retained graph page");
    let native_refs = session
        .service()
        .retained_native_refs(&repo_id, &result.query_id)
        .expect("captured refs");
    let view = repo_graph_from_result(&result, &native_refs, &repo.display().to_string(), false)
        .expect("graph projection");
    let loaded = LoadedGraph {
        view,
        result: Arc::new(result),
        native_refs,
    };
    let query_id = loaded.result.query_id.clone();

    // The real production window: every overlay is mounted including the
    // credential prompt registered last.
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.clone(), repo_id.clone(), Some(query_id.clone()), cx);
        let revision = state.graph_revision();
        assert!(state.publish_session_graph(revision, loaded, cx));
    });

    // The broker's notice goes through the session's installed notifier, so the
    // production `AppState` receiver drains it exactly like a worker notice.
    let notify_session = session.clone();
    let notifier: Notifier = Arc::new(move |notice| notify_session.dispatch_notice(notice));
    let broker = AskpassBroker::start(helper_path(), Some(notifier)).expect("start askpass broker");
    session.service().set_askpass(broker);

    // A lower overlay is open before the prompt exists.
    wait_for(cx, "find-preferences");
    let graph_focus = cx
        .update(|window, cx| window.focused(cx))
        .expect("the graph owns initial keyboard focus");
    click(cx, "find-preferences");
    let preferences_focus = wait_for_focus_change(cx, &graph_focus, "mounted preferences focus");
    assert!(cx.debug_bounds("preferences-panel").is_some());

    // Move focus onto an exact child control inside the panel. The prompt must
    // restore this handle, not the panel root, and the panel must not reclaim
    // the root on a later redraw while the prompt is occluding it.
    click(cx, "preferences-timeline.dateDisplay");
    let child_focus = wait_for_focus_change(
        cx,
        &preferences_focus,
        "preferences child control focus",
    );
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &child_focus, "the open child list closed without moving focus");

    // First fetch: the prompt must appear above the open preferences layer and
    // take the keyboard from it.
    let first = start_mounted_fetch(
        session.service().clone(),
        repo_id.clone(),
        query_id.clone(),
        "mounted-fetch-cancel",
    );
    wait_for(cx, "treering-prompt-dialog");
    assert!(cx.debug_bounds("treering-prompt-title").is_some());
    assert!(cx.debug_bounds("treering-prompt-secret-input").is_some());
    let prompt_focus =
        wait_for_focus_change(cx, &child_focus, "prompt focus over preferences");

    // Repeated redraws while the prompt occludes the panel must not make the
    // lower layer forget or reset the exact child it has to return to.
    pump(cx);
    pump(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(prompt_focus.clone()),
        "redraws while occluded must not hand focus back to preferences"
    );

    // A click on the lower preferences Close button lands on the topmost
    // overlay instead: focus stays in the prompt and preferences stays open.
    click(cx, "preferences-close");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(prompt_focus.clone()),
        "the lower preferences layer must not receive input through the prompt"
    );
    assert_ne!(
        cx.update(|window, cx| window.focused(cx)),
        Some(child_focus.clone()),
        "the prompt must keep focus over the visible preferences panel"
    );

    // Escape is owned by the topmost prompt: it cancels the credential answer,
    // releases the blocked helper, and restores the exact pre-prompt focus.
    cx.simulate_keystrokes("escape");
    let first_result = wait_for_action(first, cx);
    assert!(
        first_result.is_err()
            || first_result
                .as_ref()
                .is_ok_and(|result| result.status == treering_core::types::ActionStatus::Failed)
    );
    wait_for_focus(cx, &child_focus, "focus restored after prompt cancel");
    wait_for_status(&state, cx, "cancelled");
    assert!(
        cx.debug_bounds("preferences-panel").is_some(),
        "the lower overlay stayed open"
    );
    let cancelled_answer = std::fs::read(&answer_file).expect("stand-in answer file");
    assert!(
        cancelled_answer.is_empty(),
        "a cancelled helper must not hand Git an answer"
    );
    assert!(
        session
            .service()
            .get_prompt(GetPromptRequest {
                request_id: "mounted-get".into(),
                repo_id: Some(repo_id.clone())
            })
            .expect("read prompt state")
            .prompt
            .is_none(),
        "the cancelled prompt must settle before the action ends"
    );

    // Second fetch: type the secret into the focused prompt, submit, and prove
    // the answer reaches the real helper and leaves no prompt behind.
    let second = start_mounted_fetch(
        session.service().clone(),
        repo_id.clone(),
        query_id.clone(),
        "mounted-fetch-answer",
    );
    wait_for(cx, "treering-prompt-dialog");
    let second_prompt_focus = wait_for_focus_change(
        cx,
        &child_focus,
        "second prompt focus over preferences",
    );
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(second_prompt_focus),
        "Tab must cycle back to the prompt field instead of leaking behind it"
    );
    cx.simulate_input(ANSWER_SECRET);
    cx.simulate_keystrokes("enter");
    let second_result = wait_for_action(second, cx);
    assert!(
        second_result.is_err()
            || second_result
                .as_ref()
                .is_ok_and(|result| result.status == treering_core::types::ActionStatus::Failed)
    );
    wait_for_focus(cx, &child_focus, "focus restored after prompt answer");
    let answered = std::fs::read(&answer_file).expect("stand-in answer file");
    assert_eq!(
        answered,
        format!("{ANSWER_SECRET}\n").into_bytes(),
        "the real helper did not return the typed answer"
    );
    let status = state.read_with(cx, |state, _| {
        state.status().map(|status| status.text.clone())
    });
    assert!(
        status
            .as_deref()
            .is_none_or(|text| !text.contains(ANSWER_SECRET)),
        "the status must not retain the secret: {status:?}"
    );
    assert!(
        session
            .service()
            .get_prompt(GetPromptRequest {
                request_id: "mounted-get".into(),
                repo_id: Some(repo_id)
            })
            .expect("read prompt state")
            .prompt
            .is_none(),
        "an answered prompt must not remain pending after the action ends"
    );

    jobs.join_after_exit();
    session.shutdown();
}
