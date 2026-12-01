# Hardware validation matrix

Copied from `PLAN.md` §8 with a notes column. Rows that are not validated on real
hardware must be called out in release notes.

| Feature | Validated on | How | Notes |
|---|---|---|---|
| Linux DVB, 8 tuners | user's box | real | 7-day M9 soak passed on `main` (`2c7ccbd`, 2026-11-24 to 2026-12-01) with 0 panics, 0 leaks, and 0 error lines; all 8 adapters exercised through tvheadend. |
| DDCI, 1 CAM | user's box | real | Irdeto CAM on a DuoFlex CI (adapter 8), `-c 8:**2`: 7-day soak passed on `2c7ccbd`; `DEV-304` Biased Idle-Edge writer (`aebb474`) + `scripts/decerr.py` C++ vs Rust benchmark (`docs/benchmarks-m9.md`, 2026-12-02) confirmed 0 steady-state decrypt errors and 0 CC errors across 1.91 M ES packets. |
| Multi-CAM | — | fake CAM only | `ms-fakecam` provides N instances from M1 onwards. |
| DVBAPI / oscam | — | fake oscam only | No oscam on the box; diffed against a fake oscam socket only. |
| Unicable/JESS | — | tests + external testers | Needs external hardware to validate. |
| CI+ CAM in CI-compatible mode | user's box | real: Smit Irdeto CAM on a DuoFlex CI | Plain CI is forced on every slot (DEV-151), so the CAM runs as a CI CAM. |
| CI+ | — | external testers | Feature-gated and experimental until validated. |
| SAT>IP client | TBD | real server if available | Backend lands in M8. |
| Netceiver, hw descrambler, Enigma2 | — | tests only | Unvalidated; must be flagged in release notes. Netceiver is parked (PLAN §3) and not part of the binary. |
