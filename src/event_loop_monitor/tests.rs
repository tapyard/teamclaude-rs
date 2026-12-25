use std::cell::Cell;

use super::*;

type Tick = Rc<RefCell<Option<Box<dyn FnMut()>>>>;

// js: event-loop-monitor.test.js:5
#[test]
fn stalls_are_recorded_and_warnings_rate_limited() {
    let time = Rc::new(Cell::new(0.0));
    let tick: Tick = Rc::default();
    let cancelled = Rc::new(Cell::new(false));
    let warnings: Rc<RefCell<Vec<String>>> = Rc::default();
    let (read, keep, cancel, sink) = (time.clone(), tick.clone(), cancelled.clone(), warnings.clone());
    let monitor = start_event_loop_monitor(MonitorOptions {
        interval_ms: 100.0,
        warn_lag_ms: 50.0,
        warn_cooldown_ms: 1_000.0,
        now: Rc::new(move || read.get()),
        schedule: Box::new(move |_, f| {
            *keep.borrow_mut() = Some(f);
            Box::new(move || cancel.set(true))
        }),
        log: Rc::new(move |message| sink.borrow_mut().push(message.to_string())),
    });
    let run = |at: f64| {
        time.set(at);
        (tick.borrow_mut().as_mut().unwrap())();
    };
    run(180.0); // 80 ms late
    run(360.0); // another 80 ms late, inside the warning cooldown
    assert_eq!(warnings.borrow().len(), 1);
    assert!(warnings.borrow()[0].contains("lag=80ms"));
    let status = monitor.status();
    assert_eq!(status["lastLagMs"].as_f64(), Some(80.0));
    assert_eq!(status["maxLagMs"].as_f64(), Some(80.0));
    assert_eq!(status["stallCount"], 2);
    assert!(status["lastStallAt"].is_string());
    assert_eq!(status["warnLagMs"].as_f64(), Some(50.0));
    monitor.stop();
    assert!(cancelled.get());
}
