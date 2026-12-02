# M9 Comparison Benchmarks: `minisatip-rs` vs C++ `minisatip` (`v2.0.168~28dfd78`)

Measured on **2026-12-02** against the C++ reference baseline (`catalinii/minisatip`
`v2.0.168~28dfd78`) on real DVB/DDCI hardware (the main box and the enigma2 box) and local
static `musl` cross-builds (pre-optimization `2a71738` baseline, `ca186fd` hot-path pass,
`f2eb487`, `bb3e1d0` idle-wakeup + pacing pass, and `c82b9e9` lazy-memory trim).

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
| Rust `bb3e1d0` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,397,560 B (2.29 MiB)** | — | Includes Phase 5 idle-wakeup + DVB pacing pass (`< 3 MB` pass) |
| Rust `bb3e1d0` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **2,100,788 B (2.00 MiB)** | — | Includes Phase 5 idle-wakeup + DVB pacing pass (`< 3 MB` pass) |
| Rust `c82b9e9` (`diag-log`) | `x86_64-unknown-linux-musl` (static-pie) | **2,397,560 B (2.29 MiB)** | — | Includes Phase 6 lazy-allocation memory trim (`< 3 MB` pass) |
| Rust `c82b9e9` (`diag-log`) | `armv7-unknown-linux-musleabihf` (static) | **2,099,748 B (2.00 MiB)** | — | Includes Phase 6 lazy-allocation memory trim (`< 3 MB` pass) |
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

| Metric | C++ `v2.0.168~28dfd78` (Phase 3, 180 s) | Rust `7ceeb4e` parity flags (Phase 2, 180 s) | Rust `ca186fd` parity flags (Phase 4, 180 s) | Rust `bb3e1d0` parity flags (Phase 5, 180 s) | Rust `7ceeb4e` deployed `diag-log` + `--ddci-capture` (Phase 1, 89 s) |
|---|---:|---:|---:|---:|---:|
| **Partner stream bitrate** | 9.96 Mbps | 11.22 Mbps | 9.58 Mbps | **10.72 Mbps** | 9.73 Mbps |
| **Total CPU (% of 1 vCPU)** | **2.23%** | 16.09% | 4.23% (`−73.7%` / `3.80×`) | **2.57%** (`−84.0%` / `6.26×`) | 16.23% |
| **Top active threads (% CPU)** | `AD1` 0.65%, `AD0` 0.63%, `SRT:RcvQ` 0.28%, `AD8` 0.27%, `signal` 0.24%, `main` 0.10% | `AD6` 6.36%, `AD0` 4.79%, `AD8` 3.20%, `main` 0.68%, `CI_wr_8` 0.37%, `CA_poll` 0.32%, `AD9` 0.17% | `AD4` 1.14%, `AD0` 1.08%, `main` 0.67%, `AD8` 0.37%, `CA_poll` 0.34%, `CI_wr_8` 0.28%, `AD9` 0.16% | **`AD0` 0.87%**, **`AD2` 0.84%**, **`CI_wr_8` 0.27%**, **`AD8` 0.26%**, **`main` 0.24%**, **`CA_poll` 0.03%**, **`AD9` 0.00%** | `AD4` 6.45%, `AD0` 4.65%, `AD8` 3.20%, `main` 0.71%, `CA_poll` 0.34%, `CI_wr_8` 0.33%, `logsink` 0.19%, `AD9` 0.16% |
| **VmRSS (start → end)** | **20.3 MiB → 20.4 MiB** | 30.1 MiB → 42.2 MiB | 30.7 MiB → 42.8 MiB | **30.6 MiB → 42.4 MiB** | 382.0 MiB → 445.6 MiB |
| **VmHWM (peak RSS)** | **20.4 MiB** | 42.4 MiB | 42.9 MiB | **42.4 MiB** | 461.1 MiB |
| **RssAnon / RssFile (end)** | 14.2 MiB / 6.1 MiB | 40.4 MiB / 1.8 MiB | 40.8 MiB / 2.0 MiB | **40.4 MiB / 2.0 MiB** | 443.8 MiB / 1.8 MiB |
| **Threads** | 11 | 21 | 21 | 21 | 23 |

