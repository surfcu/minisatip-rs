//! Zero-dependency Prometheus text exposition (0.0.4) for `GET /metrics`.

use std::fmt::Write as _;
use std::time::SystemTime;

use ms_tuner::SignalStatus;

use crate::web::{
    ADAPTER_CI, ADAPTER_DVB, ADAPTER_NETCV, ADAPTER_SATIP, AdapterState, CaDeviceState, KeyState,
    StreamState, WebConfig, WebSnapshot,
};

/// Prometheus text exposition content type.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Renders `state` in Prometheus 0.0.4 text exposition format.
pub fn render(config: &WebConfig, state: &WebSnapshot, now: SystemTime) -> String {
    let mut out = String::with_capacity(2048);

    // Build and runtime metrics.
    write_header(
        &mut out,
        "minisatip_build_info",
        "Build and application identity.",
        "gauge",
    );
    out.push_str("minisatip_build_info{version=\"");
    push_label(&mut out, &config.version);
    out.push_str("\",name=\"");
    push_label(&mut out, &config.name_app);
    out.push_str("\"} 1\n");

    let uptime = state
        .runtime
        .start_time
        .and_then(|start| now.duration_since(start).ok())
        .map_or(0, |d| d.as_secs());
    write_scalar(
        &mut out,
        "minisatip_uptime_seconds",
        "Process uptime in seconds.",
        "gauge",
        uptime,
    );

    let adapters: Vec<(usize, &AdapterState)> = state
        .adapters
        .iter()
        .enumerate()
        .filter(|(_, ad)| ad.present)
        .collect();
    let streams: Vec<(usize, &StreamState)> = state
        .streams
        .iter()
        .enumerate()
        .filter(|(_, st)| st.enabled)
        .collect();
    let ca_devices: Vec<(usize, &CaDeviceState)> = state
        .ca
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| slot.as_ref().map(|ca| (id, ca)))
        .collect();
    let active_keys: Vec<(usize, &KeyState)> = state
        .keys
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| slot.as_ref().filter(|k| k.enabled != 0).map(|k| (id, k)))
        .collect();

    // Global summary gauges.
    write_scalar(
        &mut out,
        "minisatip_adapters_present",
        "Number of discovered adapter slots.",
        "gauge",
        adapters.len(),
    );
    write_scalar(
        &mut out,
        "minisatip_adapters_enabled",
        "Number of enabled adapters.",
        "gauge",
        adapters.iter().filter(|(_, ad)| ad.enabled).count(),
    );
    write_scalar(
        &mut out,
        "minisatip_streams_active",
        "Number of active client streams.",
        "gauge",
        streams.len(),
    );
    write_scalar(
        &mut out,
        "minisatip_streams_playing",
        "Number of playing client streams.",
        "gauge",
        streams.iter().filter(|(_, st)| st.play).count(),
    );
    write_scalar(
        &mut out,
        "minisatip_ca_devices",
        "Number of known CA slots.",
        "gauge",
        ca_devices.len(),
    );
    write_scalar(
        &mut out,
        "minisatip_keys_active",
        "Number of active DVBAPI key slots.",
        "gauge",
        active_keys.len(),
    );

    // Process bandwidth counters.
    let bw = &state.bandwidth;
    write_scalar(
        &mut out,
        "minisatip_bandwidth_tx_bytes_per_second",
        "Output throughput in bytes per second from the last folded window.",
        "gauge",
        bw.bw.max(0).saturating_mul(1024),
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_rx_bytes_per_second",
        "Demux/adapter input throughput in bytes per second from the last folded window.",
        "gauge",
        bw.dmx.max(0).saturating_mul(1024),
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_tx_bytes_total",
        "Total output bytes written since startup.",
        "counter",
        bw.tbw.max(0).saturating_mul(1_024_576),
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_window_reads",
        "Adapter read calls in the last folded 1s window.",
        "gauge",
        bw.reads,
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_window_writes",
        "Output write calls in the last folded 1s window.",
        "gauge",
        bw.writes,
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_window_failed_writes",
        "Failed output write calls in the last folded 1s window.",
        "gauge",
        bw.fwrites,
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_window_buffered_bytes",
        "Bytes queued into output FIFOs in the last folded 1s window.",
        "gauge",
        bw.buffered.max(0),
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_window_dropped_bytes",
        "Bytes dropped due to backpressure in the last folded 1s window.",
        "gauge",
        bw.dropped.max(0),
    );
    write_scalar(
        &mut out,
        "minisatip_bandwidth_read_microseconds",
        "Average microseconds per adapter read in the last folded 1s window.",
        "gauge",
        bw.ns_read.max(0),
    );

    if !adapters.is_empty() {
        write_adapter_metrics(&mut out, &adapters);
    }
    if !streams.is_empty() {
        write_stream_metrics(&mut out, &streams);
    }
    if !ca_devices.is_empty() {
        write_ca_metrics(&mut out, &ca_devices);
    }
    if !active_keys.is_empty() {
        write_key_metrics(&mut out, &active_keys);
    }

    out
}

