use helios_state::models::{App, Device, ImageRef};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::watch::Receiver;
use tracing::{error, info, instrument, trace};

use crate::state::{
    LocalState, UpdateStatus as LocalUpdateStatus, models::ContainerStatus as LocalServiceStatus,
};
use crate::util::http::Uri;
use crate::util::interrupt::Interrupt;
use crate::util::request::{Patch, PatchError, RequestConfig};
use crate::util::types::Uuid;

use super::config::RemoteConfig;

#[derive(Serialize, Debug, PartialEq, Eq)]
enum ServiceStatus {
    Downloading,
    Downloaded,
    Installing,
    Installed,
    Running,
    Stopping,
    Stopped,
    Dead,
    /// A service running alongside another copy of it, while one hands over
    /// to the other
    #[serde(rename = "Handing over")]
    HandingOver,
}

#[derive(Clone, Serialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum UpdateStatus {
    Rejected,
    Aborted,
    Downloading,
    Downloaded,
    #[serde(rename = "applying changes")]
    ApplyingChanges,
    Done,
}

#[derive(Serialize, Debug)]
struct ServiceReport {
    /// The service ImageUri without the sha
    image: String,
    /// The service runtime status
    status: ServiceStatus,
    // Service image pull progress
    #[serde(skip_serializing_if = "Option::is_none")]
    download_progress: Option<u8>,
}

#[derive(Serialize, Debug)]
struct ReleaseReport {
    update_status: UpdateStatus,
    services: HashMap<String, ServiceReport>,
}

#[derive(Serialize, Debug)]
struct AppReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    release_uuid: Option<Uuid>,
    releases: HashMap<Uuid, ReleaseReport>,
}

#[derive(Serialize, Debug)]
struct DeviceReport {
    // the apps object should not be present if the
    // previous report apps match the current report
    #[serde(skip_serializing_if = "Option::is_none")]
    apps: Option<HashMap<Uuid, AppReport>>,
}

// The state for report
#[derive(Serialize, Debug)]
struct Report(HashMap<String, DeviceReport>);

impl Report {
    pub fn new(device: HashMap<String, DeviceReport>) -> Self {
        Report(device)
    }
}

impl From<Report> for Value {
    fn from(value: Report) -> Self {
        serde_json::to_value(value)
            // This is probably a bug in the types, it shouldn't really happen
            .expect("state report serialization failed")
    }
}

/// return `ApplyingChanges` as status unless the seek status has returned
/// `aborted`
fn applying_unless_aborted(status: &LocalUpdateStatus) -> UpdateStatus {
    // report as applying changes unless the target state apply
    // has reported the status as aborted
    match status {
        LocalUpdateStatus::Aborted => UpdateStatus::Aborted,
        _ => UpdateStatus::ApplyingChanges,
    }
}

