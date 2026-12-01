//! Mounted integration coverage for the read-only detail panel.
//!
//! This target links the normal library, so `WindowView` mounts the real
//! details panel through its one production registration line. The library's
//! own unit tests keep mounting ②'s sample panel. Run with DISPLAY and
//! WAYLAND_DISPLAY unset, like the headless suite.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use treering::app_state::AppState;
use treering::data::load_repo;
use treering::graph::ROW_HEIGHT;
use treering::jobs::Jobs;
use treering::view::WindowView;
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point, px};

struct TestRepo {
    root: PathBuf,
}

impl TestRepo {
    fn new(root: PathBuf) -> Self {
        std::fs::create_dir(&root).expect("create fixture repository");
        let repo = Self { root };
        repo.git(&["init", "-q", "-b", "main"], None);
        repo
    }

    fn git(&self, args: &[&str], date: Option<i64>) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(&self.root)
            .args(args)
            .env_clear()
            .env("PATH", "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.com");
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", format!("{date} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{date} +0000"));
        }
        let output = command.output().expect("run fixture git");
        assert!(
            output.status.success(),
            "fixture git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn commit(&self, message: &str, date: i64, signed: bool) {
        self.git(&["add", "-A"], None);
        let mut args = vec!["commit", "-q"];
        if signed {
            args.push("-S");
        }
        args.extend(["-m", message]);
        self.git(&args, Some(date));
    }

    fn mode(&self, path: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(self.root.join(path), std::fs::Permissions::from_mode(mode))
            .unwrap();
    }

    fn configure_signing(&self, key: &Path, allowed_signers: &Path) {
        self.git(&["config", "user.name", "Fixture"], None);
        self.git(&["config", "user.email", "fixture@example.com"], None);
        self.git(&["config", "gpg.format", "ssh"], None);
        self.git(&["config", "user.signingkey", key.to_str().unwrap()], None);
        self.git(
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                allowed_signers.to_str().unwrap(),
            ],
            None,
        );
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct FixtureHome(PathBuf);

impl Drop for FixtureHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct JoinWorkers(Jobs);

impl Drop for JoinWorkers {
    fn drop(&mut self) {
        self.0.join_after_exit();
    }
}

fn verifier_config(home: &Path, program: &Path) {
    std::fs::write(
        home.join(".gitconfig"),
        format!("[gpg \"ssh\"]\n\tprogram = {}\n", program.display()),
    )
    .unwrap();
}

fn ssh_keygen() -> PathBuf {
    let path = PathBuf::from("/usr/bin/ssh-keygen");
    assert!(path.is_file(), "the detail signature fixture needs ssh-keygen");
    path
}

fn generate_ssh_key(repo: &TestRepo) -> (PathBuf, PathBuf) {
    let key = repo.root.join("fixture-signing-key");
    let allowed = repo.root.join("allowed_signers");
    let status = Command::new(ssh_keygen())
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .status()
        .expect("run ssh-keygen");
    assert!(status.success(), "ssh-keygen must create the fixture key");
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let mut fields = public.split_whitespace();
    let kind = fields.next().expect("public key type");
    let material = fields.next().expect("public key material");
    std::fs::write(
        &allowed,
        format!("fixture@example.com {kind} {material}\n"),
    )
    .unwrap();
    (key, allowed)
}

fn large_text(first: u8) -> Vec<u8> {
    // One long line keeps the patch trivial for Git while still exceeding the
    // 2 MiB patch cap once the deletion and addition are emitted.
    let mut value = Vec::with_capacity(2_200_000);
    value.push(first);
    value.resize(2_200_000, b'x');
    value
}

fn selector(value: impl Into<String>) -> &'static str {
    Box::leak(value.into().into_boxed_str())
}

fn expect(cx: &mut VisualTestContext, selector: &'static str) {
    assert!(
        cx.debug_bounds(selector).is_some(),
        "missing debug selector {selector}"
    );
}

fn absent(cx: &mut VisualTestContext, selector: &'static str) {
    assert!(
        cx.debug_bounds(selector).is_none(),
        "stale debug selector still present: {selector}"
    );
}

