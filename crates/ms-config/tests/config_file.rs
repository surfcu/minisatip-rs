//! `--config <file>` loader and CLI override precedence tests.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ms_config::{
    CaBalance, CiPlusMode, DropEncrypted, Host, OptError, parse_args, parse_args_on,
    parse_config_str, usage_text,
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct TempConf(PathBuf);

impl TempConf {
    fn write(name: &str, body: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "msconfig-test-{}-{id}-{name}.conf",
            std::process::id()
        ));
        fs::write(&path, body).expect("write temp config");
        Self(path)
    }

    fn as_str(&self) -> &str {
        self.0.to_str().expect("utf8 path")
    }
}

impl Drop for TempConf {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn config_file_parses_sections_comments_quotes_booleans_and_underscores() {
    let conf = TempConf::write(
        "full",
        "\u{FEFF}# Full configuration test\n\
         ; Semicolon comment\n\
         [minisatip]\n\
         foreground = true # stay in foreground\n\
         disable_ssdp = yes\n\
         disable-dvb = false\n\
         no-all-pids\n\
         http-port = 8081 ; web port\n\
         rtsp_port 5540\n\
         --name-app = \"My #1 \\\"Box\\\"\" # trailing comment\n\
         document-root = '/srv/minisatip html'\n\
         playlist = http://example.local/list.m3u#channels\n\
         [ca]\n\
         ci-plus = 8\n\
         ca-channels = 8:**2-0b00\n\
         ca-channels = 9:*1\n\
         ca-balance = bw\n\
         cam-recovery = 45\n",
    );