#[cfg(feature = "balenahup")]
fn report_host_app(
    host_state: crate::state::models::Host,
    seek_status: &LocalUpdateStatus,
    authorized_apps: &[Uuid],
    apps: &mut HashMap<Uuid, AppReport>,
) {
    use crate::state::models::OverlayStatus;

    // the device does not know the host app yet, or has no access to it
    let Some(app_uuid) = host_state
        .app
        .filter(|app_uuid| authorized_apps.contains(app_uuid))
    else {
        return;
    };

    let release_uuid = host_state
        .releases
        .iter()
        .find(|(_, rel)| host_state.meta.build.as_ref() == Some(&rel.hostapp.build))
        .map(|(uuid, _)| uuid.clone());

    let rejected_release = host_state.rejected_release;

    for (rel_uuid, release) in host_state.releases {
        let (update_status, service_status, app_release) =
            if Some(&rel_uuid) == release_uuid.as_ref() {
                (
                    UpdateStatus::Done,
                    ServiceStatus::Running,
                    Some(rel_uuid.clone()),
                )
            } else {
                (
                    applying_unless_aborted(seek_status),
                    ServiceStatus::Installing,
                    None,
                )
            };

        let app = apps.entry(app_uuid.clone()).or_insert(AppReport {
            release_uuid: app_release,
            releases: HashMap::new(),
        });

        // Overlay extensions are services of the host release, mirroring the
        // target format where they arrive as services of the hostapp release.
        let services = std::iter::once((
            "hostapp".to_owned(),
            ServiceReport {
                image: release.hostapp.image.repo(),
                status: service_status,
                download_progress: None,
            },
        ))
        .chain(release.overlays.iter().map(|(name, overlay)| {
            (
                name.clone(),
                ServiceReport {
                    image: overlay.image.repo(),
                    status: match overlay.status {
                        // carried by the running kernel
                        OverlayStatus::Active => ServiceStatus::Running,
                        // staged on its ext_* volume, awaiting the reboot
                        OverlayStatus::Deployed => ServiceStatus::Installed,
                        // on disk but inert: the kernel it claims is not the one
                        // running.
                        OverlayStatus::Stale => ServiceStatus::Installed,
                        // the activation container did not exit cleanly: a
                        // terminal failure, not work still in progress
                        OverlayStatus::Failed => ServiceStatus::Dead,
                    },
                    download_progress: None,
                },
            )
        }))
        .collect();

        app.releases.insert(
            rel_uuid,
            ReleaseReport {
                update_status,
                services,
            },
        );
    }

    // If the host has a `rejected_release`, add the release with
    // `update_status: "rejected"`. This is independent of any still running releases.
    if let Some(rejected) = rejected_release {
        let app = apps.entry(app_uuid).or_insert(AppReport {
            release_uuid: None,
            releases: HashMap::new(),
        });
        app.releases.insert(
            rejected,
            ReleaseReport {
                update_status: UpdateStatus::Rejected,
                services: HashMap::new(),
            },
        );
    }
}

