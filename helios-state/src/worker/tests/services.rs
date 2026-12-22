use super::helpers::*;

use mahler::dag::{Dag, dag, par, seq};
use serde_json::{Value, json};

#[test]
fn it_finds_a_workflow_to_fetch_and_install_services() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-new-app-name",
                }
            },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-new-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "service2": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "config": {},
                                },
                                "service3": {
                                    "id": 3,
                                    // repeated image should only generate one pull
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "service4": {
                                    "id": 4,
                                    // different image same digest
                                    "image": "registry2.balena-cloud.com/v2/deafc41f@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "config": {},
                                },
                                // additional images to test download batching
                                "service5": {
                                    "id": 5,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "service6": {
                                    "id": 6,
                                    "image": "alpine:3.20",
                                    "started": true,
                                    "config": {},
                                },

                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'service1' for release 'my-release-uuid'",
                "initialize service 'service2' for release 'my-release-uuid'",
                "initialize service 'service3' for release 'my-release-uuid'",
                "initialize service 'service4' for release 'my-release-uuid'",
                "initialize service 'service5' for release 'my-release-uuid'",
                "initialize service 'service6' for release 'my-release-uuid'",
            )
            + par!(
                "pull image 'ubuntu:latest'",
                "pull image 'registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080'",
                "pull image 'alpine:latest'",
            )
            + par!(
                "tag image 'registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080' \
                        as 'registry2.balena-cloud.com/v2/deafc41f@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080'",
                "pull image 'alpine:3.20'",
            )
            + par!(
                "install service 'service1' for release 'my-release-uuid'",
                "install service 'service2' for release 'my-release-uuid'",
                "install service 'service3' for release 'my-release-uuid'",
                "install service 'service4' for release 'my-release-uuid'",
                "install service 'service5' for release 'my-release-uuid'",
                "install service 'service6' for release 'my-release-uuid'",
            )
            + par!(
                "start service 'service1' for release 'my-release-uuid'",
                "start service 'service2' for release 'my-release-uuid'",
                "start service 'service3' for release 'my-release-uuid'",
                "start service 'service4' for release 'my-release-uuid'",
                "start service 'service5' for release 'my-release-uuid'",
                "start service 'service6' for release 'my-release-uuid'",
            )
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_finds_a_workflow_to_reconfigure_a_service() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "my-service": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "oci": running_container("old_container"),
                                    "config": {
                                        "command": ["sleep", "infinity"],
                                        "entrypoint": ["/bin/sh", "-c"]
                                    },
                                },
                            }
                        }
                    }
                }
            },
            "images": {
                "ubuntu:latest" : {
                    "oci_id": "abcde",
                    "download_progress": 100,
                }
            }
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "my-service": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "config": {
                                        "command": ["sleep", "10"],
                                        "entrypoint": ["/bin/bash", "-c"]
                                    },
                                },
                            }
                        }
                    }
                }
            },
        }),
        release_update(
            "my-release-uuid",
            "my-app-uuid",
            seq!(
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'my-service' for release 'my-release-uuid'",
                "remove container for service 'my-service' for release 'my-release-uuid'",
                "install service 'my-service' for release 'my-release-uuid'",
                "start service 'my-service' for release 'my-release-uuid'",
            ),
        ) + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}

// this should only happen if the someone manually removed the container at some
// point after install
#[test]
fn it_finds_a_workflow_to_reinstall_a_removed_service() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service2": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_service2"),
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
            "images": {
                "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080" : {
                    "oci_id": "abcde",
                    "download_progress": 100,
                },
                "ubuntu:latest": {
                    "oci_id": "defgh",
                    "download_progress": 100
                }
            }
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "config": {},
                                },
                                 "service2": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!(
            "initialize service 'service1' for release 'my-release-uuid'",
            "prepare release 'my-release-uuid' for app with uuid 'my-app-uuid'",
            "install service 'service1' for release 'my-release-uuid'",
            "start service 'service1' for release 'my-release-uuid'",
            "finish release 'my-release-uuid' for app with uuid 'my-app-uuid'",
        ),
    );
}

// this never really happens, but it's useful for testing that the tasks
// are well defined
#[test]
fn it_finds_a_workflow_to_uninstall_service() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_service1"),
                                    "config": {},
                                },
                                "service2": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_service2"),
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
            "images": {
                "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080" : {
                    "oci_id": "abcde",
                    "download_progress": 100,
                }
            }
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!(
            "take locks for app with uuid 'my-app-uuid'",
            "stop service 'service2' for release 'my-release-uuid'",
            "uninstall service 'service2' for release 'my-release-uuid'",
            "release locks for app with uuid 'my-app-uuid'",
        ),
    );
}