fn wait_for(
    cx: &mut VisualTestContext,
    label: &str,
    mut ready: impl FnMut(&mut VisualTestContext) -> bool,
) {
    for _ in 0..1_200 {
        if ready(cx) {
            return;
        }
        cx.cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("detail UI did not reach the expected state: {label}");
}

fn wait_selector(cx: &mut VisualTestContext, selector: &'static str) {
    wait_for(cx, selector, |cx| cx.debug_bounds(selector).is_some());
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(
        point(bounds.origin.x + px(6.0), bounds.origin.y + px(8.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn wait_for_workers_without_pumping(jobs: &Jobs) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline, "detail worker did not finish");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn click_graph_row(cx: &mut VisualTestContext, row: usize) {
    let list = cx.debug_bounds("treering-list").expect("graph list must render");
    cx.simulate_click(
        point(
            list.origin.x + px(150.0),
            list.origin.y + px(row as f32 * ROW_HEIGHT + ROW_HEIGHT / 2.0),
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn view_token(state: &Entity<AppState>, cx: &mut VisualTestContext) -> String {
    state.read_with(cx, |state, _| {
        format!(
            "{}-{}-{}",
            state.repo_epoch(),
            state.selection_epoch(),
            state.graph_revision()
        )
    })
}

fn commit_selector(token: &str, oid: &str) -> &'static str {
    selector(format!("detail-commit-{token}-{oid}"))
}

fn signature_selector(token: &str, status: &str) -> &'static str {
    selector(format!("detail-signature-{token}-{status}"))
}

fn signature_error_selector(token: &str) -> &'static str {
    selector(format!("detail-signature-error-{token}"))
}

fn file_view_selector(token: &str, view: &str) -> &'static str {
    selector(format!("detail-file-view-{token}-{view}"))
}

fn file_selector(token: &str, status: &str, path: &str) -> &'static str {
    selector(format!("detail-file-{token}-{status}-{path}"))
}

fn label_selector(token: &str, view: &str, label: &str) -> &'static str {
    selector(format!("detail-file-label-{token}-{view}-{label}"))
}

fn folder_selector(token: &str, key: &str, open: bool) -> &'static str {
    selector(format!(
        "detail-folder-{token}-{key}-{}",
        if open { "open" } else { "closed" }
    ))
}

fn diff_result_selector(token: &str, path: &str, state: &str) -> &'static str {
    selector(format!("detail-diff-result-{token}-{path}-{state}"))
}

fn diff_line_selector(token: &str, kind: &str, text: &str) -> &'static str {
    selector(format!("detail-diff-line-{token}-{kind}-{text}"))
}

#[test]
fn mounted_detail_panel_follows_live_selection_and_renders_current_payload() {
    const CHILD: &str = "TREERING_MOUNTED_DETAILS_CHILD";
    const TEST: &str = "mounted_detail_panel_follows_live_selection_and_renders_current_payload";
    if let Some(home) = std::env::var_os(CHILD) {
        let home = PathBuf::from(home);
        gpui::run_test(
            1,
            &[],
            0,
            &mut |dispatcher, _| {
                let repo = TestRepo::new(home.join("repo"));
                // Drop order also joins workers before removing the repo on unwind.
                let workers = JoinWorkers(Jobs::default());
                let mut cx = TestAppContext::build(dispatcher, Some(TEST));
                exercise_mounted_details(&mut cx, &repo, &home, workers.0.clone());
                cx.executor().forbid_parking();
                cx.quit();
                cx.run_until_parked();
            },
            None,
        );
        return;
    }

    let home = std::env::temp_dir().join(format!("treering-details-{}", std::process::id()));
    std::fs::create_dir(&home).expect("create isolated detail fixture");
    let home = FixtureHome(home);
    std::fs::create_dir(home.0.join("xdg")).unwrap();
    verifier_config(&home.0, &ssh_keygen());
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, &home.0)
        .env("HOME", &home.0)
        .env("XDG_CONFIG_HOME", home.0.join("xdg"))
        .output()
        .expect("launch isolated mounted details test");
    assert!(
        child.status.success(),
        "detail child failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
}

