# M9 Comparison Benchmarks: `minisatip-rs` vs C++ `minisatip` (`v2.0.168~28dfd78`)

Measured on **2026-12-02** against the C++ reference baseline (`catalinii/minisatip`
`v2.0.168~28dfd78`) on real DVB/DDCI hardware (the main box and the enigma2 box) and local
static `musl` cross-builds (`bb92718`).

## 1. Binary Size Comparison (`PLAN.md` §2.5 `< 3 MB` target)

Rust `[profile.release]` uses `opt-level = "z"`, `lto = true`, `codegen-units = 1`,
`panic = "abort"`, `strip = true`, producing fully self-contained static `musl` executables
with zero shared-library runtime dependencies.

| Build | Target / Link | Stripped Size | Unstripped Size | Notes |
|---|---|---:|---:|---|
| Rust `bb92718` (default) | `x86_64-unknown-linux-musl` (static-pie) | **2,032,728 B (1.94 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `bb92718` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,139,512 B (2.04 MiB)** | — | +104 KiB for diagnostics (`< 3 MB` pass) |
| Rust `bb92718` (default) | `armv7-unknown-linux-musleabihf` (static) | **1,725,884 B (1.65 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `bb92718` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **1,817,684 B (1.73 MiB)** | — | +90 KiB (`< 3 MB` pass) |
| Rust `bb92718` (default) | `aarch64-unknown-linux-musl` (static) | **1,668,152 B (1.59 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `bb92718` (`diag-log`) | `aarch64-unknown-linux-musl` (static) | **1,751,600 B (1.67 MiB)** | — | +81 KiB (`< 3 MB` pass) |
| C++ `v2.0.168~28dfd78` (main box) | `x86_64-linux-gnu` (dynamic) | **649,104 B (634 KiB)** | 7,521,800 B (7.17 MiB) | Dynamically linked: `libcrypto.so.3`, `libsrt.so.1.5`, `libstdc++.so.6`, `libc.so.6`, `libz`, `libzstd`, `libm`, `libgcc_s` |
| C++ `28dfd78` (harness build) | `x86_64-linux-gnu` (dynamic) | **680,048 B (664 KiB)** | 765,848 B (748 KiB) | Built with `scripts/build-cpp-reference.sh` |
| C++ (enigma2 box) | `armv7-linux-gnu` (static) | — | 12,296,376 B (11.73 MiB) | Deployed unstripped static binary on Enigma2 box (`strip` absent on device) |

All three stable static `musl` targets stay comfortably below the 3 MiB (`3,145,728 B`)
embedded ceiling in both default and `diag-log` configurations.

---

## 2. Live Hardware Memory & CPU Comparison

### Testbed
- **Main box:** Debian 13 (`Linux 6.12.113+deb13-amd64`), 3 vCPUs (QEMU Virtual CPU 2.5+),
  3.8 GiB RAM, 8× Digital Devices DVB-S2 tuners + DuoFlex CI (`adapter8` Smit Irdeto CAM in
  plain-CI mode, `-c "8:**2"`).
- **Enigma2 box:** `armv7` receiver, 2 tuners, no CAM, running `minisatip-rs` `2c7ccbd`
  (`diag-log`, `-E`, `--log-remote`).

### Main Box Apples-to-Apples Workload
Two simultaneous scrambled HD DDCI channels saturating `-c "8:**2"`:
1. Steady background load-generator stream via tvheadend on a scrambled HD transponder.
2. Direct HTTP partner stream on a second scrambled HD transponder (~10–11 Mbps) verified
   packet-by-packet from the workstation.

Each parity phase ran on a fresh service start for **180 s** (90 × 2 s `scripts/decerr.py` polls)
with matching CLI flags (`-f -c "8:**2" -d *:*1-0 -R /usr/src/minisatip/html -l pmt,ca,ddci`;
C++ additionally passed `-C 8` to force plain CI matching Rust's `DEV-151` default). A separate
90 s Phase 1 run captured deployed production `diag-log` + `--ddci-capture` overhead.

| Metric | C++ `v2.0.168~28dfd78` (Phase 3, 180 s) | Rust `aebb474` C++-parity flags (Phase 2, 180 s) | Rust `aebb474` deployed `diag-log` + `--ddci-capture` (Phase 1, 89 s) |
|---|---:|---:|---:|
| **Partner stream bitrate** | 9.96 Mbps | 11.22 Mbps | 9.73 Mbps |
| **Total CPU (% of 1 vCPU)** | **2.23%** | **16.09%** | **16.23%** |
| **Top active threads (% CPU)** | `AD1` 0.65%, `AD0` 0.63%, `SRT:RcvQ` 0.28%, `AD8` 0.27%, `signal` 0.24%, `main` 0.10% | `AD6` 6.36%, `AD0` 4.79%, `AD8` 3.20%, `main` 0.68%, `CI_wr_8` 0.37%, `CA_poll` 0.32%, `AD9` 0.17% | `AD4` 6.45%, `AD0` 4.65%, `AD8` 3.20%, `main` 0.71%, `CA_poll` 0.34%, `CI_wr_8` 0.33%, `logsink` 0.19%, `AD9` 0.16% |
| **VmRSS (start → end)** | **20.3 MiB → 20.4 MiB** | **30.1 MiB → 42.2 MiB** | 382.0 MiB → 445.6 MiB |
| **VmHWM (peak RSS)** | **20.4 MiB** | **42.4 MiB** | 461.1 MiB |
| **RssAnon / RssFile (end)** | 14.2 MiB / 6.1 MiB | 40.4 MiB / 1.8 MiB | 443.8 MiB / 1.8 MiB |
| **Threads** | 11 | 21 | 23 |

### Enigma2 Box Long-Running Footprint (24 h Window at 6.8 d Uptime)
- `minisatip-rs` `2c7ccbd` (`armv7` static musl, `diag-log`, no `--ddci-capture`):
  **10.7–11.2 MiB RSS** (`min = 10,972 kB`, `p50 = 11,268 kB`, `max = 11,436 kB` across 1,440
  heartbeat samples at 6.8 days uptime; 10–13 threads; 0–2 streams; zero RSS drift).

### Analysis of Memory & CPU Deltas
1. **Memory (+21.8 MiB parity, +404 MiB with `--ddci-capture`):**
   - Deployed main-box RSS (`~446 MiB`) is dominated by `--ddci-capture` (160 MiB IN + 160 MiB
     OUT ring per CI device plus in-flight chunks; `docs/logging-setup.md`).
   - Without `--ddci-capture`, Rust `VmRSS` drops to **42.2 MiB** (vs 20.4 MiB C++). The +21.8 MiB
     difference reflects Rust's static `musl` lower `RssFile` (1.8 MiB vs 6.1 MiB shared libs)
     offset by higher `RssAnon` (40.4 MiB vs 14.2 MiB) from eager per-adapter threads (`21` vs `11`),
     default `--log-ring 20000` in the `diag-log` binary, per-adapter `TsBuf` + `DdciDevice` FIFO
     buffers, and `[PidCounters; 8192]` per descrambler.
2. **CPU (16.09% Rust vs 2.23% C++ — ~7× on active DDCI data-plane threads):**
   - A 5 s read-only user/kernel split on live `minisatip-rs` confirmed the load is **~65–75%
     userspace** (`AD2` single stream: `1.80%` user / `1.00%` sys, `172.7 VCS/s`; `AD8`: `0.60%`
     user / `0.20%` sys; `CI_wr_8`: `0.00%` user / `0.20%` sys).
   - The `DEV-304` `CI_wr_8` writer thread itself is nearly free (**0.33–0.37% CPU** at ~20 Mbps).
   - Three clear M10 optimization targets explain the active-adapter userspace gap:
     1. `[profile.release]` compiles the entire workspace at **`opt-level = "z"`** (minimum code
        size), inhibiting loop unrolling, auto-vectorization, and cross-crate inlining on the
        188-byte packet loops (`ms-ts`, `ms-ca-drivers`, `ms-net`).
     2. `Ddci::prepare_device_maps` zeroes two stack arrays (`ad_dd: [0u16; 8192]` + `dd_ad:
        [0u16; 8192]` = **32 KiB**) and moves `dd_ad` (**16 KiB**) by value in `PreparedDdciWrite`
        on every tuner read batch (~170×/s per active DDCI tuner).
     3. `DataPlane::process` performs separate full-buffer scans per batch (`ContinuityCounter`,
        `tap_sections`, `DdciStage`, `DescramblerStage::{count_packets, decrypt_stream,
        mark_pids_null}`, and per-subscriber `Output::process`) rather than fused passes.

---

## 3. `scripts/decerr.py` Decrypt-Error & Stream-Integrity Comparison (Main Box)

### `scripts/decerr.py compare` Output (Active Adapters)

```text
label           adapter samples nonzero_samples nonzero_share peak episodes episode_max_s episode_p50_s joins startup_nonzero_samples poll_errors
cpp-28dfd78     0       90      0               0.000         0    0        0.000         0.000         0     0                       0
cpp-28dfd78     1       90      0               0.000         0    0        0.000         0.000         0     0                       0
cpp-28dfd78     8       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-aebb474      0       90      1*              0.011*        5313 1*       2.020*        2.020*        0     0                       0
rs-aebb474      6       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-aebb474      8       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-aebb474-diag 0       45      1*              0.022*        1326 1*       2.020*        2.020*        0     0                       0
rs-aebb474-diag 4       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
rs-aebb474-diag 8       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
```

- **`*` Initial join sample (not steady-state):** The benchmark started the partner HTTP stream
  1.0 s before sample #1, so `sidcount` was already `1` when polling began (preventing
  `decerr.py`'s `0 → 1` join-grace classifier from masking sample #1). On `rs-aebb474` adapter 0,
  `ad_decerr` was `[5313, 0, 0, 0, ...]` (`time_to_clear = 1.718 s`), and on `rs-aebb474-diag`
  adapter 0 it was `[1326, 0, 0, 0, ...]` (`time_to_clear = 1.030 s`). All remaining steady-state
  samples (**89/89** in Phase 2, **44/44** in Phase 1) were **`0` (`0.000` steady-state error
  share)** — identical to C++ `28dfd78` (**90/90 = `0`** on adapters 0, 1, and 8).
- **`**` Pre-existing latched counter on Phase 1:** `rs-aebb474-diag` was sampled on a long-running
  process whose `ad_decerr` on adapter 4 and adapter 8 had previously latched at `7546` during an
  earlier 3-transponder overload test against `-c "8:**2"` (matching C++ `pmt.cpp:1366`,
  `dec_err` only resets on a PID's *first* clear packet). It remained completely flat at `7546`
  across all 45 samples (0 new decrypt errors).

### Partner-Stream Packet-by-Packet Verification

| Phase | Total TS Packets | Clear ES Packets | Scrambled Before Clear | Scrambled After Clear | CC Errors After Clear | Time to Clear |
|---|---:|---:|---:|---:|---:|---:|
| C++ `v2.0.168~28dfd78` (Phase 3, 180 s) | 1,197,774 | 1,191,830 | **0** | **0** | **0** | 1.342 s |
| Rust `aebb474` parity flags (Phase 2, 180 s) | 1,342,790 | 1,336,869 | **0** | **0** | **0** | 1.718 s |
| Rust `aebb474` `diag-log` (Phase 1, 89 s) | 575,880 | 572,930 | **0** | **0** | **0** | 1.030 s |

**Result:** Exact steady-state decrypt-error and stream-integrity parity with C++ `v2.0.168~28dfd78`
(**0** scrambled packets after clear, **0** CC errors across 1.91 M Rust ES packets vs 1.19 M C++
ES packets, **0.000** steady-state `decerr` share on both builds).