    let outcome = parse_args(&argv(&["--config", conf.as_str()]));
    assert!(
        outcome.error.is_none(),
        "unexpected error: {:?}",
        outcome.error
    );
    assert!(
        outcome.warnings.is_empty(),
        "warnings: {:?}",
        outcome.warnings
    );
    let opts = outcome.options;
    assert_eq!(opts.daemon, 0);
    assert!(opts.disable_ssdp);
    assert!(!opts.disable_dvb);
    assert!(opts.emulate_pids_all);
    assert_eq!(opts.http_port, 8081);
    assert_eq!(opts.rtsp_port, 5540);
    assert_eq!(opts.name_app, "My #1 \"Box\"");
    assert_eq!(opts.document_root, "/srv/minisatip html");
    assert_eq!(
        opts.playlist.as_deref(),
        Some(
            "<satip:X_SATIPM3U xmlns:satip=\"urn:ses-com:satip\">http://example.local/list.m3u#channels</satip:X_SATIPM3U>\r\n"
        )
    );
    assert_eq!(opts.ci_plus_mode, CiPlusMode::Slots(vec![8]));
    assert_eq!(opts.ca_channels.len(), 2);
    assert_eq!(opts.ca_balance, CaBalance::Bandwidth);
    assert_eq!(opts.cam_recovery, 45);
    assert_eq!(opts.config_files, [conf.as_str()]);
}

#[test]
fn cli_flags_always_override_config_file_regardless_of_position() {
    let conf = TempConf::write(
        "override",
        "http-port = 8081\n\
         rtsp-port = 5540\n\
         ci-plus = 8\n\
         ca-balance = bw\n\
         ca-channels = 8:**2\n\
         enable-adapters = 0-3\n",
    );

    // CLI flags before --config still override values from the config file.
    let before = parse_args(&argv(&[
        "-x",
        "9090",
        "--ci-plus",
        "off",
        "--ca-balance",
        "pack",
        "-c",
        "8:*1",
        "-e",
        "0",
        "--config",
        conf.as_str(),
    ]))
    .into_options()
    .expect("parse before");
    assert_eq!(before.http_port, 9090);
    assert_eq!(before.rtsp_port, 5540);
    assert_eq!(before.ci_plus_mode, CiPlusMode::Off);
    assert_eq!(before.ca_balance, CaBalance::Pack);
    assert_eq!(before.ca_channels[0].max_ca_pmt, 1);
    assert_eq!(before.ca_channels[0].multiple_pmt, 1);
    assert_eq!(before.enabled_adapters, Some(vec![0]));

    // Inline --config=path and single-dash -config path work too.
    let inline_arg = format!("--config={}", conf.as_str());
    let after = parse_args(&argv(&[&inline_arg, "-y", "1554"]))
        .into_options()
        .expect("parse inline");
    assert_eq!(after.http_port, 8081);
    assert_eq!(after.rtsp_port, 1554);

    let single = parse_args(&argv(&["-config", conf.as_str(), "-x", "7070"]))
        .into_options()
        .expect("parse single-dash");
    assert_eq!(single.http_port, 7070);
}

#[test]
fn multiple_config_files_layer_in_order() {
    let base = TempConf::write(
        "base",
        "http-port = 8081\nrtsp-port = 5541\nname-app = Base\n",
    );
    let extra = TempConf::write("extra", "http-port = 8082\nname-app = Extra\n");

    let opts = parse_args(&argv(&[
        "--config",
        base.as_str(),
        "--config",
        extra.as_str(),
        "--name-app",
        "Cli",
    ]))
    .into_options()
    .expect("layered configs");
    assert_eq!(opts.http_port, 8082);
    assert_eq!(opts.rtsp_port, 5541);
    assert_eq!(opts.name_app, "Cli");
    assert_eq!(opts.config_files, [base.as_str(), extra.as_str()]);
}

#[test]
fn non_config_uses_and_early_help_do_not_load_config() {
    // `-I --config` passes "--config" as the value of `-I`.
    let opts = parse_args(&argv(&["-I", "--config", "-x", "8090"]))
        .into_options()
        .expect("literal arg");
    assert_eq!(opts.name_app, "--config");
    assert_eq!(opts.http_port, 8090);
    assert!(opts.config_files.is_empty());

    // After `--`, `--config` is a positional argument, not an option.
    let after_sep = parse_args(&argv(&[
        "-x",
        "8091",
        "--",
        "--config",
        "/no/such/file.conf",
    ]))
    .into_options()
    .expect("after --");
    assert_eq!(after_sep.http_port, 8091);
    assert!(after_sep.config_files.is_empty());

    // `--help` before `--config` stops early without failing on a missing file.
    let help = parse_args(&argv(&["--help", "--config", "/no/such/file.conf"]))
        .into_options()
        .expect("help early exit");
    assert!(help.help);
}

#[test]
fn config_errors_report_path_and_line() {
    let missing = parse_args(&argv(&["--config", "/no/such/minisatip-missing.conf"]));
    assert!(matches!(
        missing.error,
        Some(OptError::InvalidValue { ref message, .. })
            if message.contains("cannot read config file")
    ));

    let empty = parse_args(&argv(&["--config"]));
    assert!(matches!(
        empty.error,
        Some(OptError::InvalidValue { ref message, .. })
            if message.contains("requires a file path")
    ));

    let cases: &[(&str, &str)] = &[
        (
            "htpp-port = 8080\n",
            "test.conf:1: unknown option 'htpp-port'",
        ),
        ("\nconfig = other.conf\n", "test.conf:2: nested 'config'"),
        ("help = true\n", "test.conf:1: 'help' cannot be set"),
        (
            "foreground = maybe\n",
            "test.conf:1: invalid boolean value 'maybe'",
        ),
        ("foreground =\n", "test.conf:1: missing boolean value"),
        (
            "http-port =\n",
            "test.conf:1: option 'http-port' requires a value",
        ),
        (
            "http-port\n",
            "test.conf:1: option 'http-port' requires a value",
        ),
        (
            "name-app = \"unterminated\n",
            "test.conf:1: unterminated quoted string",
        ),
        (
            "name-app = 'unterminated\n",
            "test.conf:1: unterminated quoted string",
        ),
        (
            "name-app = \"ok\" junk\n",
            "test.conf:1: unexpected trailing characters",
        ),
        ("[unclosed\n", "test.conf:1: malformed section header"),
        ("[]\n", "test.conf:1: malformed section header"),
    ];
    for &(input, expected) in cases {
        let err = parse_config_str(input, "test.conf").expect_err(input);
        assert!(
            err.to_string().contains(expected),
            "input {input:?}: expected {expected:?}, got {err}"
        );
    }
}

#[test]
fn usage_text_mentions_config_option() {
    assert!(usage_text().contains("* --config file:"));
}

#[test]
fn feature_gated_and_oversized_configs_fail_cleanly() {
    if !cfg!(feature = "diag-log") {
        let err = parse_config_str("log-remote = tcp://127.0.0.1:514\n", "test.conf")
            .expect_err("diag-log disabled");
        assert!(
            err.to_string()
                .contains("test.conf:1: option 'log-remote' is not enabled in this build"),
            "unexpected error: {err}"
        );
    }

    let big = TempConf::write("big", &" ".repeat(1024 * 1024 + 8));
    let outcome = parse_args(&argv(&["--config", big.as_str()]));
    assert!(matches!(
        outcome.error,
        Some(OptError::InvalidValue { ref message, .. })
            if message.contains("byte limit")
    ));
}

#[test]
fn bundled_example_config_file_parses_cleanly() {
    let example =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/minisatip.conf.example");
    let outcome = parse_args(&argv(&["--config", example.to_str().expect("utf8 path")]));
    assert!(
        outcome.error.is_none(),
        "example config failed: {:?}",
        outcome.error
    );
    assert!(
        outcome.warnings.is_empty(),
        "example config warnings: {:?}",
        outcome.warnings
    );
    assert_eq!(outcome.options.daemon, 0);
    assert_eq!(outcome.options.http_port, 8080);
    assert_eq!(outcome.options.rtsp_port, 554);
    assert_eq!(
        outcome.options.document_root,
        "/usr/local/share/minisatip/html"
    );
}

#[test]
fn config_false_overrides_true_and_default_true_options() {
    let base = TempConf::write(
        "bool-base",
        "disable-ssdp = true\n\
         disable-ssdp = false\n\
         foreground = true\n\
         no-all-pids = false\n",
    );
    let extra = TempConf::write("bool-extra", "foreground = false\n");

    let outcome = parse_args_on(
        &argv(&["--config", base.as_str(), "--config", extra.as_str()]),
        Host {
            enigma: true,
            fbc: false,
        },
    );
    let opts = outcome.into_options().expect("layered booleans");
    assert!(!opts.disable_ssdp);
    assert_eq!(opts.daemon, 1);
    assert!(!opts.emulate_pids_all);

    let tokens = parse_config_str("disable-ssdp = true\ndisable-ssdp = false\n", "t.conf")
        .expect("parse_config_str");
    assert!(tokens.is_empty());
}

#[test]
fn config_toggles_and_ci_plus_do_not_double_apply_or_union_with_cli() {
    let conf = TempConf::write(
        "toggles",
        "ipv6 = true\n\
         disable-pmt-scan = true\n\
         drop-encrypted = true\n\
         syslog = true\n\
         ci-plus = 8\n\
         ca-pin = 0:1234\n",
    );

    let opts = parse_args(&argv(&[
        "--config",
        conf.as_str(),
        "-4",
        "-9",
        "-E",
        "-g",
        "--ci-plus",
        "9",
    ]))
    .into_options()
    .expect("toggle overrides");

    assert_eq!(opts.use_ipv4_only, 0);
    assert_eq!(opts.pmt_scan, 0);
    assert_eq!(opts.drop_encrypted, DropEncrypted::Send);
    assert_eq!(opts.slog, 1);
    assert_eq!(opts.ci_plus_mode, CiPlusMode::Slots(vec![9]));
    // command_line keeps only original CLI argv, never config-file tokens or secrets.
    assert!(opts.command_line.contains("--config"));
    assert!(!opts.command_line.contains("1234"));
    assert!(!opts.command_line.contains("--ca-pin"));
}
