use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_abai-harness");

#[test]
fn version_flag_prints_the_version_line() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "abai-harness 0.1.0 (stub 0.1.0)"
    );
}

#[test]
fn no_arguments_exits_with_code_2() {
    let out = Command::new(BIN).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn auto_and_deny_mutate_are_refused_together() {
    for args in [
        &["run", "--auto", "--deny-mutate", "--", "true"][..],
        &["attach", "--deny-mutate", "--auto", "nothing"][..],
        &["session", "--auto", "--deny-mutate", "nothing"][..],
    ] {
        let out = Command::new(BIN).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("--auto and --deny-mutate exclude each other"),
            "{err}"
        );
    }
}

#[test]
fn help_prints_the_usage_on_stdout() {
    for flag in ["help", "--help", "-h"] {
        let out = Command::new(BIN).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{flag}");
        let usage = String::from_utf8(out.stdout).unwrap();
        assert!(usage.starts_with("usage: abai-harness"), "{usage}");
        assert!(usage.contains("--budget N"), "{usage}");
        assert!(usage.contains("--wake EVENT,..."), "{usage}");
    }
}

#[test]
fn a_budget_that_is_not_a_whole_number_is_a_usage_error() {
    for value in ["-1", "1.5", "many", ""] {
        for args in [
            &["run", "--budget", value, "--", "true"][..],
            &["attach", "nothing", "--budget", value][..],
            &["session", "--budget", value, "nothing"][..],
            &["mcp", "nothing", "--budget", value][..],
        ] {
            let out = Command::new(BIN).args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{args:?}");
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(err.contains("--budget"), "{err}");
        }
    }
    let out = Command::new(BIN)
        .args(["run", "--budget"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn an_empty_wake_list_is_a_usage_error() {
    for value in ["", ",", " , "] {
        for args in [
            &["run", "--wake", value, "--", "true"][..],
            &["attach", "nothing", "--wake", value][..],
            &["session", "--wake", value, "nothing"][..],
            &["mcp", "nothing", "--wake", value][..],
        ] {
            let out = Command::new(BIN).args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{args:?}");
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(err.contains("--wake needs one event name or more"), "{err}");
        }
    }
    // another flag is not the list
    let out = Command::new(BIN)
        .args(["run", "--wake", "--auto", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn budget_and_wake_are_taken_by_run_attach_session_and_mcp() {
    // a target that is not running: the options parsed, the run fails
    // past the usage, with 1
    for args in [
        &["attach", "nothing", "--budget", "1", "--wake", "a,b"][..],
        &["session", "--budget", "6", "--wake", "a", "nothing"][..],
        &["mcp", "nothing", "--budget", "6", "--wake", "a"][..],
    ] {
        let out = Command::new(BIN)
            .args(args)
            .env("ABAI_HOME", env!("CARGO_TARGET_TMPDIR"))
            .output()
            .unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?} {err}");
        assert!(err.contains("no running program is nothing"), "{err}");
    }
}
