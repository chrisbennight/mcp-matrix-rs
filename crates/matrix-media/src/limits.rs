//! Bounds applied to every ingest.
//!
//! These exist because this crate decodes media supplied by a caller. Decoder formats
//! are complex, and an unbounded decode is a denial-of-service vector even when the
//! decoder is sound: a small input can declare enormous dimensions or duration.
//!
//! Every bound is enforced before or during decode, never only after.

use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LimitError {
    #[error("source is {actual} bytes, limit is {limit}")]
    SourceTooLarge { actual: u64, limit: u64 },

    #[error("normalized output would be {actual} frames, the decode memory holds {limit}")]
    TooManyFrames { actual: u64, limit: u64 },

    #[error("one {frame_bytes}-byte frame exceeds the {limit}-byte normalized ceiling")]
    FrameExceedsMemoryCeiling { frame_bytes: usize, limit: u64 },

    #[error("decode exceeded its {0:?} deadline")]
    DecodeTimeout(Duration),
}

impl LimitError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::SourceTooLarge { .. } => "media_source_too_large",
            Self::TooManyFrames { .. } => "media_too_many_frames",
            Self::FrameExceedsMemoryCeiling { .. } => "media_frame_exceeds_memory_ceiling",
            Self::DecodeTimeout(_) => "media_decode_timeout",
        }
    }
}

/// Caps on what a single ingest may consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest accepted source payload.
    pub max_source_bytes: u64,

    /// Wall-clock deadline for the whole decode, enforced by killing the subprocess.
    pub decode_timeout: Duration,

    /// Ceiling on normalized bytes the parent will hold at peak.
    ///
    /// This is what bounds how long a source may run: a frame's size follows the canvas,
    /// so the same budget holds fewer frames of a larger one.
    ///
    /// The peak is assembly, where the raw decoder output and the frame sequence are
    /// both live — a `Vec` keeps its allocation as it shrinks, so nothing about the
    /// order of taking frames off it avoids that. The raw output is therefore capped at
    /// half this figure, which is what makes this the real ceiling rather than half of
    /// one.
    pub max_normalized_bytes: u64,

    /// Address-space ceiling applied to the decoder process itself.
    ///
    /// The deadline bounds time and the output ceiling bounds what the parent holds,
    /// but neither constrains the decoder's own allocations. A source declaring an
    /// enormous frame can exhaust the container inside FFmpeg before either check runs,
    /// so the limit is imposed on the child by the kernel rather than by watching it.
    ///
    /// Most of what FFmpeg reserves is a startup cost that does not follow the source.
    /// Worker threads are sized from the host's visible CPU count, and glibc reserves a
    /// 64 MiB arena per thread. Measured across a 3600-fold range of source pixels the
    /// requirement moves by single-digit percent, while going from one visible core to
    /// eight nearly doubles it. A ceiling set to cover only the decode therefore fails
    /// at startup on a wider host instead of refusing the pathological source it exists
    /// for, and it fails for scaled media first, because the scale filter is what adds
    /// the threads.
    ///
    /// The default is sized for an eight-core host with headroom. Operators on wider
    /// machines may have to raise it.
    pub decoder_address_space_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_source_bytes: 64 * 1024 * 1024,
            decode_timeout: Duration::from_secs(30),
            max_normalized_bytes: 48 * 1024 * 1024,
            decoder_address_space_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

impl Limits {
    pub fn check_source_bytes(&self, actual: u64) -> Result<(), LimitError> {
        if actual > self.max_source_bytes {
            return Err(LimitError::SourceTooLarge {
                actual,
                limit: self.max_source_bytes,
            });
        }
        Ok(())
    }

    /// Frames of `frame_bytes` that fit the memory budget.
    ///
    /// Zero when a single frame already exceeds it. Rounding up to one there would let
    /// the parent hold two such frames — the raw buffer and the clone assembly makes —
    /// and quietly exceed the bound it documents.
    pub fn frame_cap(&self, frame_bytes: usize) -> u64 {
        // Half, because assembly holds the raw block and the assembled frames together.
        (self.max_normalized_bytes / 2) / frame_bytes.max(1) as u64
    }

    /// Frames a source of `duration` would produce at `fps`, refused if over the cap.
    ///
    /// Checked before decode starts rather than by counting frames as they arrive, so a
    /// source that would blow the budget never gets to allocate any of it.
    pub fn projected_frames(
        &self,
        duration: Duration,
        fps: u16,
        frame_bytes: usize,
    ) -> Result<u64, LimitError> {
        let projected = (duration.as_secs_f64() * f64::from(fps)).ceil() as u64;
        let cap = self.frame_cap(frame_bytes);
        if cap == 0 {
            return Err(LimitError::FrameExceedsMemoryCeiling {
                frame_bytes,
                limit: self.max_normalized_bytes,
            });
        }
        if projected > cap {
            return Err(LimitError::TooManyFrames {
                actual: projected,
                limit: cap,
            });
        }
        Ok(projected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_source_is_refused_by_byte_count() {
        let limits = Limits::default();
        assert!(limits.check_source_bytes(limits.max_source_bytes).is_ok());
        let err = limits
            .check_source_bytes(limits.max_source_bytes + 1)
            .expect_err("one byte over the cap must be refused");
        assert_eq!(err.code(), "media_source_too_large");
    }

    #[test]
    fn the_memory_budget_is_the_only_bound_on_length() {
        let limits = Limits::default();
        // 64x64 is 12,288 bytes a frame, so 24 MiB holds 2,048 of them.
        assert_eq!(limits.frame_cap(12_288), 2_048);
        assert_eq!(
            limits.projected_frames(Duration::from_secs(80), 25, 12_288),
            Ok(2_000)
        );
        // The same source on a 256x256 canvas needs sixteen times the memory.
        let err = limits
            .projected_frames(Duration::from_secs(80), 25, 196_608)
            .expect_err("the memory budget must bind before decode starts");
        assert_eq!(err.code(), "media_too_many_frames");

        let roomy = Limits {
            max_normalized_bytes: 1 << 30,
            ..limits
        };
        assert!(
            roomy
                .projected_frames(Duration::from_secs(600), 25, 12_288)
                .is_ok()
        );
    }

    #[test]
    fn a_canvas_too_large_for_the_byte_ceiling_yields_no_budget() {
        assert_eq!(Limits::default().frame_cap(1 << 30), 0);
    }

    #[test]
    fn projection_rounds_a_partial_frame_up() {
        let limits = Limits::default();
        assert_eq!(
            limits.projected_frames(Duration::from_millis(1500), 25, 12_288),
            Ok(38)
        );
    }
}
