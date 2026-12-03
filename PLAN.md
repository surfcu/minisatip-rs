# minisatip-rs — Rust rewrite plan

Living plan for rewriting minisatip in Rust. Every Claude Code session reads this
file first and updates **Status** and the milestone checkboxes last.

Reference implementation: `catalinii/minisatip` master (C++, ~31k lines src,
~13.5k lines tests). Work happens from the fork `surfcu/minisatip`.

---

## 1. Goal

A Rust implementation of minisatip that is a drop-in replacement for the C++
binary: same RTSP/HTTP behaviour, same CLI flags, same web UI, same hardware
support. Its internals are restructured so that CA/CAPMT handling, adapter
allocation and PSI processing are each owned by one component.

## 2. Principles

1. **The C++ binary is the oracle.** Behaviour is defined by what the C++ build
   does, verified with the differential harness. Deliberate deviations are listed
   in `docs/deviations.md`, each with a reason.
2. **Harness before port.** No module is ported until the harness can exercise it
   and compare outputs.
3. **A module is done when the two outputs match**, not when it compiles.
4. **No shared mutable globals.** Data plane: one thread per adapter. Control
   plane: one async task owning all decisions. They communicate only through messages.
5. **Keep it small.** Target the same devices (MIPS/ARM routers, Enigma2 boxes):
   static musl builds, release binary < 3 MB stripped, no heavy dependencies.
6. **Port the tests first.** Each module starts by porting its C++ test file.

## 3. Scope

### In scope (parity target)
- RTSP/SAT>IP server, HTTP streaming, RTP/UDP, RTP-over-TCP, SRT output
- SSDP/UPnP discovery, web UI (reuse `html/` as-is), status/variables API
- Linux DVB frontends: DiSEqC 1.0/1.1, unicable/JESS, LNB sharing, adapter allocation
- SAT>IP client backend (satipc)
- PSI: PAT/PMT/CAT/SDT, section assembly, charset decoding
- CA: EN50221 CI stack incl. CI+, DDCI, DVBAPI (oscam), software CSA/AES,
  hardware descrambler
- Full CLI option compatibility (`opts.cpp`)

### Explicitly deferred
- Enigma2-specific paths (was deferred): ported in M9 (2026-10-23/24) and tested on the
  user's enigma2 box, except the CI routing, which needs a CAM in that box
- CI+ content control: ported behind the `ci-plus` cargo feature, marked
  experimental until validated on real CI+ CAMs. The default build still forces
  plain CI on every slot, even when CI+ certificates are installed (DEV-151)

### Supported / parked / dropped

Decisions that override the lists above. Do not port or wire parked or dropped
items back in without the user's explicit go-ahead.

- **Supported:** everything under "In scope" above, plus iCAM CSA (`dvbcsa-icam`
  feature, needs a libdvbcsa with `dvbcsa_bs_key_set_ecm`).
- **Parked (2026-10-22):** netceiver backend. The `ms-tuner` netceiver module and
  its tests stay (DEV-132–139), but nothing wires it into the binary; `-n` is an
  unknown option, as in a C++ build without NETCVCLIENT.
- **Dropped:** DVBAPI AES key delivery (`CA_SET_DESCR_AES`): the message is skipped
  cleanly and never applied (DEV-080).

### Non-goals
- New features before parity (exceptions: anything needed by the harness; `diag-log` for soak and glitch hunting, approved 2026-10-24)
- Changing the web UI or wire protocols

## 4. Architecture

```
            ┌──────────────── control plane (tokio, single task) ────────────────┐
 clients ──▶│ rtsp / http / ssdp ──▶ session mgr ──▶ scheduler ──▶ adapter cmds │
            │                             │              ▲                       │
            │                       psi service ──▶ ca dispatch  ──▶ ca drivers │
            └─────────────────────────────┼────────────────────────────┼─────────┘
                                          │ events                     │ CAPMT / CW
 data plane (thread per adapter):  dvr read → pid router → subscribers (rtp/http/srt)
                                                     └──▶ descrambler (csa/hw/ddci)
```

### Crates (cargo workspace)
| Crate | Responsibility | C++ origin |
|---|---|---|
| `ms-ts` | TS packet, PES/section assembly, CRC, PID router, zero-copy buffers | parts of utils, pmt |
| `ms-psi` | PAT/PMT/CAT/SDT parsing, versioning, charset tables | tables, pmt, dvb_charset |
| `ms-tuner` | `Tuner` trait + backends: linux-dvb, satipc, netceiver, file-replay | dvb, satipc, netceiver |
| `ms-sched` | adapter allocation, LNB/DiSEqC/unicable constraints, same-mux reuse | adapter |
| `ms-ca` | CAPMT building, CA device slots, the driver-facing `CaDriver` interface | ca, ddci, dvbapi (logic) |
| `ms-ca-drivers` | en50221 (+ci-plus feature), ddci, dvbapi, hw descrambler, csa/aes | ca, ddci, dvbapi, csa, aes, hw_descrambler |
| `ms-net` | rtsp, http, rtp/udp/tcp, srt, ssdp | socketworks, stream, minisatip, srt, httpc |
| `ms-config` | CLI compat parser, config file, variables/status API | opts, api |
| `minisatip` | binary: wiring, logging, signals | minisatip |
| `ms-harness` | differential test runner (see §5) | new |
| `ms-fakecam` | EN50221/DDCI CAM simulator (see §6) | new |

### Key interfaces (sketch)
```rust
trait Tuner {
    fn tune(&mut self, t: &TuneParams) -> Result<()>;
    fn set_pids(&mut self, pids: &PidSet) -> Result<()>;
    fn status(&self) -> SignalStatus;
    fn read(&mut self, buf: &mut TsBuf) -> Result<usize>;
}

trait CaDriver {
    fn capabilities(&self) -> CaCaps;              // max services, bandwidth
    fn apply(&mut self, diff: &CapmtDiff) -> Result<()>;
    fn events(&mut self) -> Option<CaEvent>;        // CW, MMI, ready, error
}
```