impl From<LocalState> for DeviceReport {
    fn from(state: LocalState) -> Self {
        let mut apps = HashMap::new();

        let LocalState {
            authorized_apps,
            status: seek_status,
            device:
                Device {
                    #[cfg(feature = "balenahup")]
                    host,
                    apps: userapps,
                    images,
                    ..
                },
            ..
        } = state;

        // Convert the host data into an app report if any
        #[cfg(feature = "balenahup")]
        if let Some(host) = host {
            report_host_app(host, &seek_status, &authorized_apps, &mut apps);
        }

        // convert the user apps to an accepted report
        for (app_uuid, app) in userapps {
            // do not report on apps to which the device has no access
            if !authorized_apps.contains(&app_uuid) {
                continue;
            }

            let App {
                releases,
                rejected_release,
                ..
            } = app;
            let release_is_unique = releases.len() == 1;

            // running containers per service name, more than one meaning a
            // handover is in progress
            let mut running: HashMap<String, usize> = HashMap::new();
            if !release_is_unique {
                for (svc_name, svc) in releases.values().flat_map(|rel| rel.services.iter()) {
                    if svc
                        .oci
                        .as_ref()
                        .is_some_and(|c| c.status == LocalServiceStatus::Running)
                    {
                        *running.entry(svc_name.clone()).or_default() += 1;
                    }
                }
            }

            for (rel_uuid, rel) in releases {
                for (svc_name, svc) in rel.services {
                    let svc_img = if let ImageRef::Uri(img) = svc.image {
                        img
                    } else {
                        // skip services that don't have an image uri defined
                        continue;
                    };
                    // Get the status of the app as services based on
                    // whether the running release is the current release
                    let (service_status, download_progress) =
                        match svc.oci.as_ref().map(|c| &c.status) {
                            // there is no container yet, the service is either
                            // downloading or installing depending on the download
                            // progress
                            None => {
                                let maybe_img = images.get(&svc_img);
                                if maybe_img.is_none() {
                                    (ServiceStatus::Downloading, Some(0))
                                } else if let Some(img) = maybe_img
                                    && img.download_progress < 100
                                {
                                    (ServiceStatus::Downloading, Some(img.download_progress))
                                } else if svc.installing {
                                    (ServiceStatus::Installing, None)
                                } else {
                                    (ServiceStatus::Downloaded, None)
                                }
                            }
                            Some(LocalServiceStatus::Created) => (ServiceStatus::Installed, None),
                            Some(LocalServiceStatus::Running) => {
                                let status = if running.get(&svc_name).is_some_and(|n| *n > 1) {
                                    ServiceStatus::HandingOver
                                } else {
                                    ServiceStatus::Running
                                };
                                (status, None)
                            }
                            Some(LocalServiceStatus::Stopping) => (ServiceStatus::Stopping, None),
                            Some(LocalServiceStatus::Stopped(_)) => (ServiceStatus::Stopped, None),
                            Some(LocalServiceStatus::Dead) => (ServiceStatus::Dead, None),
                        };

                    let (update_status, cur_release_uuid) =
                        // derive the update status from the service status if downloading|downloaded
                        if service_status == ServiceStatus::Downloading {
                            (UpdateStatus::Downloading, None)
                        } else if service_status == ServiceStatus::Downloaded {
                            (UpdateStatus::Downloaded, None)
                        // if the release has been finalized, then report it as the current release
                        } else if release_is_unique && rel.installed {
                            (UpdateStatus::Done, Some(rel_uuid.clone()))
                        // otherwise assume is applying unless the stare engine reports 'aborted'
                        } else {
                            (applying_unless_aborted(&seek_status), None)
                        };

                    // Get or create the app
                    let app = apps.entry(app_uuid.clone()).or_insert(AppReport {
                        release_uuid: cur_release_uuid,
                        releases: HashMap::new(),
                    });

                    let release = app
                        .releases
                        .entry(rel_uuid.clone())
                        .or_insert(ReleaseReport {
                            update_status: update_status.clone(),
                            services: HashMap::new(),
                        });

                    // use the lowest status precedence
                    if release.update_status > update_status {
                        release.update_status = update_status;
                    }

                    release.services.insert(
                        svc_name,
                        ServiceReport {
                            image: svc_img.repo(),
                            status: service_status,
                            download_progress,
                        },
                    );
                }
            }

            // If the app contains a `rejected_release` property, add the release with
            // `update_status: "rejected"`. This is independent of any still running releases.
            if let Some(rejected) = rejected_release {
                let report = apps.entry(app_uuid).or_insert(AppReport {
                    release_uuid: None,
                    releases: HashMap::new(),
                });
                report.releases.insert(
                    rejected,
                    ReleaseReport {
                        update_status: UpdateStatus::Rejected,
                        services: HashMap::new(),
                    },
                );
            }
        }

        DeviceReport { apps: Some(apps) }
    }
}

impl From<LocalState> for Report {
    fn from(state: LocalState) -> Self {
        Report::new(HashMap::from([(
            state.device.uuid.clone().into(),
            state.into(),
        )]))
    }
}

fn get_report_client(config: &RemoteConfig) -> Patch {
    let uri = config.api_endpoint.clone();
    let endpoint = Uri::from_parts(uri, "/device/v3/state", None)
        .expect("remote API endpoint must be a valid URI")
        .to_string();

    let client_config = RequestConfig {
        timeout: config.request.timeout,
        min_interval: config.request.poll_min_interval,
        max_backoff: config.request.poll_interval,
        auth_token: Some(config.api_key.to_string()),
    };

    Patch::new(endpoint, client_config)
}

// Return type from send_report
type LastReport = Option<Value>;

fn calculate_report_diff(
    device_uuid: String,
    last_report: &Option<Value>,
    new_report: Value,
) -> Value {
    let mut new_report = new_report;

    // calculate differences with the last report
    if let Some(old_device) = last_report
        .as_ref()
        .and_then(|old_report| old_report.get(&device_uuid))
        && let Some(device) = new_report
            .get_mut(&device_uuid)
            .and_then(|d| d.as_object_mut())
    {
        // If apps haven't changed at all, remove the apps key
        if device.get("apps") == old_device.get("apps") {
            device.remove("apps");
        }
    }

    new_report
}

