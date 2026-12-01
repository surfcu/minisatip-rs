# minisatip-rs

A Rust rewrite of [minisatip](https://github.com/catalinii/minisatip), aiming to be
a drop-in replacement: the same RTSP/HTTP streaming, SAT>IP behaviour, CLI flags,
web UI and hardware support, with CA, adapter allocation and PSI processing each
owned by one component.

The architecture, milestones and conventions are in [PLAN.md](PLAN.md).

## Status

**Pre-release, M9 (parity hardening).** All modules of the C++ reference are
ported. The binary runs as a daily-driver tvheadend SAT>IP backend on real
hardware and passed its 7-day standard-mix soak test (`main` `2c7ccbd`,
2026-11-24 to 2026-12-01, both `x86_64` and `armv7` Enigma2 boxes); M9 exit
remains gated on the C++ vs Rust decrypt-error/resource comparison.

- Upstream baseline: `catalinii/minisatip` `28dfd78`.
- The C++ test suites are ported; `test_utils.cpp` 9 of its 12 tests (DEV-282).
- The differential harness matches the C++ binary on 25 scenarios: RTSP/HTTP/RTP,
  DVBAPI against a fake OSCam, and direct + DDCI EN50221 CAPMTs through a fake CAM.
- Intentional differences from C++ are listed in [docs/deviations.md](docs/deviations.md).

### Hardware validation

| Feature | State |
|---|---|
| Linux DVB (8 DVB-S2 tuners) | verified: FTA through tvheadend |
| DDCI (DuoFlex CI, a CI+ CAM in plain-CI mode, `-c 8:**2`) | verified: 3 channels descrambled without glitches, including rejoin |
| DVBAPI / oscam | fake oscam only |
| Multi-CAM | fake CAM only |
| SAT>IP client, netceiver, unicable/JESS, hardware descrambler | unit tests only |
| Enigma2 (armv7, demux mode 3, `-k`) | verified: FTA and pids=all; CI routing untested (no CAM in that box) |

Details are in [docs/hardware-matrix.md](docs/hardware-matrix.md).

### Known limitations

- CI+ content control (DEV-151) is experimental and only built with the `ci-plus`
  cargo feature; it was validated once on a real CI+ CAM (2026-10-24, see PLAN.md), but
  needs more testers. A default build has no
  CI+ support and forces plain CI on every slot, so CI+ CAMs work in CI-compatible
  mode and CI+-protected channels will not descramble.
- In `ci-plus` builds, `--ci-plus-recovery seconds` (off by default) resets a CAM
  that stops delivering CI+ keys after an MMI message (DEV-281).
- `--cam-recovery seconds` (off by default, every build; DEV-284) re-sends the CAPMTs
  of a CI adapter whose output stays mostly scrambled for that long after an MMI
  message, at most once per 10 minutes. A CAPMT change (a zap) needs a clean window
  before the MMI message to arm it, unless `--cam-recovery-no-zap-guard` is given;
  with the guard, a CAM error right after a zap, before the new service has
  descrambled, gets no automatic recovery until a clean window that starts after the
  zap is seen.
- On a DDCI CAM, `--cam-recovery` also judges each service by its own ES pids: a
  service that stays at least 90% scrambled for 30 s, or for the longer timeout, gets
  one leave-and-rejoin of its own CAPMT per join, with no MMI message needed and
  outside the 10-minute gap. The join lag (2 s) runs from the first service window
  after the CAPMT join. A window counts as stuck only with at least 1000 scrambled ES
  packets, so very low-rate services (for example a 64 kbit/s audio-only service) do
  not trigger it, and a SID on more than one PMT of the CAM is excluded.
- With `--cam-recovery`, `--cam-recovery-reset` (off by default, every build; DEV-303)
  escalates confirmed input-healthy `cam_stuck` / `cam_single_stuck` episodes to a
  single-slot `CA_RESET` (releasing and re-offering only that slot's PMTs without
  disturbing FTA or other CI slots), rate-limited with persistent per-slot exponential
  backoff (`30m → 1h → 2h → 4h` cap) that decays only after `2×cooldown` sustained
  post-ready clean descrambling.
- The runtime drives `ms_ca::CaDevice` directly, one PMT at a time as the scheduler offers
  and removes it (the C++ event-driven path). Optional M10 CA policies (all off / C++-default
  by default, every build; DEV-305) sit on that `CaSink` hook and DDCI allocator:
  `--ca-lazy-leave seconds` defers `del_pmt` with in-place rescue and slot-pressure eviction,
  `--ca-rejoin-debounce ms` delays fresh rejoins after a real leave, and
  `--ca-balance slots|bw|pack` switches multi-CAM DDCI selection from fewest channels (`slots`)
  to lowest live CI input bitrate (`bw`) or same-adapter CAT/EMM packing (`pack`).
- Netceiver is parked (PLAN §3): the `ms-tuner` backend exists but the binary does
  not use it, and `-n` is an unknown option, as in a C++ build without NETCVCLIENT.

## Layout

Cargo workspace (Rust 2024) with these members:

| Crate | Role |
|---|---|
| `ms-ts` | TS packet/section handling, CRC, PID router |
| `ms-psi` | PAT/PMT/CAT/SDT parsing and generated charset tables |
| `ms-tuner` | `Tuner` trait and backends: Linux DVB, SAT>IP client, netceiver, file replay |
| `ms-sched` | adapter allocation, PMT/PID state, DiSEqC/unicable constraints |
| `ms-ca` | CAPMT building, CA device slots and the driver-facing interface |
| `ms-ca-drivers` | EN50221, DDCI, DVBAPI, CSA/AES and hardware descramblers |
| `ms-net` | RTSP, HTTP, RTP, SSDP, the adapter data plane and the web/status pages |
| `ms-srt` | SRT bindings |
| `ms-log` | logging compatible with the C++ `-l`/`-v` modules |
| `ms-config` | CLI compatibility and options |
| `ms-harness` | differential test runner |
| `ms-fakecam` | EN50221/DDCI CAM simulator |
| `minisatip` | binary: wiring, CA runtime, signals |

Fuzz targets for the PSI parsers and the section assembler are in `fuzz/`.

## Build and test

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

Release build and version check:

```sh
cargo build --release -p minisatip
./target/release/minisatip --version
```

Cargo features of the `minisatip` crate:

| Feature | Default | Effect |
|---|---|---|
| `linux-dvb` | yes | Linux DVB tuner backend and `/dev/dvb` enumeration |
| `dvbcsa` | no | software DVB-CSA descrambling; links `libdvbcsa` |
| `dvbcsa-icam` | no | iCAM CSA (implies `dvbcsa`); needs a `libdvbcsa` with `dvbcsa_bs_key_set_ecm` |
| `srt` | no | SRT output; links `libsrt` |
| `ci-plus` | no | CI+ content control (DEV-151); needs OpenSSL (`libssl-dev`) |
| `ci-plus-vendored` | no | `ci-plus` with a statically built OpenSSL (musl builds) |
| `diag-log` | no | JSON diagnostic events, a remote syslog sink, a flight recorder, and the CAM diagnostics `--ddci-capture`, `--cam-menu`, `--cam-menu-unsolicited`, `--cam-ecm-trace` and `--cam-menu-snapshot` (DEV-280, DEV-285 to DEV-289; see [docs/logging-setup.md](docs/logging-setup.md)) |

```sh
cargo build --release -p minisatip --features dvbcsa,srt
```

The release binary is about 1.5 MB stripped (x86_64).

Cross builds use [`cross`](https://github.com/cross-rs/cross); see
`.github/workflows/ci.yml` for the musl target matrix (x86_64, armv7, aarch64 and
mipsel). `scripts/check-cross.sh` type-checks the same targets locally. The C++
reference build is also produced there (`scripts/build-cpp-reference.sh`).

The differential harness runs both binaries over the YAML scenarios in
`harness/scenarios/` and diffs normalised RTSP/HTTP/RTP output. See
[docs/harness.md](docs/harness.md) for the scenario format, normalisation rules
and commands; `cargo run -p ms-harness -- run --fast --runs 10` is the CI subset.

## Running the binary

The binary starts an RTSP listener (`-y`, default 554), an HTTP listener (`-x`,
default 8080) and, unless `--disable-ssdp` is given, the SSDP discovery socket.
Each scheduler adapter has one data-plane thread. `SIGINT`/`SIGTERM` send the
SSDP byebye set and close the listeners.

The default build includes the DVB hardware backend (`linux-dvb` feature). On
Linux it enumerates `/dev/dvb` frontends at startup; every frontend becomes a
scheduler adapter whose data-plane thread opens the frontend and DVR device and
tunes it. A frontend that cannot be opened is listed but disabled, like the C++
startup path, and `-N`/`--disable-dvb` skips detection entirely.

To exercise the data path without hardware, point the hidden `MINISATIP_REPLAY`
variable at a TS capture:

```sh
MINISATIP_REPLAY=/path/to/capture.ts \
  ./target/release/minisatip -V 127.0.0.1 -P 5500 -x 8080 -y 554 -e 0
```

The variable is a PLAN §3 harness aid, not a user-facing option: when it is set,
every adapter listed by `-e` (one adapter by default) is backed by
`FileReplayTuner`, looping over the file, and DVB enumeration is skipped. See
`docs/deviations.md` (DEV-056).

The end-to-end test starts the binary on OS-assigned ports with a generated
capture and covers OPTIONS, DESCRIBE, SETUP, PLAY (RTP/UDP), TEARDOWN and the
`/desc.xml` and `/state.json` endpoints:

```sh
cargo test -p minisatip --test smoke
```

## Logging

Log output follows the C++ reference and is implemented by `ms-log`:

```sh
minisatip -f -l http,pmt -v stream
```

- `-l module1,module2` raises the listed modules to the normal log level.
  The module names are `general`, `http`, `socketworks`, `stream`, `adapter`,
  `satipc`, `pmt`, `tables`, `dvbapi`, `lock`, `netceiver`, `ca`, `socket`,
  `utils`, `dmx`, `ssdp`, `dvb`, `ddci`; `-l all` enables every module.
  Listing an unknown name logs `module <name> not recognised`.
- `-v module1,module2` raises the listed modules to the debug level and implies
  `-l` for them (debug output is a superset). Both options accumulate, and
  `-v all` enables every debug module.
- With neither option the mask is empty and only the always-on `LOG0` lines
  print, exactly as in C++.
- `-f` keeps the process in the foreground and writes to stdout. Without `-f`
  the binary daemonises and stdout/stderr are redirected to `-F file`
  (default `/tmp/minisatip.log`), appending when the file already exists.
- `-g` writes through syslog (ident `minisatip`, `LOG_NOTICE`) instead of
  stdout; `-gg` also mirrors the lines to stderr (`LOG_PERROR`).

A foreground line looks like

```text
[22/10 14:07:09.042 main]: Running mode: foreground
```

The bracketed fields are the local timestamp with milliseconds and the thread
name. The main thread is `main`, each adapter data-plane thread is `AD<n>`, the
CI poller is `CA_poll`, and the listener threads use their own names.

## License

Licensed under the GNU General Public License, version 2 or later
(`GPL-2.0-or-later`), matching upstream `catalinii/minisatip`. See
[LICENSE](LICENSE) for the full text.
