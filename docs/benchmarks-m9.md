# M9 Comparison Benchmarks: `minisatip-rs` vs C++ `minisatip` (`v2.0.168~28dfd78`)

Measured on **2026-12-02** against the C++ reference baseline (`catalinii/minisatip`
`v2.0.168~28dfd78`) on real DVB/DDCI hardware (the main box and the enigma2 box) and local
static `musl` cross-builds (pre-optimization `2a71738` baseline, `ca186fd` post-optimization, and
merged `main` `f2eb487`).

## 1. Binary Size Comparison (`PLAN.md` §2.5 `< 3 MB` target)

Rust `[profile.release]` uses `opt-level = "z"`, `lto = true`, `codegen-units = 1`,
`panic = "abort"`, `strip = true`, producing fully self-contained static `musl` executables
with zero shared-library runtime dependencies. Starting with `ca186fd`, the four hot
packet-processing crates (`ms-ts`, `ms-tuner`, `ms-ca-drivers`, `ms-net`) use per-package
`opt-level = 2` while the rest of the workspace remains at `opt-level = "z"`.

| Build | Target / Link | Stripped Size | Unstripped Size | Notes |
|---|---|---:|---:|---|
| Rust `2a71738` (default) | `x86_64-unknown-linux-musl` (static-pie) | **2,032,728 B (1.94 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `2a71738` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,139,512 B (2.04 MiB)** | — | +104 KiB for diagnostics (`< 3 MB` pass) |
| Rust `2a71738` (default) | `armv7-unknown-linux-musleabihf` (static) | **1,725,884 B (1.65 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `2a71738` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **1,817,684 B (1.73 MiB)** | — | +90 KiB (`< 3 MB` pass) |
| Rust `2a71738` (default) | `aarch64-unknown-linux-musl` (static) | **1,668,152 B (1.59 MiB)** | — | Self-contained (`< 3 MB` pass) |
| Rust `2a71738` (`diag-log`) | `aarch64-unknown-linux-musl` (static) | **1,751,600 B (1.67 MiB)** | — | +81 KiB (`< 3 MB` pass) |
| Rust `ca186fd` (default) | `x86_64-unknown-linux-musl` (static-pie) | **2,221,144 B (2.12 MiB)** | — | +184 KiB with hot-crate `opt-level = 2` (`< 3 MB` pass) |
| Rust `ca186fd` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,344,312 B (2.24 MiB)** | — | +200 KiB (`< 3 MB` pass) |
| Rust `ca186fd` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **2,053,516 B (1.96 MiB)** | — | +230 KiB (`< 3 MB` pass) |
| Rust `ca186fd` (`diag-log`) | `aarch64-unknown-linux-musl` (static) | **1,951,024 B (1.86 MiB)** | — | +195 KiB (`< 3 MB` pass) |
| Rust `f2eb487` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,389,368 B (2.28 MiB)** | — | Includes `#1527` `--enigma-ddci` + M10 review fixes (`< 3 MB` pass) |
| Rust `f2eb487` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **2,092,340 B (2.00 MiB)** | — | Includes `#1527` `--enigma-ddci` + M10 review fixes (`< 3 MB` pass) |
| C++ `v2.0.168~28dfd78` (main box) | `x86_64-linux-gnu` (dynamic) | **649,104 B (634 KiB)** | 7,521,800 B (7.17 MiB) | Dynamically linked: `libcrypto.so.3`, `libsrt.so.1.5`, `libstdc++.so.6`, `libc.so.6`, `libz`, `libzstd`, `libm`, `libgcc_s` |
| C++ `28dfd78` (harness build) | `x86_64-linux-gnu` (dynamic) | **680,048 B (664 KiB)** | 765,848 B (748 KiB) | Built with `scripts/build-cpp-reference.sh` |
| C++ (enigma2 box) | `armv7-linux-gnu` (static) | — | 12,296,376 B (11.73 MiB) | Deployed unstripped static binary on Enigma2 box (`strip` absent on device) |

All three stable static `musl` targets stay comfortably below the 3 MiB (`3,145,728 B`)
embedded ceiling in both default and `diag-log` configurations, including with hot-crate
`opt-level = 2`.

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

| Metric | C++ `v2.0.168~28dfd78` (Phase 3, 180 s) | Rust `7ceeb4e` parity flags (Phase 2, 180 s) | Rust `ca186fd` parity flags (Phase 4, 180 s) | Rust `7ceeb4e` deployed `diag-log` + `--ddci-capture` (Phase 1, 89 s) |
|---|---:|---:|---:|---:|
| **Partner stream bitrate** | 9.96 Mbps | 11.22 Mbps | 9.58 Mbps | 9.73 Mbps |
| **Total CPU (% of 1 vCPU)** | **2.23%** | 16.09% | **4.23%** (`−73.7%` / `3.80×`) | 16.23% |
| **Top active threads (% CPU)** | `AD1` 0.65%, `AD0` 0.63%, `SRT:RcvQ` 0.28%, `AD8` 0.27%, `signal` 0.24%, `main` 0.10% | `AD6` 6.36%, `AD0` 4.79%, `AD8` 3.20%, `main` 0.68%, `CI_wr_8` 0.37%, `CA_poll` 0.32%, `AD9` 0.17% | **`AD4` 1.14%**, **`AD0` 1.08%**, `main` 0.67%, **`AD8` 0.37%**, `CA_poll` 0.34%, **`CI_wr_8` 0.28%**, `AD9` 0.16% | `AD4` 6.45%, `AD0` 4.65%, `AD8` 3.20%, `main` 0.71%, `CA_poll` 0.34%, `CI_wr_8` 0.33%, `logsink` 0.19%, `AD9` 0.16% |
| **VmRSS (start → end)** | **20.3 MiB → 20.4 MiB** | 30.1 MiB → 42.2 MiB | **30.7 MiB → 42.8 MiB** | 382.0 MiB → 445.6 MiB |
| **VmHWM (peak RSS)** | **20.4 MiB** | 42.4 MiB | **42.9 MiB** | 461.1 MiB |
| **RssAnon / RssFile (end)** | 14.2 MiB / 6.1 MiB | 40.4 MiB / 1.8 MiB | 40.8 MiB / 2.0 MiB | 443.8 MiB / 1.8 MiB |
| **Threads** | 11 | 21 | 21 | 23 |

### Enigma2 Box Long-Running Footprint (24 h Window at 6.8 d Uptime)
- `minisatip-rs` `2c7ccbd` (`armv7` static musl, `diag-log`, no `--ddci-capture`):
  **10.7–11.2 MiB RSS** (`min = 10,972 kB`, `p50 = 11,268 kB`, `max = 11,436 kB` across 1,440
  heartbeat samples at 6.8 days uptime; 10–13 threads; 0–2 streams; zero RSS drift).

### Analysis of Memory & CPU Deltas
1. **Memory (+21.8 MiB parity, +404 MiB with `--ddci-capture`):**
   - Deployed main-box RSS (`~446 MiB`) is dominated by `--ddci-capture` (160 MiB IN + 160 MiB
     OUT ring per CI device plus in-flight chunks; `docs/logging-setup.md`).
   - Without `--ddci-capture`, Rust `VmRSS` drops to **42.2–42.8 MiB** (vs 20.4 MiB C++). The
     +21.8–22.4 MiB difference reflects Rust's static `musl` lower `RssFile` (1.8–2.0 MiB vs
     6.1 MiB shared libs) offset by higher `RssAnon` (40.4–40.8 MiB vs 14.2 MiB) from eager
     per-adapter threads (`21` vs `11`), default `--log-ring 20000` in the `diag-log` binary,
     per-adapter `TsBuf` + `DdciDevice` FIFO buffers, and `[PidCounters; 8192]` per descrambler.
2. **CPU (16.09% baseline → 4.23% post-optimization vs 2.23% C++):**
   - On baseline `aebb474`, a 5 s read-only user/kernel split confirmed the load was **~65–75%
     userspace** (`AD2` single stream: `1.80%` user / `1.00%` sys, `172.7 VCS/s`; `AD8`: `0.60%`
     user / `0.20%` sys; `CI_wr_8`: `0.00%` user / `0.20%` sys).
   - After the 7 hot-path fixes in `ca186fd` (Section 4 below), total CPU dropped
     from **16.09% → 4.23%** (**−73.7% / 3.80×**): active DDCI tuner threads dropped **5.58×**
     (`6.36% → 1.14%`) and **4.44×** (`4.79% → 1.08%`), the 20 Mbps CI reader `AD8` dropped
     **8.65×** (`3.20% → 0.37%`), and `CI_wr_8` dropped to **0.28%**.
   - A post-optimization 5 s user/kernel split on an active HD stream confirmed userspace packet
     processing is now tiny: `AD4` **`0.40%` user / `0.80%` sys** (`171.3 VCS/s`), `AD8`
     **`0.20%` user / `0.20%` sys**, `CI_wr_8` **`0.00%` user / `0.00%` sys** (`25.4 VCS/s`).
   - The remaining ~2.0% gap vs C++ (`4.23%` vs `2.23%`) is now primarily kernel wakeup cadence
     rather than packet-loop cost: `main` (`0.67%`, 50 Hz control tick), `CA_poll` (`0.34%`,
     100 Hz EN50221 poll), idle second CI slot `AD9` (`0.16%`, 50 Hz), and ~171 VCS/s per-batch
     DVR reads on `AD0`/`AD4`.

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
rs-cpuopt       0       90      1*              0.011*        2411 1*       2.019*        2.019*        0     0                       0
rs-cpuopt       4       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-cpuopt       8       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-aebb474-diag 0       45      1*              0.022*        1326 1*       2.020*        2.020*        0     0                       0
rs-aebb474-diag 4       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
rs-aebb474-diag 8       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
```

- **`*` Initial join sample (not steady-state):** The benchmark started the partner HTTP stream
  1.0 s before sample #1, so `sidcount` was already `1` when polling began (preventing
  `decerr.py`'s `0 → 1` join-grace classifier from masking sample #1). On `rs-aebb474` adapter 0,
  `ad_decerr` was `[5313, 0, 0, 0, ...]` (`time_to_clear = 1.718 s`), on `rs-cpuopt` adapter 0 it
  was `[2411, 0, 0, 0, ...]` (`time_to_clear = 1.460 s`), and on `rs-aebb474-diag` adapter 0 it
  was `[1326, 0, 0, 0, ...]` (`time_to_clear = 1.030 s`). All remaining steady-state samples
  (**89/89** in Phases 2 & 4, **44/44** in Phase 1) were **`0` (`0.000` steady-state error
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
| Rust `7ceeb4e` parity flags (Phase 2, 180 s) | 1,342,790 | 1,336,869 | **0** | **0** | **0** | 1.718 s |
| Rust `ca186fd` parity flags (Phase 4, 180 s) | 1,147,228 | 1,141,311 | **0** | **0** | **0** | 1.460 s |
| Rust `7ceeb4e` `diag-log` (Phase 1, 89 s) | 575,880 | 572,930 | **0** | **0** | **0** | 1.030 s |

**Result:** Exact steady-state decrypt-error and stream-integrity parity with C++ `v2.0.168~28dfd78`
(**0** scrambled packets after clear, **0** CC errors across 3.05 M Rust ES packets vs 1.19 M C++
ES packets, **0.000** steady-state `decerr` share on all builds).

---

## 4. Data-Plane CPU Optimization Summary (`ca186fd`)

Seven hot-path changes closed the active-adapter userspace gap with zero behavioral changes
(verified by 25/25 `ms-harness` differential runs against C++ `28dfd78` + `harness/golden` and
Phase 4 live hardware measurement above):

1. **DDCI ring FIFO slice `memcpy` (`crates/ms-ca-drivers/src/ddci/fifo.rs`):** Replaced
   per-byte 64-bit modulo (`% cap`) loops in `Fifo::push` and `Fifo::pop_offset` with 1–2
   `copy_from_slice` operations.
2. **Bulk DVR partial drain (`crates/ms-tuner/src/linux_dvb/backend.rs`, `tuner.rs`):**
   Eliminated O(N²) `self.partial.drain(..188)` inside the per-packet loop in `LinuxDvbTuner::read`
   and replaced `TsBuf::push_data`'s per-packet loop with a single `extend_from_slice`.
3. **Eliminated 376 KiB/batch DDCI zero-fill + double lock (`crates/minisatip/src/ddci.rs`,
   `crates/ms-ca-drivers/src/ddci/mod.rs`):** Replaced eager `data.resize(capacity, 0)` with
   on-demand `finish_ts_write_capped` growth + O(1) empty-FIFO fast exit, and merged the two
   per-batch `DdciHub` locks into one.
4. **Cached per-adapter DDCI PID maps & zero-alloc PSI check
   (`crates/ms-ca-drivers/src/ddci/mod.rs`):** Cached `ad_dd`/`dd_ad`/`ecm_pids`/`classes` in
   `AdapterMapCache` on `DdciDevice` (eliminating 32 KiB zeroing + 16 KiB by-value moves per
   batch) and added `psi_due()` + reusable `psi_scratch` (zero allocations when no PAT/SDT/PMT
   is due).
5. **O(1) bitset `PidSet` & flat `ContinuityCounter` (`crates/ms-tuner/src/tuner.rs`,
   `crates/ms-net/src/dataplane.rs`):** Replaced per-packet `BTreeSet`/`BTreeMap` lookups with a
   128 × `u64` bitset (`PidSet`) and lazy `Box<[CcPid; 8192]>` (`ContinuityCounter`), hoisted
   `LOG_DMX` checks out of inner loops, and avoided allocating `cc_errors` on clean batches.
6. **Fused single-pass FTA/CI descrambler scan (`crates/ms-ca-drivers/src/descramble/`):**
   Early-returned when `services.is_empty()` and fused `count_packets` + `mark_pids_null` into
   `count_and_mark_pids_null` (1 buffer pass instead of 3).
7. **Batched Linux `sendmmsg(2)` UDP output + hot-crate `opt-level = 2` (`crates/ms-net/src/sys.rs`,
   `output.rs`, `Cargo.toml`):** Sent up to 64 vectored UDP datagrams per syscall via
   `libc::sendmmsg` with cached remote `SocketAddr` (eliminating per-datagram `Vec<u8>` +
   `send()` + `peer_addr()`), and compiled `ms-ts`, `ms-tuner`, `ms-ca-drivers`, and `ms-net` at
   `opt-level = 2` (keeping all stripped static `musl` binaries `1.86–2.24 MiB < 3 MB`).
