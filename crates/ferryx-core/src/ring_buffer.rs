//! Pure sequence-number, byte-offset, and `ReplayGap` calculation kernel
//! extracted from `src-tauri/src/terminal/output_hub.rs`.

use std::fmt;

#[cfg(all(feature = "serde", not(kani)))]
use serde::{Deserialize, Serialize};

/// Describes a discontinuity in replayed output where chunks requested after
/// `requested_after_sequence` were already evicted before `available_from_sequence`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(all(feature = "serde", not(kani)), derive(Serialize, Deserialize))]
pub struct ReplayGap {
    pub requested_after_sequence: u64,
    pub available_from_sequence: u64,
}

impl ReplayGap {
    /// Computes a [`ReplayGap`] when a consumer asks for chunks strictly after
    /// `requested_after_sequence` while the oldest retained chunk is
    /// `available_from_sequence`.
    pub fn compute(requested_after_sequence: u64, available_from_sequence: u64) -> Option<Self> {
        if requested_after_sequence < available_from_sequence.saturating_sub(1) {
            Some(Self {
                requested_after_sequence,
                available_from_sequence,
            })
        } else {
            None
        }
    }

    /// Validates that the gap range is well-formed relative to `next_sequence`.
    pub fn validate(&self, next_sequence: u64) -> Result<(), ReplayGapError> {
        if self.requested_after_sequence >= self.available_from_sequence {
            return Err(ReplayGapError::InvalidRange {
                requested: self.requested_after_sequence,
                available: self.available_from_sequence,
            });
        }
        if self.available_from_sequence > next_sequence {
            return Err(ReplayGapError::ExceedsNextSequence {
                available: self.available_from_sequence,
                next_sequence,
            });
        }
        Ok(())
    }
}

/// Errors produced when validating a [`ReplayGap`] or chunk sequence progression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayGapError {
    InvalidRange { requested: u64, available: u64 },
    ExceedsNextSequence { available: u64, next_sequence: u64 },
}

impl fmt::Display for ReplayGapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange {
                requested,
                available,
            } => write!(
                f,
                "invalid replay gap range: requested_after_sequence {requested} >= available_from_sequence {available}"
            ),
            Self::ExceedsNextSequence {
                available,
                next_sequence,
            } => write!(
                f,
                "replay gap available_from_sequence {available} exceeds next_sequence {next_sequence}"
            ),
        }
    }
}

impl std::error::Error for ReplayGapError {}

/// Errors produced when validating a sequence of ring-buffer chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RingSequenceError {
    InvalidNextSequence(u64),
    InvalidChunkSequence(u64),
    ChunkSequenceExceedsNextSequence { sequence: u64, next_sequence: u64 },
    ChunkSequenceNotMonotonic { sequence: u64, previous: u64 },
    RetainedBytesExceedCapacity { actual: usize, capacity: usize },
}

impl fmt::Display for RingSequenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNextSequence(v) => {
                write!(f, "next_sequence must be greater than 0, got {v}")
            }
            Self::InvalidChunkSequence(v) => {
                write!(f, "chunk sequence must be greater than 0, got {v}")
            }
            Self::ChunkSequenceExceedsNextSequence {
                sequence,
                next_sequence,
            } => write!(
                f,
                "chunk sequence {sequence} exceeds or equals next_sequence {next_sequence}"
            ),
            Self::ChunkSequenceNotMonotonic { sequence, previous } => {
                write!(
                    f,
                    "chunk sequences must be strictly increasing: {sequence} <= {previous}"
                )
            }
            Self::RetainedBytesExceedCapacity { actual, capacity } => write!(
                f,
                "retained chunks byte size ({actual} bytes) exceeds capacity ({capacity} bytes)"
            ),
        }
    }
}

impl std::error::Error for RingSequenceError {}

/// Validates a single chunk sequence number against the previous chunk and `next_sequence`.
pub fn validate_chunk_sequence(
    sequence: u64,
    prev_sequence: u64,
    next_sequence: u64,
) -> Result<(), RingSequenceError> {
    if next_sequence == 0 {
        return Err(RingSequenceError::InvalidNextSequence(0));
    }
    if sequence == 0 {
        return Err(RingSequenceError::InvalidChunkSequence(0));
    }
    if sequence >= next_sequence {
        return Err(RingSequenceError::ChunkSequenceExceedsNextSequence {
            sequence,
            next_sequence,
        });
    }
    if sequence <= prev_sequence {
        return Err(RingSequenceError::ChunkSequenceNotMonotonic {
            sequence,
            previous: prev_sequence,
        });
    }
    Ok(())
}