async fn send_report(
    client: &mut Patch,
    report: Report,
    last_report: LastReport,
    interrupt: Interrupt,
) -> LastReport {
    let device_uuid = report
        .0
        .keys()
        .last()
        .expect("report cannot be empty")
        .clone();

    // FIXME: this may conflict with service installs coming from the supervisor. Needs testing
    // Once we implement more complete service management, reporting can be done by this service
    // and we will block report calls from the legacy supervisor to the backend
    let full_report: Value = report.into();
    let diff = calculate_report_diff(device_uuid, &last_report, full_report.clone());

    match client.patch(diff, Some(interrupt)).await {
        Ok(_) => Some(full_report),
        Err(PatchError::Cancelled) => last_report,
        Err(e) => {
            error!("report failed: {e}");
            last_report
        }
    }
}

#[instrument(name = "report", skip_all)]
pub async fn start_report(config: RemoteConfig, mut state_rx: Receiver<LocalState>) {
    let mut report_client = get_report_client(&config);

    info!("waiting for state changes");
    let mut last_report = LastReport::None;
    let mut state_changed = false;
    'report: loop {
        // loop again if the state changed while waiting for the previous patch to complete
        if !state_changed && state_rx.changed().await.is_err() {
            break;
        }

        let report = state_rx.borrow_and_update().clone().into();
        let interrupt = Interrupt::new();
        let report_future = send_report(
            &mut report_client,
            report,
            last_report.clone(),
            interrupt.clone(),
        );
        tokio::pin!(report_future);

        // Wait for the report to be sent. Only interrupt the patch if the channel closes,
        // which indicates an error condition. State changes during the request should not
        // interrupt it - we'll report the new state after this request completes.
        state_changed = false;
        last_report = loop {
            tokio::select! {
                res = &mut report_future => break res,
                res = state_rx.changed() => {
                    if res.is_err() {
                        // Channel closed - interrupt the request and exit
                        interrupt.trigger();
                        report_future.await;
                        break 'report;
                    }

                    // mark the state changed and keep waiting
                    state_changed = true
                }
            }
        };
    }
    trace!("state channel closed");
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::state::models::Device;

    use super::*;

    #[test]
    fn it_reports_authorized_apps() {
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": {
                "ubuntu": {
                    "oci_id": "sha256:abc",
                    "download_progress": 100,
                },
                "alpine": {
                    "download_progress": 50,
                },
                "fedora": {
                    "oci_id": "sha256:def",
                    "download_progress": 100,
                }
            },
            "apps": {
                "my-app": {
                    "id": 1,
                    "releases": {
                        "new-release": {
                            "installed": false,
                            "services": {
                                "one": {
                                    "id": 1,
                                    "image": "ubuntu",
                                    "oci": {
                                        "name": "new-release_one",
                                        "status": "created",
                                        "created": "2026-02-01T20:39:15+00:00"
                                    },
                                },
                                "two": {
                                    "id": 2,
                                    "image": "alpine",
                                },
                                "three": {
                                    "id": 3,
                                    "image": "fedora",
                                    "installing": true,
                                    "config": {},
                                },
                                // the image for this service does not exist yet
                                "four": {
                                    "id": 4,
                                    "image": "debian",
                                }
                            }
                        }
                    }
                }
            },
            "needs_cleanup": true,
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("my-app")],
            status: crate::state::UpdateStatus::ApplyingChanges,
            device,
        });

        assert_eq!(
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from("new-release")))
                .map(|rel| &rel.update_status),
            Some(&UpdateStatus::Downloading),
        );
        assert_eq!(
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from("new-release")))
                .and_then(|rel| rel.services.get("one"))
                .map(|svc| (&svc.status, svc.download_progress)),
            Some((&ServiceStatus::Installed, None)),
        );
        assert_eq!(
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from("new-release")))
                .and_then(|rel| rel.services.get("two"))
                .map(|svc| (&svc.status, svc.download_progress)),
            Some((&ServiceStatus::Downloading, Some(50))),
        );
        assert_eq!(
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from("new-release")))
                .and_then(|rel| rel.services.get("three"))
                .map(|svc| (&svc.status, svc.download_progress)),
            Some((&ServiceStatus::Installing, None)),
        );
        assert_eq!(
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from("new-release")))
                .and_then(|rel| rel.services.get("four"))
                .map(|svc| (&svc.status, svc.download_progress)),
            Some((&ServiceStatus::Downloading, Some(0))),
        );
    }

    #[test]
    fn it_reports_both_sides_of_a_handover() {
        let running = |name: &str, created: &str| {
            json!({
                "id": 1,
                "image": "ubuntu",
                "oci": { "name": name, "status": "running", "created": created },
            })
        };
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": { "ubuntu": { "oci_id": "sha256:abc", "download_progress": 100 } },
            "apps": {
                "my-app": {
                    "id": 1,
                    "releases": {
                        "old-release": {
                            "installed": true,
                            "services": {
                                "one": running("old-release_one", "2026-02-01T20:39:15+00:00"),
                            }
                        },
                        "new-release": {
                            "installed": true,
                            "services": {
                                "one": running("new-release_one", "2026-02-02T20:39:15+00:00"),
                            }
                        }
                    }
                }
            },
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("my-app")],
            status: crate::state::UpdateStatus::ApplyingChanges,
            device,
        });

        let status = |rel: &str| {
            report
                .0
                .get("device-123")
                .and_then(|device| device.apps.as_ref())
                .and_then(|apps| apps.get(&Uuid::from("my-app")))
                .and_then(|app| app.releases.get(&Uuid::from(rel)))
                .and_then(|rel| rel.services.get("one"))
                .map(|svc| &svc.status)
        };
        assert_eq!(status("old-release"), Some(&ServiceStatus::HandingOver));
        assert_eq!(status("new-release"), Some(&ServiceStatus::HandingOver));
    }

    #[test]
    fn it_excludes_unauthorized_user_apps_from_report() {
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": {},
            "apps": {
                "my-app": {
                    "id": 1,
                    "releases": {
                        "rel-1": {
                            "installed": true,
                            "services": {
                                "svc-a": {
                                    "id": 1,
                                    "image": "img-a",
                                    "oci": {
                                        "name": "rel-1_svc-a",
                                        "status": "running",
                                        "created": "2026-02-01T20:39:15+00:00"
                                    },
                                }
                            }
                        }
                    }
                },
                "other-app": {
                    "id": 2,
                    "releases": {
                        "rel-2": {
                            "installed": true,
                            "services": {
                                "svc-b": {
                                    "id": 2,
                                    "image": "img-b",
                                    "oci": {
                                        "name": "rel-2_svc-b",
                                        "status": "running",
                                        "created": "2026-02-01T20:39:15+00:00"
                                    },
                                }
                            }
                        }
                    }
                }
            },
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("my-app")],
            status: crate::state::UpdateStatus::Done,
            device,
        });

        let apps = report
            .0
            .get("device-123")
            .and_then(|d| d.apps.as_ref())
            .expect("apps should be present");

        assert!(apps.contains_key(&Uuid::from("my-app")));
        assert!(!apps.contains_key(&Uuid::from("other-app")));
    }

    #[test]
    fn it_reports_rejected_release_alongside_current() {
        // A rejected app whose current release is still running. The report
        // should keep the current release entry (with its real status) and
        // add a rejected release entry next to it.
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": {
                "img-a": {
                    "oci_id": "sha256:abc",
                    "download_progress": 100,
                }
            },
            "apps": {
                "rejected-app": {
                    "id": 1,
                    "rejected_release": "bad-release",
                    "releases": {
                        "current-release": {
                            "installed": true,
                            "services": {
                                "svc-a": {
                                    "id": 1,
                                    "image": "img-a",
                                    "oci": {
                                        "name": "current-release_svc-a",
                                        "status": "running",
                                        "created": "2026-02-01T20:39:15+00:00"
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("rejected-app")],
            status: crate::state::UpdateStatus::Done,
            device,
        });

        let app = report
            .0
            .get("device-123")
            .and_then(|d| d.apps.as_ref())
            .and_then(|apps| apps.get(&Uuid::from("rejected-app")))
            .expect("rejected app should be in the report");

        // Current release still reported with its actual status.
        assert_eq!(app.release_uuid, Some(Uuid::from("current-release")));
        let current = app
            .releases
            .get(&Uuid::from("current-release"))
            .expect("current release entry should be preserved");
        assert_eq!(current.update_status, UpdateStatus::Done);
        assert!(current.services.contains_key("svc-a"));

        // Rejected release reported alongside.
        let rejected = app
            .releases
            .get(&Uuid::from("bad-release"))
            .expect("rejected release entry should be emitted");
        assert_eq!(rejected.update_status, UpdateStatus::Rejected);
        assert!(rejected.services.is_empty());
    }

    #[cfg(feature = "balenahup")]
    #[test]
    fn it_reports_rejected_host_release_alongside_current() {
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "host": {
                "app": "host-app",
                "meta": { "name": "balenaOS", "version": "6.9.4", "build": "abcd1234" },
                "rejected_release": "bad-release",
                "releases": {
                    "current-release": {
                        "hostapp": {
                            "image": "registry2.balena-cloud.com/v2/hostapp@sha256:a111111111111111111111111111111111111111111111111111111111111111",
                            "updater": "bh.cr/balena_os/balenahup",
                            "build": "abcd1234",
                            "install_attempts": 0,
                        },
                        "status": "running",
                    }
                }
            }
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("host-app")],
            status: crate::state::UpdateStatus::Done,
            device,
        });

        let app = report
            .0
            .get("device-123")
            .and_then(|d| d.apps.as_ref())
            .and_then(|apps| apps.get(&Uuid::from("host-app")))
            .expect("host app should be in the report");

        assert_eq!(app.release_uuid, Some(Uuid::from("current-release")));
        let current = app
            .releases
            .get(&Uuid::from("current-release"))
            .expect("current release should be reported");
        assert_eq!(current.update_status, UpdateStatus::Done);

        let rejected = app
            .releases
            .get(&Uuid::from("bad-release"))
            .expect("rejected release entry should be emitted");
        assert_eq!(rejected.update_status, UpdateStatus::Rejected);
        assert!(rejected.services.is_empty());
    }

    #[test]
    fn it_reports_never_installed_rejected_app() {
        // A rejected app with no current release: emit an app entry with
        // a single rejected release.
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": {},
            "apps": {
                "never-installed": {
                    "id": 1,
                    "rejected_release": "bad-release",
                    "releases": {}
                }
            }
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: vec![Uuid::from("never-installed")],
            status: crate::state::UpdateStatus::Done,
            device,
        });

        let app = report
            .0
            .get("device-123")
            .and_then(|d| d.apps.as_ref())
            .and_then(|apps| apps.get(&Uuid::from("never-installed")))
            .expect("rejected app should be in the report");
        assert_eq!(app.release_uuid, None);
        assert_eq!(app.releases.len(), 1);
        let release = app
            .releases
            .get(&Uuid::from("bad-release"))
            .expect("rejected release should be present");
        assert_eq!(release.update_status, UpdateStatus::Rejected);
    }

    #[test]
    fn it_skips_unauthorized_rejected_apps() {
        let device = serde_json::from_value::<Device>(json!({
            "uuid": "device-123",
            "type": "generic-aarch64",
            "images": {},
            "apps": {
                "unauthorized-app": {
                    "id": 1,
                    "rejected_release": "rel",
                    "releases": {}
                }
            }
        }))
        .unwrap();

        let report = Report::from(LocalState {
            authorized_apps: Vec::new(),
            status: crate::state::UpdateStatus::Done,
            device,
        });

        let apps = report
            .0
            .get("device-123")
            .and_then(|d| d.apps.as_ref())
            .expect("apps should be present");
        assert!(apps.is_empty());
    }

    #[test]
    fn calculate_report_diff_returns_full_report_when_no_last_report() {
        let device_uuid = "device-123".to_string();
        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-456": {
                        "release_uuid": "release-789",
                        "releases": {
                            "release-789": {
                                "update_status": "Done",
                                "services": {
                                    "hostapp": {
                                        "image": "example/hostapp",
                                        "status": "Running"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &None, new_report.clone());

        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_removes_unchanged_apps() {
        let device_uuid = "device-123".to_string();
        let app_data = json!({
            "release_uuid": "release-789",
            "releases": {
                "release-789": {
                    "update_status": "Done",
                    "services": {
                        "hostapp": {
                            "image": "example/hostapp",
                            "status": "Running"
                        }
                    }
                }
            }
        });

        let last_report = Some(json!({
            "device-123": {
                "apps": {
                    "app-456": app_data.clone()
                }
            }
        }));

        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-456": app_data
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report);

        assert_eq!(
            result,
            json!({
                "device-123": {}
            })
        );
    }

    #[test]
    fn calculate_report_diff_keeps_changed_apps() {
        let device_uuid = "device-123".to_string();
        let last_report = Some(json!({
            "device-123": {
                "apps": {
                    "app-456": {
                        "release_uuid": "release-789",
                        "releases": {
                            "release-789": {
                                "update_status": "Done",
                                "services": {
                                    "hostapp": {
                                        "image": "example/hostapp",
                                        "status": "Running"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }));

        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-456": {
                        "release_uuid": "release-999",
                        "releases": {
                            "release-999": {
                                "update_status": "ApplyingChanges",
                                "services": {
                                    "hostapp": {
                                        "image": "example/hostapp-new",
                                        "status": "Installing"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report.clone());

        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_includes_all_apps_when_any_changed() {
        let device_uuid = "device-123".to_string();
        let unchanged_app = json!({
            "release_uuid": "release-789",
            "releases": {
                "release-789": {
                    "update_status": "Done",
                    "services": {
                        "hostapp": {
                            "image": "example/hostapp",
                            "status": "Running"
                        }
                    }
                }
            }
        });

        let last_report = Some(json!({
            "device-123": {
                "apps": {
                    "app-unchanged": unchanged_app.clone(),
                    "app-changed": {
                        "release_uuid": "release-old",
                        "releases": {}
                    }
                }
            }
        }));

        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-unchanged": unchanged_app.clone(),
                    "app-changed": {
                        "release_uuid": "release-new",
                        "releases": {}
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report.clone());

        // All apps are re-reported when any app changed
        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_includes_all_apps_when_app_added() {
        let device_uuid = "device-123".to_string();
        let last_report = Some(json!({
            "device-123": {
                "apps": {
                    "app-existing": {
                        "release_uuid": "release-789",
                        "releases": {}
                    }
                }
            }
        }));

        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-existing": {
                        "release_uuid": "release-789",
                        "releases": {}
                    },
                    "app-new": {
                        "release_uuid": "release-999",
                        "releases": {}
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report.clone());

        // All apps are re-reported when the set of apps changed
        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_handles_missing_apps_field_in_last_report() {
        let device_uuid = "device-123".to_string();
        let last_report = Some(json!({
            "device-123": {}
        }));

        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-456": {
                        "release_uuid": "release-789",
                        "releases": {}
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report.clone());

        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_includes_all_apps_when_app_removed() {
        let device_uuid = "device-123".to_string();
        let last_report = Some(json!({
            "device-123": {
                "apps": {
                    "app-kept": {
                        "release_uuid": "release-1",
                        "releases": {}
                    },
                    "app-removed": {
                        "release_uuid": "release-2",
                        "releases": {}
                    }
                }
            }
        }));

        // New report only has app-kept (app-removed was removed from state)
        let new_report = json!({
            "device-123": {
                "apps": {
                    "app-kept": {
                        "release_uuid": "release-1",
                        "releases": {}
                    }
                }
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report.clone());

        // Apps differ (one removed), so all current apps are reported
        assert_eq!(result, new_report);
    }

    #[test]
    fn calculate_report_diff_handles_empty_apps_object() {
        let device_uuid = "device-123".to_string();
        let last_report = Some(json!({
            "device-123": {
                "apps": {}
            }
        }));

        let new_report = json!({
            "device-123": {
                "apps": {}
            }
        });

        let result = calculate_report_diff(device_uuid, &last_report, new_report);

        assert_eq!(
            result,
            json!({
                "device-123": {}
            })
        );
    }
}
