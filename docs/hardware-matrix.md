# Hardware validation matrix

Copied from `PLAN.md` §8 with a notes column. Rows that are not validated on real
hardware must be called out in release notes.

| Feature | Validated on | How | Notes |
|---|---|---|---|
| Linux DVB, 8 tuners | user's box | real | 7-day M9 soak passed on `main` (`2c7ccbd`, 2026-11-24 to 2026-12-01) with 0 panics, 0 leaks, and 0 error lines; all 8 adapters exercised through tvheadend; now running `c82b9e9` (`18.5 MiB` peak parity RSS across 3 live streams vs `20.4 MiB` C++). |
| DDCI, 1 CAM | user's box | real | Irdeto CAM on a DuoFlex CI (adapter 8), `-c 8:**2`: 7-day soak passed on `2c7ccbd`; `DEV-304` Biased Idle-Edge writer + CPU & memory passes (`ca186fd`, `bb3e1d0`, `c82b9e9`: 6.26× CPU cut `16.09% → 2.57%` vs `2.23%` C++, parity RSS cut `42.4 → 18.5 MiB` vs `20.4 MiB` C++) + `scripts/decerr.py` C++ vs Rust benchmark (`docs/benchmarks-m9.md`, 2026-12-02) confirmed 0 steady-state decrypt errors and 0 CC errors; now running `c82b9e9`. |
| Multi-CAM | — | fake CAM only | `ms-fakecam` provides N instances from M1 onwards; `--ca-balance slots\|bw\|pack` (`DEV-305`) covered by unit tests. |
| DVBAPI / oscam | — | fake oscam only | No oscam on the box; diffed against a fake oscam socket only (scenarios 16–18). |
| Unicable/JESS | — | tests + external testers | Needs external hardware to validate. |
| CI+ CAM in CI-compatible mode | user's box | real: Smit Irdeto CAM on a DuoFlex CI | Plain CI is forced on every slot (`DEV-151`), so the CAM runs as a CI CAM. |
| CI+ | user's box (once) + external testers | real (2026-10-24) + unit tests | Feature-gated (`ci-plus` / `ci-plus-vendored`) and experimental: validated once on real CI+ hardware (full handshake, SAC keys, clear stream), needs more external testers. |
| SAT>IP client | TBD | tests + real server if available | Ported with unit tests (`test_satipc`, `test_satipc_rtsp`); needs a real SAT>IP server for hardware validation. |
| Enigma2 (`armv7`, demux mode 3, `-k`) | user's enigma2 box | real (FTA) / tests (CI) | 7-day M9 soak passed (`2c7ccbd`, 323/323 FTA streams, 11.1 MiB flat RSS), now running `c82b9e9` (`28.4 VCS/s` idle, `2.78 MiB` RSS); live CI routing and opt-in `--enigma-ddci` (`#1527`, `DEV-306`) untested on hardware (no CAM in that box). |
| Netceiver (parked), hw descrambler | — | tests only | Unvalidated; must be flagged in release notes. Netceiver is parked (`PLAN.md` §3) and not wired into the binary. |
