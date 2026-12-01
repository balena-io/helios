use crate::models::{Device, DeviceTarget};

use mahler::dag::{Dag, seq};
use mahler::worker::{FindPlan, Workflow};
use pretty_assertions::assert_eq;
use serde_json::Value;
use tracing_subscriber::fmt::{self, format::FmtSpan};
use tracing_subscriber::{EnvFilter, prelude::*};

pub(super) fn init_tracing() {
    tracing_subscriber::registry()
        .with(EnvFilter::from_default_env())
        .with(
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_span_events(FmtSpan::CLOSE)
                .event_format(fmt::format().pretty().with_target(false)),
        )
        .try_init()
        .unwrap_or(());
}

/// Parse the current state, defaulting the device type which is not relevant to planning
fn device(mut current: Value) -> Device {
    current
        .as_object_mut()
        .expect("device state is an object")
        .entry("type")
        .or_insert_with(|| "generic-aarch64".into());
    serde_json::from_value(current).unwrap()
}

pub(super) fn assert_workflow(current: Value, target: Value, expected: Dag<&str>) -> Workflow {
    let current = device(current);
    let target = serde_json::from_value::<DeviceTarget>(target).unwrap();
    let (_, workflow) = super::super::worker()
        .initial_state(current)
        .find_plan(target)
        .unwrap();
    let workflow = workflow.expect("workflow should be found");
    assert_eq!(
        workflow.to_string(),
        expected.to_string(),
        "unexpected plan:\n{workflow}"
    );

    workflow
}

pub(super) fn plan_tasks(current: Value, target: Value) -> Vec<String> {
    let current = device(current);
    let target = serde_json::from_value::<DeviceTarget>(target).unwrap();
    let (_, workflow) = super::super::worker()
        .initial_state(current)
        .find_plan(target)
        .unwrap();
    workflow
        .expect("workflow should be found")
        .to_string()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Assert the planner skips the operation on `path` with the given reason and
/// finds no other work to do. Used for targets the planner cannot reach, e.g. a
/// service start gated on a `depends_on` condition that has terminally failed.
pub(super) fn assert_exception(current: Value, target: Value, path: &str, reason: &str) {
    let workflow = assert_workflow(current, target, Dag::new([]));
    let exceptions = workflow.exceptions();
    assert_eq!(
        exceptions.len(),
        1,
        "expected a single exception, found {exceptions:?}"
    );
    assert_eq!(exceptions[0].operation.path().as_str(), path);
    assert_eq!(exceptions[0].reason.as_deref(), Some(reason));
}

/// Assert that the planner rules out every pending change for the given
/// current/target pair because an exception matched, and that the skip is
/// reported with `reason`.
pub(super) fn assert_aborted(current: Value, target: Value, reason: &str) {
    let current = device(current);
    let target = serde_json::from_value::<DeviceTarget>(target).unwrap();
    let (_, workflow) = super::super::worker()
        .initial_state(current)
        .find_plan(target)
        .unwrap();
    let workflow = workflow.expect("workflow should be found");
    assert_eq!(
        workflow.to_string(),
        Dag::<&str>::default().to_string(),
        "expected no tasks to be planned, got:\n{workflow}"
    );

    let reasons: Vec<&str> = workflow
        .exceptions()
        .iter()
        .filter_map(|ignored| ignored.reason.as_deref())
        .collect();
    assert!(
        reasons.contains(&reason),
        "expected a skipped operation with reason '{reason}', got: {reasons:?}"
    );
}

/// Assert the target is already met: the planner finds no work to do and no
/// operation is skipped. An empty plan on its own is ambiguous, it also results
/// from a target the planner cannot reach, see [`assert_exception`].
pub(super) fn assert_converged(current: Value, target: Value) {
    let workflow = assert_workflow(current, target, Dag::new([]));
    let exceptions = workflow.exceptions();
    assert!(
        exceptions.is_empty(),
        "expected no exceptions, found {exceptions:?}"
    );
}

/// Wraps a DAG with `prepare release` and `finish release` steps,
/// matching the pattern for updates to an existing release.
pub(super) fn release_update(
    release: &str,
    app: &str,
    inner: Dag<&'static str>,
) -> Dag<&'static str> {
    let prepare: &str = format!("prepare release '{release}' for app with uuid '{app}'").leak();
    let finish: &str = format!("finish release '{release}' for app with uuid '{app}'").leak();
    seq!(prepare) + inner + seq!(finish)
}

pub(super) fn running_container(name: &str) -> Value {
    serde_json::json!({
        "name": name,
        "status": "running",
        "created": "2026-02-11T15:03:43Z",
    })
}

pub(super) fn stopped_container(name: &str) -> Value {
    serde_json::json!({
        "name": name,
        "status": "stopped",
        "exit_code": 0,
        "created": "2026-02-11T15:03:43Z",
    })
}

pub(super) fn created_container(name: &str) -> Value {
    serde_json::json!({
        "name": name,
        "status": "created",
        "created": "2026-02-11T15:03:43Z",
    })
}
