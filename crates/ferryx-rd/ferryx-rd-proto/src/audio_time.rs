//! Optional audio source-time prefix, applied to the reassembled audio payload.
//! The timestamp uses the host session origin, exactly like TimestampStats::capture_us.
use crate::Capabilities;

pub fn audio_source_prefix(payload: &[u8], capture_us: u64, capabilities: Capabilities) -> Vec<u8> {
    let mut output = Vec::new();
    write_audio_source_prefix_into(payload, capture_us, capabilities, &mut output);
    output
}

/// Writes `payload` (prefixed with big-endian `capture_us` when `AUDIO_SOURCE_TIME`
/// is negotiated) into caller-owned `out`, clearing any previous bytes so steady-state
/// callers avoid per-frame heap allocations.
pub fn write_audio_source_prefix_into(
    payload: &[u8],
    capture_us: u64,
    capabilities: Capabilities,
    out: &mut Vec<u8>,
) {
    out.clear();
    if capabilities.contains(Capabilities::AUDIO_SOURCE_TIME) {
        out.reserve(payload.len() + 8);
        out.extend_from_slice(&capture_us.to_be_bytes());
    } else {
        out.reserve(payload.len());
    }
    out.extend_from_slice(payload);
}

pub fn split_audio_source_time(
    payload: &[u8],
    capabilities: Capabilities,
) -> Option<(Option<u64>, &[u8])> {
    if capabilities.contains(Capabilities::AUDIO_SOURCE_TIME) {
        let timestamp = u64::from_be_bytes(payload.get(..8)?.try_into().ok()?);
        Some((Some(timestamp), &payload[8..]))
    } else {
        Some((None, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timestamp_prefix_is_negotiated_independently_of_codec() {
        for caps in [
            Capabilities::empty(),
            Capabilities::AUDIO_OPUS,
            Capabilities::AUDIO_SOURCE_TIME,
            Capabilities::AUDIO_OPUS | Capabilities::AUDIO_SOURCE_TIME,
        ] {
            let encoded = audio_source_prefix(&[1, 2, 3], 123456, caps);
            let (time, data) = split_audio_source_time(&encoded, caps).unwrap();
            assert_eq!(data, &[1, 2, 3]);
            assert_eq!(
                time,
                caps.contains(Capabilities::AUDIO_SOURCE_TIME)
                    .then_some(123456)
            );
            if !caps.contains(Capabilities::AUDIO_SOURCE_TIME) {
                assert_eq!(encoded, [1, 2, 3]);
            }
        }
        assert!(split_audio_source_time(&[0; 7], Capabilities::AUDIO_SOURCE_TIME).is_none());
    }

    #[test]
    fn write_audio_source_prefix_into_reuses_capacity_and_matches_allocating_helper() {
        let mut scratch = Vec::with_capacity(64);
        let initial_cap = scratch.capacity();
        for caps in [
            Capabilities::empty(),
            Capabilities::AUDIO_OPUS,
            Capabilities::AUDIO_SOURCE_TIME,
            Capabilities::AUDIO_OPUS | Capabilities::AUDIO_SOURCE_TIME,
        ] {
            write_audio_source_prefix_into(&[1, 0xf4, 0xff, 0xfe], 987_654, caps, &mut scratch);
            assert_eq!(
                scratch,
                audio_source_prefix(&[1, 0xf4, 0xff, 0xfe], 987_654, caps)
            );
            assert_eq!(scratch.capacity(), initial_cap);
        }
    }
}
