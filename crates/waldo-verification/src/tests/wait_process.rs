use super::*;

#[test]
fn the_wait_process_stays_alive_through_slow_preparation() {
    let mut child = ChildGuard::spawn(&mut wait_command()).unwrap();
    let mut trigger = child.child.stdin.take().unwrap();

    thread::sleep(Duration::from_millis(2100));
    assert!(child.child.try_wait().unwrap().is_none());

    let armed_at = Instant::now();
    trigger.write_all(b"\n").unwrap();
    drop(trigger);
    assert!(child.child.wait().unwrap().success());
    assert!(armed_at.elapsed() >= Duration::from_secs(2));
}

#[test]
fn closing_the_pipe_cancels_the_wait_process() {
    let mut child = ChildGuard::spawn(&mut wait_command()).unwrap();
    drop(child.child.stdin.take().unwrap());
    assert!(child.child.wait().unwrap().success());
}
