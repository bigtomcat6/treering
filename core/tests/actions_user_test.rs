mod common;
use common::{git_binary, ActionFixture, TestRepo};
use treering_core::types::*;
use std::process::Command;

/// Reads the fixture global config file only; never the developer's real one.
fn global_value(f: &ActionFixture, key: &str) -> Option<String> {
    let out = Command::new(git_binary())
        .env_clear()
        .env("HOME", &f.home.root)
        .env("GIT_CONFIG_GLOBAL", &f.global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .args(["config", "--global", "--get", key])
        .output()
        .unwrap();
    match out.status.code().unwrap() {
        0 => Some(String::from_utf8(out.stdout).unwrap().trim_end_matches('\n').to_owned()),
        1 => None,
        code => panic!("global config read failed ({code}): {}", String::from_utf8_lossy(&out.stderr)),
    }
}

fn local_value(t: &TestRepo, key: &str) -> Option<String> {
    match t.try_git(&["config", "--local", "--get", key]) {
        (0, out) => Some(String::from_utf8(out).unwrap().trim_end_matches('\n').to_owned()),
        (1, _) => None,
        (code, out) => panic!("local config read failed ({code}): {}", String::from_utf8_lossy(&out)),
    }
}

fn fixture() -> (TestRepo, ActionFixture) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    (t, f)
}

#[test]
fn set_local_and_global() {
    let (t, f) = fixture();
    let local = f.run(Action::SetUserDetails {
        location: ConfigLocation::Local,
        name: "Local User".into(),
        email: "local@example.invalid".into(),
        delete_local_override: false,
    }).unwrap();
    assert_eq!(local.status, ActionStatus::Succeeded);
    assert_eq!(local.steps.len(), 2);
    assert_eq!(local.steps[0].step, StepKind::SetConfig);
    assert_eq!(local.steps[0].target.as_deref(), Some("user.name"));
    assert_eq!(local.steps[0].status, StepStatus::Succeeded);
    assert_eq!(local.steps[1].step, StepKind::SetConfig);
    assert_eq!(local.steps[1].target.as_deref(), Some("user.email"));
    assert_eq!(local.steps[1].status, StepStatus::Succeeded);
    assert_eq!(local_value(&t, "user.name").as_deref(), Some("Local User"));
    assert_eq!(local_value(&t, "user.email").as_deref(), Some("local@example.invalid"));
    assert_eq!(global_value(&f, "user.name").as_deref(), Some("Fixture"));

    let global = f.run(Action::SetUserDetails {
        location: ConfigLocation::Global,
        name: "Global User".into(),
        email: "global@example.invalid".into(),
        delete_local_override: false,
    }).unwrap();
    assert_eq!(global.status, ActionStatus::Succeeded);
    assert_eq!(global.steps.len(), 2);
    assert_eq!(global.steps[0].step, StepKind::SetConfig);
    assert_eq!(global.steps[1].step, StepKind::SetConfig);
    assert_eq!(global_value(&f, "user.name").as_deref(), Some("Global User"));
    assert_eq!(global_value(&f, "user.email").as_deref(), Some("global@example.invalid"));
    assert_eq!(local_value(&t, "user.name").as_deref(), Some("Local User"));
    assert_eq!(local_value(&t, "user.email").as_deref(), Some("local@example.invalid"));
}

#[test]
fn delete_local_override() {
    let (t, f) = fixture();
    t.git(&["config", "--local", "user.name", "Mine"]);
    t.git(&["config", "--local", "user.email", "mine@example.invalid"]);
    let result = f.run(Action::SetUserDetails {
        location: ConfigLocation::Global,
        name: "Global User".into(),
        email: "global@example.invalid".into(),
        delete_local_override: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 4);
    assert_eq!(result.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::SetConfig, StepKind::SetConfig, StepKind::UnsetConfig, StepKind::UnsetConfig,
    ]);
    assert_eq!(result.steps.iter().map(|step| step.target.as_deref()).collect::<Vec<_>>(), vec![
        Some("user.name"), Some("user.email"), Some("user.name"), Some("user.email"),
    ]);
    assert!(result.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert_eq!(local_value(&t, "user.name"), None);
    assert_eq!(local_value(&t, "user.email"), None);
    assert_eq!(global_value(&f, "user.name").as_deref(), Some("Global User"));
    assert_eq!(global_value(&f, "user.email").as_deref(), Some("global@example.invalid"));
}

#[test]
fn dash_name_stored_verbatim() {
    let (t, f) = fixture();
    let result = f.run(Action::SetUserDetails {
        location: ConfigLocation::Local,
        name: "-Alice".into(),
        email: "alice@example.invalid".into(),
        delete_local_override: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(local_value(&t, "user.name").as_deref(), Some("-Alice"));
    assert_eq!(local_value(&t, "user.email").as_deref(), Some("alice@example.invalid"));
}

#[test]
fn unset_missing_key_is_skipped() {
    let (t, f) = fixture();
    t.git(&["config", "--local", "user.name", "Mine"]);
    let result = f.run(Action::UnsetUserDetails {
        location: ConfigLocation::Local,
        name: false,
        email: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::UnsetConfig);
    assert_eq!(result.steps[0].target.as_deref(), Some("user.email"));
    assert_eq!(result.steps[0].status, StepStatus::Skipped);
    assert_eq!(local_value(&t, "user.name").as_deref(), Some("Mine"));
    assert_eq!(local_value(&t, "user.email"), None);
}

#[test]
fn field_validation() {
    let (t, f) = fixture();
    let too_long = "a".repeat(256);
    let cases = [
        ("empty name", Action::SetUserDetails {
            location: ConfigLocation::Local, name: String::new(), email: "a@example.invalid".into(), delete_local_override: false,
        }),
        ("long name", Action::SetUserDetails {
            location: ConfigLocation::Local, name: too_long.clone(), email: "a@example.invalid".into(), delete_local_override: false,
        }),
        ("newline name", Action::SetUserDetails {
            location: ConfigLocation::Local, name: "a\nb".into(), email: "a@example.invalid".into(), delete_local_override: false,
        }),
        ("empty email", Action::SetUserDetails {
            location: ConfigLocation::Local, name: "Alice".into(), email: String::new(), delete_local_override: false,
        }),
        ("long email", Action::SetUserDetails {
            location: ConfigLocation::Local, name: "Alice".into(), email: too_long, delete_local_override: false,
        }),
        ("newline email", Action::SetUserDetails {
            location: ConfigLocation::Local, name: "Alice".into(), email: "a\nb@example.invalid".into(), delete_local_override: false,
        }),
        ("local override", Action::SetUserDetails {
            location: ConfigLocation::Local, name: "Alice".into(), email: "a@example.invalid".into(), delete_local_override: true,
        }),
        ("nothing to unset", Action::UnsetUserDetails {
            location: ConfigLocation::Local, name: false, email: false,
        }),
    ];
    for (label, action) in cases {
        let err = f.run(action).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest, "{label}");
        assert_eq!(local_value(&t, "user.name"), None, "{label}: must not run a step");
        assert_eq!(local_value(&t, "user.email"), None, "{label}: must not run a step");
        assert_eq!(global_value(&f, "user.name").as_deref(), Some("Fixture"), "{label}: must not run a step");
    }
}