### Enigma2 Box Long-Running Footprint (24 h Window at 6.8 d Uptime)
- `minisatip-rs` `2c7ccbd` (`armv7` static musl, `diag-log`, no `--ddci-capture`):
  **10.7–11.2 MiB RSS** (`min = 10,972 kB`, `p50 = 11,268 kB`, `max = 11,436 kB` across 1,440
  heartbeat samples at 6.8 days uptime; 10–13 threads; 0–2 streams; zero RSS drift).

### Analysis of Memory & CPU Deltas
1. **Memory (`42.4 MiB` Phase 5 → `18.5 MiB` Phase 6 parity peak vs `20.4 MiB` C++):**
   - Deployed main-box RSS (`~446 MiB` steady-state with active DDCI) is dominated by
     `--ddci-capture` (160 MiB IN + 160 MiB OUT ring per CI device plus in-flight chunks;
     `docs/logging-setup.md`).
   - Prior to `c82b9e9`, parity-mode `VmRSS` was **42.2–42.8 MiB** (`40.4–40.8 MiB` `RssAnon`) vs
     **20.4 MiB** C++ (`14.2 MiB` `RssAnon`), driven by eager 25,600-slot `PmtTables::pmts`
     (`5.3 MiB`), boxed-absent `Scheduler::adapters` (`860 KiB`), eager per-adapter `Descrambler`
     (`352 KiB × 10`), `TsBuf` (`368 KiB × 10`), `LinuxDvbTuner::read_buf` (`64 KiB × 8`), eager
     `ddci::Fifo` on empty CI slots (`3.59 MiB`), a compiler-inlined `192 KiB` stack slot from
     `Box::new([CcPid::default(); 8192])` in `DataPlane::run` (`208 KiB × 10`), and
     `ms-net::Fifo::ensure_allocated` calling `Vec::resize(10 MiB, 0)` (`+10 MiB` faulted on the
     first TCP `WouldBlock`).
   - After the Phase 6 lazy-allocation pass (`c82b9e9`, Section 6 below):
     - **Local 8-adapter idle (`x86_64` static `musl`):** `VmRSS` dropped **−80.3%** from
       `12.56 MiB` → **`2.47 MiB`** (`RssAnon` `10.62 MiB` → **`0.53 MiB`**, **−95.0%**;
       per-idle-adapter cost `594 KiB` → **`37 KiB`**, `16×` lower), **`4.2×` smaller than C++**
       (`10.37 MiB` `VmRSS` / `4.30 MiB` `RssAnon`).
     - **Main box live parity flags (`8` DVB-S2 tuners + `2` CI slots, CAM `state=2`):** `VmRSS`
       started at **`7.62 MiB`** (`5.61 MiB` `RssAnon`), held **`15.17 MiB`** (`13.16 MiB`
       `RssAnon`, `2.19%` CPU, `0` `ad_decerr`) over 180 s of 2× FTA across 3 exercised tuners,
       and peaked at **`18.47 MiB`** (`16.42 MiB` `RssAnon` / `2.01 MiB` `RssFile`, `2.97%` CPU)
       across **3 simultaneous live streams** (`2×` FTA + `1×` 6.83 Mbps HTTP HD DDCI; `265,401`
       clear ES packets, `0` scrambled, `0` CC errors, `0` `ad_decerr`, `1.848 s` TTC) —
       **−56.4%** vs `bb3e1d0` (`42.4 MiB`) and **below C++ `28dfd78` (`20.4 MiB`)**.
     - **Enigma2 box (`armv7` static `musl`, `diag-log`, `--log-remote`, idle):** `VmRSS` dropped
       **−61.9%** from `7.3 MiB` (`bb3e1d0`) → **`2.78 MiB`** (`2,848 KiB`), preserving
       **`28.4 VCS/s`** total idle wakeups (`CA_poll` `1.0/s`, `main` `10.0/s`, `AD0`/`AD1`/accept
       `1.0–1.3/s`).
