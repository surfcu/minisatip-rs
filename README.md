# minisatip-rs

A Rust rewrite of [minisatip](https://github.com/catalinii/minisatip), designed as a
drop-in SAT>IP server replacement: matching RTSP/HTTP streaming, SAT>IP behaviour,
CLI flags, web UI, and Linux DVB/CI/DVBAPI hardware support, with CA, adapter
allocation, and PSI processing each cleanly owned by a single component.

Architecture, milestones, and parity rules are documented in [PLAN.md](PLAN.md);
intentional differences and opt-in extensions are tracked in
[docs/deviations.md](docs/deviations.md).

## Status

**`v1.0.0` — Finalized drop-in Rust rewrite of `minisatip` (M9 parity & 7-day soak complete; M10 operational, CA, observability, security-hardening, and release milestones shipped).**

- **Upstream parity:** Baseline `catalinii/minisatip` `28dfd78` with upstream bugfixes
  synced through `490b1c4` (`#1527` `--enigma-ddci`, `#1555` EMM ownership, `#1556`
  JSON/PIN/MMI safety, `#1558` late-CW diagnostics, `#1565` DDCI PSI reservation,
  `#1580` all-PID CC error sum, `#1584` CI+ cert validation, `#1585` `-c`/`-B`/DDCI
  bounds, `#1586` per-CA `tables_close_device` dispatch).
- **Real-hardware soak & benchmarks:** Daily-driver tvheadend SAT>IP backend on an
  `x86_64` 8-tuner/DuoFlex CI host and an `armv7` Enigma2 receiver. Passed 7-day soak
  testing (`2c7ccbd`) with zero panics, leaks, or error lines, and matched C++ in
  steady-state benchmarks ([docs/benchmarks-m9.md](docs/benchmarks-m9.md)):
  `0.000` steady-state decrypt-error share, `0` scrambled packets after clear, `0` CC
  errors, `2.57%` vs `2.23%` CPU on 2× HD DDCI, and `18.5 MiB` peak live parity RSS
  vs `20.4 MiB` C++ (`2.78 MiB` idle on Enigma2).
- **Automated verification:** All ported C++ test suites pass (`test_utils.cpp` 9/12,
  `DEV-282`), `ms-harness` matches the C++ reference on **25/25** differential
  scenarios (RTSP/HTTP/RTP, DVBAPI via fake OSCam, direct + DDCI EN50221 CAPMTs via
  `ms-fakecam`), and GitHub Actions CI + release workflows verify all 4 static `musl`
  architectures (`x86_64`, `armv7`, `aarch64`, `mipsel`).
- **M10 features shipped:** `--config <file>` (`DEV-311`), structured `GET /mmi.json`
  (`DEV-309`), zero-dependency Prometheus `GET /metrics` (`DEV-310`), runtime
  `--ci-plus` / `--ci-plus-certs` control (`DEV-307`), `--ca-balance` /
  `--ca-lazy-leave` / `--ca-rejoin-debounce` policies (`DEV-305`), `--cam-recovery` /
  `--cam-recovery-reset` (`DEV-284`, `DEV-303`), `--enigma-ddci` (`DEV-306`), and
  automated multi-arch static `musl` release packaging.

### Hardware validation

| Feature | State |
|---|---|
| Linux DVB (8 DVB-S2 tuners) | Verified: 7-day soak + FTA/scrambled through tvheadend |
| DDCI (DuoFlex CI, plain-CI mode, `-c 8:**2`) | Verified: 7-day soak, 3 simultaneous channels without glitches/rejoin, `DEV-304` idle-edge CI writer, and C++ vs Rust `decerr.py` benchmark (0 steady-state decrypt errors, 0 CC errors) |
| CI+ (`--features ci-plus` / `ci-plus-vendored`) | Experimental: validated on a single real CI+ CAM (24h CI+ soak, fresh DH/RSA-PSS `Signature_B` pairing, SAC keys, clear stream, runtime `--ci-plus` / `--ci-plus-certs` controls); needs broader CAM testing |
| Enigma2 (`armv7`, demux mode 3, `-k`) | Verified: 7-day soak (`2c7ccbd`) + `2.78 MiB` idle RSS (`c82b9e9`), FTA and `pids=all`; live CI routing and opt-in `--enigma-ddci` (`#1527`) untested on hardware |
| DVBAPI / OSCam | Fake OSCam + differential harness only |
| Multi-CAM (`--ca-balance`) | `ms-fakecam` + unit tests only |
| SAT>IP client, Unicable/JESS, hardware descrambler | Unit tests only |
| Netceiver | Parked (`PLAN.md` §3): backend exists in `ms-tuner`, not wired into the binary |

Details are in [docs/hardware-matrix.md](docs/hardware-matrix.md) and
[docs/benchmarks-m9.md](docs/benchmarks-m9.md).

### Known limitations

- **CI+ content control (`DEV-151`):** Feature-gated behind `ci-plus` /
  `ci-plus-vendored` and still experimental; default builds force plain CI on every
  slot (so CI+ CAMs run in CI-compatible mode and CI+-protected channels do not
  descramble unless built with `ci-plus` and valid certificates).
- **Netceiver:** Parked (`PLAN.md` §3); `-n` is rejected as an unknown option,
  matching a C++ build without `NETCVCLIENT`.
- **Hardware coverage:** Multi-CAM, DVBAPI/OSCam, SAT>IP client, Unicable/JESS,
  hardware descrambler, and Enigma2 CI / `--enigma-ddci` need real-hardware testing.

---

## Quick Start & Usage

### Running the binary

`minisatip` starts an RTSP listener (`-y`, default `554`), an HTTP listener (`-x`,
default `8080`), and an SSDP discovery socket (disable with `-G` / `--disable-ssdp`).
By default it daemonises and writes logs to `/tmp/minisatip.log`; pass `-f` to stay
in the foreground (recommended under `systemd`). `SIGINT`/`SIGTERM` send SSDP byebye
announcements and shut down cleanly.

```sh
# Foreground on standard ports with web UI assets and DVB auto-detection
minisatip -f -R /usr/local/share/minisatip/html

# Non-root ports, bound to a specific IP, SSDP disabled
minisatip -f -V 192.168.1.10 -y 5544 -x 8080 -P 5500 -G -R /usr/local/share/minisatip/html

# Restrict to specific adapters and configure DiSEqC 1.0 fast-switch
minisatip -f -e 0-7 -d '*:*1-0' -R /usr/local/share/minisatip/html
```

> **Note:** On Linux, the default `linux-dvb` build enumerates `/dev/dvb` frontends
> at startup. Use `-N` / `--disable-dvb` to skip local DVB detection (for example
> when relaying remote SAT>IP servers with `-s`).

### Configuration file (`--config <file>`, `DEV-311`)

Instead of maintaining long command lines, pass `--config <file>` (repeatable).
Config files use a zero-dependency UTF-8 INI / `key = value` syntax (1 MiB limit):

- Keys match long CLI option names (`--` prefix optional; `_` is accepted as `-`).
- Blank lines, `#` / `;` full-line comments, whitespace-preceded inline comments,
  and optional `[section]` headers are supported.
- Single (`'...'`) and double (`"..."`, with `\"`, `\\`, `\n`, `\t`) quotes protect
  values containing spaces or `#`/`;`.
- Boolean flags accept bare `key`, `true`/`yes`/`on`/`1`, or `false`/`no`/`off`/`0`.
- Repeatable options (such as `ca-channels`, `delsys`, `satip-servers`, `log`) can
  appear on multiple lines.
- **Precedence:** Multiple `--config` files layer in order, and **explicit CLI flags
  always override config file values** regardless of argument position. Unknown keys,
  nested `config`, or syntax errors fail fast with exact `file:line` messages.
- `command_line` in startup logs and `/state.json` records only the CLI arguments
  (not expanded file contents).

Example `/etc/minisatip.conf`:

```ini
[minisatip]
foreground = true
document-root = /usr/local/share/minisatip/html
http-port = 8080
rtsp-port = 554
name-app = "SAT>IP Server"
log = general,pmt,ca,ddci

[tuners]
enable-adapters = 0-8
diseqc = *:*1-0
adapter-timeout = *:30

[ca]
ca-channels = 8:**2
ci-plus = off
ca-balance = slots
ca-lazy-leave = 5
cam-recovery = 60
```

Launch with a config file and ad-hoc CLI overrides:

```sh
# Uses /etc/minisatip.conf, overrides HTTP port and enables CI+ on slot 8
minisatip --config /etc/minisatip.conf -x 9090 --ci-plus 8
```

### Running with systemd

Release bundles include [`packaging/minisatip-rs.service`](packaging/minisatip-rs.service)
and [`packaging/minisatip.conf.example`](packaging/minisatip.conf.example):

```sh
sudo install -m 0755 minisatip /usr/local/bin/minisatip
sudo mkdir -p /usr/local/share/minisatip
sudo cp -r html /usr/local/share/minisatip/
sudo install -m 0644 packaging/minisatip-rs.service /etc/systemd/system/minisatip-rs.service
sudo install -m 0644 packaging/minisatip.conf.example /etc/minisatip.conf

# Pass flags or point at /etc/minisatip.conf in /etc/default/minisatip-rs
echo 'MINISATIP_OPTS="--config /etc/minisatip.conf"' | sudo tee /etc/default/minisatip-rs

sudo systemctl daemon-reload
sudo systemctl enable --now minisatip-rs
```

### Common CLI recipes

#### Tuners, DiSEqC, Unicable / JESS, and FBC

```sh
# Universal LNB (default) vs custom Ku/C-band LNB per adapter
minisatip -f -L 0:10750-0-0,1:9750-10600-11700

# Unicable (EN 50494) / JESS (EN 50607): adapter:slot-freq[-pin]
minisatip -f -u 0:0-1210,1:1-1420 -Z *:0

# Bonded / FBC slave adapters (adapters 2-7 share LNB input of master 0)
minisatip -f -S 2-7:0

# Override delivery system detection or disable frontend polling (-M *:0-0)
minisatip -f -Y 0:dvbt2,1:dvbc -M *:0-0
```

#### Conditional Access: CI / DDCI, CI+, and DVBAPI

```sh
# DuoFlex / DDCI slot 8: pack up to 3 PMTs per CAPMT (**) across 2 CAPMTs
minisatip -f -c '8:**2'

# Pin forced CAIDs (hex) and force plain CI on slot 8
minisatip -f -c '8:**2-0b00-0500' -C 8

# Runtime CI+ control (when built with --features ci-plus / ci-plus-vendored)
minisatip -f --ci-plus off                        # force plain CI on all slots
minisatip -f --ci-plus 8 --ci-plus-certs /etc/ssl/ciplus

# Multi-CAM selection policy, lazy leave, rejoin debounce, and stuck-CAM recovery
minisatip -f -c '8:**2,9:**2' --ca-balance bw --ca-lazy-leave 5 \
  --ca-rejoin-debounce 500 --cam-recovery 60 --cam-recovery-reset

# DVBAPI / OSCam client (TCP or local unix socket)
minisatip -f -o 192.168.1.20:9000
minisatip -f -o /tmp/camd.socket
```

#### SAT>IP client / relay and Enigma2

```sh
# Relay remote SAT>IP servers over TCP without local DVB probing
minisatip -f -N -O -s dvbs2:192.168.1.30:554 -s dvbt:192.168.1.31:554

# Enigma2 receiver (auto-detects /etc/enigma2/settings -> -1 3, -k, -z /var/lib/minisatip)
minisatip -f -g
# Opt-in 4K Broadcom DVR loopback MTD (upstream #1527, DEV-306)
minisatip -f --enigma-ddci
```

### HTTP, Monitoring & CAM Endpoints

All HTTP endpoints are served on the `-x` / `--http-port` listener (default `8080`):

| Endpoint | Method | Availability | Description |
|---|---|---|---|
| `/` , `/status.html` | `GET`, `HEAD` | Always | Web status UI and static assets from `-R` / `--document-root` |
| `/desc.xml` | `GET`, `HEAD` | Always | UPnP / SAT>IP device description (`-X` overrides file name) |
| `/state.json` | `GET`, `HEAD` | Always | C++-compatible live status JSON (adapters, streams, CA, keys, runtime) |
| `/bandwidth.json` | `GET`, `HEAD` | Always | C++-compatible 1 s folded bandwidth counters |
| `/mmi.json` (`?ca=<id>`) | `GET`, `HEAD` | Always | Structured JSON CAM slot & MMI menu/list/enquiry state (`DEV-309`) |
| `/metrics` | `GET`, `HEAD` | Always | Prometheus `0.0.4` text metrics exposition (`DEV-310`) |
| `/debug/log?lines=N` | `GET` | `diag-log` (`--log-ring > 0`) | In-memory flight-recorder log tail (`DEV-280`) |
| `/debug/cam/<ca>/menu` | `POST` | `diag-log` + `--cam-menu` | Open CAM menu (`enter_menu`); `/menu/answer?choice=N`, `/menu/close` (`DEV-286`) |

#### Structured CAM MMI (`GET /mmi.json`)

Returns all known CA slots (or one slot via `/mmi.json?ca=8`, `404` if absent, `400`
if invalid). Captures menus, lists, and enquiries with FNV-1a `text_hash` and
monotonic per-slot `seq`; PIN digits are never stored or exposed.

```sh
curl -s http://127.0.0.1:8080/mmi.json?ca=8
```

```json
{
  "ca": [
    {
      "id": 8,
      "enabled": true,
      "state": 2,
      "state_name": "initialized",
      "ci_name": "CAM Name",
      "caids": ["0b00"],
      "ai_session": true,
      "mmi_session": true,
      "menu_open": true,
      "mmi": {
        "kind": "menu",
        "open": true,
        "solicited": true,
        "title": "Main Menu",
        "subtitle": "CAM Info",
        "bottom": "Press OK",
        "choices": ["Smartcard", "Settings"],
        "blind": false,
        "answer_len": 0,
        "text_hash": "0123456789abcdef",
        "action": "request",
        "seq": 1,
        "updated_ms": 12345
      }
    }
  ]
}
```

#### Prometheus metrics (`GET /metrics`)

Zero-dependency Prometheus `0.0.4` text exposition (`Content-Type: text/plain; version=0.0.4; charset=utf-8`):

- **Identity & summary:** `minisatip_build_info`, `minisatip_uptime_seconds`,
  `minisatip_adapters_present`, `minisatip_adapters_enabled`,
  `minisatip_streams_active`, `minisatip_streams_playing`, `minisatip_ca_devices`,
  `minisatip_keys_active`.
- **Bandwidth:** `minisatip_bandwidth_tx_bytes_per_second`,
  `minisatip_bandwidth_rx_bytes_per_second`, `minisatip_bandwidth_tx_bytes_total`,
  `minisatip_bandwidth_window_{reads,writes,failed_writes,buffered_bytes,dropped_bytes}`,
  `minisatip_bandwidth_read_microseconds`.
- **Per-adapter (`adapter`, `type`):** `minisatip_adapter_enabled`,
  `minisatip_adapter_streams`, `minisatip_adapter_frequency_khz`,
  `minisatip_adapter_signal_strength`, `minisatip_adapter_signal_snr`,
  `minisatip_adapter_signal_db` (scaled in dB; `DB_UNKNOWN` omitted),
  `minisatip_adapter_ber`, `minisatip_adapter_pids`,
  `minisatip_adapter_pmts_running`, `minisatip_adapter_cc_errors_total`,
  `minisatip_adapter_decrypt_errors_total`.
- **Per-stream (`stream`, `adapter`, `protocol`):** `minisatip_stream_playing`,
  `minisatip_stream_pids`, `minisatip_stream_buffered_bytes`,
  `minisatip_stream_overflow_bytes`.
- **Per-CA (`ca`, `name`):** `minisatip_ca_enabled`, `minisatip_ca_state`,
  `minisatip_ca_caids`, `minisatip_ca_mmi_open`.
- **Per-key (`key`, `adapter`, `protocol`):** `minisatip_key_ecm_time_ms`,
  `minisatip_key_hops`.

Example Prometheus scrape config:

```yaml
scrape_configs:
  - job_name: minisatip
    static_configs:
      - targets: ["192.168.1.10:8080"]
```

### Opt-in M10 extensions summary

All M10 options default to C++ `28dfd78` behaviour unless explicitly enabled (full
details in [docs/deviations.md](docs/deviations.md)):

| Option | Build | Default | Purpose |
|---|---|---|---|
| `--config <file>` | All | none | Load INI/`key = value` config file; CLI flags override (`DEV-311`) |
| `--ci-plus auto\|off\|<slots>` | All | `auto` | Runtime CI+ policy; `-C` keeps highest precedence (`DEV-307`) |
| `--ci-plus-certs <dir>` | All | `/etc/ssl/certs` | Directory for CI+ `{root,customer,device}.pem` (`DEV-307`) |
| `--ca-balance slots\|bw\|pack` | All | `slots` | Multi-CAM DDCI selection policy (`DEV-305`) |
| `--ca-lazy-leave <sec>` | All | `0` (off) | Defer CI/DDCI PMT leaves to rescue quick zaps (`DEV-305`) |
| `--ca-rejoin-debounce <ms>` | All | `0` (off) | Minimum wait after a real CI/DDCI leave before re-offer (`DEV-305`) |
| `--cam-recovery <sec>` | All | `0` (off) | Re-send CAPMTs / silent service rejoin on stuck scrambled output (`DEV-284`) |
| `--cam-recovery-no-zap-guard` | All | off | Allow pre-zap clean windows to arm MMI recovery (`DEV-284`) |
| `--cam-recovery-reset` | All | off | Escalate confirmed `cam_stuck` to single-slot `CA_RESET` with backoff (`DEV-303`) |
| `--ci-plus-recovery <sec>` | `ci-plus` | `0` (off) | Reset a CI+ CAM that stops delivering keys after MMI (`DEV-281`) |
| `--enigma-ddci` | All | off | Enigma2 4K DVR loopback MTD with `/dev/ci{0,1}` (`DEV-306`, `#1527`) |
| `--log-max-size <bytes>` | All | `0` (off) | Rotate `-F` log file to `<file>.1` at size limit |
| `--log-remote`, `--log-ring`, `--ddci-capture`, `--cam-menu`, `--cam-menu-snapshot`, `--cam-menu-unsolicited`, `--cam-ecm-trace` | `diag-log` | off / `20000` ring | Structured diagnostics, RFC 5424 syslog, flight recorder, CAM menu & TS ring capture ([docs/logging-setup.md](docs/logging-setup.md)) |

### Logging

Log flags mirror the C++ reference (`ms-log`):

```sh
minisatip -f -l http,pmt -v stream
```

- `-l module1,module2`: normal log verbosity for the listed modules (`general`,
  `http`, `socketworks`, `stream`, `adapter`, `satipc`, `pmt`, `tables`, `dvbapi`,
  `lock`, `netceiver`, `ca`, `socket`, `utils`, `dmx`, `ssdp`, `dvb`, `ddci`, or
  `all`). Unknown names log `module <name> not recognised`.
- `-v module1,module2`: debug verbosity (superset of `-l`); both `-l` and `-v`
  accumulate. With neither set, only `LOG0` lines are printed.
- `-f`: foreground (stdout). Without `-f`, daemonises and appends to `-F file`
  (default `/tmp/minisatip.log`; rotate with `--log-max-size <bytes>`).
- `-g`: syslog (`ident minisatip`, `LOG_NOTICE`); `-gg` also mirrors to stderr.

Foreground line format:

```text
[22/10 14:07:09.042 main]: Running mode: foreground
```

Thread names identify `main`, each adapter data-plane thread (`AD<n>`), the CI poller
(`CA_poll`), each DDCI writer (`CI_wr_<n>`), and optional `diag-log` threads
(`logsink`, `heartbeat`). See [docs/logging-setup.md](docs/logging-setup.md) for
structured diagnostics, Loki/syslog pipelines, and `--ddci-capture`.

### Testing without hardware (`MINISATIP_REPLAY`)

Point the harness-aid environment variable `MINISATIP_REPLAY` (`DEV-056`) at any
MPEG-TS capture to exercise the full RTSP/HTTP/RTP stack without DVB hardware:

```sh
MINISATIP_REPLAY=/path/to/capture.ts \
  ./target/release/minisatip -f -V 127.0.0.1 -P 5500 -x 8080 -y 5544 -e 0
```

The end-to-end smoke suite generates a TS capture on OS-assigned ports and verifies
OPTIONS, DESCRIBE, SETUP, PLAY (RTP/UDP & TCP interleaved), TEARDOWN, `--config`,
`/desc.xml`, `/state.json`, `/mmi.json`, and `/metrics`:

```sh
cargo test -p minisatip --test smoke
```

---

## Building, Architecture & Releases

### Workspace layout

Cargo workspace (Rust 2024, `unsafe_code = "deny"` outside FFI/`ioctl` modules):

| Crate | Role |
|---|---|
| `ms-ts` | TS packet/section handling, CRC, PID router |
| `ms-psi` | PAT/PMT/CAT/SDT parsing and generated charset tables |
| `ms-tuner` | `Tuner` trait and backends: Linux DVB, SAT>IP client, netceiver, file replay |
| `ms-sched` | Adapter allocation, PMT/PID state, DiSEqC/Unicable constraints |
| `ms-ca` | CAPMT building, CA device slots, and driver-facing `CaSink` interface |
| `ms-ca-drivers` | EN50221, DDCI, DVBAPI, CSA/AES, CI+, and hardware descramblers |
| `ms-net` | RTSP, HTTP, RTP, SSDP, adapter data plane, web/status UI, `/mmi.json`, `/metrics` |
| `ms-srt` | SRT bindings |
| `ms-log` | C++-compatible `-l`/`-v` logger and optional `diag-log` sinks |
| `ms-config` | CLI compatibility parser, `--config` file loader, and options |
| `ms-harness` | Differential test runner against C++ `minisatip` |
| `ms-fakecam` | EN50221/DDCI/CI+ CAM simulator |
| `minisatip` | Binary entry point: runtime wiring, CA worker, signals |

Fuzz targets for the PSI parsers and section assembler live in `fuzz/`.

### Build and test

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release -p minisatip
./target/release/minisatip --version
```

Cargo features on the `minisatip` crate:

| Feature | Default | Effect |
|---|---|---|
| `linux-dvb` | yes | Linux DVB tuner backend and `/dev/dvb` enumeration |
| `dvbcsa` | no | Software DVB-CSA descrambling; links `libdvbcsa` |
| `dvbcsa-icam` | no | iCAM CSA (implies `dvbcsa`); needs `libdvbcsa` with `dvbcsa_bs_key_set_ecm` |
| `srt` | no | SRT output; links `libsrt` |
| `ci-plus` | no | CI+ content control (`DEV-151`); links OpenSSL (`libssl-dev`) |
| `ci-plus-vendored` | no | `ci-plus` with statically built OpenSSL (for static `musl` builds) |
| `diag-log` | no | Structured JSON events, RFC 5424 syslog, flight recorder, `--ddci-capture`, `--cam-menu*`, `--cam-ecm-trace` ([docs/logging-setup.md](docs/logging-setup.md)) |

Example feature build:

```sh
cargo build --release -p minisatip --features dvbcsa,srt
cargo build --release -p minisatip --features ci-plus,diag-log
```

Stripped static `musl` release binaries are ~`2.1–2.3 MiB` on `x86_64` and
~`1.9–2.0 MiB` on `armv7`/`aarch64` (under the `3 MiB` embedded ceiling even with
`diag-log` and hot-crate `opt-level = 2`; see
[docs/benchmarks-m9.md](docs/benchmarks-m9.md)).

Cross-checks and differential harness:

```sh
./scripts/check-cross.sh                         # type-check x86_64, armv7, aarch64, mipsel musl
cargo run -p ms-harness -- run --fast --runs 10  # 25-scenario differential suite (docs/harness.md)
```

### Release packaging

Pushing a version tag matching `[workspace.package].version` in `Cargo.toml`
(e.g. `v1.0.0`) triggers
[`.github/workflows/release.yml`](.github/workflows/release.yml), which re-runs
formatting, clippy, and tests, cross-compiles all 7 static `musl` artifacts via
[`cross`](https://github.com/cross-rs/cross), enforces the `< 3 MiB` stripped binary
ceiling on standard builds, and publishes `.tar.gz` bundles with `SHA256SUMS`:

- **Standard static `musl` (`< 3 MiB` stripped):** `x86_64-unknown-linux-musl`,
  `armv7-unknown-linux-musleabihf`, `aarch64-unknown-linux-musl`, and tier-3
  `mipsel-unknown-linux-musl`.
- **`ci-plus` static `musl` (`ci-plus-vendored,diag-log`):**
  `x86_64-unknown-linux-musl`, `armv7-unknown-linux-musleabihf`, and
  `aarch64-unknown-linux-musl`.

Each bundle contains `minisatip`, `html/`, `packaging/minisatip-rs.service`,
`packaging/minisatip.conf.example`, `README.md`, and `LICENSE`. Dry-run builds can
be triggered via `workflow_dispatch`, or packaged locally with
`scripts/package-release.sh`:

```sh
scripts/package-release.sh bundle \
  --version v1.0.0 \
  --target x86_64-unknown-linux-musl \
  --binary target/x86_64-unknown-linux-musl/release/minisatip \
  --out dist \
  --max-size-bytes 3145728
scripts/package-release.sh checksums dist
```

## License

Licensed under the GNU General Public License, version 2 or later
(`GPL-2.0-or-later`), matching upstream `catalinii/minisatip`. See
[LICENSE](LICENSE) for the full text.