#[test]
fn it_finds_a_workflow_to_remove_an_app() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app-name",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "ubuntu:latest",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_service1"),
                                    "config": {},
                                },
                                "service2": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_service2"),
                                    "config": {},
                                },
                            },
                            "networks": {
                                "my-network": {
                                    "oci_name": "my-network_my-app-uuid",
                                    "config": {
                                        "driver": "bridge",
                                        "driver_opts": {},
                                        "enable_ipv6": false,
                                        "internal": false,
                                        "labels": {},
                                        "ipam": {
                                            "driver": "default",
                                            "config": [],
                                            "options": {},
                                        },
                                    },
                                },
                            },
                        }
                    }
                }
            },
            "images": {
                "ubuntu:latest": {
                    "oci_id": "dfe123",
                    "download_progress": 100,
                },
                "registry2.balena-cloud.com/v2/deafbeef@sha256:4923e45e976ab2c67aa0f2eebadab4a59d76b74064313f2c57fdd052c49cb080" : {
                    "oci_id": "abcde",
                    "download_progress": 100,
                }
            }
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {},
        }),
        seq!(
            "remove network 'my-network' for app 'my-app-uuid'",
            "take locks for app with uuid 'my-app-uuid'",
            "stop service 'service1' for release 'my-release-uuid'",
            "uninstall service 'service1' for release 'my-release-uuid'",
            "stop service 'service2' for release 'my-release-uuid'",
            "uninstall service 'service2' for release 'my-release-uuid'",
            "remove release 'my-release-uuid' for app with uuid 'my-app-uuid'",
            "release locks for app with uuid 'my-app-uuid'",
            "remove app with uuid 'my-app-uuid'",
        ),
    );
}

#[test]
fn it_finds_a_workflow_to_update_services_image_metadata() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "one": {
                                    "id": 1,
                                    "image": "sha256:deadbeef",
                                    "started": true,
                                    "oci": running_container("my-release-uuid_one"),
                                    "config": {},
                                },
                                "two": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:b111111111111111111111111111111111111111111111111111111111111111",
                                    "oci": running_container("my-release-uuid_two"),
                                    "started": true,
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "one": {
                                    "id": 1,
                                    "image": "registry2.balena-cloud.com/v2/deafc41f@sha256:a111111111111111111111111111111111111111111111111111111111111111",
                                    "started": true,
                                    "config": {},
                                },
                                "two": {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/deafbeef@sha256:b111111111111111111111111111111111111111111111111111111111111111",
                                    "started": true,
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("update image metadata for service 'one' of release 'my-release-uuid'",),
    );
}

