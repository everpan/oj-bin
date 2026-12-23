#[tokio::test(flavor = "current_thread")]
async fn probe_task_loop_and_task_connect_missing_paths() {
    let b = crate::bridge::Bridge::new(
        std::sync::Arc::new(crate::bridge::InMemoryAccessor::new()),
        std::sync::Arc::new(crate::bridge::InMemoryKV::new()),
    );
    let d = tempfile::tempdir().unwrap();
    let loop_f = d.path().join("task_loop.ts");
    std::fs::write(&loop_f, "export async function loop_body() {}\n").unwrap();
    let plain_f = d.path().join("task_plain.ts");
    std::fs::write(&plain_f, "export async function get() { return 1; }\n").unwrap();
    let _ = b.probe_task_loop(&loop_f).await;
    let _ = b.probe_task_loop(&plain_f).await;
    let _ = b.probe_task_loop(&d.path().join("missing_task.ts")).await;
    let _ = b.task_connect(&d.path().join("missing_task2.ts")).await;
}
