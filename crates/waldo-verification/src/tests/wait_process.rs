use super::*;

#[test]
fn the_wait_process_stays_alive_through_slow_preparation() {
    let mut child = ChildGuard(wait_command().spawn().unwrap());
    let mut trigger = child.0.stdin.take().unwrap();

    thread::sleep(Duration::from_millis(2100));
    assert!(child.0.try_wait().unwrap().is_none());

    let armed_at = Instant::now();
    trigger.write_all(b"\n").unwrap();
    drop(trigger);
    assert!(child.0.wait().unwrap().success());
    assert!(armed_at.elapsed() >= Duration::from_secs(2));
}

#[test]
fn closing_the_pipe_cancels_the_wait_process() {
    let mut child = ChildGuard(wait_command().spawn().unwrap());
    drop(child.0.stdin.take().unwrap());
    assert!(child.0.wait().unwrap().success());
}
