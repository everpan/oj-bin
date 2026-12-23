use super::*;
use crate::bridge::{Bridge, InMemoryAccessor, InMemoryKV};

#[test]
fn parse_progress_states_and_engine_unassembled_error() {
    assert!(matches!(
        parse_progress_state("pending"),
        Ok(ProgressState::Pending)
    ));
    assert!(matches!(
        parse_progress_state("running"),
        Ok(ProgressState::Running)
    ));
    assert!(matches!(
        parse_progress_state("done"),
        Ok(ProgressState::Done)
    ));
    assert!(matches!(
        parse_progress_state("failed"),
        Ok(ProgressState::Failed)
    ));
    assert_eq!(parse_progress_state("bogus"), Err("bogus".to_string()));
    let b = Bridge::new(
        Arc::new(InMemoryAccessor::new()),
        Arc::new(InMemoryKV::new()),
    );
    assert!(engine(&b.stable()).is_err());
}