// The worker doesn't have any tasks to update services or delete releases
// so this plan should fail
#[test]
fn it_finds_a_workflow_for_updating_services() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-new-app-name",
                    "releases": {
                        "old-release": {
                            "installed": true,
                            "services": {
                                // this service is being updated
                                "service1": {
                                    "id": 1,
                                    "image": "registry2.balena-cloud.com/v2/oldsvc1@sha256:a111111111111111111111111111111111111111111111111111111111111111",
                                    "started": true,
                                    "oci": running_container("old-release_service1"),
                                    "config": {},
                                },
                                // so is this service, however is not currently running
                                "service2":  {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/oldsvc2@sha256:a222222222222222222222222222222222222222222222222222222222222222",
                                    "started": true,
                                    "oci": stopped_container("old-release_service2"),
                                    "config": {},
                                },
                                // this service should be migrated
                                "service3":  {
                                    "id": 3,
                                    "image": "registry2.balena-cloud.com/v2/oldsvc2@sha256:a333333333333333333333333333333333333333333333333333333333333333",
                                    "started": true,
                                    "oci": running_container("old-release_service3"),
                                    "config": {},
                                },
                                // this service is being removed
                                "service4a":  {
                                    "id": 3,
                                    "image": "registry2.balena-cloud.com/v2/oldsvc4@sha256:a444444444444444444444444444444444444444444444444444444444444444",
                                    "started": true,
                                    "oci": running_container("old-release_service4a"),
                                    "config": {},
                                },

                            }
                        }
                    }
                }
            },
            "images": {
                "registry2.balena-cloud.com/v2/oldsvc1@sha256:a111111111111111111111111111111111111111111111111111111111111111": {
                    "config": {},
                    "download_progress": 100,
                    "oci_id": "111"
                },
                "registry2.balena-cloud.com/v2/oldsvc2@sha256:a222222222222222222222222222222222222222222222222222222222222222": {
                    "config": {},
                    "download_progress": 100,
                    "oci_id": "222"
                },
                "registry2.balena-cloud.com/v2/oldsvc3@sha256:a333333333333333333333333333333333333333333333333333333333333333": {
                    "config": {},
                    "download_progress": 100,
                    "oci_id": "333"
                }
            },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-new-app-name",
                    "releases": {
                        "new-release": {
                            "installed": true,
                            "services": {
                                "service1": {
                                    "id": 1,
                                    "image": "registry2.balena-cloud.com/v2/newsvc1@sha256:b111111111111111111111111111111111111111111111111111111111111111",
                                    "started": true,
                                    "config": {},
                                },
                                "service2":  {
                                    "id": 2,
                                    "image": "registry2.balena-cloud.com/v2/newsvc2@sha256:b222222222222222222222222222222222222222222222222222222222222222",
                                    "started": true,
                                    "config": {},
                                },
                                "service3":  {
                                    "id": 3,
                                    // same image hash as the service from the old release
                                    "image": "registry2.balena-cloud.com/v2/newsvc3@sha256:a333333333333333333333333333333333333333333333333333333333333333",
                                    "started": true,
                                    "config": {},
                                },
                                // this is a new service
                                "service4b":  {
                                    "id": 3,
                                    "image": "registry2.balena-cloud.com/v2/newsvc4@sha256:b444444444444444444444444444444444444444444444444444444444444444",
                                    "started": true,
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'new-release' for app with uuid 'my-app-uuid'",)
            + par!(
                "initialize service 'service1' for release 'new-release'",
                "initialize service 'service2' for release 'new-release'",
                "initialize service 'service3' for release 'new-release'",
                "initialize service 'service4b' for release 'new-release'"
            )
            + par!(
                "pull image 'registry2.balena-cloud.com/v2/newsvc1@sha256:b111111111111111111111111111111111111111111111111111111111111111'",
                "pull image 'registry2.balena-cloud.com/v2/newsvc2@sha256:b222222222222222222222222222222222222222222222222222222222222222'",
                "tag image 'registry2.balena-cloud.com/v2/oldsvc3@sha256:a333333333333333333333333333333333333333333333333333333333333333' as 'registry2.balena-cloud.com/v2/newsvc3@sha256:a333333333333333333333333333333333333333333333333333333333333333'"
            )
            + seq!(
                "pull image 'registry2.balena-cloud.com/v2/newsvc4@sha256:b444444444444444444444444444444444444444444444444444444444444444'"
            )
            + par!(
                // all the operations below can happen concurrently
                // uninstalls cannot happen until all images have been downloaded
                "install service 'service1' for release 'new-release'",
                "install service 'service2' for release 'new-release'",
                "install service 'service4b' for release 'new-release'",
                "uninstall service 'service2' for release 'old-release'",
            )
            + seq!(
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'service1' for release 'old-release'",
                "uninstall service 'service1' for release 'old-release'"
            )
            + dag!(
                seq!("start service 'service1' for release 'new-release'"),
                seq!("start service 'service2' for release 'new-release'"),
                seq!("start service 'service4b' for release 'new-release'"),
                par!(
                    "remove data for 'service3' for release 'old-release'",
                    "migrate service 'service3' to release 'new-release'"
                ),
                seq!(
                    "stop service 'service4a' for release 'old-release'",
                    "uninstall service 'service4a' for release 'old-release'"
                ),
            )
            + par!(
                "finish release 'new-release' for app with uuid 'my-app-uuid'",
                "remove release 'old-release' for app with uuid 'my-app-uuid'"
            )
            + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_orders_service_start_by_depends_on() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "db": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "web": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_started", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'db' for release 'my-release-uuid'",
                "initialize service 'web' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            // db is installed before web as a dependency, web installs while db starts
            + seq!("install service 'db' for release 'my-release-uuid'")
            + par!(
                "start service 'db' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            )
            + seq!("start service 'web' for release 'my-release-uuid'")
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_awaits_health_before_starting_a_dependent() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "db": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "web": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'db' for release 'my-release-uuid'",
                "initialize service 'web' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            // db is installed before web as a dependency, web installs while db starts
            + seq!("install service 'db' for release 'my-release-uuid'")
            + par!(
                "start service 'db' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            )
            // db must report healthy before web may start
            + seq!(
                "wait until service 'db' for release 'my-release-uuid' is healthy",
                "start service 'web' for release 'my-release-uuid'",
            )
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_awaits_completion_before_starting_a_dependent() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "migrate": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "web": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "migrate": {"condition": "service_completed_successfully", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'migrate' for release 'my-release-uuid'",
                "initialize service 'web' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            + seq!("install service 'migrate' for release 'my-release-uuid'")
            + par!(
                "start service 'migrate' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            )
            // migrate must exit 0 before web may start
            + seq!(
                "wait until service 'migrate' for release 'my-release-uuid' has completed",
                "start service 'web' for release 'my-release-uuid'",
            )
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_emits_a_single_await_for_a_shared_healthy_dependency() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "db": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "web": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                                "api": {
                                    "id": 3,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'api' for release 'my-release-uuid'",
                "initialize service 'db' for release 'my-release-uuid'",
                "initialize service 'web' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            + seq!("install service 'db' for release 'my-release-uuid'")
            + par!(
                "install service 'api' for release 'my-release-uuid'",
                "start service 'db' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            )
            // a single await for the shared 'db' dependency gates both dependents
            + seq!("wait until service 'db' for release 'my-release-uuid' is healthy")
            + par!(
                "start service 'api' for release 'my-release-uuid'",
                "start service 'web' for release 'my-release-uuid'",
            )
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

// One service depended on under two different conditions emits a separate await
// per condition.
//
// TODO: both starts are gated on both awaits, so 'on-healthy' waits for the
// completion await it does not depend on. mahler chains each planning level
// through a single join, so a start cannot attach to one await branch. Asserted
// as-is to pin current behaviour; the plan-ordering fix will update it.
#[test]
fn it_emits_separate_awaits_for_a_shared_dependency_under_two_conditions() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "shared": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "on-healthy": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "shared": {"condition": "service_healthy", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                                "on-completed": {
                                    "id": 3,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "shared": {"condition": "service_completed_successfully", "restart": false, "required": true}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'on-completed' for release 'my-release-uuid'",
                "initialize service 'on-healthy' for release 'my-release-uuid'",
                "initialize service 'shared' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            + seq!("install service 'shared' for release 'my-release-uuid'")
            + par!(
                "install service 'on-completed' for release 'my-release-uuid'",
                "install service 'on-healthy' for release 'my-release-uuid'",
                "start service 'shared' for release 'my-release-uuid'",
            )
            // the completion await is scoped to the whole oci subfield, since
            // the exit code sits next to the status, so it cannot run
            // concurrently with the health await
            + seq!("wait until service 'shared' for release 'my-release-uuid' has completed")
            + par!(
                "start service 'on-completed' for release 'my-release-uuid'",
                "wait until service 'shared' for release 'my-release-uuid' is healthy",
            )
            + seq!("start service 'on-healthy' for release 'my-release-uuid'")
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_awaits_an_optional_healthy_dependency() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "db": {
                                    "id": 1,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "config": {},
                                },
                                "web": {
                                    "id": 2,
                                    "image": "alpine:latest",
                                    "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": false}
                                    },
                                    "config": {},
                                },
                            }
                        }
                    }
                }
            },
        }),
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'db' for release 'my-release-uuid'",
                "initialize service 'web' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            // db is installed before web as a dependency, web installs while db starts
            + seq!("install service 'db' for release 'my-release-uuid'")
            + par!(
                "start service 'db' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            )
            // an optional dependency is waited on like a required one, it only
            // differs once the condition has terminally failed
            + seq!("optionally wait until service 'db' for release 'my-release-uuid' is healthy")
            + seq!("start service 'web' for release 'my-release-uuid'")
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_orders_a_realistic_dependency_graph() {
    init_tracing();
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": { "my-app-uuid": { "id": 1, "name": "my-app" } },
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {
                "my-app-uuid": {
                    "id": 1,
                    "name": "my-app",
                    "releases": {
                        "my-release-uuid": {
                            "installed": true,
                            "services": {
                                "db": {
                                    "id": 1, "image": "alpine:latest", "started": true, "config": {}
                                },
                                "oneshot": {
                                    "id": 2, "image": "alpine:latest", "started": true, "config": {}
                                },
                                "server": {
                                    "id": 3, "image": "alpine:latest", "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": true}
                                    },
                                    "config": {}
                                },
                                "client": {
                                    "id": 4, "image": "alpine:latest", "started": true,
                                    "depends_on": {
                                        "db": {"condition": "service_healthy", "restart": false, "required": true},
                                        "server": {"condition": "service_started", "restart": false, "required": true},
                                        "oneshot": {"condition": "service_completed_successfully", "restart": false, "required": true}
                                    },
                                    "config": {}
                                }
                            }
                        }
                    }
                }
            },
        }),
        // db and oneshot have no deps and are installed and started in parallel.
        // Each dependent is installed once its dependencies are. A single
        // `await db healthy` is shared by server and client. server starts after
        // db is healthy, concurrently with the oneshot await; client starts last,
        // gated on db healthy, server started and oneshot completed.
        seq!("initialize release 'my-release-uuid' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'client' for release 'my-release-uuid'",
                "initialize service 'db' for release 'my-release-uuid'",
                "initialize service 'oneshot' for release 'my-release-uuid'",
                "initialize service 'server' for release 'my-release-uuid'",
            )
            + seq!("pull image 'alpine:latest'")
            + par!(
                "install service 'db' for release 'my-release-uuid'",
                "install service 'oneshot' for release 'my-release-uuid'",
            )
            + par!(
                "start service 'db' for release 'my-release-uuid'",
                "start service 'oneshot' for release 'my-release-uuid'",
                "install service 'server' for release 'my-release-uuid'",
            )
            + par!(
                "install service 'client' for release 'my-release-uuid'",
                "wait until service 'db' for release 'my-release-uuid' is healthy",
            )
            + par!(
                "wait until service 'oneshot' for release 'my-release-uuid' has completed",
                "start service 'server' for release 'my-release-uuid'",
            )
            + seq!("start service 'client' for release 'my-release-uuid'")
            + seq!("finish release 'my-release-uuid' for app with uuid 'my-app-uuid'"),
    );
}

