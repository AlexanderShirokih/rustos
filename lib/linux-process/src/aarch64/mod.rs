//! Раскладка структур и кадров ABI Linux-гостя, специфичная для AArch64.

mod signal_frame;

pub use signal_frame::{
    Context, FrameError, RestoredContext, SIGNAL_FRAME_ALIGN, SIGNAL_FRAME_BYTES,
    SIGNAL_FRAME_RECORD_OFFSET, SIGNAL_UCONTEXT_OFFSET, read_frame, write_frame,
};
