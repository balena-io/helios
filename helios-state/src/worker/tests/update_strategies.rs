use super::helpers::*;

use mahler::dag::{Dag, dag, par, seq};
use serde_json::{Value, json};

const OLD_IMG_1: &str = "registry2.balena-cloud.com/v2/oldsvc1@sha256:a111111111111111111111111111111111111111111111111111111111111111";
const NEW_IMG_1: &str = "registry2.balena-cloud.com/v2/newsvc1@sha256:b111111111111111111111111111111111111111111111111111111111111111";
const OLD_IMG_2: &str = "registry2.balena-cloud.com/v2/oldsvc2@sha256:a222222222222222222222222222222222222222222222222222222222222222";
const NEW_IMG_2: &str = "registry2.balena-cloud.com/v2/newsvc2@sha256:b222222222222222222222222222222222222222222222222222222222222222";

fn labels(strategy: &str) -> Value {
    json!({ "io.balena.update.strategy": strategy })
}

/// The strategy parsed from `labels(strategy)`
fn update_strategy(strategy: &str) -> Value {
    match strategy {
        "hand-over" => json!({ "hand-over": { "timeout": 60_000 } }),
        other => json!(other),
    }
}

/// A service of the old release with a container in the given state
fn old_service(id: u32, image: &str, strategy: &str, oci: Value) -> Value {
    json!({
        "id": id,
        "image": image,
        "started": true,
        "oci": oci,
        "config": { "labels": labels(strategy) },
        "update_strategy": update_strategy(strategy),
    })
}

fn new_service(id: u32, image: &str, strategy: &str) -> Value {
    json!({
        "id": id,
        "image": image,
        "started": true,
        "config": { "labels": labels(strategy) },
        "update_strategy": update_strategy(strategy),
    })
}

fn image(oci_id: &str) -> Value {
    json!({ "download_progress": 100, "oci_id": oci_id })
}

fn device(services: Value, images: Value) -> Value {
    json!({
        "uuid": "my-device-uuid",
        "apps": {
            "my-app-uuid": {
                "id": 1,
                "name": "my-app",
                "releases": {
                    "old-release": { "installed": true, "services": services }
                }
            }
        },
        "images": images,
    })
}

fn target(services: Value) -> Value {
    json!({
        "uuid": "my-device-uuid",
        "apps": {
            "my-app-uuid": {
                "id": 1,
                "name": "my-app",
                "releases": {
                    "new-release": { "installed": true, "services": services }
                }
            }
        },
    })
}

const INIT_RELEASE: &str = "initialize release 'new-release' for app with uuid 'my-app-uuid'";
const TAKE_LOCKS: &str = "take locks for app with uuid 'my-app-uuid'";
const FINISH_RELEASE: &str = "finish release 'new-release' for app with uuid 'my-app-uuid'";
const REMOVE_OLD_RELEASE: &str = "remove release 'old-release' for app with uuid 'my-app-uuid'";
const RELEASE_LOCKS: &str = "release locks for app with uuid 'my-app-uuid'";

// mahler's DAG macros take `&'static str` steps
fn pull(img: &str) -> &'static str {
    format!("pull image '{img}'").leak()
}

fn delete(img: &str) -> &'static str {
    format!("delete image '{img}'").leak()
}

fn with_depends_on(mut svc: Value, dep: &str, restart: bool) -> Value {
    svc["depends_on"] = json!({
        dep: { "condition": "service_started", "restart": restart, "required": true }
    });
    svc
}