### CA policies on the event-driven path (M10)
- The CA path is event-driven and C++-compatible; there is no reconciler (#37, option 2).
  `ms-sched` offers one PMT at a time to every enabled CA (`send_pmt_to_cas`) and removes it
  (`close_pmt_for_cas`), with per-PMT `ca_mask`, `ca_registered_mask` and `disabled_ca_mask`
  deciding each send, so CAPMT bytes, `update` flags and send order match C++.
- The hook is `ms_sched::pmt::CaSink::add_pmt`/`del_pmt`, implemented by `DvbcaSink` (the dvbca
  worker calls `CaDevice::process_pmt`/`del_pmt`) and `DdciSink`. A policy wraps that sink, so it
  sees each offer and removal as the scheduler issues them.
- M10 policies (lazy leave with hysteresis, rejoin debounce, least-used CAM selection, bandwidth
  balancing, pre-packing most-requested services) are added on that hook, each individually
  testable with the `ms-sched` CA dispatch tests (`pmt_tests.rs`) and the `ms-ca-drivers` ported CA tests.
- Regression net: the CA harness scenarios (§5, EN50221 CAPMT sequences against `ms-fakecam`)
  must keep matching C++ for every policy. A policy that changes a sequence is documented in `docs/deviations.md`.

## 5. Differential harness (`ms-harness`)

Runs the C++ binary and the Rust binary side by side with identical inputs and diffs:
- RTSP/HTTP responses (normalised: session IDs, timestamps, ports)
- Output TS per stream: PID set, packet counts, PAT/PMT/SDT rewrites, CC continuity
- CAPMT/APDU sequence sent to the fake CAM (order and content)
- DVBAPI messages sent to a fake oscam socket

Inputs:
- **TS captures**: generated by `tsgen` (FTA, multi-service, PMT version change) for CI,
  plus recordings from the box kept outside git (`--captures DIR`,
  `harness/scenarios-real/`): FTA, multi-service mux and a scrambled service.
- **Scenario scripts** (YAML): sequences of RTSP SETUP/PLAY/TEARDOWN, HTTP requests,
  timing, expected tuner commands.
- **file-replay tuner** in both builds: add a minimal replay backend to the C++ fork
  if `tools/replay.py` / `test_play` aren't sufficient (decide in M0).

Output: per-scenario pass/fail, plus a readable diff. CI runs every scenario.

## 6. Fake CAM (`ms-fakecam`)

- Speaks EN50221 over a pty/socket for CI, and the DDCI TS interface.
- Configurable: number of services, CI bandwidth, descramble start latency, CAPMT
  handling quirks (e.g. ignores `update`, resets on `only`).
- Records every APDU with a timestamp for the harness.
- Multi-CAM: N instances, to test selection and balancing without buying CAMs.
- Calibrated against the real CAM using the numbers from the `measure-ddci` branch.

## 7. Milestones

Each milestone lists exit criteria. Tick only when all criteria hold.

### M0 — Groundwork
- [x] Cargo workspace, CI (x86_64 + cross-build armv7/aarch64/mipsel musl)
- [x] Decide replay mechanism for the C++ side; build C++ reference binary in CI
- [x] Record initial TS captures on the box (FTA, scrambled, multi-service; local only)
- [x] `docs/deviations.md`, `docs/hardware-matrix.md` created
- **Exit:** CI green on all targets with an empty binary; C++ reference builds in CI

### M1 — Harness + fake CAM
- [x] `ms-harness` drives the C++ binary through scenarios, captures all outputs
- [x] `ms-fakecam` EN50221 + DDCI, records APDUs
- [x] 10+ scenarios recorded as golden output from C++
- **Exit:** harness runs C++ against itself deterministically (zero diffs, 10 runs)

### M2 — TS + PSI
- [x] Port `test_pmt.cpp` (PSI parts), `test_dvb_charset.cpp`
- [x] `ms-ts`, `ms-psi` incl. charset tables (generate, don't hand-port)
- [x] Fuzz targets for section parsing
- **Exit:** ported tests pass; fuzzers run 1 h clean (met 2026-12-02: 1.0 CPU-h / `6 × 10 min` parallel ASAN `cargo-fuzz` campaign with CRC-valid seeds, `237.8M` execs, 0 crashes)

### M3 — Networking + streaming (file-replay tuner)
- [x] Port `test_socketworks.cpp`, `test_stream.cpp`, `test_srt.cpp`
- [x] RTSP, HTTP, RTP/UDP, RTP-over-TCP, SRT, SSDP; reuse `html/`
- [x] CLI compat parser; port `test_opts.cpp`
- **Exit:** harness FTA scenarios match C++; tvheadend plays from the Rust build via replay

### M4 — Linux DVB + scheduler
- [x] Port `test_dvb.cpp`, `test_adapter.cpp`
- [x] Linux DVB backend, DiSEqC, unicable/JESS, LNB sharing
- [x] Scheduler incl. same-mux reuse (#1509 behaviour)
- **Exit:** FTA on real tuners on the box, all 8 adapters; zapping scenarios match C++

### M5 — DVBAPI + software descrambling
- [x] Port `test_dvbapi.cpp`
- [x] DVBAPI protocol against fake oscam; CSA (libdvbcsa FFI) + AES
- **Exit:** scrambled channels play against fake oscam; DVBAPI message diff clean

### M6 — CA path + DDCI
- [x] Port `test_ddci.cpp` and DDCI-related parts of `test_ca.cpp`
- [x] Event-driven, C++-compatible CA path: `ms-sched` offers and removes one PMT at a time, reproducing current sequences (the unused `ms-ca` reconciler was removed, #37)
- [x] DDCI driver: virtual adapter, PID remapping, generated PAT/SDT (#1511 behaviour)
- **Exit:** CAPMT sequences identical to C++ in all scenarios; real CAM on the box
  descrambles with no new glitches on join/leave/rejoin

### M7 — EN50221 CI stack
- [x] Port remaining `test_ca.cpp`
- [x] Resources: resource manager, application info, CA support, date-time, MMI
- **Exit:** APDU diff clean with fake CAM; real CAM works through the CI path

### M8 — Remaining backends
- [x] SAT>IP client (port `test_satipc.cpp`, `test_satipc_rtsp.cpp`, `fake_satip_server.h`)
- [x] Netceiver, hardware descrambler (port `test_hw_descrambler.cpp`)
- [x] Status/variables API parity
- **Exit:** ported tests pass; satipc against at least one real SAT>IP server

### M9 — Parity hardening
- [x] All C++ tests ported and passing; full harness suite clean (all 16 `28dfd78` C++ test suites ported, `test_utils.cpp` 9/12 per `DEV-282`; `#78` load-flaky tests fixed; 25/25 `ms-harness` scenarios incl. DVBAPI, CAPMT & DDCI `#36` clean against C++ `28dfd78`)
- [x] Soak test on the box: 7 days as tvheadend backend, no regressions (passed 2026-11-24 to 2026-12-01 on `main` `2c7ccbd`; see "Soak")
- [x] Memory/CPU/binary size comparison vs C++ documented (2026-12-02, `docs/benchmarks-m9.md`: static `musl` stripped sizes 1.59–1.94 MiB default / 1.67–2.04 MiB `diag-log` baseline, and 1.86–2.29 MiB with hot-crate `opt-level = 2` + Phase 5–6, vs 634 KiB dynamic C++; main-box 2× HD DDCI CPU reduced from 16.09% → 4.23% (`ca186fd`) → **2.57%** (`−84.0%` / `6.26×`, `bb3e1d0`) vs 2.23% C++, Phase 6 (`c82b9e9`) peak live parity RSS **18.5 MiB** vs 20.4 MiB C++, and the enigma2 box down to **2.78 MiB** idle RSS / `28.4 VCS/s`)
- [x] Decrypt-error comparison vs C++ on the main box (`scripts/decerr.py`, `docs/logging-setup.md`, `docs/benchmarks-m9.md`): 0.000 steady-state `nonzero_share`, 0 scrambled packets after clear, and 0 CC errors across 1.34 M Rust ES packets vs 1.19 M C++ ES packets under matching 2× HD DDCI load
- [x] `-k` (`emulate_pids_all`) and the enigma2 path: pids=all emulation (#45), demux
  modes 1-3 (#46), enigma2 detection, FBC and `DMX_SET_SOURCE` (#47), CI routing
  (#48), log fixes (#50, #52); FTA and pids=all verified on the enigma2 box; CI routing
  untested (no CAM in that box)
- **Exit:** daily-driver replacement for the user's own setup

### M10 — Experimental + improvements
- [ ] CI+ validated on real CI+ CAMs (port done behind `ci-plus`; experimental,
  needs external testers)
- [x] New CA policies (lazy leave with hysteresis, rejoin debounce, multi-CAM bandwidth
  balancing & same-adapter packing) as documented opt-in deviations (`DEV-305`:
  `--ca-lazy-leave seconds`, `--ca-rejoin-debounce ms`, `--ca-balance slots|bw|pack`, all
  off / C++-default by default; `ms_sched::ca_policy::PolicySink` on the `CaSink` hook +
  `Ddci::balance_policy` with live smoothed `tx_bps`)
- [x] Opt-in Step 3 `--cam-recovery` escalation (`--cam-recovery-reset`, `DEV-303`: `ioctl(CA_RESET)` on the affected CI slot
  only, after Step 1 CAPMT re-send `#88` and Step 2 per-service silent leave/rejoin `#94`
  both fail to clear scrambled output): gated on input-healthy `cam_stuck` confirmation
  (`DEV-284`, or sustained `cam_single_stuck` after prior clear descrambling) and strictly
  rate-limited with persistent per-slot exponential backoff (`30m → 1h → 2h → 4h` cap,
  decaying after `2×cooldown` sustained post-ready clean) so a genuinely unsubscribed channel
  or flaky CAM cannot reset-loop, while restarting a wedged CAM-internal EMM/entitlement
  service and letting `HostEvent::ReleasePmts` re-offer active PMTs without restarting
  `minisatip-rs` or disturbing FTA/other-CA streams
- [x] Fix DDCI mandatory `PID 1` (CAT) & `PID 20` (TDT/TOT) multi-PMT reference tracking
  and cross-adapter ownership/handover (`crates/ms-ca-drivers/src/ddci/mod.rs`
  `Ddci::process_pmt` / `del_pmt_mapping_table`, inherited from C++ `ddci.cpp:561-573`):
  (1) always attach every active same-adapter `pmt.id` to `(ad, 1)` and `(ad, 20)` so
  closing the first service on `ad` does not unmap `PID 1`/`20` while sibling PMTs on `ad`
  remain active; and (2) reserve `ddpid 1` and `ddpid 20` exclusively for the single
  active CAT/EMM-owning adapter instead of spilling secondary adapters onto `ddpid 2` /
  `ddpid 21` (which injects raw CAT/TDT onto reserved/network-sync PIDs, leaves `ddpid 1`/
  `20` unmapped when the first adapter exits, and can pair one transponder's `CAT` on
  `ddpid 1` with another transponder's EMM PIDs), atomically promoting a surviving active
  adapter onto `ddpid 1` + `ddpid 20` + `process_cat` when the owner's last DDCI PMT
  leaves (recorded as a `DEV-xxx` row in `docs/deviations.md`; evaluate upstream PR
  alongside `#1565`)
- [x] Revisit the DDCI 128-byte FPGA/DMA read-granularity fix
  (`catalinii/minisatip#1437`, `catalinii/minisatip#1447` — `DEV-304`): adopted the
  **Biased Idle-Edge Writer Task** (`CI_wr_<aid>` per DDCI device in `crates/minisatip/src/ddci.rs`):
  decouples `CiWriter` from tuner threads and `DdciHub` (single lock per batch, 1 MiB bounded
  queue evicting oldest whole batches), coalesces tiny bursts up to `32 × 188 = 6,016` B
  (`47 × 128`, max `1.5 ms`) and caps chunks at `256 × 188 = 48,128` B (`376 × 128`), sends one
  contiguous `write` (eliminating multi-slice kernel `sec_write` looping), appends one `0x1FFF`
  null packet only on active-to-idle edges when the queue drains empty (zero intermediate nulls),
  and retries `EAGAIN`/short writes via `poll(POLLOUT)` up to `200 ms` (so `ddbridge`'s real CI
  bus clock self-paces bursts without requiring a separate manually-calibrated MTD token-bucket
  shaper, which would still underrun below the FPGA bus clock or inflate null traffic above it)
- [x] Data-plane CPU optimization (`rs/dataplane-cpu-opt`, `docs/benchmarks-m9.md`): eliminated
  the 7 hot-path bottlenecks identified in the M9 hardware benchmark — slice-`memcpy` DDCI
  `Fifo::push`/`pop_offset`, single-drain bulk `LinuxDvbTuner::read`, capped on-demand DDCI
  output sizing + merged `DdciHub` lock, cached per-adapter DDCI PID maps + zero-alloc
  `psi_due()`/`psi_scratch`, O(1) bitset `PidSet` + flat `[CcPid; 8192]` `ContinuityCounter`,
  single-pass FTA/CI `DescramblerStage::count_and_mark_pids_null`, batched `sendmmsg(2)` UDP
  output with cached remote `SocketAddr`, and per-package `opt-level = 2` on `ms-ts`, `ms-tuner`,
  `ms-ca-drivers`, and `ms-net` (stripped static `musl` binaries `1.86–2.24 MiB`, `< 3 MB`).
  Reduced live main-box 2× HD DDCI CPU from **16.09% → 4.23%** (`−73.7%` / `3.80×`; `AD`
  `6.36% → 1.14%` & `4.79% → 1.08%`, `AD8` `3.20% → 0.37%` = `8.65×`) with `0` scrambled packets,
  `0` CC errors, and 25/25 `ms-harness` parity
- [x] Idle-wakeup & active DVB pacing CPU pass (`rs/idle-wakeup-cpu-opt`, `86a5dcb`..`bb3e1d0`,
  `docs/benchmarks-m9.md` §5): eventfd-interruptible `poll(2)` on `CA_poll`, idle CI/DVB waits
  (`1000 ms`), TCP accept loops (`1000 ms`), and persistent idle connections (`1000 ms`);
  `main` idle tick raised to C++ `SELECT_TIMEOUT` (`100 ms`) with coalesced `EventWake`, lazy
  HTTP-only `web_state`/`web_decerr`, `sync_version`-gated `sync_requested_pids`, lock-free
  `DdciHub::sync_version()`, steady-state `TablePackets` coalescing (immediate for 3 s on
  tune/PID/filter changes and always for DVBAPI), and `udp_threshold`-aligned (`26 ms`) active
  Linux DVB read pacing. Cut 2× HD DDCI parity CPU further from **4.23% → 2.57%** (`−84.0%` /
  `6.26×` vs baseline, within `0.34%` of C++ `2.23%` at `10.72 Mbps` vs `9.96 Mbps`; `AD8`
  `0.26%` vs C++ `0.27%`, `CA_poll` `0.03%`, `AD9` `0.00%`, `main` `0.24%`), cut deployed 1× HD
  DDCI wakeups `2×` (`603.8 → 302.3 VCS/s`, `3.81% → 1.81%` CPU), and dropped Enigma2 idle
  wakeups to `28.8 VCS/s` (`CA_poll` `80.2 → 2.0 VCS/s`, `7.3 MiB` RSS)
- [x] Upstream #1565 (`fix-1565-ddci-sdt17`): reserve DDCI PID 17 for generated SDT and
  ignore transponder PID 0/17 mappings (avoiding the `dd_ad[0] = 17` reverse-table
  overwrite and CI-side PID 0 teardown traps)
- [x] Upstream #1558 (`4b6f0ba`/`88bf2fe`): late-CW / scrambled-burst margin diagnostics (`DEV-163`)
- [x] Upstream #1527 (`b78943f`): `enigma-ddci` MTD DVR loopback over `/dev/ciN` on 4K
  Enigma2 receivers (`rs/enigma-ddci`, `DEV-306`, opt-in `--enigma-ddci`: frontend-less
  `demuxN`/`dvrN` discovery for up to 2 CI slots, `CaMode::{Dvb, Ddci, Enigma, EnigmaDdci}`
  slot ownership & no-routing isolation, `EnigmaDdciReader` shared-demux PID sequencing +
  idle→active `output_shed`, playpump priming/`tsclk`/`PVR` routing/`video0` unpause, PSI-first
  ~2 MB drop-newest loopback writer with `100 µs` `EAGAIN` retry and stall micro-kick; also sync
  #1548 `key_ecmpids` when bumping the C++ harness baseline)
- [x] Multi-model code review fixes — Rust port bugs (`V-01`–`V-14`, verified 2026-11-19):
  - [x] `V-01` (`crates/ms-ca-drivers/src/en50221/sys.rs:9-12, 121-137`): derive `CA_RESET` and
    `CA_GET_SLOT_INFO` from `ms_tuner::linux_dvb::NATIVE` instead of hardcoded `asm-generic`
    `0x6F80`/`0x800C_6F82` so `mipsel` gets `0x2000_6F80`/`0x400C_6F82` instead of `ENOTTY`
  - [x] `V-02` (`crates/ms-net/src/srt_ffi.rs:78-90` `pre_accept`): drop `pending.lock()` before
    calling `ms_srt::close(replaced)` and `ms_srt::set_flag(ns, SockOpt::SndTimeo, ...)` to
    preserve `srt.cpp:38` `libsrt` lock-order safety
  - [x] `V-03` (`crates/ms-sched/src/pmt.rs:2222-2253` `Scheduler::process_pmt`): run
    `ParsedPmt::parse(section, CrcCheck::Skip)` before `release_pmt_claims` and `pmt.caids = 0`
    so a single malformed section with `version != pmt.version` cannot wipe `caids` without
    advancing `pmt.version`
  - [x] `V-04` (`crates/minisatip/src/runtime.rs:2464-2475, 644-650` `spawn_ddci_adapters`,
    `add_satip_adapter`): allocate only where `scheduler.adapter(aid).is_none() &&
    handles[aid].is_none()` so DDCI and SAT>IP client adapters never overwrite `-e`-disabled or
    failed-to-open DVB slots (`DEV-258`)
  - [x] `V-05` (`crates/ms-tuner/src/satipc/driver.rs:702-707, 757-771`,
    `crates/ms-tuner/src/satipc/media.rs:111-124, 185-209`): bound `Driver::rbuf` and
    `TcpDemux::data` RTSP headers/bodies and include `demux.buffered()` in `Driver::poll`
    backpressure so an unfinished/oversized SAT>IP server response resets via `rtsp_eof()` instead
    of growing to OOM (`panic = "abort"`)
  - [x] `V-06` (`crates/minisatip/src/runtime.rs:1279-1301, 1405-1438, 1465-1474, 1583-1608`,
    `crates/ms-net/src/dataplane.rs:613-626`): cache per-adapter `SetThreshold` values so
    `update_thresholds()` only sends on change instead of flooding `MAX_PENDING_COMMANDS` (4096)
    on every request, and exempt/retry rejected `StopOutput`, `StartOutput`,
    `ReplaceUdpSockets`, `SetSsrc` and `SetPids` transitions
  - [x] `V-07` (`crates/ms-net/src/bandwidth.rs:154-173`,
    `crates/ms-net/src/dataplane.rs:1242-1316, 1374-1408`): keep cumulative `tbw` outside
    `Window::default()` 1 s resets (`DEV-174`), compute `stats.octets`/`packets` deltas modulo
    `u32` across 4 GiB wraps, and fold/clear `bandwidth_marks[&sid]` on `StopOutput`/`StartOutput`
  - [x] `V-08` (`crates/ms-tuner/src/linux_dvb/backend.rs:683-714, 842-861`
    `LinuxDvbTuner::tune`): clear `self.partial` alongside `self.psi` on every tune and reset the
    `SignalStatus` placeholder on failed tunes so old-transponder partial packets and stale lock
    levels never cross retunes
  - [x] `V-09` (`crates/ms-tuner/src/satipc/driver.rs:505-516, 617-624, 881-887, 944-952,
    980-993`): clear `self.tcp_ts` in `tune_open`, `drop_rtsp_socket`, `Op::CloseData` and
    `standby`, and gate the `Transport::Tcp` arm of `read_media` on `!self.client.ignore_packets`
  - [x] `V-10` (`crates/ms-tuner/src/satipc/driver.rs:368-495, 535-542`): move `open_srt()` DNS
    resolution (`to_socket_addrs`) and blocking `ms_srt::connect` outside the `Driver` mutex
    under `connect_epoch`
  - [x] `V-11` (`crates/minisatip/src/ca.rs:438-448, 478-480` `CaRuntime::sync_ddci`): record
    `(aid, pid)` in `link.mirrored` only when `sched.mark_pid_add(aid, DDCI_SID, pid) >= 0` (and
    set `ok = false` on rejection) so DDCI PID claims retry when adapter PID slots free up
  - [x] `V-12` (`crates/ms-net/src/output.rs:733-744` `poll_rtcp`,
    `crates/ms-tuner/src/linux_dvb/backend.rs:633-668, 827-841` `read_sections`): cap per-tick
    RTCP datagram drains and per-`read` demux section reads / `self.psi` backlog so UDP/PSI
    floods cannot starve `DataPlane::run`
  - [x] `V-13` (`crates/ms-net/src/session.rs:197, 1490-1579`,
    `crates/minisatip/src/runtime.rs`): populate `AdapterState::name` (`ad_adapter_names`),
    `WebSnapshot::satipc` (`ad_satip`, `ad_satip_transport_type`), and `-1` `st_overflow` for
    enabled streams without an output socket
  - [x] `V-14` (`crates/ms-tuner/src/netceiver/backend.rs:109-134` `NetceiverTuner::del_pid`,
    parked): iterate `0..self.lp` and zero vacated tail slots so slot `MAX_PIDS - 1` (127) can be
    deleted and stale tail entries cannot decrement `self.lp`
- [x] Multi-model code review fixes — inherited upstream C++ `28dfd78` bugs (`U-01`–`U-09`,
  verified 2026-11-19; record each adopted fix as a `DEV-xxx` row in `docs/deviations.md` and
  evaluate upstream PRs):
  - [x] `U-01` (`crates/ms-ca-drivers/src/en50221/device.rs:462-466, 593`,
    `crates/ms-ca-drivers/src/en50221/apps.rs:343-362`, C++ `ca.cpp:839`): preserve forced `-c`/
    `--ca-channels` CAIDs across `teardown()` instead of clearing `self.caids` while keeping
    `has_forced_caids = true` (which leaves reconnects with an empty CAID list)
  - [x] `U-02` (`crates/minisatip/src/dvbca.rs:1180` `HostEvent::CaSessionClosed`, C++
    `ca.cpp:2845-2850`): call `capmt.release_pmts()` and emit `Notice::Released` when the CAM
    closes its CA Support session so `Running` PMTs clear `ca_mask` and re-offer on reopen
  - [x] `U-03` (`crates/ms-config/src/parse.rs:1520-1616` `parse_signal_multiplier`, C++
    `adapter.cpp:2111-2170`): locate the strength/SNR `-` separator after `:`, expand documented
    `ad1-ad2` adapter ranges (`-M 4-6:1.2-1.3`), reset `SignalForce` per comma token, and apply
    wildcard `*` `SignalForce` (`-M *:%1.0-#1.0`)
  - [x] `U-04` (`crates/ms-ca-drivers/src/en50221/device.rs:880-980, 1007-1098`, C++
    `ca.cpp:3752-3837`): buffer `T_DATA_MORE` fragments across separate `read()` calls until
    `T_DATA_LAST` and loop `handle_spdu` over multiple SPDUs in a single Enigma `/dev/ciN` read
  - [x] `U-05` (`crates/ms-ca-drivers/src/en50221/device.rs:1001-1004`
    `find_session_for_resource`, C++ `ca.cpp:3403-3409`): search `0..MAX_SESSIONS` instead of
    `1..MAX_SESSIONS` so slot 0 (wire session 1) is not skipped
  - [x] `U-06` (`crates/ms-ca-drivers/src/ddci/mod.rs:1861-1872` `prepare_device_maps`, C++
    `ddci.cpp:1213-1214`): track per-adapter FIFO initialization explicitly instead of overloading
    `read_index == 0` so the very first CAM output batch after startup (`write_index` `0 -> N`)
    is not discarded
  - [x] `U-07` (`crates/ms-ts/src/section.rs:56-129` `SectionAssembler::assemble_packet`, C++
    `pmt.cpp:1864-1866`): reset `pos`/`expected`/`synced` (keeping `last_len`) after returning a
    section so trailing non-PUSI packets do not re-emit the completed section
  - [x] `U-08` (`crates/ms-ca-drivers/src/dvbapi/client.rs:603-634` `dmx_stop`, C++
    `dvbapi.cpp:341-345`): decrement `k.ecms` only inside `if let Some(slot) = index`
  - [x] `U-09` (`crates/ms-ca-drivers/src/en50221/ciplus/crypto.rs:286-305`
    `get_bin_from_nibble`, C++ `ca.cpp:659-670`): restrict hex ranges to `b'A'..=b'F'` and
    `b'a'..=b'f'`
- [x] Multi-model code review fixes — `LOW` hardening & `ms-harness`/`ms-fakecam` hygiene
  (verified 2026-11-19):
  - [x] Production `LOW`: `satipc/client.rs:624, 1051` (`u32::from_be_bytes` for RTCP SR packet
    count; emit `pol=none` when `pol_specified && pol == Polarization::None`),
    `ms-net/src/satip.rs:49-120` (preserve existing `TuneParams` fields on invalid re-SETUP
    tokens), `runtime.rs:684-712, 2955-2957, 3015-3017, 226` (`detach_stream_conns` in
    `remove_satip_server`; `break` instead of `return` on `try_clone` failure so `Inbound::Closed`
    fires; fallible `spawn_ssdp` and `SatipXmlPoll` thread spawns under `panic = "abort"`),
    `ddci.rs:335-342` & `ddci/mod.rs:816, 1013, 2013-2039` (`state.programs.del` in
    `DdciSink::del_pmt`; prune unlocked `Ddci::channels`; drop latent `.expect`, dead
    `push_from_cam` `left == 0` log, and legacy single-writer `Ddci::ddci_ts`),
    `ca.rs:969-975, 1558-1586, 2110-2183` (100-bit `handles_mask` for `MAX_ADAPTERS = 100`;
    check `FILTER_CRC` vs `FILTER_ADD_REMOVE` in `forget_stale_filters` for `(aid, 1)`;
    non-sleeping `Dvbapi::flush`), `ciplus/{crypto.rs:71-79, cc.rs:356-423, 577-634,
    asn1.rs:4-12, authdata.rs:68}` (check `OsRng::fill`; bound `data_req_loop`/`encode_len` at
    `0xFFFF`; `index >= MAX_PAIRS`), `descramble/csa.rs:64` (fallible `dvbcsa_bs_key_alloc`),
    `session.rs:1227` & `ssdp.rs:654-662` & `fifo.rs:130-146` & `writeq.rs:333` &
    `ms-sched/src/lib.rs:1080` (checked `stream=` subtraction, `bootid.saturating_add(1)`,
    clamped `Fifo::peek` and `prio_data.drain`, graceful lookup error),
    `dataplane.rs:753-764, 1455, 1761-1773` (private `events()` receiver, skip `read == 0`/CI in
    `record_read`, gate `standby_if_idle` on `!keep_reading`), `file.rs:194-233` (bound
    `scanned` packets, guard truncated looping files and unfiltered PCR pacing), and
    `ms-log/src/diag/mod.rs:314-322` (reset `HEARTBEAT_STARTED`/`FLUSH_STARTED` in `diag::stop`)
  - [x] Harness & FakeCAM (`ms-harness`, `ms-fakecam`): `fakeoscam.rs:32-48, 63, 138-145`
    (guard `< 13`-byte `CA_PMT` frames and stop listener threads on drop across `--runs N`),
    `runner.rs:59-67, 604-611` (write `capture_file` once before parallel `thread::scope` A/B
    runs), `client.rs:259-264` (`end.checked_add(length)`), `fakecam.rs:77-85` (join serving
    thread before `remove_dir_all`), `diff.rs:40` (emit `@@` when `start == 0`),
    `ms-fakecam/src/host.rs:45` (`data.first().copied().unwrap_or(0)` in `tpdu`), and
    `ms-fakecam/src/ciplus.rs:656-658` (fallible `rand_fill`)
- [x] Runtime CI+ control (`rs/ci-plus-runtime-control`, `DEV-307`): keep C++ `-C`/`--ci <slots>`
  verbatim with highest precedence, expose long-only `--ci-plus-certs <dir>` (default
  `/etc/ssl/certs`, wiring `DEV-277`), and add long-only `--ci-plus auto|off|<slots>` in every
  build (strict range parser rejecting invalid tokens; defaults preserve 100% C++ behaviour)
- [ ] Decide on upstream proposal vs separate project

## 8. Hardware matrix

| Feature | Validated on | How |
|---|---|---|
| Linux DVB, 8 tuners | user's box | real: FTA/scrambled through tvheadend; 7-day M9 soak passed (`2c7ccbd`), Phase 6 RSS `18.5 MiB` peak (`c82b9e9`) |
| DDCI, 1 CAM | user's box | real: a CI+ CAM on a DuoFlex CI, `-c 8:**2`, 7-day soak + `DEV-304` idle-edge writer + `decerr.py` benchmark (`docs/benchmarks-m9.md`: 0 steady-state decrypt errors, 0 CC errors, 2.57% CPU on 2× HD DDCI vs 2.23% C++) |
| CI+ CAM in CI-compatible mode | user's box | real: the same CI+ CAM on a DuoFlex CI |
| Multi-CAM | — | fake CAM only (`--ca-balance` unit tests) |
| DVBAPI / oscam | — | fake oscam only (scenarios 16–18); no oscam on the box |
| Unicable/JESS | — | tests + external testers |
| CI+ | user's box + external testers | real (2026-10-24 & 2026-12-02 24h test on `d54f459` `ci-plus-vendored` + `--ci-plus 8`) + unit tests; experimental until broader external validation |
| SAT>IP client | TBD | unit tests + real server if available |
| Enigma2 (armv7, demux mode 3, `-k`) | user's enigma2 box | real: 7-day soak (323/323 FTA streams), now running `c82b9e9` (`2.78 MiB` idle RSS, `28.4 VCS/s`); live CI routing and opt-in `--enigma-ddci` (`#1527`, `DEV-306`) untested (no CAM in that box) |
| Netceiver (parked), hw descrambler | — | tests only |

Unvalidated rows must be called out in release notes.

## 9. Risks

| Risk | Mitigation |
|---|---|
| Subtle CAPMT timing/order differences cause glitches | harness diffs CAPMT sequences; M6 requires identical output first |
| Hardware quirks in C++ lost in translation | port tests first; read git blame on quirky code before porting |
| CI+ crypto wrong and unverifiable | feature-gated, experimental, external testers only |
| Upstream won't adopt Rust | treat parity for own setup (M9) as the success bar; decide in M10 |
| Harness nondeterminism (timing) | fake clock in Rust build; normalise timestamps; retry-free scenarios |
| Scope creep before parity | non-goals list; new ideas go to §11 Backlog |

## 10. Conventions

- Code comments: max 2 lines (matches upstream `AGENTS.md`).
- Rust 2024 edition, `clippy -D warnings`, `rustfmt`, no `unsafe` outside FFI/ioctl
  modules, and each `unsafe` block has a `// SAFETY:` line.
- Git identity: `surfcu <59124393+surfcu@users.noreply.github.com>`.
- No AI co-author or session trailers in commits or PRs.
- One milestone = one branch (`rs/m3-net` etc.); small commits; PRs to own fork.

## 11. Session workflow (Claude Code)

1. Read `PLAN.md`, then the current milestone's open items.
2. Pick one item; port its tests first, then the code.
3. Run `cargo test`, the harness scenarios for the touched area, and clippy.
4. Commit, then update **Status** below (what changed, what's next, blockers).
5. Hardware steps: write exact commands for the user to run on the box, or run them
   directly when the session is on the box.

## 12. Backlog (post-parity ideas)

- CA bandwidth balancing and pre-packing from request history
- Opt-in Step 3 `--cam-recovery` single-slot `ioctl(CA_RESET)` escalation with strict
  cooldown/backoff after `#88` CAPMT re-send + `#94` silent rejoin fail (anti-reset-loop
  guard for unsubscribed services; recovers wedged CAM EMM/entitlement state via
  `ReleasePmts`)
- DDCI mandatory `PID 1` (CAT) / `PID 20` (TDT/TOT) multi-PMT reference counting,
  single-owner `ddpid 1`/`20` reservation (no `ddpid 2`/`21` spill), and atomic
  cross-adapter CAT/EMM handover
- DDCI CI-write tail flushing and MTD shaping (`catalinii/minisatip#1437` / `#1447`
  revisit at M10: "Biased Idle-Edge Writer Task", "Underflow Stuffing in an MTD
  Token-Bucket Shaper", decoupled per-CI writer queue)
- Verified 2026-11-19 multi-model code review items (see M10 checklist: `V-01`–`V-14` Rust port
  fixes, `U-01`–`U-09` upstream C++ `DEV-xxx` / PR candidates, `LOW` hardening and
  `ms-harness`/`ms-fakecam` hygiene)
- Data-plane & idle-wakeup CPU optimization (`docs/benchmarks-m9.md` — completed in
  `rs/dataplane-cpu-opt` + `rs/idle-wakeup-cpu-opt`: reduced 2× HD DDCI CPU from 16.09% → 4.23%
  → 2.57% vs 2.23% C++ while keeping static `musl` binaries `2.00–2.29 MiB < 3 MB`)
- Pure-Rust CI+ crypto replacement (post-M10 / spin-off — implement on spin-off, or after M10
  if there is no spin-off): replace OpenSSL in
  `crates/ms-ca-drivers/src/en50221/ciplus/{certs,crypto,ffi}.rs` (+ `test_pki.rs` /
  `ms-fakecam`) with pure-Rust crypto (`x509-parser`, `rsa`, `sha1`, `sha2`, `getrandom`,
  `zeroize` + existing pure-Rust `descramble/aes.rs`) to drop `ffi.rs` (`unsafe`), OpenSSL 3
  `SECLEVEL=2` SHA-1 friction, GPL-2.0 linking friction, and the `ci-plus` / `ci-plus-vendored`
  build split so one `< 2.6 MiB` stripped static `musl` binary ships across all 4 targets (incl.
  `mipsel`) controlled purely at runtime (`-C` / `--ci-plus` / `--ci-plus-certs`). Validate
  permissive ASN.1 cert-chain parsing against real-world CI+ CAM cert chains and live CAM
  hardware before retiring OpenSSL
- Prometheus metrics endpoint
- Typed config file alongside CLI flags
- JSON status API

---

## Status

- **Current milestone:** **`v1.0.0` finalized** — M9 complete (16/16 C++ test suites ported,
  25/25 differential harness parity, 7-day soak, C++ CPU/RSS/decerr benchmarks) and M10 complete
  (`DEV-303`–`DEV-312`, upstream `#1580`/`#1584`/`#1585`/`#1586` sync, data-plane CPU &
  lazy-memory optimization, 7-target static `musl` release pipeline, 24h CI+ soak, and live
  hardware CI+ CAM fresh-pairing `Signature_B` validation).
- **Release `v1.0.0` (2026-12-03):** Finalized `minisatip-rs` on `main` (`0c7b55a`, `119b6cf`,
  `443e756`): fixed the normative `0x03` `DHPM` TLF tag in `message_B` (CI Plus v1.3.2 Table 6.3
  & Annex J Table J.1) across host and `ms-fakecam`, added Annex J TLF + negative `0x05`/length
  tests and an early 256-byte `Signature_B` length guard, validated fresh hardware CI+ pairing
  and 24h CI+ soak, and bumped workspace version to `1.0.0`.
- **Last session (2026-12-03, full audit hardening pass `DEV-312` on `rs/ergo-review-fixes`):**
  Applied all **4 HIGH** and **34 MEDIUM** findings from the workspace audit on top of `origin/main` (`d1e3fe4`):
  - **Config/PSI/TS (`S1-01`..`S1-08`):** config boolean last-value-wins + CLI `--ci-plus` replacement, `command_line` preservation, fail-closed `--ci-plus`, strict PAT multiple-of-4/length validation before PMT mutation, and TS section continuation/PUSI sync fixes (`ms-config`, `ms-psi`, `ms-sched`, `ms-ts`).
  - **Networking/Tuners/Harness (`S2-01`..`S3-09`):** DESCRIBE 999 B cap, numeric `stream=` validation, `normalize_dvb_parameters`, `DEV-040`/`DEV-075` parity (`""` unspecified, `sr_specified`, preserving `freq`/`src` on `0`), `destination=`/header caps, `signal_read` standby reset, SRT `old_srt` reuse order, `satipc` keepalive/datagram bounds & `>= MAX_PIDS`, `linux_dvb` `old_*` copy, and `ms-harness` (`Step::Silence` residual bytes, `TcpPairLease`, bounded `Seams` loop budget, `payload=` hash + updated goldens).
  - **CA/CI+/DDCI/Runtime (`S4-02`..`S6-06`):** CI+ `DHPM` `[2, DH_P - 2]` range check & `Signature_B` RSA-PSS verification (+ `ms-fakecam` signing), `ddci::create_pmt` dropped PID-0 filtering and `pcr_pid` reset, `UnavailableTuner` `set_disabled`, `Scheduler::remove_adapter` permanent filter/PMT cleanup, `sync_output` `refresh_sequence`, transient `accept_loop` recovery, `Worker::add_pmt` missing-`capmt` retry, bounded `Dvbca::drop` join, `Notice::InitFailed` clearing optimistic DDCI `cam.enabled`, `EnigmaDdciReader::set_pids` ioctl error propagation, and `linux::DdciReader` partial-TS retention (`DEV-312`).
- **Previous session (2026-12-02/03, upstream sync `#1580`–`#1586`, release packaging, M10 ops endpoints & config, `v0.2.0-rc.1`):** merged & pushed to `origin/main` (`af35a13`..`0165d33`):
  - Synced upstream `catalinii/minisatip` bugfixes (`490b1c4`, `DEV-308`): `#1580` (all-PID CC sum),
    `#1584` (CI+ `verify_cb`), `#1585` (`-c`/`-B`/DDCI bounds), and `#1586` (`CaSink::close_dev`
    per-CA `tables_close_device` dispatch across `Scheduler`, `PolicySink`, `Offering`, `HwSink`,
    `DvbcaSink`, and `DdciSink`).
  - Added automated multi-arch release packaging (`.github/workflows/release.yml`,
    `scripts/package-release.sh`, `packaging/minisatip-rs.service`,
    `packaging/minisatip.conf.example`, `Cross.toml` `mipsel` static unwind shim), verified 7/7
    green on GitHub Actions (`x86_64`, `armv7`, `aarch64`, `mipsel` standard `< 3 MiB` + 3×
    `ci-plus-vendored,diag-log`).
  - Fixed flaky CI `smoke.rs` `interleaved_teardown_is_answered` test (`5eeca90`, 30/30 stress pass).
  - Shipped structured `GET /mmi.json` (`DEV-309`), zero-dependency Prometheus `GET /metrics`
    (`DEV-310`), and `--config <file>` INI/key-value config loader (`DEV-311`), overhauled
    `README.md` with current status and full usage guide, and bumped workspace version to
    `0.2.0-rc.1` for the first prerelease tag.
- **Deployed (2026-10-24, updated 2026-12-02):** minisatip-rs replaces the C++ build on both boxes.
  - Main box (`x86_64`): running `d54f459` (`ci-plus-vendored,diag-log`, `6.82 MiB`, SHA-256
    `caa0b9ba`, `--ci-plus 8`) for a 24h CI+ test before switching to `--ci-plus off` (rollback
    `c82b9e9` `2.29 MiB` / `bb3e1d0` / `86a5dcb` / `f2eb487` / `f74d980` / `aebb474` / `2c7ccbd`).
  - Enigma2 box (`armv7`, `-E`, no CAM): running `c82b9e9` (`diag-log`, `2.00 MiB`, SHA-256
    `feb12232`, `2.78 MiB` idle RSS, `28.4 VCS/s`; rollback `pre-c82b9e9` / `pre-bb3e1d0` /
    `pre-f2eb487` / `pre-f74d980` / `pre-2c7ccbd`).
  - Logs from both boxes and tvheadend go to a central Loki/Grafana host.
- **Last session (2026-12-01/02, post-soak audit, GPL 2.0 switch, `#36` Phase C, `#1558`, `DEV-303`–`DEV-306`, M9 benchmarks, data-plane CPU opt, `#1527`, M10 review):** merged & pushed to `origin/main` (`6580030..f2eb487`):
  - Audited and marked the M9 7-day standard-mix soak complete on `main` (`2c7ccbd`, 7.89 wall days
    across both boxes; 0 panics, 0 software restarts, 0 `minisatip-rs` error/warn lines, 0/72,386
    leaked idle PIDs/FDs, 0 `#63` CAM locks, 0/64,952 zero-EMM windows; see "Soak").
  - Completed the post-soak GPL 2.0 license switch: updated `[workspace.package].license` in
    `Cargo.toml` and `fuzz/Cargo.toml` to `"GPL-2.0-or-later"` (matching upstream
    `src/minisatip.cpp:6-7` and staying compatible with optional `ci-plus` OpenSSL 3.x / Apache-2.0
    builds; `LICENSE` already holds the GNU GPL v2 text from `9a29ea2`), added `## License` and
    updated `## Status` in `README.md`.
  - Closed the final 2026-11-19 multi-model review batch (`ms-harness` & `ms-fakecam` `LOW`
    hygiene): guarded `< 13`-byte `CA_PMT` frames and joined `FakeOscam` listener threads on drop
    (keeping `FakeOscam` alive through `run_once`), made `capture_file` atomic and wrote it once
    before parallel `thread::scope` A/B runs, checked `end.checked_add(length)` in `client.rs`,
    joined `HarnessCam` serving thread before `remove_dir_all`, emitted `@@` in `diff` when
    `start == 0`, guarded empty `T_NEW_TC`/`T_TC_ERROR` in `ms-fakecam/src/host.rs`, and made
    `rand_fill` fallible in `ms-fakecam/src/ciplus.rs`. Verified with `cargo fmt`, `cargo clippy
    -D warnings` (incl. `ms-fakecam --all-features`), `cargo test --workspace`, musl cross-checks
    (`x86_64`, `armv7`, `aarch64`), and `ms-harness` 21/21 pass against C++ `28dfd78` (`--fast
    --runs 10` and `--runs 3`).
  - Closed `#36` Phase C (DDCI CAPMT differential scenarios, `DEV-302`): added unix stream DDCI
    TS server (`serve_ddci_listener`) to `ms-fakecam`, wired `MINISATIP_REPLAY_DDCI` +
    `MINISATIP_REPLAY_ADAPTERS` into both Rust (`replay_ca.rs`, `runtime.rs`) and C++
    (`harness/cpp-replay.patch` against `28dfd78`), added `ddci: true` to `ms-harness`, and
    recorded 4 new fast DDCI scenarios + goldens (`22-ddci-join-leave` with TS round-trip,
    `23-ddci-rejoin`, `24-ddci-multi` with `-c 1:**2`, and `25-ddci-two-adapters` with colliding
    PID/ECM remapping across 2 tuners -> 1 DDCI adapter). All 25 scenarios pass C++-vs-Rust
    against `harness/golden` (`--fast --runs 10`).
  - Ported upstream `#1558` (`4b6f0ba`, late-CW & pre-switch lead-margin diagnostics, `DEV-163`):
    tracked per-service `undecrypted_since`/`undecrypted_pkts` in `Descrambler::decrypt_batch`,
    emitted `first CW for parity` / `CW for parity ... late by` `LOG` lines on CW arrival and
    `ready ... ms before switch` `LOGM` lines at parity switches, forwarded SDT service names
    (`SetServiceName`) and `start_pmt` stamp resets (`ResetStamps` via `Pmt::start_count`) from
    `ca.rs`, and ported `test_late_cw_counters` plus log/margin/unkeyed-silence unit tests.
  - Added opt-in Step 3 `--cam-recovery-reset` single-slot `CA_RESET` escalation (`DEV-303`):
    long-only flag off by default (`ms-config` + `DvbcaSettings` + `CaRegistry`/`CaDevice`),
    escalating confirmed `cam_stuck` / `cam_single_stuck` to `request_close()` → `teardown()`
    (`HostEvent::ReleasePmts`) → `registry.reconnect()` (`ioctl(CA_RESET)`) on the affected slot
    only, with persistent per-slot exponential backoff (`30m → 1h → 2h → 4h` cap) decaying only
    after `2×cooldown` sustained post-ready clean windows; verified with single-slot isolation,
    backoff/decay, `cam_single_stuck`/unsubscribed-channel, and `--cam-recovery`-off unit tests.
  - Replaced per-batch DDCI `0x1FFF` null stuffing (`#1437`/`#1447`) with a decoupled Biased
    Idle-Edge per-CI writer thread (`CI_wr_<aid>`, `DEV-304`): single `DdciHub` lock per tuner
    batch, 1 MiB bounded queue with oldest-batch eviction, `6,016` B / `1.5 ms` micro-coalescing
    and `48,128` B (`256 × 188`) single-slice contiguous writes, idle-edge-only `0x1FFF` null
    flushing, and `poll(POLLOUT)` short-write/`EAGAIN` retry (`200 ms` stall cap). Hardware-verified
    live on the main box DuoFlex CI (`aebb474`, left running): 0 scrambled after clear, 0 CC errors,
    0 `write incomplete`/`write queue full`/`ci_decrypt` errors across steady, 3-transponder,
    same-mux zap, and ~186 kbps audio-only `#1437` trigger streams.
  - Implemented opt-in M10 `CaSink` & multi-CAM DDCI selection policies (`rs/ca-policies`,
    `DEV-305`): `--ca-lazy-leave seconds` (`PolicySink` deferred leave with in-place rescue,
    capacity-pressure eviction preferring CAID overlap → same adapter → oldest, retune/close
    flush, `Notice::Released` cleanup, and CI-adapter bypass on `DvbcaSink` when fronted by
    `DdciSink`), `--ca-rejoin-debounce ms` (1024-entry capped per-`(adapter, sid)` post-leave
    debounce), and `--ca-balance slots|bw|pack` (smoothed 1 s `DdciDevice::tx_bps` balancing
    with 2 s idle decay, and same-adapter CAT/EMM affinity + active-CAM consolidation).
  - Completed M9 C++ vs Rust comparison benchmarks on both boxes (`docs/m9-benchmarks`,
    `docs/benchmarks-m9.md`): measured stripped static `musl` binary sizes (1.59–1.94 MiB default,
    1.67–2.04 MiB `diag-log`, all `< 3 MB`), ran 3-phase `scripts/decerr.py` + `/proc/<pid>` CPU/RSS
    benchmarks against C++ `v2.0.168~28dfd78` under matching 2× HD DDCI load (~10–11 Mbps partner
    stream) confirming exact steady-state decrypt-error parity (`0.000` steady share, 0 scrambled
    packets after clear, 0 CC errors across 1.34 M Rust vs 1.19 M C++ ES packets) while
    identifying an actionable M10 data-plane CPU optimization target (`16.09%` vs `2.23%` CPU,
    `42.2 MiB` vs `20.4 MiB` RSS without `--ddci-capture`; `CI_wr_8` itself only `0.33–0.37%` CPU).
  - Completed data-plane CPU optimization (`rs/dataplane-cpu-opt`, `docs/benchmarks-m9.md` §4):
    slice-`memcpy` DDCI `Fifo`, bulk single-drain `LinuxDvbTuner::read`, capped on-demand DDCI
    output sizing + single `DdciHub` lock, cached per-adapter DDCI PID maps + zero-alloc
    `psi_due()`/`psi_scratch`, O(1) bitset `PidSet` + flat `[CcPid; 8192]` `ContinuityCounter`,
    single-pass FTA/CI `DescramblerStage::count_and_mark_pids_null`, batched `sendmmsg(2)` UDP
    output with cached remote `SocketAddr`, and per-package `opt-level = 2` on `ms-ts`,
    `ms-tuner`, `ms-ca-drivers`, and `ms-net` (stripped static `musl` binaries `1.86–2.24 MiB`,
    all `< 3 MB`). Hardware-verified on the main box (180 s Phase 4, matching C++-parity flags):
    total CPU dropped **`16.09% → 4.23%`** (`−73.7%` / `3.80×`; `AD` `6.36% → 1.14%` &
    `4.79% → 1.08%`, `AD8` `3.20% → 0.37%` = `8.65×`, `CI_wr_8` `0.28%`), `0` scrambled / `0` CC
    errors across `1.14 M` ES packets (`0.000` steady `decerr`), and 25/25 `ms-harness` parity.
    Deployed `f74d980` (`diag-log`) live to both boxes.
  - Ported upstream `#1527` (`b78943f`, `--enigma-ddci`, `rs/enigma-ddci`, `DEV-306`): added
    `--enigma-ddci` CLI flag (`ms-config`), arch-portable Linux DVB `VIDEO_*` + shared-demux
    ioctl wrappers (`ms-tuner`), `CaMode::{Dvb, Ddci, Enigma, EnigmaDdci}` and loopback CI slot
    ownership (`ms-ca-drivers/en50221`, `dvbca.rs`), loopback PAT/NIT mapping + PSI-first writes
    + `tsclk_pick` (`ms-ca-drivers/ddci`), loopback push mode in `CiWriterTask` (~2 MB 188-aligned
    drop-newest ring, zero null tail, `100 µs` `EAGAIN` retry, stall micro-kick), and
    `crates/minisatip/src/enigma_ddci.rs` (frontend-less `demuxN`/`dvrN` discovery, playpump
    prime/`tsclk`/`PVR` routing/`video0` unpause, `EnigmaDdciReader` shared-demux PID filtering
    and idle→active `output_shed`). Verified with 9 new unit tests, full workspace tests, clippy
    (default + `diag-log`), musl cross-checks (`x86_64`/`armv7`/`aarch64`), and 25/25 `ms-harness`.
  - M10 code review pass (`ea4b02a..c1a8679`, `PASS WITH FIXES` — 0 CRITICAL / 0 HIGH; 3 MEDIUM +
    4 LOW fixed with regression tests): carried non-188-aligned tail bytes across
    `LinuxLoopbackDemux::read_ts` reads (`enigma_ddci.rs`), documented `AdapterKind::Ci -> CaMode::Ddci`
    precedence under `--enigma-ddci` (`DEV-306`), restricted `PolicySink` in-place lazy-leave rescue
    to same-generation PMTs with guaranteed cleanup on failed update (`ca_policy.rs`, `DEV-305`),
    restored exact `set_input_ci:` log formatting (`dvbca.rs`), added `100 µs -> 2 ms` `EAGAIN`
    backoff in `write_chunk_loopback` (`ddci.rs`), added `FREEZE_BUSY` guard to `ci_freeze`
    (`enigma_ddci.rs`), and counted unsent datagrams in `udp_dropped` on non-`WouldBlock` `sendmmsg`
    errors (`output.rs`). Re-verified with `fmt`, `clippy` (default + `diag-log`), workspace tests,
    `musl` cross-checks, and 25/25 `ms-harness`.
  - CI & M2 fuzzing pass (`2026-12-02`): fixed the two CI failures caught on `da00ca9` — moved
    `enigma_ddci_ci_adapter_skips_tsmux_routing_and_live_pmt_cannot_steal_it` out of
    `mod ciplus_worker_tests` into `mod tests` (`dvbca.rs`, fixing `ci-plus` clippy/tests and
    enabling it in default builds), and replaced 64-bit atomics (`AtomicI64` in
    `ca_policy.rs::ManualPolicyClock`, `AtomicU64` in `enigma_ddci.rs::EnigmaDdciReader`) for
    32-bit `mipsel-unknown-linux-musl` (`check-cross.sh` 4/4 targets passing). Completed a 1.0
    CPU-hour (`6 × 10 min` parallel) seeded ASAN `cargo-fuzz` campaign across all 6 `fuzz/` targets
    (`237,793,193` executions, `0` crashes/errors), closing the M2 exit criterion.
- **Prior session (2026-11-23/24, pre-soak M10 batch):** merged to `main` (`2c7ccbd`) and deployed:
  - `V-01`–`V-14` Rust port fixes (mipsel `CA_RESET`/`CA_GET_SLOT_INFO` ioctls, SRT lock order,
    non-destructive PMT parse order, `-e`-disabled slot preservation, bounded `satipc` RTSP/TCP
    backpressure, cached `SetThreshold` + exempt commands, persistent `tbw` + `u32` wrap/fold,
    tune `partial`/`SignalStatus` cleanup, `satipc` TCP reset/gate, non-blocking `open_srt`,
    `sync_ddci` retry gating, RTCP/section polling caps, `AdapterState::name`/web `satipc`/
    `-1` `st_overflow`, parked `netceiver` `del_pid` bounds).
  - Production `LOW` hardening (`satipc` BE RTCP SR & `pol=none`, `satip.rs` merge validation,
    fallible `satip-xml`/`ssdp` threads, `detach_stream_conns` & `Inbound::Closed`, DDCI
    `programs.del` & unlocked `channels` pruning, `ca.rs` `u128` handle mask, flag-checked
    `forget_stale_filters` & non-blocking `Dvbapi::flush` with immediate `close_requested()`
    check, CI+ RNG/`encode_len`/`MAX_PAIRS`, fallible `Csa`, `AdapterHandle::recv_event_timeout`
    & `keep_reading` gates, bounded single-PID PCR replay scan, `diag::stop` resets).
  - DDCI mandatory `PID 1`/`20` single-owner handover + `#1565` `PID 0`/`17`/`18` reservation (`DEV-297`),
    explicit `read_index_init` tracking (`U-06`/`DEV-298`), inherited C++ `28dfd78` fixes
    `U-01`–`U-05` & `U-07`–`U-09` (`DEV-299`–`DEV-300`), and pre-soak hardening `DEV-301`
    (verified by Opus pre-soak audit `PASS WITH MINOR NOTES` + follow-up fixes).
- **Prior session (2026-11-17):** merged:
  - DDCI synthetic `PID 18` EIT `start_time` encoded directly in EN 300 468 UTC 4-bit BCD
    (`DEV-293`), eliminating local-timezone forward shift and invalid raw-binary BCD nibbles.
  - Balanced `cam_stuck` + `cam_single_stuck` detection (`DEV-284`): host RF lock, continuity
    (`<= 50` CC errors/window), and mapped ECM (`> 0`) input-health gate failing closed; 60-minute
    anchor retention + single-tuner zap latch across `del_pmt`; 24h `known_good` (512-entry) and
    cold post-Tier-1 transponder corroboration; separate 3-minute `cam_single_stuck` notice.
  - Upstream `#1556` (`7e5e822`) safety/parity backports (`DEV-140`, `DEV-246`): RFC 8259
    `CBuf::escape_json`, empty-PIN 0-digit enquiry guard, and `TAG_TEXT_MORE` joining.
  - Review round-3 CA/scheduler fixes (`DEV-181`): DVBAPI `-Z` per-adapter idle-poll grace window,
    in-place `CLM_UPDATE` preservation for slow-CAM `PendingOffer` updates, and `add_ca` capped at
    `MAX_CA` (64).
  - Post-soak independent review fixes (`DEV-294`–`DEV-296`, `DEV-077`/`DEV-141`/`DEV-217`
    withdrawn): bounded `AdapterHandle::query` (50 ms) and cached status queries, non-blocking
    RTSP-TCP/HTTP stream writes (`MSG_DONTWAIT|MSG_NOSIGNAL`), `SRTO_SNDTIMEO` (1.1 s), 2 s
    bounded shutdown/`satipc` joins, cancelled stale timed-out tunes, complete SRT
    re-SETUP/swap/pool-return lifecycle & poisoned-mutex tolerance, non-blocking `satipc` RTSP
    connect & TX queue + lock-free `status()`, split per-device DDCI CI writers with unlocked
    `writev` & lock-free unmapped skip, DDCI PMT `0xB000`/`0xC1` header + `-1` mapping rejection +
    CRC-verified `process_cat` & bounds checks, deduplicated `EmmAssembler` and
    `collect_pmt_ca_descriptors`, SDT first-wins & 1500-byte PAT guard, `MasterRegistry`
    cross-thread DVB slave-LNB switch sharing (`setup_switch`/`standby`), `MAX_SOCKS` + 60 s idle
    close, lazy `Fifo`, bounded queues, idle `DescramblerStage::tick`, and 15 s `--satip-xml` / 5 s
    `dvbapi-connect` helper deadlines.
- **Sessions (2026-11-09/11):** merged and deployed:
  - #105 (`DEV-280`, `DEV-292`): 300 ms DVB frontend status polling (skipping the first tick
    after `tune`), `poll(2)` waits on active `LinuxDvbTuner` and `DdciReader` data planes and TCP
    accept loops, a reusable `DdciReader` scratch buffer, `DdciStage::process_buf` tail resize
    gated on active DDCI mappings, `CaRuntime::after_scheduler` gated on scheduler/DDCI sync
    versions, longer idle `CA_poll` waits when no slot has a CAM link, and `idle_pids` diag-log
    reporting on stream stop and once per minute while idle.
  - #106 (`DEV-292`): pace the first empty-read wait after partial tuner bursts via `IDLE_POLL`
    so multi-burst DVB deliveries do not wake 1000 times/s.
  - #107 (`DEV-284`): initial `cam_stuck` detect-and-alert on DDCI with `--cam-recovery`.
- **Session (2026-11-04):** merged:
  - #95 PLAN and README update; #96 `scripts/decerr.py` bitrate-weighted decrypt-error
    comparison tool.
  - #97–#99 the remaining 13 findings from the first port review against C++ (all 18 code-review
    findings from the first review closed; M9 exit remains gated on the 7-day soak and hardware
    matrix below): `DDCI_SID` excluded from `entry.order`, `order == 0` normalised to
    `u32::MAX`, upstream #1533 (`11fcf4a`) PMT completeness tie-break (#97); ES descriptor
    forwarding into DDCI CAPMTs, `WouldBlock`/`Interrupted` `POLLOUT` retry on EN50221 CA link
    writes, `SendOutcome::result` aligned with C++ `send_capmt`, descrambler `ServiceStats`
    guarded by PMT `generation` (#98); per-PID continuity counters and two-busiest-PID
    `ad_ccerr`, `st_overflow` and `st_buffered` wired into `WebSnapshot`, `ad_allsys` using
    `DeliverySystem::name()`, `TuneParams::src` widened to `i32`, `DEV-291` documenting the
    bounded 5 s `satipc` RTSP connect timeout, and full 16-byte CI+ CC key check (#99).
  - #100–#103 nine additional parity and robustness fixes from a second codebase review:
    `SendOutcome::WriteFailed` and `SendOutcome::NoSession` mapped to `TablesResult::Retry`
    like upstream `3d42bee` (#100); `--sdt-charset` wired into SDT parsing and `-C`/
    `--disable-cat` wired into `DdciHub::open_device` (#101); `DISCARD_THRESHOLD` enforced on
    incomplete RTSP/HTTP `Content-Length` bodies, non-blocking `POLLPRI` polled in
    `LinkMode::Enigma` for CAM removal, and `SIGHUP` ignored via `SIG_IGN` (#102);
    `SatipXml::servers` capped at `MAX_ADAPTERS`, `SessionManager::disable_stream` releasing
    per-stream UDP and SRT sockets, and periodic `--satip-xml` refreshes moved onto a
    background thread (#103).
- **Sessions (2026-11-02/03):** merged:
  - #87 PLAN status; #88 `--cam-recovery` re-sends the CAPMTs instead of resetting the CAM
    (DEV-284).
  - #89 `--cam-menu-snapshot` (DEV-289, diag-log): reads the CAM's status pages after a menu
    the CAM opens by itself; it first ran live on 2026-11-03 and showed the entitlement loss
    below.
  - #90 DDCI EMM pids belong to the tuner whose CAT listed them and leave with its last PMT
    (DEV-290). Before, a stale EMM mapping skipped every later CAT, and no EMM reached the CAM
    for 6.5 h. The same bug is in C++; upstream PR catalinii/minisatip#1555 is open.
  - #91 the main thread sends RTSP/HTTP replies with `MSG_DONTWAIT` and a per-connection
    buffer (the C++ socket FIFO). Before, a slow status-page client blocked it for 20 s and
    then 10 s, and RTSP SETUPs waited unanswered.
  - #92 `ci_decrypt` reports `packets`, so a window's scrambled share is `errors / packets`.
  - #93 the five high findings of a port review against the C++ baseline: a PID kept while a
    `FILTER_ADD_REMOVE` filter uses it; an independent PCR PID mapped into the DDCI; a PMT
    `generation`, so a reused PMT id drops the old CW slots and stale CAM notices; the C++
    1.1 s send timeout on stream sockets.
  - #94 `--cam-recovery` also re-joins, once per join, a service on a DDCI CAM whose own ES
    pids stay scrambled for max(N, 30 s) with no MMI message (DEV-284).
- **Sessions (2026-11-01/02):** merged:
  - #80 `--cam-recovery` (DEV-284): recovers a plain-CI CAM whose output stays scrambled after
    an MMI message (a reset then; a CAPMT re-send since #88); `--cam-recovery-no-zap-guard`
    lets a clean window before a zap arm it.
  - #82 `--ddci-capture` (DEV-280): the 60 s before and after a CAM MMI message, both DDCI
    directions, written to disk with a JSON sidecar.
  - #83 `--cam-menu` / `--cam-menu-unsolicited` (DEV-285, DEV-286) and #84 `--cam-ecm-trace`
    plus APDU headers in captures (DEV-287, DEV-288), all diag-log only; #85 brought #83 and
    #84 to main (they had merged into their stacked parent branches).
  - #86 a DDCI PMT read before the CA worker has initialised the CAM, or while it
    reconnects, is retried instead of dropped (C++ parity).
  - #81 PLAN soak status.
- **Sessions (2026-10-23/24):** merged and verified:
  - #43 real-capture harness scenarios and the `pmt_scan` wiring; #44 PLAN.
  - #45 `-k` pids=all emulation; #46 demux-device modes 1-3; #47 enigma2 detection,
    FBC and `DMX_SET_SOURCE`; #48 enigma2 CI routing; #50 local time before the
    logger starts and the adapter id in the `DMX_SET_SOURCE` log.
  - #49 plain CI forced until CI+ content control exists (#35).
  - #51 a status byte without data is no longer an "unhandled tpdu_tag".
  - #52 local-time syslog on musl builds.
  - Harness: 15 synthetic scenarios (C++ vs Rust, goldens) and 3 real-capture
    scenarios, all passing with `--runs 3`.
  - M1 determinism (2026-10-24): the C++ reference (upstream `28dfd78` with the
    replay patch) against itself, all 15 scenarios with `--runs 10` and `--golden`:
    15/15, no run-to-run or golden diffs. M1's exit criterion is met.
- **Earlier (2026-10-22):** hardware bring-up behind tvheadend on the main box:
  - #21 hermetic tests (`-N`); #22 `DTV_ENUM_DELSYS` byte layout; #23 LNB kHz units.
  - #24 DDCI multi-PMT (`-c N:**M`) PID filter; #26 DDCI CAM output may grow the batch;
    #27 blocking RTP socket with the C++ 1.1 s timeout.
  - #25 C++ logging port (`-l`, `-v`, `-F`, `-g`).
  - #28 and #30 port upstream #1518 and 3d42bee. Upstream baseline is `28dfd78`.
  - #29 status page: SDT names, CI adapter type, CA info.
  - EN 50221 `-c N:**M` multiple-PMT CAPMTs from the adapter's pid table.
  - Verified: FTA, DDCI descrambling of 3 channels with MTD, rejoin without
    partner glitches.
- **Real captures (2026-10-23):** an FTA mux (12015 H), a 19-service FTA mux (11425 V)
  and a scrambled service with ECM/EMM (12073 V), kept in `~/captures`
  outside git (README there); `ms-harness run --captures ~/captures
  harness/scenarios-real`.
- **Open exit criteria:**
  - M2: met (2026-12-02: 1.0 CPU-hour / `6 × 10 min` parallel ASAN `cargo-fuzz` run across all 6
    targets with CRC-valid seeds — `237.8 M` execs, 0 crashes).
  - M3: tvheadend via the replay tuner not tried (tvheadend works on real tuners).
  - M4: all 8 adapters exercised and zapping compared with C++.
  - M5: reworded to fake oscam (2026-10-22, no oscam on the box). `ca_e2e` plays a
    CSA-scrambled replay through RTSP with fake-oscam control words; the CI `dvbcsa`
    job runs it and the CSA tests with libdvbcsa. DVBAPI messages are checked by the
    ported `test_dvbapi` tests. The harness diffs the DVBAPI messages against a
    recording fake OSCam (scenarios 16-18: join/leave, zap, two services, #36).
  - M6: the harness diffs the EN50221 CAPMT sequences with a fake CAM on both direct CI
    (scenarios 19-21: join/leave, rejoin, `-c 0:**2` shared CAPMTs) and DDCI (scenarios 22-25:
    join/leave + TS round-trip, rejoin, `-c 1:**2` shared CAPMTs, and two-adapter colliding
    PID/ECM remapping, closing `#36`). The real-CAM join/leave/rejoin check passed. The runtime drives
    `ms_ca::CaDevice` directly, one PMT at a time; the unused `Reconciler` was removed (#37).
  - M7: the same scenarios diff every APDU with the fake CAM, from the CAM init on; they
    found the first CA keepalive firing before the init reply (fixed: a 1 s idle
    timer, as `sockets_timeout`, ca.cpp:3829). The real CAM works through the CI path.
  - M8: satipc against a real SAT>IP server. SAT>IP client adapters report `ad_type` 2
    (`ADAPTER_SATIP`, DEV-053), so the status page scales their SNR as C++ does.
  - M9: `test_utils.cpp` ported (9 of 12 tests, DEV-282); 7-day standard-mix soak passed
    2026-11-24 to 2026-12-01 on `main` (`2c7ccbd`, see "Soak"); C++ vs Rust binary-size,
    CPU/RSS, and `scripts/decerr.py` comparison documented in `docs/benchmarks-m9.md` (CPU
    further cut from 16.09% → 4.23% in `rs/dataplane-cpu-opt` → 2.57% in `rs/idle-wakeup-cpu-opt`
    vs 2.23% C++).
- **Binary features (rs/binary-features):** `dvbcsa-icam` exposes iCAM CSA (the CW
  path already matched C++); CI checks it without linking. Netceiver is parked
  (§3): the binary is built without it, so `-n` is unknown as in C++.
- **Next:**
  - Decide on upstream proposal vs separate project (M10 exit gate) and evaluate remaining
    post-parity backlog items (Prometheus metrics, typed config, JSON status API).
  - Second CI (adapter 9) once a CAM is in; test the enigma2 CI routing / `--enigma-ddci` once a
    CAM is in an enigma2 box.
- **Blockers:** no SAT>IP server (M8 exit).
- **CI+ (2026-10-24):** content control runs behind the `ci-plus` feature: a slot
  keeps CI+ when `{cert_dir}/root.pem` exists and `-C` was not given, and CI+ keys
  are forwarded to the PMT's adapter descrambler. Validated on 2026-10-24 with the
  CI+ CAM on the main box (DDCI, static musl build with `ci-plus-vendored`): full
  handshake, SAC keys every ~12 s, a scrambled service clear with no DEC-ERRORS
  (#35 closed). The default build still forces plain CI with a notice.
- **Logging (2026-10-24, Part A):** panic hook through ms-log for -f/-F/-g,
  `--log-max-size` rotation of the -F file (DEV-279), the banner prints the real
  build date/time and s2api `050C` (#38).
- **Logging (2026-10-25, Part B):** the `diag-log` feature (off by default, DEV-280):
  JSON events with fixed fields, an RFC 5424 TCP sink (`--log-remote`), a flight
  recorder (`--log-ring`, `GET /debug/log`) and a 60 s heartbeat. x86_64, 60 Mbit/s
  HTTP `pids=all` replay of the FTA and the scrambled capture (no key loaded): 4.25-4.45% of one core in the default build, at most +0.12
  points with the ring and the sink; RSS +1.4 MB with the sink; about 5 event lines
  per minute on an idle replay (heartbeat, session, tune, lock).
  - armv7 (enigma2 box, `-E -c 0:*2 -F` with `--log-max-size 5000000` and
    `--log-remote`), 12 h from 2026-10-25 09:08 +03: one process, no restart and no
    panic; 719 heartbeats, max gap 60 s (none over 180 s), `sink_dropped` and
    `sink_queue` 0, no "dropped N lines"; RSS about 6.5 MB in the first hour and
    9.4-9.7 MB in the last four (it rose with 1-2 streams and stayed flat when idle).
    No error, fail or timeout log lines, as with the previous `-g` build (6 lines in
    24 h in total, none matching); the only matches are 238 `cc_errors` events.
    Events: about 890 `cam_state` per hour (10718 in 12 h), from the 15 s command
    watchdog resetting the two empty CI slots as in C++ (ca.cpp:3679-3693), plus 60
    heartbeats and the stream events. The -F file reached 2.2 MB, so it did not
    rotate.
- **Soak (M9), 2026-11-24 00:45:56 +03 to 2026-12-01 22:08:01 +03 — PASSED (`main` `2c7ccbd`, 7.89 wall days / 189.47 h; supersedes the interrupted `2026-11-17` `main108` soak):**
  Both boxes ran static musl `--features diag-log` release binaries built from `main` `2c7ccbd`
  (Batch 1 + Batch 2 pre-soak fixes, `DEV-297`–`DEV-301`), with remote log sink connected to
  the central logging host:
  - Main box (`x86_64`, `2,086,264` bytes vs C++ `7.2 MB`, sha256 `9bcdbbbc`, compile time
    `Nov 24 2026 00:39:51 +03`, `/usr/local/bin/minisatip-rs.2c7ccbd`, plain CI with `--ddci-capture`,
    `--cam-recovery 10`, `--cam-recovery-no-zap-guard`, `--cam-ecm-trace`, `--cam-menu`,
    `--cam-menu-snapshot`), started `00:42:29 +03` (CA 8 `Irdeto Access` ready `00:42:39 +03`;
    rollback `/usr/local/bin/minisatip-rs.main108`).
  - Enigma2 box (`armv7`, `1,768,556` bytes vs C++ `11.7 MB`, sha256 `28d21b99`, compile time
    `Nov 23 2026 21:40:47 +01`, `/usr/bin/minisatip-rs`), started `00:44:45 +03` (`22:44:45 +01`;
    rollback `/usr/bin/minisatip-rs.pre-2c7ccbd`).
  - `loadgen.service` (`seed 20261025`) started `00:45:56 +03`. All three hosts suffered a ~5-minute
    power outage on `2026-11-25 06:31:16 -> 06:36:04 +03` (29h 49m pre-outage + 6d 15h 32m unbroken
    post-outage uptime at audit time; counted complete by the user).
  - **Stability & leaks:** 0 panics, 0 software restarts, 0 `critical` logs, 0 `sink_dropped` /
    `dropped N lines`, 0 heartbeat gaps > 125 s outside the power outage (`11,361` main-box / `11,363`
    enigma2 heartbeats), 0 `minisatip-rs` error/warn/timeout/overflow log lines on either box,
    0/72,386 non-empty `idle_pids (idle)` checks (zero leaked PIDs or demux FDs), 0
    `ddci_fifo_overflow`, 0 `send_drops`.
  - **Resources:** enigma2 box flat `11.4 MB` RSS (`VmHWM 11.7 MB`, `10–13` threads, `5.65%` of 1 ARM
    core); main box bounded within `--ddci-capture` ring limits (`p50 219 MB`, `VmHWM 549 MB`, idle
    `132.8 MB` on day 8, `19–22` threads, `8.77%` of 1 vCPU with verbose `-l general,pmt,ca,ddci`
    and capture active; tuner temp 29–55 °C, p50 52 °C).
  - **CA / DDCI / EMM:** 0 `#63` CAM lock episodes, 0 `cam_recovery` / `cam_single_stuck` /
    `cam_stuck` / CAM `reset` / CAPMT `retry` events (`546` CAPMTs: `273` join, `247` leave, `26`
    skipped). `DEV-297` mandatory `PID 1`/`20` single-owner handover fired 23+ times cleanly with
    `0 / 64,952` zero-EMM 10 s windows (`25.4M` ECM / `268.4M` EMM packets). All 6 mid-soak
    unsolicited `cam_menu` triggers (`5` `--ddci-capture` dumps, 0 drops) were broadcaster
    Bmail/OSD promo notices with `--cam-menu-snapshot` confirming card inserted and
    `Key Status: OK`. Steady-state `ci_decrypt` (`> 25 s` after CAPMT change): `0.104%` (`104,493 /
    100.53M` packets across `1,357` windows).
  - **Loadgen end-to-end:** `1,018/1,018` scenarios (`362` zap, `282` rejoin, `191` spread, `183`
    parallel) and `728` completed streams (`435.9` stream-hours, `207.1 GiB`): Enigma2 FTA `323/323`
    (0 fails, `ttfp_ms` p50 `254`), Main FTA `193/193` (0 fails, `ttfp_ms` p50 `225`; Nov 29/30 CC
    bursts traced to satellite RF fades with frontend `ber` `1 -> 2601`), Main Scrambled `210/212`
    (`clear_ms` p50 `1,160 ms`, p95 `1,726 ms`, `ttfp_ms` p50 `359 ms`). The 2 failures on one
    scrambled service were a post-boot tvheadend EPG preemption 11 s after power recovery
    (`fail:stream_ended`, already cleared at `2,639 ms`) and one `20 s` `fail:not_clear`
    (`2026-11-27 19:56`) where audio+PSI returned clear (`416 kbps`, `ci_decrypt` `205 -> 17 -> 0`)
    without video (broadcaster hiatus or one-off CAM PID-filter miss; another scrambled service
    cleared in 1 s on the same slot 32 s later, and the same service succeeded on `25/27` other runs).
- **Soak (M9), 2026-11-11 02:20:36 +03 to 2026-11-17 (superseded by consolidated 2026-11-17 release):**
  The main box ran `main` `3c5ad09` (#105–#107; x86_64 musl with `diag-log`, sha256 `42397d49`)
  from 2026-11-11 01:39:15 +03 (patched on 2026-11-14 with `DEV-293` UTC BCD EIT `start_time`), and
  the enigma2 box ran `main` `4887d58` (#105–#106; armv7 musl with `diag-log`, sha256 `59b1d353`),
  with 0 panics across 6.5 days before restarting on the consolidated 2026-11-17 release (`DEV-284`,
  `DEV-293`–`DEV-296`, `#1556`).
- **Soak (M9), 2026-11-04 11:42:00 +03 to 2026-11-07/10 (superseded by #105–#107):**
  Both boxes ran `main` `da3d104` (#88–#103 included): the enigma2 box (armv7 musl with
  `diag-log`, sha `ae46c836`, compile time Nov 4 2026 08:16:32 UTC) from 11:41:48 +03
  (09:41:48 +01), and the main box (x86_64 musl with `diag-log`, sha `f0e38bfc`, plain CI with
  `--ddci-capture`, `--cam-recovery 10`, `--cam-recovery-no-zap-guard`, `--cam-ecm-trace`,
  `--cam-menu` and `--cam-menu-snapshot`) from 11:41:54 +03 under the standard M9 soak mix from
  11:42:00 +03. It passed a 71.8 h check with 0 panics and 0 restarts before a CAM entitlement/lock
  episode on 2026-11-07 and the #105–#107 CPU/wake-pacing and `cam_stuck` alert deploys ended it.
- **Soak (M9), status 2026-11-03 23:40 +03: a #63 soak, not the standard one.** The load
  generator restarted on 2026-11-03 09:51:38 +03 under the same scrambled-only zapping load,
  with quiet hours off, so it does not count for the 7-day criterion. Deploys restarted
  minisatip-rs at 11:11:00 (#90), 15:35:52 (#91), 16:32:43 (#92), 17:31:39 (#93) and 22:51:43
  (#94); the current run started at 22:51:43. Episodes:
  - 2026-11-03 04:02 (previous soak): every service was refused with the CAM's pay-per-view
    notice and the CAM listed no products on the card. The EMM stream to the CAM had stopped
    at 03:11, when the last service left the DDCI, because a stale EMM mapping skipped every
    later CAT (fixed by #90). A minisatip-rs restart at 09:49 re-initialised the CAM, and the
    products were back.
  - 12:44: a slow status-page client stalled the main thread for 20 s and then 10 s, and
    tvheadend's RTSP requests waited (fixed by #91).
  - 16:32: after the restart a service that reconnected before the CAM was ready got its
    normal CAPMT, but the CAM never descrambled it, with no MMI message, while another
    service was clear. A re-join of that service fixed it; #94 now does that by itself.

  No stuck episode of the #63 kind (a CAM error message mid-stream) has come since 11-02.
- **Soak (M9), status 2026-11-02 16:10 +03: a #63 soak, not the standard one.** The load
  generator started on 2026-11-02 10:05:28 +03 (a soak start) with a scrambled-only zapping
  load, not the standard mix, so it does not count for the 7-day criterion. The minisatip-rs
  restarts at 13:47:01, 15:30:46 and 16:07:44 broke it up; the current minisatip-rs run
  started at 16:07:44. Since 2026-11-01 13:55 +03 the main box ran:
  - C++ minisatip (CI+ mode) under the one-service load until 14:13:31, then the dddvb 0.9.42
    driver instead of the in-kernel one (14:12-14:15);
  - four ramp tests (one to four scrambled services, 3 min steps, no zapping): C++ and
    minisatip-rs, each in CI+ and plain CI, 14:31-15:27, all with no scrambled output;
  - minisatip-rs plain CI with `--ddci-capture` from 15:32:07, a zapping test until 15:58: one
    start-up CAM message at the first join, no stuck service;
  - C++ minisatip in plain CI from 15:58:39, no load;
  - minisatip-rs plain CI with `--ddci-capture` from 22:20:02, scripted idle-join, zap,
    rejoin and long-hold tests 22:35-06:52: one CAM error message on the first join after
    16 min idle (output clear within 5 s of the join), no stuck service;
  - 2026-11-02 10:05:13 a local merge with #80 (`--cam-recovery 60`) under a scrambled-only
    zapping load from 10:05:28. At 12:56:14 the CAM error message came on a service that had
    descrambled for 70 s (input clean in the capture, output scrambled from 3 s before the
    message), and every later join stayed scrambled. `--cam-recovery` did not fire: the
    stuck service was zapped away 3 s after the message, which dropped the anchor; later
    joins never had a clean window (zap guard), and the clients dropped each after 20 s,
    before the 60 s timeout. Restarted at 13:47:01 with `--cam-recovery 10
    --cam-recovery-no-zap-guard`;
  - 15:30:46 a local merge of #80 and #82-#84 with `--cam-ecm-trace --cam-menu`. A client
    that re-tuned within 1.5 s of the start got its PMT dropped and stayed scrambled (fixed
    by #86);
  - since 16:07:44 main `a90c11f` (#80, #82-#86) with the same options, under the same
    scrambled-only load.

  The ECM trace (from 15:31) shows the ECM parity changing at second x1 of every 10 s; the
  CAM error messages that left a service stuck came at second x4-x5, 3-4 s after a change.

  A fresh soak needs a minisatip-rs start under the standard load.
- **Soak (M9), status 2026-11-01 13:55 +03: no valid soak was running.** The main box ran:
  - minisatip-rs from 2026-10-31 19:08:47 (sha `6d59188c`) under the standard load; the
    service was restarted by hand at 21:54:32 after the CAM error (#63), which ended that
    run after 2 h 46 min;
  - the same build from 21:54:33 to 23:43:17, with no load after 21:55:05;
  - minisatip-rs 0.1.1 (sha `03fdd820`, plain CI) from 23:43:17, for 2.5 min, with the
    standard load from 23:43:33;
  - C++ minisatip (CI+ mode) from 23:45:50 to 2026-11-01 00:18:44, a CAM error comparison
    (#63) under a scrambled-only load from 23:47, with pinned channels from 23:48, until
    00:18:42;
  - minisatip-rs 0.1.1 from 00:18:44 to 13:41:40, with no load until 13:05:35, then a
    one-adapter, one-scrambled-service load test;
  - C++ minisatip (CI+ mode) since 13:41:44 under the same load (paused
    13:41:39-13:42:13), a CAM error comparison.

  A fresh soak needs a minisatip-rs start under the standard load. Earlier runs follow.
- **Soak (M9), restarted 2026-10-31 19:08:47 +03 on the main box in plain CI:** main
  `0bdd784`, static x86_64 musl with feature `diag-log` (sha `6d59188c`, banner
  compile time Oct 31 2026 16:08:13 UTC; both slots log "using plain CI"), the same
  unit and command line, and the load generator from 19:09:22 +03, reduced as for the
  16:04 run (at most 2 busy main-box tuners, no exhaustion run). The user never saw
  the CAM error message (#63) with C++ minisatip (the measured C++ window had almost
  no CAPMT traffic). `752c02b` lacked the 1 s idle CA keepalive (#70, landed via #72),
  the clearest CI-link difference to C++; this build has it, so the run also checks
  whether that was the trigger. Earlier runs: the run started 2026-10-31 16:04:56 +03
  ended after 2 h 8 min. At 18:11:23 the CAM showed its error message while channels
  were being zapped, and stopped descrambling (about 70 s until the restart; #63, this
  time in plain CI). The minisatip-rs service was restarted by hand at 18:12:35; until
  then minisatip-rs kept running, the CI link stayed up and CAPMTs were still sent.
  Whether the CAM would have recovered by itself is not known. The run started
  2026-10-25 14:30:15 +03 was stopped at about 16:36 +03, when the main box's tuner
  card overheated (I2C errors, tuners stuck), and the 16:49 driver reload restarted
  minisatip-rs. The planned Friday 2026-10-30 start was skipped (the box was rebooted
  and ran C++ minisatip on purpose). The 16:04 run used the 2026-10-25 build and
  command line (binary sha `51ebd46d`, banner compile time Oct 25 09:18:47; the remote
  sink connected and both slots log "using plain CI"), and the load generator started
  with it, cut to at most 2 busy main-box tuners (all clients) and no exhaustion run.
  That build: git `752c02b` (code as `86464d4`), static x86_64 musl with feature
  `diag-log` (no `ci-plus`, so the slot forces plain CI). The 2026-10-25 13:53 start
  with `ci-plus-vendored` was ended after 37 min, when plain CI was chosen for the
  soak: in CI+ mode a CAM MMI error message left the CAM blocked until a restart,
  while plain CI had recovered by itself until then (#63). Command line
  `/usr/local/bin/minisatip-rs -f -c 8:**2 -d *:*1-0 -R /usr/src/minisatip/html -l pmt,ca,ddci
  --log-remote tcp://<logging host>:6514`. The soak started 2026-10-24 02:37 was ended
  for the 13:53 start; it had in fact already been restarted by the later deploys
  (#54, the CI+ test build, two restarts to clear a CAM error message).
  - Load (full load of the 2026-10-25 run; the 2026-10-31 runs were reduced as above):
    a load generator on the logging host opens streams through tvheadend's HTTP API:
    2-3 long steady streams (FTA and scrambled), channel zapping every 30-120 s
    (scrambled changes at least 30 s apart), leave-and-return on a scrambled service,
    up to 3 parallel scrambled services (the CAM's limit), FTA streams spread over
    both boxes, an exhaustion run at most every 6 h (100 s with more streams than
    tuners), and quiet hours 00:00-07:00 with one steady stream and one idle hour.
    While another client is subscribed or a recording starts within 10 min, it runs
    steady streams only (at most 3 loadgen streams on the main box; enigma2 streams do
    not count). Every stream is checked with TSDuck (CC errors, bitrate, time to first
    packet and to clear picture).
  - tvheadend adapter priorities (higher first): main #1 6, enigma2 #1 5, main #2 4,
    enigma2 #2 3, main #3-#8 2.
  - Evidence: heartbeats, events and panics in Loki, a soak dashboard and a daily
    report script (private homelab notes). Known: CC errors right after a scrambled
    service starts come from the CAM.
- **Tracked issues:** #36 resolved (DVBAPI scenarios 16-18, direct EN50221 CAPMT scenarios 19-21, DDCI CAPMT + TS round-trip + two-adapter remapping scenarios 22-25); #37 resolved (the unused reconciler was removed, the event-driven CA path is the runtime);
  CAM blocked after a CAM MMI error message until restart (#63), in CI+ and in plain CI,
  with C++ as well as minisatip-rs; `--cam-recovery` (#80, a CAPMT re-send since #88, plus
  the per-service re-join of #94) is the plain-CI recovery under test. Upstream: the DDCI
  EMM fix catalinii/minisatip#1555 merged (`3b40870` / `v2.0.188`); #1565, #1558, and #1527 are
  ported in minisatip-rs.
