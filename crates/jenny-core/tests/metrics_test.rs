//! Lazy binding, in a process of its own: nothing else may install a recorder before
//! this test has recorded without one. Keep it the only test in this file.

use jenny_core::metrics::{self, Kind, Scope, Value};
use jenny_core::testing;

#[test]
fn a_handle_made_before_the_recorder_records_once_it_is_installed() {
    // Made, and recorded on, while nothing is installed: a no-op.
    let early = metrics::counter("test.early", "{thing}").build();
    early.add(5, &[("phase", "before")]);
    let framework = metrics::framework::gauge("jenny.test.early", "1").build();
    framework.record(1.0, metrics::NONE);

    let recording = testing::metrics::recording();
    assert!(recording.points("test.early").is_empty());

    early.add(2, &[("phase", "after")]);
    early.clone().add(3, &[("phase", String::from("after"))]);
    framework.record(4.0, metrics::NONE);

    let points = recording.points("test.early");
    assert_eq!(points.len(), 2, "{points:?}");
    assert!(points.iter().all(|p| p.attribute("phase") == Some("after")));
    assert_eq!(points[0].value, Value::U64(2));
    assert_eq!(points[0].kind, Kind::Counter);
    assert_eq!(points[0].scope, Scope::Service);
    assert_eq!(points[0].unit, "{thing}");

    let points = recording.points("jenny.test.early");
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].scope, Scope::Framework);
    assert_eq!(points[0].value, Value::F64(4.0));
}