/// Computes how many front chunks must be evicted so `total_bytes <= capacity`,
/// returning `(evict_count, remaining_bytes)`.
pub fn plan_ring_eviction(chunk_lens: &[usize], capacity: usize) -> (usize, usize) {
    let mut total = 0usize;
    for &len in chunk_lens {
        total = total.saturating_add(len);
    }
    let mut evict = 0usize;
    while total > capacity && evict < chunk_lens.len() {
        total = total.saturating_sub(chunk_lens[evict]);
        evict += 1;
    }
    (evict, total)
}

/// Computes the inclusive byte range `[start, end)` for a slice of chunk lengths
/// within a contiguous replay buffer.
pub fn chunk_byte_offset(chunk_lens: &[usize], index: usize) -> Option<(usize, usize)> {
    let &len = chunk_lens.get(index)?;
    let mut start = 0usize;
    for &prev in &chunk_lens[..index] {
        start = start.checked_add(prev)?;
    }
    let end = start.checked_add(len)?;
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_gap_computation_boundary() {
        assert_eq!(ReplayGap::compute(5, 6), None);
        assert_eq!(ReplayGap::compute(6, 6), None);
        assert_eq!(ReplayGap::compute(0, 1), None);
        assert_eq!(ReplayGap::compute(0, 0), None);
        assert_eq!(
            ReplayGap::compute(4, 6),
            Some(ReplayGap {
                requested_after_sequence: 4,
                available_from_sequence: 6,
            })
        );
    }

    #[test]
    fn replay_gap_validation() {
        let valid = ReplayGap {
            requested_after_sequence: 2,
            available_from_sequence: 5,
        };
        assert_eq!(valid.validate(5), Ok(()));
        assert_eq!(valid.validate(10), Ok(()));

        let inverted = ReplayGap {
            requested_after_sequence: 5,
            available_from_sequence: 5,
        };
        assert!(matches!(
            inverted.validate(10),
            Err(ReplayGapError::InvalidRange {
                requested: 5,
                available: 5
            })
        ));

        let beyond = ReplayGap {
            requested_after_sequence: 2,
            available_from_sequence: 11,
        };
        assert!(matches!(
            beyond.validate(10),
            Err(ReplayGapError::ExceedsNextSequence {
                available: 11,
                next_sequence: 10
            })
        ));
    }

    #[test]
    fn ring_eviction_and_offsets() {
        let lens = [40usize, 50, 30];
        assert_eq!(plan_ring_eviction(&lens, 120), (0, 120));
        assert_eq!(plan_ring_eviction(&lens, 80), (1, 80));
        assert_eq!(plan_ring_eviction(&lens, 30), (2, 30));
        assert_eq!(plan_ring_eviction(&lens, 10), (3, 0));

        assert_eq!(chunk_byte_offset(&lens, 0), Some((0, 40)));
        assert_eq!(chunk_byte_offset(&lens, 1), Some((40, 90)));
        assert_eq!(chunk_byte_offset(&lens, 2), Some((90, 120)));
        assert_eq!(chunk_byte_offset(&lens, 3), None);
    }

    #[test]
    fn chunk_sequence_validation() {
        assert_eq!(validate_chunk_sequence(1, 0, 2), Ok(()));
        assert_eq!(validate_chunk_sequence(5, 4, 6), Ok(()));
        assert!(matches!(
            validate_chunk_sequence(0, 0, 2),
            Err(RingSequenceError::InvalidChunkSequence(0))
        ));
        assert!(matches!(
            validate_chunk_sequence(1, 0, 0),
            Err(RingSequenceError::InvalidNextSequence(0))
        ));
        assert!(matches!(
            validate_chunk_sequence(3, 3, 5),
            Err(RingSequenceError::ChunkSequenceNotMonotonic {
                sequence: 3,
                previous: 3
            })
        ));
        assert!(matches!(
            validate_chunk_sequence(5, 3, 5),
            Err(RingSequenceError::ChunkSequenceExceedsNextSequence {
                sequence: 5,
                next_sequence: 5
            })
        ));
    }
}
