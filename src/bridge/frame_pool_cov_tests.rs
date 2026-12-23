use super::*;

#[test]
fn frame_error_display_all_variants() {
    assert_eq!(FrameError::Timeout.to_string(), "frame timeout");
    assert_eq!(FrameError::Dropped.to_string(), "frame dropped");
    assert_eq!(FrameError::PoolClosed.to_string(), "ws pool closed");
    let e = deno_core::error::CoreError::from(std::io::Error::other("io-boom"));
    assert!(FrameError::Core(e).to_string().contains("io-boom"));
}