fn write_adapter_metrics(out: &mut String, adapters: &[(usize, &AdapterState)]) {
    write_adapter_family(
        out,
        "minisatip_adapter_enabled",
        "Whether the adapter is enabled (1) or closed/idle (0).",
        "gauge",
        adapters,
        |ad| i64::from(ad.enabled),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_streams",
        "Active streams attached to this adapter.",
        "gauge",
        adapters,
        |ad| i64::from(ad.sid_count.max(0)),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_frequency_khz",
        "Currently tuned frequency in kHz.",
        "gauge",
        adapters,
        |ad| i64::from(ad.freq.max(0)),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_signal_strength",
        "Frontend signal strength.",
        "gauge",
        adapters,
        |ad| i64::from(ad.strength),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_signal_snr",
        "Frontend signal-to-noise ratio.",
        "gauge",
        adapters,
        |ad| i64::from(ad.snr),
    );
    if adapters
        .iter()
        .any(|(_, ad)| ad.db != SignalStatus::DB_UNKNOWN)
    {
        write_header(
            out,
            "minisatip_adapter_signal_db",
            "Frontend SNR in dB when reported.",
            "gauge",
        );
        for &(aid, ad) in adapters {
            if ad.db != SignalStatus::DB_UNKNOWN {
                let _ = writeln!(
                    out,
                    "minisatip_adapter_signal_db{{adapter=\"{aid}\",type=\"{}\"}} {}.{}",
                    adapter_type_label(ad.kind),
                    ad.db / 10,
                    ad.db % 10
                );
            }
        }
    }
    write_adapter_family(
        out,
        "minisatip_adapter_ber",
        "Frontend bit error rate.",
        "gauge",
        adapters,
        |ad| i64::from(ad.ber),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_pids",
        "Active PID filters on this adapter.",
        "gauge",
        adapters,
        |ad| ad.pids.len() as i64,
    );
    write_adapter_family(
        out,
        "minisatip_adapter_pmts_running",
        "Running PMTs tracked on this adapter.",
        "gauge",
        adapters,
        |ad| ad.pmts.iter().filter(|pmt| pmt.running).count() as i64,
    );
    write_adapter_family(
        out,
        "minisatip_adapter_cc_errors_total",
        "MPEG-TS continuity counter errors across active PIDs.",
        "counter",
        adapters,
        |ad| i64::from(ad.ccerr.max(0)),
    );
    write_adapter_family(
        out,
        "minisatip_adapter_decrypt_errors_total",
        "Scrambled packets remaining after decryption.",
        "counter",
        adapters,
        |ad| i64::from(ad.decerr.max(0)),
    );
}

fn write_adapter_family(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    adapters: &[(usize, &AdapterState)],
    value: impl Fn(&AdapterState) -> i64,
) {
    write_header(out, name, help, kind);
    for &(aid, ad) in adapters {
        let _ = writeln!(
            out,
            "{name}{{adapter=\"{aid}\",type=\"{}\"}} {}",
            adapter_type_label(ad.kind),
            value(ad)
        );
    }
}