/// Current and target state for `web`, installed but not started, depending on
/// `dep` under `condition` with the given `required` flag. `dep` is started and
/// observed in `dep_container`.
fn start_gated_on_dependency(
    condition: &str,
    required: bool,
    dep_container: Value,
) -> (Value, Value) {
    let current = json!({
        "uuid": "my-device-uuid",
        "apps": {
            "my-app-uuid": {
                "id": 1,
                "name": "my-app",
                "releases": {
                    "my-release-uuid": {
                        "installed": true,
                        "services": {
                            "dep": {
                                "id": 1,
                                "image": "alpine:latest",
                                "started": true,
                                "oci": dep_container,
                                "config": {},
                            },
                            "web": {
                                "id": 2,
                                "image": "alpine:latest",
                                "started": false,
                                "depends_on": {
                                    "dep": {"condition": condition, "restart": false, "required": required}
                                },
                                "oci": created_container("web_my-release-uuid"),
                                "config": {},
                            },
                        }
                    }
                }
            }
        },
    });

    let target = json!({
        "uuid": "my-device-uuid",
        "apps": {
            "my-app-uuid": {
                "id": 1,
                "name": "my-app",
                "releases": {
                    "my-release-uuid": {
                        "installed": true,
                        "services": {
                            "dep": {
                                "id": 1,
                                "image": "alpine:latest",
                                "started": true,
                                "config": {},
                            },
                            "web": {
                                "id": 2,
                                "image": "alpine:latest",
                                "started": true,
                                "depends_on": {
                                    "dep": {"condition": condition, "restart": false, "required": required}
                                },
                                "config": {},
                            },
                        }
                    }
                }
            }
        },
    });

    (current, target)
}

