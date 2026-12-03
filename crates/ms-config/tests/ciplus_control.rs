//! Runtime CI+ control options (`--ci-plus`, `--ci-plus-certs`) and `-C` coexistence.

use ms_config::{CiPlusMode, parse_args};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn defaults_preserve_cpp_auto_and_cert_dir() {
    let opts = parse_args(&[]).options;
    assert_eq!(opts.ci_plus_mode, CiPlusMode::Auto);
    assert_eq!(opts.ci_plus_certs, None);
    assert!(opts.force_ci.is_empty());
}

#[test]
fn ci_plus_off_auto_and_slots_parse_cleanly() {
    assert_eq!(
        parse_args(&args(&["--ci-plus", "off"]))
            .options
            .ci_plus_mode,
        CiPlusMode::Off
    );
    assert_eq!(
        parse_args(&args(&["--ci-plus=NONE"])).options.ci_plus_mode,
        CiPlusMode::Off
    );
    assert_eq!(
        parse_args(&args(&["--ci-plus", "off", "--ci-plus", "auto"]))
            .options
            .ci_plus_mode,
        CiPlusMode::Auto
    );
    assert_eq!(
        parse_args(&args(&["--ci-plus", "8"])).options.ci_plus_mode,
        CiPlusMode::Slots(vec![8])
    );
    assert_eq!(
        parse_args(&args(&["--ci-plus", "8,9-10", "--ci-plus", "9,12"]))
            .options
            .ci_plus_mode,
        CiPlusMode::Slots(vec![8, 9, 10, 12])
    );
    assert_eq!(
        parse_args(&args(&["--ci-plus", "8", "--ci-plus", "off"]))
            .options
            .ci_plus_mode,
        CiPlusMode::Off
    );
}

#[test]
fn invalid_ci_plus_values_fail_closed_with_error() {
    for bad in ["", "garbage", "9-8", "150", "-1", "8,bogus"] {
        let outcome = parse_args(&args(&["--ci-plus", bad]));
        assert!(
            matches!(
                outcome.error,
                Some(ms_config::OptError::InvalidValue { ref option, .. }) if option == "--ci-plus"
            ),
            "invalid value {bad:?} must return InvalidValue, got {:?}",
            outcome.error
        );
    }
}

#[test]
fn ci_plus_certs_and_force_ci_coexist() {
    let opts = parse_args(&args(&[
        "-C",
        "8",
        "--ci-plus",
        "8,9",
        "--ci-plus-certs",
        "/etc/minisatip/ciplus",
    ]))
    .options;
    assert_eq!(opts.force_ci, vec![8]);
    assert_eq!(opts.ci_plus_mode, CiPlusMode::Slots(vec![8, 9]));
    assert_eq!(opts.ci_plus_certs.as_deref(), Some("/etc/minisatip/ciplus"));
    assert_eq!(
        parse_args(&args(&["--ci-plus-certs", ""]))
            .options
            .ci_plus_certs,
        None
    );
}

#[test]
fn usage_documents_ci_plus_runtime_controls() {
    let usage = ms_config::usage_text();
    assert!(usage.contains("--ci-plus auto|off|slots"), "{usage}");
    assert!(usage.contains("--ci-plus-certs dir"), "{usage}");
    assert!(usage.contains("-C --ci"), "{usage}");
}
