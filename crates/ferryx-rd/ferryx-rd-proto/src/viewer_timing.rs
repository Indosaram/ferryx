use crate::{
    codec::{push_u64_be, Decoder},
    CodecError, WireCodec,
};

/// How long the viewer held one frame, so the host can tell viewer delay from network delay.
/// Integers are big-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerTimingReport {
    pub frame_id: u64,
    /// Time the received frame waited for the decoder.
    pub decode_wait_us: u64,
    /// Time the decoded frame was held before it was presented.
    pub presentation_hold_us: u64,
}

impl ViewerTimingReport {
    pub const SIZE: usize = 24;
}

impl WireCodec for ViewerTimingReport {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::with_capacity(Self::SIZE);
        push_u64_be(&mut output, self.frame_id);
        push_u64_be(&mut output, self.decode_wait_us);
        push_u64_be(&mut output, self.presentation_hold_us);
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let frame_id = decoder.u64_be("viewer timing frame ID")?;
        let decode_wait_us = decoder.u64_be("viewer timing decode wait")?;
        let presentation_hold_us = decoder.u64_be("viewer timing presentation hold")?;
        decoder.finish("viewer timing report")?;
        Ok(Self {
            frame_id,
            decode_wait_us,
            presentation_hold_us,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::assert_exact_codec;

    #[test]
    fn viewer_timing_report_round_trips_in_big_endian() {
        let report = ViewerTimingReport {
            frame_id: 0x0102_0304_0506_0708,
            decode_wait_us: 2,
            presentation_hold_us: u64::MAX,
        };
        assert_exact_codec(&report);
        let wire = report.encode().unwrap();
        assert_eq!(wire.len(), ViewerTimingReport::SIZE);
        assert_eq!(wire[..8], [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(wire[8..16], [0, 0, 0, 0, 0, 0, 0, 2]);
    }
}