/// Assert the planner skips the start of `web` because its required dependency
/// is observed in a state that can never meet the condition.
fn assert_start_skipped(condition: &str, dep_container: Value) {
    let (current, target) = start_gated_on_dependency(condition, true, dep_container);
    assert_exception(
        current,
        target,
        "/apps/my-app-uuid/releases/my-release-uuid/services/web/started",
        "service 'web' depends on a service that can no longer meet its condition",
    );
}

#[test]
fn it_skips_a_start_gated_on_a_dependency_with_no_healthcheck() {
    init_tracing();
    // a running dependency reporting no health has no healthcheck configured, so
    // `service_healthy` can never hold
    assert_start_skipped("service_healthy", running_container("dep_my-release-uuid"));
}

#[test]
fn it_skips_a_start_gated_on_an_unhealthy_dependency() {
    init_tracing();
    let mut dep = running_container("dep_my-release-uuid");
    dep["health"] = json!("unhealthy");

    assert_start_skipped("service_healthy", dep);
}

#[test]
fn it_starts_a_service_whose_optional_dependency_failed_its_condition() {
    init_tracing();
    let mut dep = running_container("dep_my-release-uuid");
    dep["health"] = json!("unhealthy");

    // the dependency can no longer become healthy, so there is nothing left to
    // await: 'web' starts anyway, with a warning
    let (current, target) = start_gated_on_dependency("service_healthy", false, dep);
    assert_workflow(
        current,
        target,
        seq!("start service 'web' for release 'my-release-uuid'"),
    );
}