2. **CPU (16.09% baseline → 4.23% Phase 4 → 2.57% Phase 5 vs 2.23% C++):**
   - On baseline `aebb474`, a 5 s read-only user/kernel split confirmed the load was **~65–75%
     userspace** (`AD2` single stream: `1.80%` user / `1.00%` sys, `172.7 VCS/s`; `AD8`: `0.60%`
     user / `0.20%` sys; `CI_wr_8`: `0.00%` user / `0.20%` sys).
   - After the 7 hot-path fixes in `ca186fd` (Section 4 below), total CPU dropped
     from **16.09% → 4.23%** (**−73.7% / 3.80×**): active DDCI tuner threads dropped **5.58×**
     (`6.36% → 1.14%`) and **4.44×** (`4.79% → 1.08%`), the 20 Mbps CI reader `AD8` dropped
     **8.65×** (`3.20% → 0.37%`), and `CI_wr_8` dropped to **0.28%**.
   - After the Phase 5 idle-wakeup and active DVB pacing pass (`86a5dcb`..`bb3e1d0`, Section 5
     below), total 2× HD DDCI CPU dropped another **−39.2%** from **4.23% → 2.57%** (**−84.0% /
     6.26×** vs baseline, within **0.34%** of C++'s `2.23%` while serving `+7.6%` higher partner
     bitrate: `10.72 Mbps` vs `9.96 Mbps`):
     - `AD0` (`0.87%`) + `AD2` (`0.84%`) = `1.71%` combined (including built-in 300 ms frontend
       signal polling), vs C++ `AD1` (`0.65%`) + `AD0` (`0.63%`) + `signal` (`0.24%`) = `1.52%`.
     - 20+ Mbps CI reader `AD8` reached **`0.26%`** (slightly below C++ `0.27%`).
     - `main` dropped `2.79×` (`0.67% → 0.24%`, `15.7 VCS/s`), `CA_poll` dropped `11.3×`
       (`0.34% → 0.03%`, `15.4 VCS/s`), and empty CI slot `AD9` dropped `50×` (`50.0 → 1.0 VCS/s`,
       `0.00%` CPU).
     - On deployed production (`diag-log` + `--ddci-capture` + `--cam-recovery`), 1× HD DDCI
       dropped `2.10×` from `3.81%` (`603.8 VCS/s`) on `f2eb487` to `1.81%` (`302.3 VCS/s`) on
       `86a5dcb`, and 2× HD DDCI on one transponder measured `2.33%` (`279.9 VCS/s`) on `bb3e1d0`.
     - On the Enigma2 box (`armv7`, idle), `bb3e1d0` measured **`28.8 VCS/s` total** (`main`
       `10.0/s`, `CA_poll` `2.0/s` down `40×` from `80.2/s`, `AD0`/`AD1`/accept threads `1.0/s`
       each, `7.3 MiB` RSS).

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
rs-bb3e1d0      0       90      1*              0.011*        2906 1*       2.024*        2.024*        0     0                       0
rs-bb3e1d0      2       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-bb3e1d0      8       90      0               0.000         0    0        0.000         0.000         0     0                       0
rs-aebb474-diag 0       45      1*              0.022*        1326 1*       2.020*        2.020*        0     0                       0
rs-aebb474-diag 4       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
rs-aebb474-diag 8       45      45**            1.000**       7546 1**      90.928**      90.928**      0     0                       0
```

- **`*` Initial join sample (not steady-state):** The benchmark started the partner HTTP stream
  1.0 s before sample #1, so `sidcount` was already `1` when polling began (preventing
  `decerr.py`'s `0 → 1` join-grace classifier from masking sample #1). On `rs-aebb474` adapter 0,
  `ad_decerr` was `[5313, 0, 0, 0, ...]` (`time_to_clear = 1.718 s`), on `rs-cpuopt` adapter 0 it
  was `[2411, 0, 0, 0, ...]` (`time_to_clear = 1.460 s`), on `rs-bb3e1d0` adapter 0 it was
  `[2906, 0, 0, 0, ...]` (`time_to_clear = 1.863 s`), and on `rs-aebb474-diag` adapter 0 it was
  `[1326, 0, 0, 0, ...]` (`time_to_clear = 1.030 s`). All remaining steady-state samples
  (**89/89** in Phases 2, 4 & 5, **44/44** in Phase 1) were **`0` (`0.000` steady-state error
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
| Rust `bb3e1d0` parity flags (Phase 5, 180 s) | 1,287,015 | 1,281,074 | **0** | **0** | **0** | 1.863 s |
| Rust `7ceeb4e` `diag-log` (Phase 1, 89 s) | 575,880 | 572,930 | **0** | **0** | **0** | 1.030 s |

**Result:** Exact steady-state decrypt-error and stream-integrity parity with C++ `v2.0.168~28dfd78`
(**0** scrambled packets after clear, **0** CC errors across 4.33 M Rust ES packets vs 1.19 M C++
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

---

## 5. Idle-Wakeup & Active-Pacing CPU Optimization Summary (`86a5dcb`..`bb3e1d0`)

Following Phase 4, kernel wakeup profiling closed almost the entire remaining gap to C++
(`4.23% → 2.57%` vs `2.23%` C++, `25/25` `ms-harness` parity, all 4 `musl` targets green,
stripped static `musl` sizes `2.00–2.29 MiB`):

1. **Event-driven `CA_poll` with `eventfd` (`crates/minisatip/src/dvbca.rs`,
   `crates/ms-ca-drivers/src/en50221/`):** Replaced unconditional `10 ms` (`~111 Hz`) polling with
   `poll(2)` over open CA descriptors plus a Linux `WakeFd` (`CaWake`) up to the 1 s timer
   deadline, guarded against persistent `POLLPRI`/`POLLERR` spins via `service_checked()`, with
   zero-alloc unchanged `DeviceView` comparisons (`CA_poll`: `0.34% → 0.03%` on main box;
   `80.2 → 2.0 VCS/s` on Enigma2).
2. **Coalesced `main` control loop & lazy web snapshots (`crates/minisatip/src/runtime.rs`,
   `ca.rs`, `ddci.rs`):** Raised idle `LOOP_TICK` from `20 ms` to C++ `SELECT_TIMEOUT` (`100 ms`)
   with `EventWake` (`Inbound::Wake`) from data-plane and CA threads (keeping `20 ms` `FAST_TICK`
   for active DVBAPI/deferred sync), moved `web_state()`/`web_decerr()` to HTTP requests only,
   gated `sync_requested_pids()` on `sched.sync_version()`, exposed lock-free
   `DdciHub::sync_version()` (`AtomicUsize`), and coalesced steady-state `Event::TablePackets`
   onto the `100 ms` tick while keeping immediate `< 1 ms` wakeups for 3 s after tune/PID/filter
   changes and unconditionally for DVBAPI (`main`: `0.67% → 0.24%`, `15.7 VCS/s`).
3. **Interruptible idle waits & active DVB threshold pacing (`crates/ms-net/src/sys.rs`,
   `dataplane.rs`, `crates/ms-tuner/src/linux_dvb/`, `crates/minisatip/src/ddci*.rs`,
   `enigma_ddci.rs`):** Added Linux `WakeFd` interruption for idle DVB/CI waits (`1000 ms`), TCP
   accept loops (`1000 ms`), and persistent idle connections (`1000 ms`, dropping idle CI `AD9`
   `50.0 → 1.0 VCS/s` and idle tuners/listeners `5.0 → 1.0 VCS/s`). Aligned active Linux DVB
   partial-read pacing with `udp_threshold + 1 ms` (`26 ms`, guarded by `wait_new_stream` and
   half-buffer checks) and gated hot-loop `SystemTime::now()`, `input_health`, `latest_stats`, and
   `sync_bandwidth()` updates, eliminating `futex`/`poll` ping-pong (`do_sys_poll` `155/300 → 0/300`
   samples on active `AD1`).

---

## 6. Idle-Adapter & `WriteQueue` Memory Trim Summary (`c82b9e9`)

Six targeted allocation fixes cut 8-adapter idle `RssAnon` by **−95.0%** (`10.62 → 0.53 MiB`),
Enigma2 idle `VmRSS` by **−61.9%** (`7.3 → 2.78 MiB`), and live main-box parity peak `VmRSS` by
**−56.4%** (`42.4 → 18.47 MiB` across 3 simultaneous streams with active DDCI + HTTP, below C++'s
`20.4 MiB`), with `25/25` `ms-harness` parity and zero CPU regression:

1. **Lazy `PmtTables::pmts` growth (`crates/ms-sched/src/pmt.rs`):** Start `pmts` empty and grow
   on demand in `pmt_add` up to `MAX_PMT` (reusing freed slots first) instead of eagerly
   allocating 25,600 `Pmt` slots (`~5.3 MiB`) at startup.
2. **Boxed adapter & stream slot tables (`crates/ms-sched/src/lib.rs`,
   `crates/ms-net/src/session.rs`):** Store `Vec<Option<Box<Adapter>>>` and
   `Vec<Option<Box<Stream>>>` so unoccupied slots cost one pointer (`~0.85 MiB` saved).
3. **Lazy per-adapter & DDCI buffers (`crates/ms-ca-drivers/src/descramble/pipeline.rs`,
   `crates/ms-tuner/src/tuner.rs`, `crates/ms-tuner/src/linux_dvb/backend.rs`,
   `crates/ms-net/src/dataplane.rs`, `crates/ms-ca-drivers/src/ddci/`):** Allocate `Descrambler`
   `pid_pmt`/`pids` (`352 KiB`/adapter), `TsBuf` (`368 KiB`), `LinuxDvbTuner::{read_buf, partial}`
   (`64 KiB`), and `ddci::Fifo` (`3.59 MiB`) lazily on first use; release `TsBuf`, Linux DVB read
   buffers, and idle DDCI FIFOs on `standby` / empty `reset_output_fifo`.
4. **Demand-paged `WriteQueue` FIFO with drain rewind (`crates/ms-net/src/fifo.rs`,
   `crates/ms-net/src/writeq.rs`):** Replace `Vec::resize(capacity, 0)` (which `memset`-faulted
   all `10 MiB` on the first TCP `WouldBlock`) with `alloc_zeroed` `vec![0; capacity]`, and call
   `Fifo::reset_if_empty()` on empty drain to rewind cursors to offset `0` and release bursts
   exceeding `256 KiB`.
5. **Cold out-of-line 8192-entry heap helpers (`crates/ms-net/src/dataplane.rs`,
   `crates/ms-ca-drivers/src/descramble/pipeline.rs`, `crates/ms-ca-drivers/src/ddci/mod.rs`):**
   Move `Box::new([...; 8192])` array literals into `#[cold] #[inline(never)]` heap helpers,
   eliminating a `192 KiB` stack slot on entry to `DataPlane::run` (`208 KiB → 12 KiB` per idle
   `AD*` thread).
6. **Manifest hygiene (`crates/ms-srt/Cargo.toml`):** Dropped unused `ms-log` and gated `libc`
   behind feature `srt` (`srt = ["dep:libc"]`), eliminating the last workspace manifest warnings.
