# minisatip-rs

A Rust rewrite of [minisatip](https://github.com/catalinii/minisatip), aiming to be
a drop-in replacement: the same RTSP/HTTP streaming, SAT>IP behaviour, CLI flags,
web UI and hardware support, with CA, adapter allocation and PSI processing each
owned by one component.

The architecture, milestones and conventions are in [PLAN.md](PLAN.md).

## Status

**Pre-release, M9 complete on user hardware / M10 improvements in progress.** All
modules of the C++ reference are ported. The binary runs as a daily-driver
tvheadend SAT>IP backend on real hardware (`x86_64` 8-tuner/DuoFlex CI main box
and `armv7` Enigma2 box), passed its 7-day standard-mix soak test (`2c7ccbd`,
2026-11-24 to 2026-12-01), and matched the C++ reference in steady-state
decrypt-error and resource benchmarks ([docs/benchmarks-m9.md](docs/benchmarks-m9.md):
`0.000` steady-state decrypt-error share, `0` scrambled packets after clear, `0`
CC errors, `2.57%` vs `2.23%` CPU on 2× HD DDCI, and `18.5 MiB` peak live parity
RSS vs `20.4 MiB` C++ / `2.78 MiB` idle on Enigma2).

- Upstream baseline: `catalinii/minisatip` `28dfd78` (with selected upstream fixes
  ported: `#1555` EMM ownership, `#1556` JSON/PIN/MMI safety, `#1558` late-CW
  diagnostics, `#1565` DDCI PSI reservation, and opt-in `#1527` `--enigma-ddci`).
- The C++ test suites are ported; `test_utils.cpp` 9 of its 12 tests (DEV-282).
- The differential harness matches the C++ binary on 25 scenarios: RTSP/HTTP/RTP,
  DVBAPI against a fake OSCam, and direct + DDCI EN50221 CAPMTs through a fake CAM.
- Intentional differences from C++ are listed in [docs/deviations.md](docs/deviations.md).

### Hardware validation

| Feature | State |
|---|---|
| Linux DVB (8 DVB-S2 tuners) | verified: 7-day soak + FTA/scrambled through tvheadend |
| DDCI (DuoFlex CI, a CI+ CAM in plain-CI mode, `-c 8:**2`) | verified: 7-day soak, 3 channels without glitches/rejoin, `DEV-304` idle-edge CI writer, and C++ vs Rust `decerr.py` benchmark (0 steady-state decrypt errors, 0 CC errors) |
| DVBAPI / oscam | fake oscam only |
| Multi-CAM | fake CAM only |
| SAT>IP client, netceiver, unicable/JESS, hardware descrambler | unit tests only |
| Enigma2 (armv7, demux mode 3, `-k`) | verified: 7-day soak (`2c7ccbd`) + `c82b9e9` (`2.78 MiB` idle RSS, `28.4 VCS/s`), FTA and `pids=all`; live CI routing and opt-in `--enigma-ddci` (`#1527`) untested (no CAM in that box) |

Details are in [docs/hardware-matrix.md](docs/hardware-matrix.md) and
[docs/benchmarks-m9.md](docs/benchmarks-m9.md).

### Opt-in extensions (off / C++-default by default)

All M10 extensions below are disabled by default so the binary preserves C++
`28dfd78` behaviour unless explicitly enabled (details in
[docs/deviations.md](docs/deviations.md)):

- **CAM recovery (`DEV-284`, `DEV-303`):**
  - `--cam-recovery seconds` (every build) re-sends CAPMTs of a CI adapter whose
    output stays mostly scrambled for that long after an MMI message (at most once
    per 10 minutes; requires a post-zap clean window unless
    `--cam-recovery-no-zap-guard` is set). On a DDCI CAM it also monitors each
    service's ES pids and performs one silent leave-and-rejoin per join when a
    service stays ≥90% scrambled for `max(seconds, 30 s)` (≥1000 scrambled ES
    packets/window, excluding duplicate SIDs).
  - `--cam-recovery-reset` (requires `--cam-recovery`) escalates confirmed
    input-healthy `cam_stuck` / `cam_single_stuck` episodes to a single-slot
    `CA_RESET` without disturbing FTA or other CI slots, with persistent per-slot
    exponential backoff (`30m → 1h → 2h → 4h` cap) that decays after `2×cooldown`
    sustained clean descrambling.
  - `--ci-plus-recovery seconds` (`ci-plus` builds only, `DEV-281`) resets a CAM
    that stops delivering CI+ keys after an MMI message.
- **CA scheduling & multi-CAM policies (`DEV-305`):**
  - `--ca-lazy-leave seconds` defers `del_pmt` on the `CaSink` hook with
    same-generation in-place rescue and slot-pressure eviction.
  - `--ca-rejoin-debounce ms` delays fresh rejoins after a real leave.
  - `--ca-balance slots|bw|pack` switches multi-CAM DDCI allocation from fewest
    channels (`slots`) to lowest smoothed CI input bitrate (`bw`) or same-adapter
    CAT/EMM packing (`pack`).
- **Runtime CI+ control (`DEV-307`):**
  - `--ci-plus auto|off|<slots>` (every build, default `auto` = C++ behaviour when
    `root.pem` exists): `off`/`none` forces plain CI on every slot; `<slots>`
    (e.g. `8`, `8,9`, `8-9`) allowlists CI+ only on those adapters. C++ `-C` / `--ci`
    keeps highest precedence and always forces plain CI on its listed slots.
  - `--ci-plus-certs <dir>` (every build, default `/etc/ssl/certs`) overrides the
    directory used for `{root,customer,device}.pem` (`DEV-277`).
- **Enigma2 4K DVR loopback MTD (`DEV-306`, upstream `#1527`):**
  - `--enigma-ddci` (active only with `-E` / Enigma2 detection) pairs frontend-less
    `adapter0/demuxN` + `dvrN` devices with `/dev/ci{0,1}` over a ~2 MB 188-aligned
    loopback push ring, `tsmux` PVR routing, `ciN_tsclk=high`, and `video0`
    playpump unpause for multi-transponder CI on 4K Broadcom Enigma2 receivers.
- **Configuration file & observability endpoints (`DEV-309`–`DEV-311`):**
  - `--config <file>` (repeatable) loads long-option `key = value` settings from a
    config file (supports `#`/`;` comments, optional `[section]` headers, single/double
    quotes, and boolean flags); explicit CLI flags always override config file values.
  - `GET /mmi.json` (optional `?ca=<id>`) exposes structured JSON CAM slot and MMI
    menu/list/enquiry state (`kind`, `open`, `title`, `subtitle`, `bottom`, `choices`,
    `text_hash`, `action`, `seq`, `updated_ms`; PIN digits are never exposed).
  - `GET /metrics` exposes zero-dependency Prometheus `0.0.4` text metrics for build
    info, uptime, bandwidth, adapters (signal/dB/BER/PIDs/CC/decrypt errors),
    streams, CA slots, and active DVBAPI keys.

### Known limitations

- CI+ content control (`DEV-151`) is experimental and only built with the `ci-plus`
  cargo feature; it was validated once on a real CI+ CAM (2026-10-24, see `PLAN.md`),
  but needs more testers. A default build has no CI+ support and forces plain CI on
  every slot, so CI+ CAMs work in CI-compatible mode and CI+-protected channels
  will not descramble.
- Netceiver is parked (`PLAN.md` §3): the `ms-tuner` backend exists but the binary
  does not use it, and `-n` is an unknown option, as in a C++ build without
  `NETCVCLIENT`.
- Multi-CAM, DVBAPI/OSCam, SAT>IP client, Unicable/JESS, hardware descrambler,
  and Enigma2 CI / `--enigma-ddci` have not yet been validated on real hardware
  (see [docs/hardware-matrix.md](docs/hardware-matrix.md)).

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
| `ms-config` | CLI compatibility, `--config` file loader and options |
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

Stripped static `musl` release binaries are ~`2.1–2.3 MiB` on `x86_64` and
~`1.9–2.0 MiB` on `armv7`/`aarch64` (under the 3 MiB embedded ceiling even with
`diag-log` and hot-crate `opt-level = 2`; see
[docs/benchmarks-m9.md](docs/benchmarks-m9.md)).

Cross builds use [`cross`](https://github.com/cross-rs/cross); see
`.github/workflows/ci.yml` for the musl target matrix (x86_64, armv7, aarch64 and
mipsel). `scripts/check-cross.sh` type-checks the same targets locally. The C++
reference build is also produced there (`scripts/build-cpp-reference.sh`).

### Release packaging

Pushing a version tag matching `[workspace.package].version` in `Cargo.toml`
(e.g. `v0.1.1`, or a prerelease tag such as `v0.2.0-rc.1`) triggers
[`.github/workflows/release.yml`](.github/workflows/release.yml), which re-runs
the formatting/clippy/test gate and publishes `.tar.gz` bundles plus
`SHA256SUMS`:

- **Standard static `musl` (`< 3 MiB` stripped):** `x86_64-unknown-linux-musl`,
  `armv7-unknown-linux-musleabihf`, `aarch64-unknown-linux-musl`, and
  best-effort tier-3 `mipsel-unknown-linux-musl`.
- **`ci-plus` static `musl` (`ci-plus-vendored,diag-log`):**
  `x86_64-unknown-linux-musl`, `armv7-unknown-linux-musleabihf`, and
  `aarch64-unknown-linux-musl` (supports runtime `--ci-plus auto|off|<slots>`).

Each archive contains `minisatip`, `html/`, the sample systemd unit
[`packaging/minisatip-rs.service`](packaging/minisatip-rs.service), `README.md`,
and `LICENSE`. You can also run a dry-run build from the GitHub Actions
`Release` workflow (`workflow_dispatch`) without creating a release, or build
local archives with `scripts/package-release.sh`:

```sh
scripts/package-release.sh bundle \
  --version v0.1.1 \
  --target x86_64-unknown-linux-musl \
  --binary target/x86_64-unknown-linux-musl/release/minisatip \
  --out dist \
  --max-size-bytes 3145728
scripts/package-release.sh checksums dist
```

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
CI poller is `CA_poll`, each DDCI writer thread is `CI_wr_<n>`, and the listener
and `diag-log` (`logsink`, `heartbeat`) threads use their own names.

## License

Licensed under the GNU General Public License, version 2 or later
(`GPL-2.0-or-later`), matching upstream `catalinii/minisatip`. See
[LICENSE](LICENSE) for the full text.