#[test]
fn it_skips_a_start_gated_on_a_dependency_that_exited_with_an_error() {
    init_tracing();
    // already exited non-zero, so `service_completed_successfully` can never hold
    let mut dep = stopped_container("dep_my-release-uuid");
    dep["exit_code"] = json!(137);

    assert_start_skipped("service_completed_successfully", dep);
}

#[test]
fn it_recreates_a_service_that_joined_a_reconfigured_namespace() {
    init_tracing();
    // 'web' joins the namespace of 'db', which goes away with its container, so
    // both are recreated even though only 'db' changed
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "my-release-uuid": {
                    "installed": true,
                    "services": {
                        "db": {
                            "id": 1,
                            "image": "alpine:latest",
                            "started": true,
                            "config": {"command": ["sh", "-c", "old"]},
                            "oci": running_container("db_my-release-uuid"),
                        },
                        "web": {
                            "id": 2,
                            "image": "alpine:latest",
                            "started": true,
                            "config": {"network_mode": "service:db"},
                            "depends_on": {
                                "db": {"condition": "service_started", "restart": true, "required": true}
                            },
                            "oci": running_container("web_my-release-uuid"),
                        },
                    }
                }
            }}},
            "images": {"alpine:latest": {"config": {}, "download_progress": 100, "oci_id": "111"}},
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "my-release-uuid": {
                    "installed": true,
                    "services": {
                        "db": {
                            "id": 1,
                            "image": "alpine:latest",
                            "started": true,
                            "config": {"command": ["sh", "-c", "new"]},
                        },
                        "web": {
                            "id": 2,
                            "image": "alpine:latest",
                            "started": true,
                            "config": {"network_mode": "service:db"},
                            "depends_on": {
                                "db": {"condition": "service_started", "restart": true, "required": true}
                            },
                        },
                    }
                }
            }}},
        }),
        seq!(
            "prepare release 'my-release-uuid' for app with uuid 'my-app-uuid'",
            "take locks for app with uuid 'my-app-uuid'",
            // the service that joined the namespace is removed first, then the
            // dependency is replaced
            "stop service 'web' for release 'my-release-uuid'",
            "remove container for service 'web' for release 'my-release-uuid'",
            "stop service 'db' for release 'my-release-uuid'",
            "remove container for service 'db' for release 'my-release-uuid'",
            "install service 'db' for release 'my-release-uuid'",
        ) + par!(
            "start service 'db' for release 'my-release-uuid'",
            "install service 'web' for release 'my-release-uuid'",
        ) + seq!(
            "start service 'web' for release 'my-release-uuid'",
            "finish release 'my-release-uuid' for app with uuid 'my-app-uuid'",
            "release locks for app with uuid 'my-app-uuid'",
        ),
    );
}

#[test]
fn it_recreates_a_restarting_dependent_when_its_dependency_changes_across_releases() {
    init_tracing();
    // only 'db' changes in the new release, but 'web' has a `restart: true`
    // dependency on it, so it is re-created instead of migrated
    let db = |cmd: &str| {
        json!({
            "id": 1,
            "image": "alpine:latest",
            "started": true,
            "config": {"command": ["sh", "-c", cmd]},
        })
    };
    let web = json!({
        "id": 2,
        "image": "alpine:latest",
        "started": true,
        "config": {},
        "depends_on": {
            "db": {"condition": "service_started", "restart": true, "required": true}
        },
    });
    let with_container = |mut svc: Value, name: &str| {
        svc["oci"] = running_container(name);
        svc
    };
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "old-release": {
                    "installed": true,
                    "services": {
                        "db": with_container(db("old"), "old-release_db"),
                        "web": with_container(web.clone(), "old-release_web"),
                    }
                }
            }}},
            "images": {"alpine:latest": {"config": {}, "download_progress": 100, "oci_id": "111"}},
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "new-release": {
                    "installed": true,
                    "services": {"db": db("new"), "web": web}
                }
            }}},
        }),
        seq!("initialize release 'new-release' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'db' for release 'new-release'",
                "initialize service 'web' for release 'new-release'",
            )
            + seq!(
                "install service 'db' for release 'new-release'",
                "take locks for app with uuid 'my-app-uuid'",
                // 'web' is removed before the 'db' it depends on
                "stop service 'web' for release 'old-release'",
                "uninstall service 'web' for release 'old-release'",
                "stop service 'db' for release 'old-release'",
                "uninstall service 'db' for release 'old-release'",
            )
            + par!(
                "remove release 'old-release' for app with uuid 'my-app-uuid'",
                "start service 'db' for release 'new-release'",
                "install service 'web' for release 'new-release'",
            )
            + seq!(
                "start service 'web' for release 'new-release'",
                "finish release 'new-release' for app with uuid 'my-app-uuid'",
                "release locks for app with uuid 'my-app-uuid'",
            ),
    );
}

