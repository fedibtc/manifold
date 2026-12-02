//! LAB ONLY (manifold `scripts/mg-network-lab`), never shipped: counts each
//! guardian P2P frame by message kind and exact size, and exports the QUIC
//! counters of each Iroh 1.0 P2P connection, so the lab can split
//! `peer_transport_bytes_total` into its parts.
#![allow(clippy::disallowed_types)]

use std::sync::LazyLock;

use fedimint_metrics::prometheus::{IntGaugeVec, register_int_gauge_vec_with_registry};
use fedimint_metrics::{REGISTRY, opts, register_int_counter_vec_with_registry};
use fedimint_metrics::prometheus::IntCounterVec;

static FRAMES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec_with_registry!(
        opts!("lab_p2p_frames_total", "LAB: P2P frames by kind and size"),
        &["direction", "kind", "size"],
        REGISTRY
    )
    .unwrap()
});

static QUIC: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    register_int_gauge_vec_with_registry!(
        opts!("lab_quic", "LAB: cumulative QUIC counters per P2P connection"),
        &["conn", "remote", "path", "dir", "stat"],
        REGISTRY
    )
    .unwrap()
});

const UNIT_MESSAGES: [&str; 7] = [
    "NewUnit",
    "RequestCoord",
    "ResponseCoord",
    "RequestParents",
    "ResponseParents",
    "RequestNewest",
    "ResponseNewest",
];
const ALERT_MESSAGES: [&str; 3] = ["ForkAlert", "RmcMessage", "AlertRequest"];

/// The kind of a bincode- or consensus-encoded `P2PMessage`.
fn classify(bytes: &[u8]) -> String {
    let Some(variant) = bytes.get(..4) else {
        return "short".to_owned();
    };
    // Bincode starts with a little-endian u32 variant, so its first four
    // bytes are a small number. The consensus encoding starts with a BigSize
    // variant and then the BigSize length of a body that is never empty.
    let bincode = variant[1..] == [0, 0, 0];
    let (variant, body) = if bincode {
        // `Aleph(Vec<u8>)`: a u64 length, then SCALE `NetworkData`.
        (u64::from(variant[0]), 12)
    } else {
        let mut at = 0;
        let mut big_size = || -> Option<u64> {
            let first = *bytes.get(at)?;
            let (len, value) = match first {
                0xfd => (3, u64::from(u16::from_be_bytes(bytes.get(at + 1..at + 3)?.try_into().ok()?))),
                0xfe => (5, u64::from(u32::from_be_bytes(bytes.get(at + 1..at + 5)?.try_into().ok()?))),
                0xff => (9, u64::from_be_bytes(bytes.get(at + 1..at + 9)?.try_into().ok()?)),
                small => (1, u64::from(small)),
            };
            at += len;
            Some(value)
        };
        let Some(variant) = big_size() else {
            return "short".to_owned();
        };
        // `Aleph(Vec<u8>)`: the variant body length, then the vector length.
        let _ = big_size();
        let _ = big_size();
        (variant, at)
    };
    let encoding = if bincode { "" } else { "c_" };
    let kind = match variant {
        0 => match (bytes.get(body), bytes.get(body + 1)) {
            (Some(0), Some(sub)) => format!(
                "aleph_{}",
                UNIT_MESSAGES.get(usize::from(*sub)).unwrap_or(&"unit_unknown")
            ),
            (Some(1), Some(sub)) => format!(
                "aleph_alert_{}",
                ALERT_MESSAGES.get(usize::from(*sub)).unwrap_or(&"unknown")
            ),
            _ => "aleph_unknown".to_owned(),
        },
        1 => "session_signature".to_owned(),
        2 => "session_index".to_owned(),
        3 => "signed_session_outcome".to_owned(),
        4 => "checksum".to_owned(),
        5 => "dkg_g1".to_owned(),
        6 => "dkg_g2".to_owned(),
        7 => "encodable".to_owned(),
        8 if bincode => "default".to_owned(),
        other => format!("variant_{other}"),
    };
    format!("{encoding}{kind}")
}

pub fn record_frame(direction: &str, bytes: &[u8]) {
    FRAMES
        .with_label_values(&[direction, &classify(bytes), &bytes.len().to_string()])
        .inc();
}