#[test]
fn it_kills_the_old_service_before_downloading_with_kill_then_download() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "kill-then-download"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            pull(NEW_IMG_1),
        ) + par!(
            REMOVE_OLD_RELEASE,
            "install service 'service1' for release 'new-release'"
        ) + seq!(
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_deletes_the_old_image_before_downloading_with_delete_then_download() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "delete-then-download", running_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "delete-then-download"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            delete(OLD_IMG_1),
            pull(NEW_IMG_1),
        ) + par!(
            REMOVE_OLD_RELEASE,
            "install service 'service1' for release 'new-release'"
        ) + seq!(
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_keeps_an_image_another_service_uses_with_delete_then_download() {
    init_tracing();
    // service2 keeps running the old image of service1, so it is not deleted
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "delete-then-download", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_1, "download-then-kill", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "delete-then-download"),
            "service2": new_service(2, OLD_IMG_1, "download-then-kill"),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + seq!(
                TAKE_LOCKS,
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
                pull(NEW_IMG_1),
            )
            + dag!(
                seq!("install service 'service1' for release 'new-release'"),
                par!(
                    "remove data for 'service2' for release 'old-release'",
                    "migrate service 'service2' to release 'new-release'",
                ),
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "start service 'service1' for release 'new-release'"
            )
            + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_deletes_the_image_of_a_removed_service_with_delete_then_download() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "delete-then-download", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service2": new_service(2, NEW_IMG_2, "download-then-kill"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service2' for release 'new-release'",
            pull(NEW_IMG_2),
            "install service 'service2' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            delete(OLD_IMG_1),
            "stop service 'service2' for release 'old-release'",
            "uninstall service 'service2' for release 'old-release'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "start service 'service2' for release 'new-release'"
        ) + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_only_holds_back_the_download_of_the_service_being_killed() {
    init_tracing();
    // service2 is download-then-kill, so its image is pulled right away and it
    // is only stopped once every image is ready
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "kill-then-download"),
            "service2": new_service(2, NEW_IMG_2, "download-then-kill"),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + seq!(
                pull(NEW_IMG_2),
                "install service 'service2' for release 'new-release'",
                TAKE_LOCKS,
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
                pull(NEW_IMG_1),
            )
            + dag!(
                seq!("install service 'service1' for release 'new-release'"),
                seq!(
                    "stop service 'service2' for release 'old-release'",
                    "uninstall service 'service2' for release 'old-release'",
                ),
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "start service 'service1' for release 'new-release'",
                "start service 'service2' for release 'new-release'",
            )
            + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_migrates_an_unchanged_service_with_kill_then_download() {
    init_tracing();
    let unchanged = old_service(
        1,
        OLD_IMG_1,
        "kill-then-download",
        running_container("old-release_service1"),
    );
    assert_workflow(
        device(
            json!({ "service1": unchanged }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, OLD_IMG_1, "kill-then-download"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'"
        ) + par!(
            "remove data for 'service1' for release 'old-release'",
            "migrate service 'service1' to release 'new-release'",
        ) + par!(FINISH_RELEASE, REMOVE_OLD_RELEASE),
    );
}

#[test]
fn it_removes_a_stopped_service_before_downloading_with_kill_then_download() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "kill-then-download", stopped_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "kill-then-download"),
        })),
        par!(
            INIT_RELEASE,
            "uninstall service 'service1' for release 'old-release'"
        ) + par!(
            REMOVE_OLD_RELEASE,
            "initialize service 'service1' for release 'new-release'"
        ) + seq!(
            pull(NEW_IMG_1),
            "install service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
        ),
    );
}

#[test]
fn it_starts_the_new_service_before_stopping_the_old_with_hand_over() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            pull(NEW_IMG_1),
            "install service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "clear handover signal for service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
        ) + dag!(
            seq!(FINISH_RELEASE),
            seq!(
                "hand over service 'service1' for release 'old-release'",
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
            ),
        ) + seq!(RELEASE_LOCKS, REMOVE_OLD_RELEASE),
    );
}