#[test]
fn it_migrates_a_restarting_dependent_along_with_its_dependency() {
    init_tracing();
    // 'web' has a `restart: true` dependency on 'db', neither changes in the new
    // release, so both are migrated while only 'log' is re-created
    let svc = |id: u32, cmd: &str| {
        json!({
            "id": id,
            "image": "alpine:latest",
            "started": true,
            "config": {"command": ["sh", "-c", cmd]},
        })
    };
    let web = json!({
        "id": 2,
        "image": "alpine:latest",
        "started": true,
        "config": {},
        "depends_on": {
            "db": {"condition": "service_started", "restart": true, "required": true}
        },
    });
    let with_container = |mut svc: Value, name: &str| {
        svc["oci"] = running_container(name);
        svc
    };
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "old-release": {
                    "installed": true,
                    "services": {
                        "db": with_container(svc(1, "db"), "old-release_db"),
                        "web": with_container(web.clone(), "old-release_web"),
                        "log": with_container(svc(3, "old"), "old-release_log"),
                    }
                }
            }}},
            "images": {"alpine:latest": {"config": {}, "download_progress": 100, "oci_id": "111"}},
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "new-release": {
                    "installed": true,
                    "services": {"db": svc(1, "db"), "web": web, "log": svc(3, "new")}
                }
            }}},
        }),
        seq!("initialize release 'new-release' for app with uuid 'my-app-uuid'")
            + par!(
                "initialize service 'db' for release 'new-release'",
                "initialize service 'log' for release 'new-release'",
                "initialize service 'web' for release 'new-release'",
            )
            + seq!(
                "install service 'log' for release 'new-release'",
                // services are only migrated once locks are taken
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'log' for release 'old-release'",
                "uninstall service 'log' for release 'old-release'",
            )
            + dag!(
                seq!("start service 'log' for release 'new-release'"),
                par!(
                    "remove data for 'db' for release 'old-release'",
                    "migrate service 'db' to release 'new-release'",
                ),
                par!(
                    "remove data for 'web' for release 'old-release'",
                    "migrate service 'web' to release 'new-release'",
                ),
            )
            + par!(
                "finish release 'new-release' for app with uuid 'my-app-uuid'",
                "remove release 'old-release' for app with uuid 'my-app-uuid'",
            )
            + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_migrates_a_restarting_dependent_whose_dependency_is_not_in_its_release() {
    init_tracing();
    // 'db' is already in the new release but not in the release of 'web'
    // but we can assume it's part of an interrupted migration otherwise 'web' would already
    // be gone given the uninstall ordering enforced by the engine.
    let db = json!({
        "id": 1,
        "image": "alpine:latest",
        "started": true,
        "config": {},
    });
    let web = json!({
        "id": 2,
        "image": "alpine:latest",
        "started": true,
        "config": {"network_mode": "service:db"},
        "depends_on": {
            "db": {"condition": "service_started", "restart": true, "required": true}
        },
    });
    let with_container = |mut svc: Value, name: &str| {
        svc["oci"] = running_container(name);
        svc
    };
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "old-release": {
                    "installed": true,
                    "services": {"web": with_container(web.clone(), "old-release_web")}
                },
                "new-release": {
                    "installed": false,
                    "services": {"db": with_container(db.clone(), "new-release_db")}
                }
            }}},
            "images": {"alpine:latest": {"config": {}, "download_progress": 100, "oci_id": "111"}},
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "new-release": {
                    "installed": true,
                    "services": {"db": db, "web": web}
                }
            }}},
        }),
        seq!("initialize service 'web' for release 'new-release'",)
            + par!(
                "remove data for 'web' for release 'old-release'",
                "migrate service 'web' to release 'new-release'",
            )
            + par!(
                "finish release 'new-release' for app with uuid 'my-app-uuid'",
                "remove release 'old-release' for app with uuid 'my-app-uuid'",
            ),
    );
}