fn set_side(
    conn: &str,
    remote: &str,
    path: &str,
    dir: &str,
    udp: &iroh_next::endpoint::UdpStats,
    frames: &iroh_next::endpoint::FrameStats,
) {
    let stats: [(&str, u64); 29] = [
        ("udp_datagrams", udp.datagrams),
        ("udp_bytes", udp.bytes),
        ("f_acks", frames.acks),
        ("f_path_acks", frames.path_acks),
        ("f_ack_frequency", frames.ack_frequency),
        ("f_immediate_ack", frames.immediate_ack),
        ("f_crypto", frames.crypto),
        ("f_ping", frames.ping),
        ("f_stream", frames.stream),
        ("f_max_data", frames.max_data),
        ("f_max_stream_data", frames.max_stream_data),
        ("f_max_streams_uni", frames.max_streams_uni),
        ("f_max_streams_bidi", frames.max_streams_bidi),
        ("f_streams_blocked_uni", frames.streams_blocked_uni),
        ("f_new_connection_id", frames.new_connection_id),
        ("f_path_new_connection_id", frames.path_new_connection_id),
        ("f_retire_connection_id", frames.retire_connection_id),
        ("f_path_retire_connection_id", frames.path_retire_connection_id),
        ("f_path_challenge", frames.path_challenge),
        ("f_path_response", frames.path_response),
        ("f_observed_addr", frames.observed_addr),
        ("f_path_abandon", frames.path_abandon),
        ("f_path_status_available", frames.path_status_available),
        ("f_path_status_backup", frames.path_status_backup),
        ("f_max_path_id", frames.max_path_id),
        ("f_add_address", frames.add_address),
        ("f_reach_out", frames.reach_out),
        ("f_remove_address", frames.remove_address),
        ("f_reset_stream", frames.reset_stream),
    ];
    for (stat, value) in stats {
        QUIC.with_label_values(&[conn, remote, path, dir, stat])
            .set(i64::try_from(value).unwrap_or(i64::MAX));
    }
}

pub fn record_quic(connection: &iroh_next::endpoint::Connection) {
    let conn = connection.stable_id().to_string();
    let remote: String = connection.remote_id().to_string().chars().take(10).collect();
    let stats = connection.stats();
    set_side(&conn, &remote, "all", "tx", &stats.udp_tx, &stats.frame_tx);
    set_side(&conn, &remote, "all", "rx", &stats.udp_rx, &stats.frame_rx);
    for (stat, value) in [
        ("sent_packets", stats.sent_packets),
        ("lost_packets", stats.lost_packets),
        ("lost_bytes", stats.lost_bytes),
    ] {
        QUIC.with_label_values(&[&conn, &remote, "all", "tx", stat])
            .set(i64::try_from(value).unwrap_or(i64::MAX));
    }
    for path in connection.paths().iter() {
        let kind = if path.is_relay() {
            "relay"
        } else if path.is_ip() {
            "ip"
        } else {
            "other"
        };
        let label = format!("{kind}-{:?}", path.id());
        let path_stats = path.stats();
        set_side(&conn, &remote, &label, "tx", &path_stats.udp_tx, &path_stats.frame_tx);
        set_side(&conn, &remote, &label, "rx", &path_stats.udp_rx, &path_stats.frame_rx);
    }
}

/// LAB knob: `LAB_ACK_FREQ=<ack-eliciting threshold>:<max_ack_delay ms>` asks
/// P2P peers to acknowledge less often (QUIC ACK frequency extension).
pub fn ack_frequency() -> Option<iroh_next::endpoint::AckFrequencyConfig> {
    let value = std::env::var("LAB_ACK_FREQ").ok()?;
    let (threshold, delay_ms) = value.split_once(':')?;
    let mut config = iroh_next::endpoint::AckFrequencyConfig::default();
    config.ack_eliciting_threshold(iroh_next::endpoint::VarInt::from_u32(threshold.parse().ok()?));
    config.max_ack_delay(Some(std::time::Duration::from_millis(delay_ms.parse().ok()?)));
    tracing::info!(%value, "LAB: P2P ACK frequency set");
    Some(config)
}

static DATA_PROVIDER: LazyLock<IntCounterVec> = LazyLock::new(|| {
    register_int_counter_vec_with_registry!(
        opts!("lab_data_provider_total", "LAB: why the data provider returned or woke up"),
        &["event"],
        REGISTRY
    )
    .unwrap()
});

/// Count a data provider decision, such as why it did not wait for the idle
/// round delay.
pub fn record_data_provider(event: &str) {
    DATA_PROVIDER.with_label_values(&[event]).inc();
}