#[test]
fn it_hands_over_several_services_at_once() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_2, "hand-over", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
            "service2": new_service(2, NEW_IMG_2, "hand-over"),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + par!(pull(NEW_IMG_1), pull(NEW_IMG_2))
            + par!(
                "install service 'service1' for release 'new-release'",
                "install service 'service2' for release 'new-release'",
            )
            // each service reads the signal from its own directory, so
            // service2 does not wait for service1 to hand over
            + seq!(
                TAKE_LOCKS,
                "clear handover signal for service 'service1' for release 'new-release'",
                "start service 'service1' for release 'new-release'",
            )
            + dag!(
                seq!(
                    "clear handover signal for service 'service2' for release 'new-release'",
                    "start service 'service2' for release 'new-release'",
                ),
                seq!(
                    "hand over service 'service1' for release 'old-release'",
                    "stop service 'service1' for release 'old-release'",
                    "uninstall service 'service1' for release 'old-release'",
                ),
            )
            + dag!(
                seq!(FINISH_RELEASE),
                seq!(
                    "hand over service 'service2' for release 'old-release'",
                    "stop service 'service2' for release 'old-release'",
                    "uninstall service 'service2' for release 'old-release'",
                ),
            )
            + seq!(RELEASE_LOCKS, REMOVE_OLD_RELEASE),
    );
}

#[test]
fn it_starts_a_dependency_before_its_dependent_with_hand_over() {
    init_tracing();
    // service1 sorts first, but it depends on service2 so cannot start before it
    assert_workflow(
        device(
            json!({
                "service1": with_depends_on(old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")), "service2", false),
                "service2": old_service(2, OLD_IMG_2, "hand-over", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service1": with_depends_on(new_service(1, NEW_IMG_1, "hand-over"), "service2", false),
            "service2": new_service(2, NEW_IMG_2, "hand-over"),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + par!(pull(NEW_IMG_1), pull(NEW_IMG_2))
            + seq!(
                "install service 'service2' for release 'new-release'",
                "install service 'service1' for release 'new-release'",
                TAKE_LOCKS,
                "clear handover signal for service 'service2' for release 'new-release'",
                "start service 'service2' for release 'new-release'",
            )
            + dag!(
                seq!(
                    "clear handover signal for service 'service1' for release 'new-release'",
                    "start service 'service1' for release 'new-release'",
                ),
                seq!(
                    "hand over service 'service2' for release 'old-release'",
                    "stop service 'service2' for release 'old-release'",
                    "uninstall service 'service2' for release 'old-release'",
                ),
            )
            + dag!(
                seq!(FINISH_RELEASE),
                seq!(
                    "hand over service 'service1' for release 'old-release'",
                    "stop service 'service1' for release 'old-release'",
                    "uninstall service 'service1' for release 'old-release'",
                ),
            )
            + seq!(RELEASE_LOCKS, REMOVE_OLD_RELEASE),
    );
}

#[test]
fn it_stops_restart_dependents_for_the_handover() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
                "service2": with_depends_on(old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")), "service1", true),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
            "service2": with_depends_on(new_service(2, NEW_IMG_2, "download-then-kill"), "service1", true),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + par!(pull(NEW_IMG_1), pull(NEW_IMG_2))
            + seq!(
                "install service 'service1' for release 'new-release'",
                TAKE_LOCKS,
                "clear handover signal for service 'service1' for release 'new-release'",
                "start service 'service1' for release 'new-release'",
            )
            // the old service2 runs until the handover completes, and the new one
            // only starts once the old service1 is gone
            + dag!(
                seq!("install service 'service2' for release 'new-release'"),
                seq!("hand over service 'service1' for release 'old-release'")
                    + dag!(
                        seq!(
                            "stop service 'service2' for release 'old-release'",
                            "uninstall service 'service2' for release 'old-release'",
                        ),
                        seq!("stop service 'service1' for release 'old-release'"),
                    )
                    + seq!("uninstall service 'service1' for release 'old-release'"),
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "start service 'service2' for release 'new-release'"
            )
            + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_replaces_a_stopped_service_without_handing_over() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "hand-over", stopped_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            pull(NEW_IMG_1),
        ) + par!(
            "install service 'service1' for release 'new-release'",
            "uninstall service 'service1' for release 'old-release'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "start service 'service1' for release 'new-release'"
        ) + seq!(FINISH_RELEASE),
    );
}

#[test]
fn it_completes_a_handover_interrupted_after_the_new_service_started() {
    init_tracing();
    let mut current = device(
        json!({
            "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
        }),
        json!({ OLD_IMG_1: image("111"), NEW_IMG_1: image("112") }),
    );
    current["apps"]["my-app-uuid"]["releases"]["new-release"] = json!({
        "installed": false,
        "services": {
            "service1": old_service(1, NEW_IMG_1, "hand-over", running_container("new-release_service1")),
        }
    });
    assert_workflow(
        current,
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
        })),
        seq!(
            FINISH_RELEASE,
            "hand over service 'service1' for release 'old-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            RELEASE_LOCKS,
            REMOVE_OLD_RELEASE,
        ),
    );
}