fn write_stream_metrics(out: &mut String, streams: &[(usize, &StreamState)]) {
    write_stream_family(
        out,
        "minisatip_stream_playing",
        "Whether the stream is currently playing (1) or paused/setup (0).",
        "gauge",
        streams,
        |st| i64::from(st.play),
    );
    write_stream_family(
        out,
        "minisatip_stream_pids",
        "PIDs routed to this stream.",
        "gauge",
        streams,
        |st| st.pids.len() as i64,
    );
    write_stream_family(
        out,
        "minisatip_stream_buffered_bytes",
        "Bytes queued in the stream output buffer.",
        "gauge",
        streams,
        |st| i64::from(st.buffered.max(0)),
    );
    write_stream_family(
        out,
        "minisatip_stream_overflow_bytes",
        "Output socket overflow counter for this stream.",
        "gauge",
        streams,
        |st| i64::from(st.overflow.max(0)),
    );
}

fn write_stream_family(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    streams: &[(usize, &StreamState)],
    value: impl Fn(&StreamState) -> i64,
) {
    write_header(out, name, help, kind);
    for &(sid, st) in streams {
        let _ = write!(
            out,
            "{name}{{stream=\"{sid}\",adapter=\"{}\",protocol=\"",
            st.adapter
        );
        push_label(out, &st.protocol);
        let _ = writeln!(out, "\"}} {}", value(st));
    }
}

fn write_ca_metrics(out: &mut String, ca_devices: &[(usize, &CaDeviceState)]) {
    write_ca_family(
        out,
        "minisatip_ca_enabled",
        "Whether the CA slot is enabled (1) or disabled (0).",
        "gauge",
        ca_devices,
        |ca| i64::from(ca.enabled != 0),
    );
    write_ca_family(
        out,
        "minisatip_ca_state",
        "CA slot state (0=inactive, 1=active, 2=initialized).",
        "gauge",
        ca_devices,
        |ca| i64::from(ca.state),
    );
    write_ca_family(
        out,
        "minisatip_ca_caids",
        "Number of CAIDs advertised by the CAM.",
        "gauge",
        ca_devices,
        |ca| ca.caids.len() as i64,
    );
    write_ca_family(
        out,
        "minisatip_ca_mmi_open",
        "Whether an MMI page is currently open on the CAM (1) or not (0).",
        "gauge",
        ca_devices,
        |ca| i64::from(ca.mmi.as_ref().is_some_and(|mmi| mmi.open)),
    );
}

fn write_ca_family(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    ca_devices: &[(usize, &CaDeviceState)],
    value: impl Fn(&CaDeviceState) -> i64,
) {
    write_header(out, name, help, kind);
    for &(cid, ca) in ca_devices {
        let _ = write!(out, "{name}{{ca=\"{cid}\",name=\"");
        push_label(out, &ca.ci_name);
        let _ = writeln!(out, "\"}} {}", value(ca));
    }
}

fn write_key_metrics(out: &mut String, keys: &[(usize, &KeyState)]) {
    write_key_family(
        out,
        "minisatip_key_ecm_time_ms",
        "Last ECM response time in milliseconds for an active DVBAPI key.",
        "gauge",
        keys,
        |key| i64::from(key.ecmtime.max(0)),
    );
    write_key_family(
        out,
        "minisatip_key_hops",
        "Hop count reported for an active DVBAPI key.",
        "gauge",
        keys,
        |key| i64::from(key.hops.max(0)),
    );
}

fn write_key_family(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    keys: &[(usize, &KeyState)],
    value: impl Fn(&KeyState) -> i64,
) {
    write_header(out, name, help, kind);
    for &(kid, key) in keys {
        let _ = write!(
            out,
            "{name}{{key=\"{kid}\",adapter=\"{}\",protocol=\"",
            key.adapter
        );
        push_label(out, &key.protocol);
        let _ = writeln!(out, "\"}} {}", value(key));
    }
}

fn write_header(out: &mut String, name: &str, help: &str, kind: &str) {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
}

fn write_scalar(
    out: &mut String,
    name: &str,
    help: &str,
    kind: &str,
    value: impl std::fmt::Display,
) {
    write_header(out, name, help, kind);
    let _ = writeln!(out, "{name} {value}");
}

fn adapter_type_label(kind: i32) -> &'static str {
    match kind {
        ADAPTER_DVB => "dvb",
        ADAPTER_SATIP => "satip",
        ADAPTER_NETCV => "netcv",
        ADAPTER_CI => "ci",
        _ => "unknown",
    }
}

/// Escapes Prometheus label values (`\`, `"`, and `\n`; strips `\r`).
fn push_label(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
}