fn exercise_mounted_details(cx: &mut TestAppContext, repo: &TestRepo, home: &Path, jobs: Jobs) {
    let (key, allowed) = generate_ssh_key(repo);
    repo.configure_signing(&key, &allowed);

    repo.write("delete.txt", b"delete me\n");
    repo.write("rename-src.txt", b"rename me\n");
    repo.write("mode-only.sh", b"echo fixture\n");
    repo.write("binary.bin", &[0, 1, 2, 3, 0, b'\n']);
    repo.write("bad.txt", b"ascii\n");
    repo.write("large.txt", &large_text(b'a'));
    repo.write("keep.txt", b"keep\n");
    repo.write("nested/deep/one.txt", b"one\n");
    repo.write("nested/deep/two.txt", b"two\n");
    repo.write("nested/three.sh", b"three\n");
    repo.commit("base", 1_700_000_000, false);

    repo.write("nested/deep/one.txt", b"one middle\n");
    repo.write("nested/deep/two.txt", b"two middle\n");
    repo.write("nested/three.sh", b"three middle\n");
    repo.commit("middle", 1_700_000_060, false);

    repo.write("added.txt", b"added\n");
    std::fs::remove_file(repo.root.join("delete.txt")).unwrap();
    repo.git(&["mv", "rename-src.txt", "rename-dst.txt"], None);
    repo.mode("mode-only.sh", 0o755);
    repo.write("binary.bin", &[0, 9, 8, 7, 0, b'\n']);
    repo.write("bad.txt", &[0xff, 0xfe, b'\n']);
    repo.write("large.txt", &large_text(b'b'));
    repo.commit("feature", 1_700_000_120, true);

    let graph = load_repo(&repo.root, 20).expect("load detail fixture");
    let feature = graph.commits[0].hash.clone();
    let middle = graph.commits[1].hash.clone();
    assert_eq!(graph.commits[0].subject, "feature");
    assert_eq!(graph.commits[1].subject, "middle");
    assert_eq!(graph.commits[2].subject, "base");

    let (window_view, mut cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(repo.root.clone(), graph.clone(), jobs.clone(), window, cx)
    });
    let state = window_view.read_with(cx, |view, _| view.state());

    let initial = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&initial, &feature));
    expect(&mut cx, signature_selector(&initial, "G"));
    expect(&mut cx, file_view_selector(&initial, "tree"));
    expect(&mut cx, file_selector(&initial, "A", "added.txt"));
    expect(&mut cx, file_selector(&initial, "D", "delete.txt"));
    expect(&mut cx, file_selector(&initial, "R", "rename-dst.txt"));
    expect(&mut cx, file_selector(&initial, "M", "mode-only.sh"));
    expect(&mut cx, file_selector(&initial, "M", "binary.bin"));
    expect(&mut cx, file_selector(&initial, "M", "bad.txt"));
    expect(&mut cx, file_selector(&initial, "M", "large.txt"));
    expect(
        &mut cx,
        label_selector(
            &initial,
            "tree",
            "rename-src.txt → rename-dst.txt (100% similar)",
        ),
    );

    click(&mut cx, file_selector(&initial, "A", "added.txt"));
    wait_selector(&mut cx, diff_result_selector(&initial, "added.txt", "text"));
    expect(&mut cx, diff_line_selector(&initial, "add", "+added"));
    absent(&mut cx, diff_line_selector(&initial, "add", "++added"));

    click(&mut cx, file_selector(&initial, "D", "delete.txt"));
    wait_selector(&mut cx, diff_result_selector(&initial, "delete.txt", "text"));
    expect(&mut cx, diff_line_selector(&initial, "del", "-delete me"));

    click(&mut cx, file_selector(&initial, "R", "rename-dst.txt"));
    wait_selector(&mut cx, diff_result_selector(&initial, "rename-dst.txt", "empty"));

    click(&mut cx, file_selector(&initial, "M", "mode-only.sh"));
    wait_selector(&mut cx, diff_result_selector(&initial, "mode-only.sh", "empty"));

    click(&mut cx, file_selector(&initial, "M", "binary.bin"));
    wait_selector(&mut cx, diff_result_selector(&initial, "binary.bin", "binary"));

    click(&mut cx, file_selector(&initial, "M", "bad.txt"));
    wait_selector(
        &mut cx,
        diff_result_selector(&initial, "bad.txt", "unsupportedEncoding"),
    );

    click(&mut cx, file_selector(&initial, "M", "large.txt"));
    wait_selector(&mut cx, diff_result_selector(&initial, "large.txt", "tooLarge"));

    click(&mut cx, "detail-view-toggle");
    wait_selector(&mut cx, file_view_selector(&initial, "list"));
    expect(
        &mut cx,
        label_selector(
            &initial,
            "list",
            "rename-src.txt → rename-dst.txt (100% similar)",
        ),
    );
    click(&mut cx, "detail-view-toggle");

    click_graph_row(&mut cx, 1);
    let middle_token = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&middle_token, &middle));
    expect(
        &mut cx,
        file_selector(&middle_token, "M", "nested/deep/one.txt"),
    );
    expect(&mut cx, folder_selector(&middle_token, "nested", true));
    expect(&mut cx, folder_selector(&middle_token, "nested/deep", true));
    expect(
        &mut cx,
        label_selector(&middle_token, "tree", "one.txt"),
    );
    click(&mut cx, folder_selector(&middle_token, "nested", true));
    wait_selector(&mut cx, folder_selector(&middle_token, "nested", false));
    click(&mut cx, folder_selector(&middle_token, "nested", false));
    click(
        &mut cx,
        file_selector(&middle_token, "M", "nested/deep/one.txt"),
    );
    wait_selector(
        &mut cx,
        diff_result_selector(&middle_token, "nested/deep/one.txt", "text"),
    );
    expect(
        &mut cx,
        diff_line_selector(&middle_token, "add", "+one middle"),
    );
    click(&mut cx, "detail-view-toggle");
    wait_selector(&mut cx, file_view_selector(&middle_token, "list"));
    expect(
        &mut cx,
        label_selector(&middle_token, "list", "nested/deep/one.txt"),
    );
    click(&mut cx, "detail-view-toggle");

    click_graph_row(&mut cx, 0);
    let feature_token = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&feature_token, &feature));
    wait_selector(&mut cx, file_selector(&feature_token, "M", "binary.bin"));

    // Same OID, new graph revision: the row captured from the previous frame
    // must not start a diff after the refresh, and a current row still must.
    let old_binary = cx
        .debug_bounds(file_selector(&feature_token, "M", "binary.bin"))
        .expect("binary row before refresh");
    state.update(cx, |state, cx| state.refresh_graph(cx));
    cx.simulate_click(
        point(old_binary.origin.x + px(6.0), old_binary.origin.y + px(8.0)),
        Modifiers::none(),
    );
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.publish_graph(revision, Arc::new(graph.clone()), cx));
    });
    let refreshed = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&refreshed, &feature));
    wait_selector(&mut cx, file_selector(&refreshed, "M", "binary.bin"));
    absent(
        &mut cx,
        diff_result_selector(&refreshed, "binary.bin", "binary"),
    );
    click(
        &mut cx,
        file_selector(&refreshed, "M", "binary.bin"),
    );
    wait_selector(&mut cx, diff_result_selector(&refreshed, "binary.bin", "binary"));

    // The click parks the receiver on its fake-clock timer. Require that the
    // diff is still loading, then finish Git without advancing that clock.
    click(&mut cx, file_selector(&refreshed, "A", "added.txt"));
    expect(&mut cx, diff_result_selector(&refreshed, "added.txt", "loading"));
    wait_for_workers_without_pumping(&jobs);
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 1, cx));
    });
    let after_old_diff = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&after_old_diff, &middle));
    absent(&mut cx, diff_line_selector(&after_old_diff, "add", "+added"));
    for path in ["nested/deep/one.txt", "nested/deep/two.txt", "nested/three.sh"] {
        absent(&mut cx, diff_result_selector(&after_old_diff, path, "text"));
        absent(&mut cx, diff_result_selector(&after_old_diff, path, "failed"));
    }

    // Queue a detail result for feature, then return to middle before delivery.
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 0, cx));
    });
    let queued = view_token(&state, &mut cx);
    wait_for_workers_without_pumping(&jobs);
    absent(&mut cx, commit_selector(&queued, &feature));
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 1, cx));
    });
    let after_old_details = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&after_old_details, &middle));
    expect(
        &mut cx,
        file_selector(&after_old_details, "M", "nested/deep/one.txt"),
    );
    absent(&mut cx, commit_selector(&after_old_details, &feature));
    absent(&mut cx, file_selector(&after_old_details, "A", "added.txt"));

    // A verifier setup failure is rendered separately and must not hide the
    // signed commit or its files. The benign link is never a trusted entry.
    let link = repo.root.join("ssh-keygen");
    std::os::unix::fs::symlink(ssh_keygen(), &link).unwrap();
    verifier_config(home, &link);
    click_graph_row(&mut cx, 0);
    let broken = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&broken, &feature));
    expect(&mut cx, file_selector(&broken, "A", "added.txt"));
    wait_selector(&mut cx, signature_error_selector(&broken));
    absent(&mut cx, signature_selector(&broken, "G"));
    wait_for_workers_without_pumping(&jobs);
    verifier_config(home, &ssh_keygen());
    click_graph_row(&mut cx, 1);
    click_graph_row(&mut cx, 0);
    let restored = view_token(&state, &mut cx);
    wait_selector(&mut cx, commit_selector(&restored, &feature));
    wait_selector(&mut cx, signature_selector(&restored, "G"));
    absent(&mut cx, signature_error_selector(&restored));

    // Cancellation stays wired through the replaced slots: shutdown must not
    // deliver a late result into a torn-down panel.
    jobs.cancel();
    cx.run_until_parked();
}