fn service_with_dependency_device(
    web_config: serde_json::Value,
    web_depends_on: serde_json::Value,
    with_containers: bool,
) -> serde_json::Value {
    let oci = |name: &str| {
        if with_containers {
            running_container(name)
        } else {
            serde_json::Value::Null
        }
    };
    let mut db = json!({
        "id": 1,
        "image": "alpine:latest",
        "started": true,
        "config": {},
    });
    let mut web = json!({
        "id": 2,
        "image": "alpine:latest",
        "started": true,
        "depends_on": web_depends_on,
        "config": web_config,
    });
    if with_containers {
        db["oci"] = oci("my-release-uuid_db");
        web["oci"] = oci("my-release-uuid_web");
    }
    let mut device = json!({
        "uuid": "my-device-uuid",
        "apps": {
            "my-app-uuid": {
                "id": 1,
                "name": "my-app-name",
                "releases": {
                    "my-release-uuid": {
                        "installed": true,
                        "services": { "db": db, "web": web }
                    }
                }
            }
        },
    });
    if with_containers {
        device["images"] = json!({
            "alpine:latest": {"oci_id": "abcde", "download_progress": 100}
        });
    }
    device
}

#[test]
fn it_finds_a_workflow_to_recreate_a_service_with_a_new_dependency() {
    init_tracing();
    let depends_on =
        json!({"db": {"condition": "service_started", "restart": false, "required": true}});
    assert_workflow(
        service_with_dependency_device(json!({"command": ["sleep", "infinity"]}), json!({}), true),
        service_with_dependency_device(json!({"command": ["sleep", "10"]}), depends_on, false),
        release_update(
            "my-release-uuid",
            "my-app-uuid",
            seq!(
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'web' for release 'my-release-uuid'",
                "remove container for service 'web' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
                "start service 'web' for release 'my-release-uuid'",
            ),
        ) + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_finds_a_workflow_to_recreate_a_service_when_only_its_dependencies_change() {
    init_tracing();
    let config = json!({"command": ["sleep", "infinity"]});
    let depends_on =
        json!({"db": {"condition": "service_started", "restart": false, "required": true}});
    assert_workflow(
        service_with_dependency_device(config.clone(), json!({}), true),
        service_with_dependency_device(config, depends_on, false),
        release_update(
            "my-release-uuid",
            "my-app-uuid",
            seq!(
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'web' for release 'my-release-uuid'",
                "remove container for service 'web' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
                "start service 'web' for release 'my-release-uuid'",
            ),
        ) + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}

#[test]
fn it_recreates_an_ipc_dependent_after_its_dependency_on_an_env_var_change() {
    init_tracing();
    // 'sidecar' joins the IPC namespace of 'web', which the target parser turns
    // into a `restart: true` dependency. An app wide variable changes both, so
    // 'sidecar' must only be created once the new 'web' container exists,
    // otherwise it would join the namespace of the container being replaced
    let services = |value: &str| {
        json!({
            "web": {
                "id": 1,
                "image": "alpine:latest",
                "started": true,
                "config": {"ipc": "shareable", "environment": {"FOO": value}},
            },
            "sidecar": {
                "id": 2,
                "image": "alpine:latest",
                "started": true,
                "config": {"ipc": "service:web", "environment": {"FOO": value}},
                "depends_on": {
                    "web": {"condition": "service_started", "restart": true, "required": true}
                },
            },
        })
    };
    let mut current = services("one");
    current["web"]["oci"] = running_container("web_my-release-uuid");
    current["sidecar"]["oci"] = running_container("sidecar_my-release-uuid");
    assert_workflow(
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "my-release-uuid": {"installed": true, "services": current}
            }}},
            "images": {"alpine:latest": {"config": {}, "download_progress": 100, "oci_id": "111"}},
        }),
        json!({
            "uuid": "my-device-uuid",
            "apps": {"my-app-uuid": {"id": 1, "name": "my-app", "releases": {
                "my-release-uuid": {"installed": true, "services": services("two")}
            }}},
        }),
        release_update(
            "my-release-uuid",
            "my-app-uuid",
            seq!(
                "take locks for app with uuid 'my-app-uuid'",
                "stop service 'sidecar' for release 'my-release-uuid'",
                "remove container for service 'sidecar' for release 'my-release-uuid'",
                "stop service 'web' for release 'my-release-uuid'",
                "remove container for service 'web' for release 'my-release-uuid'",
                "install service 'web' for release 'my-release-uuid'",
            ) + par!(
                "install service 'sidecar' for release 'my-release-uuid'",
                "start service 'web' for release 'my-release-uuid'",
            ) + seq!("start service 'sidecar' for release 'my-release-uuid'"),
        ) + seq!("release locks for app with uuid 'my-app-uuid'"),
    );
}
