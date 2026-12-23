use super::*;
use crate::bridge::{InMemoryAccessor, InMemoryKV};

fn limits3() -> WorkLimits {
    WorkLimits {
        max_workers: 3,
        budget: Duration::from_millis(3000),
        max_message_bytes: 1 << 20,
        max_slab_bytes: 1 << 20,
        idle_ttl: Duration::from_secs(30),
        default_heap: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn worker_entry_no_parent_and_compile_error_paths() {
    _assert_worker_plane_send_sync();
    let mgr = WorkerManager::new(
        Arc::new(|| {
            Bridge::new(
                Arc::new(InMemoryAccessor::new()),
                Arc::new(InMemoryKV::new()),
            )
        }),
        limits3(),
    );
    {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = mgr.spawn(Path::new("/"), None);
        assert!(r.is_err(), "root path has no parent and must fail startup");
    }

    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("broken.ts");
    std::fs::write(&bad, "export function broken( { : : ").unwrap();
    let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let r = mgr.spawn(&bad, None);
    assert!(
        matches!(r, Err(SpawnError::EntryCrashed(_))),
        "compile failure must map to EntryCrashed: {:?}",
        r.err()
    );
}