#[test]
fn it_applies_every_strategy_in_one_release() {
    init_tracing();
    const OLD_IMG_3: &str = "registry2.balena-cloud.com/v2/oldsvc3@sha256:a333333333333333333333333333333333333333333333333333333333333333";
    const NEW_IMG_3: &str = "registry2.balena-cloud.com/v2/newsvc3@sha256:b333333333333333333333333333333333333333333333333333333333333333";
    const OLD_IMG_4: &str = "registry2.balena-cloud.com/v2/oldsvc4@sha256:a444444444444444444444444444444444444444444444444444444444444444";
    const NEW_IMG_4: &str = "registry2.balena-cloud.com/v2/newsvc4@sha256:b444444444444444444444444444444444444444444444444444444444444444";
    assert_workflow(
        device(
            json!({
                "dtk": old_service(1, OLD_IMG_1, "download-then-kill", running_container("old-release_dtk")),
                "ktd": old_service(2, OLD_IMG_2, "kill-then-download", running_container("old-release_ktd")),
                "dtd": old_service(3, OLD_IMG_3, "delete-then-download", running_container("old-release_dtd")),
                "ho": old_service(4, OLD_IMG_4, "hand-over", running_container("old-release_ho")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222"), OLD_IMG_3: image("333"), OLD_IMG_4: image("444") }),
        ),
        target(json!({
            "dtk": new_service(1, NEW_IMG_1, "download-then-kill"),
            "ktd": new_service(2, NEW_IMG_2, "kill-then-download"),
            "dtd": new_service(3, NEW_IMG_3, "delete-then-download"),
            "ho": new_service(4, NEW_IMG_4, "hand-over"),
        })),
        // each strategy holds its own ordering against its own pull; the hand-over
        // starts once every image is ready
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'dtd' for release 'new-release'",
                "initialize service 'dtk' for release 'new-release'",
                "initialize service 'ho' for release 'new-release'",
                "initialize service 'ktd' for release 'new-release'",
            )
            + par!(pull(NEW_IMG_1), pull(NEW_IMG_4))
            + par!(
                "install service 'dtk' for release 'new-release'",
                "install service 'ho' for release 'new-release'",
            )
            + seq!(
                TAKE_LOCKS,
                "stop service 'dtd' for release 'old-release'",
                "uninstall service 'dtd' for release 'old-release'",
                delete(OLD_IMG_3),
                pull(NEW_IMG_3),
            )
            + dag!(
                seq!("install service 'dtd' for release 'new-release'"),
                seq!(
                    "stop service 'ktd' for release 'old-release'",
                    "uninstall service 'ktd' for release 'old-release'",
                ),
            )
            + seq!(pull(NEW_IMG_2))
            + dag!(
                seq!("start service 'dtd' for release 'new-release'"),
                seq!(
                    "clear handover signal for service 'ho' for release 'new-release'",
                    "start service 'ho' for release 'new-release'",
                ),
                seq!("install service 'ktd' for release 'new-release'"),
                seq!(
                    "stop service 'dtk' for release 'old-release'",
                    "uninstall service 'dtk' for release 'old-release'",
                ),
            )
            + dag!(
                seq!("start service 'dtk' for release 'new-release'"),
                seq!("start service 'ktd' for release 'new-release'"),
                seq!(
                    "hand over service 'ho' for release 'old-release'",
                    "stop service 'ho' for release 'old-release'",
                    "uninstall service 'ho' for release 'old-release'",
                ),
            )
            + par!(FINISH_RELEASE, REMOVE_OLD_RELEASE)
            + seq!(RELEASE_LOCKS),
    );
}

#[test]
fn it_waits_for_pulls_to_remove_a_service_with_kill_then_download() {
    init_tracing();
    // no pull waits on the removed service, so it goes once every image is ready
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service2": new_service(2, NEW_IMG_2, "download-then-kill"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service2' for release 'new-release'",
            pull(NEW_IMG_2),
            "install service 'service2' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            "stop service 'service2' for release 'old-release'",
            "uninstall service 'service2' for release 'old-release'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "start service 'service2' for release 'new-release'"
        ) + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_waits_for_pulls_to_recreate_a_same_image_service_with_kill_then_download() {
    init_tracing();
    // service1 keeps its image, so killing it early would only lengthen its downtime
    let mut changed = new_service(1, OLD_IMG_1, "kill-then-download");
    changed["config"]["environment"] = json!({ "FOO": "bar" });
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1")),
                "service2": old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")),
            }),
            json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
        ),
        target(json!({
            "service1": changed,
            "service2": new_service(2, NEW_IMG_2, "download-then-kill"),
        })),
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + seq!(pull(NEW_IMG_2))
            + par!(
                "install service 'service1' for release 'new-release'",
                "install service 'service2' for release 'new-release'",
            )
            + seq!(
                TAKE_LOCKS,
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
            )
            + dag!(
                seq!("start service 'service1' for release 'new-release'"),
                seq!(
                    "stop service 'service2' for release 'old-release'",
                    "uninstall service 'service2' for release 'old-release'",
                ),
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "start service 'service2' for release 'new-release'"
            )
            + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_recreates_a_service_on_an_env_var_change_within_the_release() {
    init_tracing();
    // no image changes, so nothing is pulled or deleted and both services are
    // re-created as with download-then-kill
    let with_env = |mut svc: Value, value: &str| {
        svc["config"]["environment"] = json!({ "FOO": value });
        svc
    };
    let mut current = device(
        json!({}),
        json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
    );
    current["apps"]["my-app-uuid"]["releases"] = json!({
        "new-release": {
            "installed": true,
            "services": {
                "service1": with_env(old_service(1, OLD_IMG_1, "kill-then-download", running_container("new-release_service1")), "one"),
                "service2": with_env(old_service(2, OLD_IMG_2, "delete-then-download", running_container("new-release_service2")), "one"),
            }
        }
    });
    assert_workflow(
        current,
        target(json!({
            "service1": with_env(new_service(1, OLD_IMG_1, "kill-then-download"), "two"),
            "service2": with_env(new_service(2, OLD_IMG_2, "delete-then-download"), "two"),
        })),
        seq!(
            "prepare release 'new-release' for app with uuid 'my-app-uuid'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'new-release'",
            "remove container for service 'service1' for release 'new-release'",
        ) + dag!(
            seq!("install service 'service1' for release 'new-release'"),
            seq!(
                "stop service 'service2' for release 'new-release'",
                "remove container for service 'service2' for release 'new-release'",
            ),
        ) + par!(
            "start service 'service1' for release 'new-release'",
            "install service 'service2' for release 'new-release'",
        ) + seq!(
            "start service 'service2' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_follows_the_strategy_of_the_target_service() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "download-then-kill", running_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "kill-then-download"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            pull(NEW_IMG_1),
        ) + par!(
            REMOVE_OLD_RELEASE,
            "install service 'service1' for release 'new-release'"
        ) + seq!(
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_does_not_hand_over_from_a_service_without_the_strategy() {
    init_tracing();
    // the running service may not know how to hand over, so the target
    // strategy only applies from the next release
    assert_workflow(
        device(
            json!({
                "service1": old_service(1, OLD_IMG_1, "download-then-kill", running_container("old-release_service1")),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            pull(NEW_IMG_1),
            "install service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "start service 'service1' for release 'new-release'"
        ) + seq!(FINISH_RELEASE, RELEASE_LOCKS),
    );
}

#[test]
fn it_hands_over_to_a_replacement_that_exited() {
    init_tracing();
    let mut current = device(
        json!({
            "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
        }),
        json!({ OLD_IMG_1: image("111"), NEW_IMG_1: image("112") }),
    );
    let mut exited = stopped_container("new-release_service1");
    exited["exit_code"] = json!(1);
    current["apps"]["my-app-uuid"]["releases"]["new-release"] = json!({
        "installed": false,
        "services": {
            "service1": old_service(1, NEW_IMG_1, "hand-over", exited),
        }
    });
    assert_workflow(
        current,
        target(json!({
            "service1": new_service(1, NEW_IMG_1, "hand-over"),
        })),
        // the signal never comes, so the old service goes at the timeout and the
        // engine's restart policy is left to bring the new one back
        seq!(
            FINISH_RELEASE,
            "hand over service 'service1' for release 'old-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            RELEASE_LOCKS,
            REMOVE_OLD_RELEASE,
        ),
    );
}

#[test]
fn it_hands_over_in_two_apps_at_once() {
    init_tracing();
    let mut current = device(
        json!({
            "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
        }),
        json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
    );
    current["apps"]["other-app-uuid"] = json!({
        "id": 2,
        "name": "other-app",
        "releases": {
            "other-old-release": { "installed": true, "services": {
                "service2": old_service(2, OLD_IMG_2, "hand-over", running_container("other-old-release_service2")),
            }}
        }
    });
    let mut tgt = target(json!({
        "service1": new_service(1, NEW_IMG_1, "hand-over"),
    }));
    tgt["apps"]["other-app-uuid"] = json!({
        "id": 2,
        "name": "other-app",
        "releases": {
            "other-new-release": { "installed": true, "services": {
                "service2": new_service(2, NEW_IMG_2, "hand-over"),
            }}
        }
    });
    // each app has its own signal directory, so the handovers run concurrently
    assert_workflow(
        current,
        tgt,
        par!(
            INIT_RELEASE,
            "initialize release 'other-new-release' for app with uuid 'other-app-uuid'",
        ) + par!(
            "initialize service 'service1' for release 'new-release'",
            "initialize service 'service2' for release 'other-new-release'",
        ) + par!(pull(NEW_IMG_1), pull(NEW_IMG_2))
            + par!(
                "install service 'service1' for release 'new-release'",
                "install service 'service2' for release 'other-new-release'",
            )
            + dag!(
                seq!(
                    TAKE_LOCKS,
                    "clear handover signal for service 'service1' for release 'new-release'",
                    "start service 'service1' for release 'new-release'",
                ),
                seq!(
                    "take locks for app with uuid 'other-app-uuid'",
                    "clear handover signal for service 'service2' for release 'other-new-release'",
                    "start service 'service2' for release 'other-new-release'",
                ),
            )
            + dag!(
                seq!(FINISH_RELEASE),
                seq!("finish release 'other-new-release' for app with uuid 'other-app-uuid'"),
                seq!(
                    "hand over service 'service1' for release 'old-release'",
                    "stop service 'service1' for release 'old-release'",
                    "uninstall service 'service1' for release 'old-release'",
                ),
                seq!(
                    "hand over service 'service2' for release 'other-old-release'",
                    "stop service 'service2' for release 'other-old-release'",
                    "uninstall service 'service2' for release 'other-old-release'",
                ),
            )
            + par!(
                RELEASE_LOCKS,
                "release locks for app with uuid 'other-app-uuid'",
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "remove release 'other-old-release' for app with uuid 'other-app-uuid'",
            ),
    );
}

fn with_network(mut svc: Value) -> Value {
    svc["config"]["networks"] = json!({ "my-net": {} });
    svc
}

fn network(driver: &str) -> Value {
    json!({ "my-net": { "oci_name": "my-app-uuid_my-net", "config": { "driver": driver, "enable_ipv6": false } } })
}

fn network_target(driver: &str) -> Value {
    json!({ "my-net": { "config": { "driver": driver, "enable_ipv6": false } } })
}

#[test]
fn it_kills_before_downloading_when_the_network_changes_too() {
    init_tracing();
    let mut current = device(
        json!({
            "service1": with_network(old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1"))),
        }),
        json!({ OLD_IMG_1: image("111") }),
    );
    current["apps"]["my-app-uuid"]["releases"]["old-release"]["networks"] = network("bridge");
    let mut tgt = target(json!({
        "service1": with_network(new_service(1, NEW_IMG_1, "kill-then-download")),
    }));
    tgt["apps"]["my-app-uuid"]["releases"]["new-release"]["networks"] = network_target("overlay");
    assert_workflow(
        current,
        tgt,
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            pull(NEW_IMG_1),
            "remove network 'my-net' for app 'my-app-uuid'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "setup network 'my-net' for app 'my-app-uuid'"
        ) + seq!(
            "install service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_waits_for_pulls_to_recreate_a_same_image_service_when_the_network_changes() {
    init_tracing();
    // as with any other config change, service1 keeps its image so it is not
    // killed before service2's pull
    let mut current = device(
        json!({
            "service1": with_network(old_service(1, OLD_IMG_1, "kill-then-download", running_container("old-release_service1"))),
            "service2": old_service(2, OLD_IMG_2, "download-then-kill", running_container("old-release_service2")),
        }),
        json!({ OLD_IMG_1: image("111"), OLD_IMG_2: image("222") }),
    );
    current["apps"]["my-app-uuid"]["releases"]["old-release"]["networks"] = network("bridge");
    let mut tgt = target(json!({
        "service1": with_network(new_service(1, OLD_IMG_1, "kill-then-download")),
        "service2": new_service(2, NEW_IMG_2, "download-then-kill"),
    }));
    tgt["apps"]["my-app-uuid"]["releases"]["new-release"]["networks"] = network_target("overlay");
    assert_workflow(
        current,
        tgt,
        seq!(INIT_RELEASE)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
            )
            + seq!(
                pull(NEW_IMG_2),
                "install service 'service2' for release 'new-release'",
                TAKE_LOCKS,
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
            )
            + dag!(
                seq!("remove network 'my-net' for app 'my-app-uuid'"),
                seq!(
                    "stop service 'service2' for release 'old-release'",
                    "uninstall service 'service2' for release 'old-release'",
                ),
            )
            + par!(
                REMOVE_OLD_RELEASE,
                "setup network 'my-net' for app 'my-app-uuid'",
                "start service 'service2' for release 'new-release'",
            )
            + seq!(
                "install service 'service1' for release 'new-release'",
                "start service 'service1' for release 'new-release'",
                FINISH_RELEASE,
                RELEASE_LOCKS,
            ),
    );
}

#[test]
fn it_does_not_hand_over_when_the_network_changes_too() {
    init_tracing();
    let mut current = device(
        json!({
            "service1": with_network(old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1"))),
        }),
        json!({ OLD_IMG_1: image("111") }),
    );
    current["apps"]["my-app-uuid"]["releases"]["old-release"]["networks"] = network("bridge");
    let mut tgt = target(json!({
        "service1": with_network(new_service(1, NEW_IMG_1, "hand-over")),
    }));
    tgt["apps"]["my-app-uuid"]["releases"]["new-release"]["networks"] = network_target("overlay");
    // the new service can't join the network until it is recreated, which needs the
    // old service gone, so this falls back to download-then-kill
    assert_workflow(
        current,
        tgt,
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            pull(NEW_IMG_1),
            TAKE_LOCKS,
            "stop service 'service1' for release 'old-release'",
            "uninstall service 'service1' for release 'old-release'",
            "remove network 'my-net' for app 'my-app-uuid'",
        ) + par!(
            REMOVE_OLD_RELEASE,
            "setup network 'my-net' for app 'my-app-uuid'"
        ) + seq!(
            "install service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}

#[test]
fn it_resumes_a_handover_held_by_a_lock() {
    init_tracing();
    // the state helios reads back after a failed take_locks: the new service is
    // created but not started, and the old one still runs
    let mut current = device(
        json!({
            "service1": old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")),
        }),
        json!({ OLD_IMG_1: image("111") }),
    );
    let mut created = old_service(
        1,
        OLD_IMG_1,
        "hand-over",
        created_container("new-release_service1"),
    );
    created["started"] = json!(false);
    created["config"]["environment"] = json!({ "MARK": "two" });
    current["apps"]["my-app-uuid"]["releases"]["new-release"] = json!({
        "installed": false,
        "services": { "service1": created }
    });
    let mut changed = new_service(1, OLD_IMG_1, "hand-over");
    changed["config"]["environment"] = json!({ "MARK": "two" });
    assert_workflow(
        current,
        target(json!({
            "service1": changed,
        })),
        seq!(
            TAKE_LOCKS,
            "clear handover signal for service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
        ) + dag!(
            seq!(FINISH_RELEASE),
            seq!(
                "hand over service 'service1' for release 'old-release'",
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
            ),
        ) + seq!(RELEASE_LOCKS, REMOVE_OLD_RELEASE),
    );
}

fn with_env(mut svc: Value, value: &str) -> Value {
    svc["config"]["environment"] = json!({ "FOO": value });
    svc
}

#[test]
fn it_hands_over_an_env_var_change_in_a_new_release() {
    init_tracing();
    assert_workflow(
        device(
            json!({
                "service1": with_env(old_service(1, OLD_IMG_1, "hand-over", running_container("old-release_service1")), "one"),
            }),
            json!({ OLD_IMG_1: image("111") }),
        ),
        target(json!({
            "service1": with_env(new_service(1, OLD_IMG_1, "hand-over"), "two"),
        })),
        seq!(
            INIT_RELEASE,
            "initialize service 'service1' for release 'new-release'",
            "install service 'service1' for release 'new-release'",
            TAKE_LOCKS,
            "clear handover signal for service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
        ) + dag!(
            seq!(FINISH_RELEASE),
            seq!(
                "hand over service 'service1' for release 'old-release'",
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'",
            ),
        ) + seq!(RELEASE_LOCKS, REMOVE_OLD_RELEASE),
    );
}

#[test]
fn it_recreates_a_hand_over_service_on_a_change_within_the_release() {
    init_tracing();
    // handing over within a release is not supported yet
    let mut current = device(json!({}), json!({ OLD_IMG_1: image("111") }));
    current["apps"]["my-app-uuid"]["releases"] = json!({
        "new-release": {
            "installed": true,
            "services": {
                "service1": with_env(old_service(1, OLD_IMG_1, "hand-over", running_container("new-release_service1")), "one"),
            }
        }
    });
    assert_workflow(
        current,
        target(json!({
            "service1": with_env(new_service(1, OLD_IMG_1, "hand-over"), "two"),
        })),
        seq!(
            "prepare release 'new-release' for app with uuid 'my-app-uuid'",
            TAKE_LOCKS,
            "stop service 'service1' for release 'new-release'",
            "remove container for service 'service1' for release 'new-release'",
            "install service 'service1' for release 'new-release'",
            "start service 'service1' for release 'new-release'",
            FINISH_RELEASE,
            RELEASE_LOCKS,
        ),
    );
}
