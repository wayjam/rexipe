use rexipe::error::RexipeError;
use rexipe::fs_util::ProcessLock;
use tempfile::TempDir;

#[test]
fn process_lock_prevents_concurrent_access() {
    let dir = TempDir::new().unwrap();
    let guard = ProcessLock::acquire(dir.path()).unwrap();
    assert!(matches!(
        ProcessLock::try_acquire(dir.path()),
        Err(RexipeError::Runtime(msg)) if msg.contains("already in progress")
    ));
    drop(guard);
    assert!(ProcessLock::try_acquire(dir.path()).is_ok());
}
