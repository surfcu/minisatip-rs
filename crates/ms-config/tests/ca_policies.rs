//! `--ca-lazy-leave`, `--ca-rejoin-debounce`, and `--ca-balance`: opt-in M10 CA policies.

use ms_config::{CaBalance, OptError, parse_args};

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_string()).collect()
}

#[test]
fn ca_policies_default_to_cpp_parity() {
    let opts = parse_args(&[]).options;
    assert_eq!(opts.ca_lazy_leave, 0);
    assert_eq!(opts.ca_rejoin_debounce, 0);
    assert_eq!(opts.ca_balance, CaBalance::Slots);
}

#[test]
fn ca_lazy_leave_and_rejoin_debounce_parse_nonnegative() {
    let out = parse_args(&args(&[
        "--ca-lazy-leave",
        "8",
        "--ca-rejoin-debounce",
        "500",
    ]));
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.options.ca_lazy_leave, 8);
    assert_eq!(out.options.ca_rejoin_debounce, 500);

    let neg = parse_args(&args(&["--ca-lazy-leave=-3", "--ca-rejoin-debounce=-10"]));
    assert!(neg.error.is_none(), "{:?}", neg.error);
    assert_eq!(neg.options.ca_lazy_leave, 0);
    assert_eq!(neg.options.ca_rejoin_debounce, 0);
}

#[test]
fn ca_balance_accepts_slots_bw_pack_and_rejects_unknown() {
    for (arg, expected) in [
        ("slots", CaBalance::Slots),
        ("bw", CaBalance::Bandwidth),
        ("BANDWIDTH", CaBalance::Bandwidth),
        ("pack", CaBalance::Pack),
    ] {
        let out = parse_args(&args(&["--ca-balance", arg]));
        assert!(out.error.is_none(), "{arg}: {:?}", out.error);
        assert_eq!(out.options.ca_balance, expected);
    }

    let bad = parse_args(&args(&["--ca-balance", "random"]));
    assert!(matches!(
        bad.error,
        Some(OptError::InvalidValue {
            ref option,
            show_usage: true,
            ..
        }) if option == "--ca-balance"
    ));
}

#[test]
fn usage_lists_ca_policy_options() {
    let usage = ms_config::usage_text();
    assert!(usage.contains("--ca-lazy-leave seconds"), "{usage}");
    assert!(usage.contains("--ca-rejoin-debounce ms"), "{usage}");
    assert!(usage.contains("--ca-balance slots|bw|pack"), "{usage}");
}
