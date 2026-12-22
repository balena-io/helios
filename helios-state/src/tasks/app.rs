use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mahler::exception;
use mahler::extract::{Args, RawTarget, Res, System, SystemTarget, Target, View};
use mahler::job;
use mahler::state::Map;
use mahler::task::prelude::*;
use mahler::worker::{Uninitialized, Worker};
use tokio_stream::StreamExt;
use tracing::{info, trace, warn};

use crate::common_types::{HostRuntimeDir, ImageUri, Uuid};
use crate::models::{
    App, AppMap, AppTarget, Container, ContainerStatus, DependsOn, DependsOnCondition, Device,
    HANDOVER_SIGNAL_FILE, Health, ImageRef, Network, Release, ReleaseTarget, Service,
    ServiceConfig, ServiceTarget, UpdateStrategy, Volume,
};
use crate::oci::{
    Client as Docker, Error as OciError, LocalNamespace, Mount, Namespace, WithContext,
};
use crate::store::{self, DocumentStore};
use crate::util::dirs::runtime_dir;
use crate::util::fs::run_async;
use crate::util::json;
use crate::util::locking::{self, ForceAcquireLocks, LockSet};

use super::helpers::{
    ConditionEvaluator, DependsOnConditionOutcome, any_dependency_failed,
    any_images_are_pending_download, dependencies_satisfied, depends_on_condition_pending,
    evaluate_completion, evaluate_health, external_volume_names, find_future_network,
    find_future_service, find_future_volume, find_installed_network, find_installed_service,
    find_installed_service_with_release, find_installed_volume, hands_over, release_services,
    service_matches_target, services_need_stopping, services_restarting_with,
    target_release_services,
};
use super::image::{create_image, remove_unused_image};

/// Maximum number of images to pull concurrently per planning cycle.
const MAX_CONCURRENT_IMAGE_PULLS: usize = 3;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Store(#[from] store::Error),
    #[error(transparent)]
    Oci(#[from] OciError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Initialize the app and store its local data
fn create_app(
    maybe_app: View<Option<App>>,
    Target(tgt_app): Target<App>,
    Args(app_uuid): Args<Uuid>,
    store: Res<DocumentStore>,
) -> IO<App, store::Error> {
    enforce!(maybe_app.is_none(), "app already exists");

    let AppTarget {
        id,
        name,
        rejected_release,
        ..
    } = tgt_app;
    let app = maybe_app.create(App {
        id,
        name,
        locked: false,
        lockfiles: Vec::new(),
        releases: Map::new(),
        rejected_release,
    });

    with_io(app, async move |app| {
        let local_store = store.as_ref().expect("store should be available");
        // store id and name as local state
        local_store
            .put(format!("apps/{app_uuid}/id"), &app.id)
            .await?;
        local_store
            .put(format!("apps/{app_uuid}/name"), &app.name)
            .await?;

        Ok(app)
    })
}

/// Remove an empty app
fn remove_app(mut app: View<Option<App>>) -> View<Option<App>> {
    if app
        .as_ref()
        .map(|a| !a.locked && a.releases.is_empty())
        .unwrap_or_default()
    {
        app.take();
    }
    app
}

/// Set or clear the app's rejected release flag.
///
/// The field is in-memory only — it tracks the target's rejection state
/// so the planner can preserve the current release via an exception and
/// so the report layer can surface the rejected release uuid.
fn set_rejected_release(
    mut current: View<Option<Uuid>>,
    Target(target): Target<Option<Uuid>>,
) -> View<Option<Uuid>> {
    *current = target;
    current
}

/// Update the local app id
fn store_app_id(
    mut id: View<u32>,
    Target(tgt): Target<u32>,
    Args(app_uuid): Args<String>,
    store: Res<DocumentStore>,
) -> IO<u32, store::Error> {
    *id = tgt;
    with_io(id, async move |id| {
        let local_store = store.as_ref().expect("store should be available");
        local_store.put(format!("apps/{app_uuid}/id"), &*id).await?;
        Ok(id)
    })
}

/// Update the local app name
fn store_app_name(
    mut name: View<Option<String>>,
    Target(tgt): Target<Option<String>>,
    Args(app_uuid): Args<String>,
    store: Res<DocumentStore>,
) -> IO<Option<String>, store::Error> {
    *name = tgt;
    with_io(name, async move |name| {
        let local_store = store.as_ref().expect("store should be available");
        local_store
            .put(format!("apps/{app_uuid}/name"), &*name)
            .await?;
        Ok(name)
    })
}

/// If a target service is staged (exists in state without a container yet)
/// and its image has not been pulled, return the URI to pull. Otherwise None.
fn service_needs_image_download<'a>(
    device: &Device,
    app_uuid: &Uuid,
    rel_uuid: &Uuid,
    svc_name: &str,
    tgt_svc: &'a ServiceTarget,
) -> Option<&'a ImageUri> {
    // service must exist in current state without a container yet
    let svc = release_services(device, app_uuid, rel_uuid).and_then(|svcs| svcs.get(svc_name))?;
    if svc.oci.is_some() {
        return None;
    }

    // image must be a URI not yet pulled
    let ImageRef::Uri(uri) = &tgt_svc.image else {
        return None;
    };
    if device.images.contains_key(uri) {
        return None;
    }
    Some(uri)
}

/// True if `candidate` is already represented in `queued` — either by full
/// URI equality or by a matching non-empty digest. Two URIs sharing a digest
/// resolve to the same content, so pulling either is sufficient.
fn already_queued_for_pull(queued: &[&ImageUri], candidate: &ImageUri) -> bool {
    queued.iter().any(|img| {
        *img == candidate || (img.digest().is_some() && img.digest() == candidate.digest())
    })
}

/// Install all new images for all target apps
fn fetch_apps_images(
    System(device): System<Device>,
    Target(tgt_apps): Target<AppMap>,
) -> Vec<Task> {
    let images_to_install = tgt_apps
        .iter()
        .flat_map(|(app_uuid, t_app)| {
            t_app.releases.iter().flat_map(|(rel_uuid, t_rel)| {
                t_rel.services.iter().filter_map(|(svc_name, t_svc)| {
                    let image =
                        service_needs_image_download(&device, app_uuid, rel_uuid, svc_name, t_svc)?;
                    // under kill-then-download, the pull waits for the service it
                    // replaces to be removed
                    let waits_for_kill = t_svc.config.update_strategy().kills_before_download()
                        && find_installed_service(&device, app_uuid, rel_uuid, svc_name).is_some();
                    (!waits_for_kill).then_some(image)
                })
            })
        })
        .fold(Vec::<&ImageUri>::new(), |mut acc, candidate| {
            if !already_queued_for_pull(&acc, candidate) {
                acc.push(candidate);
            }
            acc
        });

    images_to_install
        .into_iter()
        .take(MAX_CONCURRENT_IMAGE_PULLS)
        .map(|image| create_image.with_arg("image_name", image.clone()))
        .collect()
}

/// The helios side of the directory a service has mounted at `/tmp/balena`, if
/// it lives under the host runtime directory
fn service_runtime_dir(config: &ServiceConfig, host_runtime_dir: &Path) -> Option<PathBuf> {
    let bind_source = config.volumes.iter().find_map(|mount| match mount {
        Mount::Bind { source, target, .. } if target == "/tmp/balena" => Some(source),
        _ => None,
    })?;
    let suffix = Path::new(bind_source).strip_prefix(host_runtime_dir).ok()?;
    Some(runtime_dir().join(suffix))
}

/// Take locks for the running app once all target services have been installed
fn take_locks(
    mut app: View<App>,
    host_runtime_dir: Res<HostRuntimeDir>,
    locks: Res<LockSet>,
    force_acquire_locks: Res<ForceAcquireLocks>,
) -> IO<App, io::Error> {
    app.locked = true;
    with_io(app, async move |mut app| {
        let host_runtime_dir = host_runtime_dir
            .as_ref()
            .expect("host_runtime_dir resource should be available");
        let force_acquire_locks = force_acquire_locks
            .as_ref()
            .expect("force_acquire_locks should be available")
            .enabled();

        // resolve a lock file for each running service whose /tmp/balena bind
        // mount lives under the host runtime directory, grouping the services
        // that share each lock path so each lock is taken at most once.
        let service_locks: HashMap<PathBuf, Vec<String>> = app
            .releases
            .values()
            .flat_map(|rel| rel.services.iter())
            .filter(|(_, svc)| svc.oci.is_some())
            .filter_map(|(svc_name, svc)| {
                Some((
                    service_runtime_dir(&svc.config, host_runtime_dir)?
                        .join(helios_util::locking::UPDATE_LOCK_FILENAME),
                    svc_name.clone(),
                ))
            })
            .fold(HashMap::new(), |mut acc, (path, svc_name)| {
                acc.entry(path).or_default().push(svc_name);
                acc
            });

        if force_acquire_locks && !service_locks.is_empty() {
            warn!("taking locks by force per-user request");
        }

        let acquired = run_async(move || {
            let locks = locks.as_ref().expect("locks resource should be available");
            let mut acquired: Vec<PathBuf> = Vec::with_capacity(service_locks.len());
            for (lock_path, svc_names) in service_locks {
                if let Err(e) = locks.try_lock(lock_path.clone(), force_acquire_locks) {
                    for p in acquired {
                        let _ = locks.unlock(p);
                    }
                    return match e {
                        locking::Error::WouldBlock => Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("services locked: {}", svc_names.join(", ")),
                        )),
                        locking::Error::IO(e) => Err(e),
                    };
                }
                acquired.push(lock_path);
            }
            Ok(acquired)
        })
        .await?;

        app.lockfiles = acquired;
        Ok(app)
    })
}

/// Release locks for the running app once all current services have been removed
fn release_locks(
    mut app: View<App>,
    Target(tgt_app): Target<Option<App>>,
    locks: Res<LockSet>,
) -> IO<App, io::Error> {
    // if there is no target app, wait until releases are deleted
    enforce!(tgt_app.is_some() || app.releases.is_empty());

    // if there is a target app with a target release, wait until the release is installed
    if let Some((t_rel_uuid, _)) = tgt_app
        .as_ref()
        .and_then(|t_app| t_app.releases.first_key_value())
        && app
            .releases
            .get(t_rel_uuid)
            .is_none_or(|rel| !rel.installed)
    {
        return IO::abort(format!("target release {t_rel_uuid} is not installed"));
    }

    app.locked = false;
    with_io(app, async move |mut app| {
        let to_release = std::mem::take(&mut app.lockfiles);
        run_async(move || {
            let locks = locks.as_ref().expect("locks resource should be available");
            for path in to_release {
                locks.unlock(path)?;
            }
            Ok(())
        })
        .await?;

        Ok(app)
    })
}

/// Initialize an empty release
fn create_release(release: View<Option<Release>>) -> View<Release> {
    release.create(Release {
        installed: false,
        services: Map::new(),
        networks: Map::new(),
        volumes: Map::new(),
    })
}

/// True if any target service is missing in the current release or has a
/// different image, config, or started state.
fn any_service_differs(rel: &Release, tgt_rel: &ReleaseTarget) -> bool {
    tgt_rel.services.iter().any(|(name, tgt_svc)| {
        rel.services.get(name).is_none_or(|svc| {
            svc.started != tgt_svc.started
                || svc.image != tgt_svc.image
                || svc.config != tgt_svc.config
        })
    })
}

/// True if any target network is missing in the current release or has a
/// different config.
fn any_network_differs(rel: &Release, tgt_rel: &ReleaseTarget) -> bool {
    tgt_rel.networks.iter().any(|(name, tgt_net)| {
        rel.networks
            .get(name)
            .is_none_or(|net| net.config != tgt_net.config)
    })
}

/// True if any target volume is missing in the current release or has a
/// different config.
fn any_volume_differs(rel: &Release, tgt_rel: &ReleaseTarget) -> bool {
    tgt_rel.volumes.iter().any(|(name, tgt_vol)| {
        rel.volumes
            .get(name)
            .is_none_or(|vol| !vol.matches(tgt_vol))
    })
}

/// True if the release exists and is already marked as installed
pub fn release_already_installed(device: &Device, app_uuid: &Uuid, commit: &Uuid) -> bool {
    device
        .apps
        .get(app_uuid)
        .and_then(|app| app.releases.get(commit))
        .is_some_and(|rel| rel.installed)
}

/// If modifying a release, make sure `release.installed` is set to false to
/// ensure the release gets finished afterwards
fn ensure_release_is_finalized(mut rel: View<Release>) -> View<Release> {
    // We only modify the release in memory to avoid writing to disk.
    // If something interrupts the update, services/network/volumes won't match
    // so this task will be executed again
    rel.installed = false;
    rel
}

/// Finalize an installed release
fn finish_release(
    mut rel: View<Release>,
    Target(t_rel): Target<Release>,
    Args((app_uuid, rel_uuid)): Args<(Uuid, Uuid)>,
    store: Res<DocumentStore>,
) -> IO<Release, store::Error> {
    enforce!(
        !any_service_differs(&rel, &t_rel),
        "all services should have the correct configuration, diff: {}",
        json::map_diff(&rel.services, &t_rel.services)
    );
    enforce!(
        !any_network_differs(&rel, &t_rel),
        "all networks should have the correct configuration, diff: {}",
        json::map_diff(&rel.networks, &t_rel.networks)
    );
    enforce!(
        !any_volume_differs(&rel, &t_rel),
        "all volumes should have the correct configuration, diff: {}",
        json::map_diff(&rel.volumes, &t_rel.volumes)
    );

    rel.installed = true;
    with_io(rel, async move |rel| {
        // mark the release as installed on the local store
        let local_store = store.as_ref().expect("store should be available");
        local_store
            .put(
                format!("apps/{app_uuid}/releases/{rel_uuid}/installed"),
                &true,
            )
            .await?;

        Ok(rel)
    })
}

/// Remove an empty release
fn remove_release(mut release: View<Option<Release>>) -> View<Option<Release>> {
    // remove the release if it has no services, no networks, and no volumes
    if release
        .as_ref()
        .map(|r| r.services.is_empty() && r.networks.is_empty() && r.volumes.is_empty())
        .unwrap_or_default()
    {
        release.take();
    }
    release
}

fn create_network_when_requirements_are_met(
    System(device): System<Device>,
    Target(tgt): Target<Network>,
    Args((app_uuid, rel_uuid, net_name)): Args<(Uuid, Uuid, String)>,
) -> Option<Task> {
    // Do not create a new network if there is an installed network from a different release
    // as that network needs to be removed first
    if let Some(cur_net) = find_installed_network(&device, &app_uuid, &rel_uuid, &net_name)
        && tgt.config != cur_net.config
    {
        return None;
    }

    Some(create_network.into_task())
}

/// Create or migrate a network
///
/// If the network already exists in Docker with the same config, migrate it
/// from the previous release. If it doesn't exist, create it fresh. If it
/// exists with different config, skip and let the planner retry after the old
/// network is uninstalled.
fn create_network(
    net: View<Option<Network>>,
    Target(tgt): Target<Network>,
    docker: Res<Docker>,
    Args((app_uuid, _, net_name)): Args<(Uuid, Uuid, String)>,
) -> IO<Network, Error> {
    let net = net.create(Network {
        // use a mock name for planning only
        oci_name: String::default(),
        config: tgt.config,
    });

    with_io(net, async move |mut net| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        let network_config = std::mem::take(&mut net.config).into_oci_config(&net_name);

        // create the network namespaced by app-uuid
        let network_name = docker
            .network()
            .create(&net_name, app_uuid.as_str(), network_config)
            .await?;

        let local_network = docker
            .network()
            .inspect(&network_name)
            .await
            .with_context(|| format!("failed to inspect network '{network_name}'"))?;
        *net = Network::from(local_network);

        Ok(net)
    })
}

/// Reconfigure a network by uninstalling it when the config has changed
///
/// After uninstall, the planner will re-create the network with the new config.
fn reconfigure_network(
    net: View<Network>,
    Target(tgt): Target<Network>,
    System(device): System<Device>,
    Args((app_uuid, rel_uuid, _)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let mut tasks = Vec::new();
    if net.config != tgt.config {
        // set release.installed to false if a reconfiguration is needed
        if release_already_installed(&device, &app_uuid, &rel_uuid) {
            tasks.push(ensure_release_is_finalized.into_task());
        }

        tasks.push(remove_network_when_requirements_are_met.into_task());
    }
    tasks
}

/// Uninstall a network from Docker and the state tree
fn uninstall_network(net: View<Network>, docker: Res<Docker>) -> IO<Option<Network>, Error> {
    let docker_name = net.oci_name.clone();
    let net = net.delete();

    with_io(net, async move |net| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        docker.network().remove(&docker_name).await?;
        Ok(net)
    })
}

fn create_volume_when_requirements_are_met(
    System(device): System<Device>,
    Target(tgt): Target<Volume>,
    Args((app_uuid, rel_uuid, vol_name)): Args<(Uuid, Uuid, String)>,
) -> Option<Task> {
    // Do not create a new volume if there is an installed volume from a different release
    // as that volume needs to be removed first
    if let Some(cur_vol) = find_installed_volume(&device, &app_uuid, &rel_uuid, &vol_name)
        && !cur_vol.matches(&tgt)
    {
        return None;
    }

    Some(create_volume.into_task())
}

/// Create or migrate a volume
///
/// If the volume already exists in Docker with the same config, migrate it
/// from the previous release. If it doesn't exist, create it fresh. If it
/// exists with different config, skip and let the planner retry after the old
/// volume is uninstalled.
fn create_volume(
    vol: View<Option<Volume>>,
    Target(tgt): Target<Volume>,
    Args((app_uuid, _, vol_name)): Args<(Uuid, Uuid, String)>,
    docker: Res<Docker>,
) -> IO<Volume, Error> {
    // external volumes are only tracked in the state, they are managed outside of helios
    let vol = vol.create(Volume::from(tgt));

    with_io(vol, async move |mut vol| {
        // external volumes are not created by helios
        let Volume::Internal(local) = &mut *vol else {
            return Ok(vol);
        };

        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let volume_config = std::mem::take(&mut local.config).into_oci_config(&vol_name);

        // create the volume namespaced by app_uuid
        let volume_name = docker
            .volume()
            .create(&vol_name, app_uuid.as_str(), volume_config)
            .await?;

        let local_volume = docker
            .volume()
            .inspect(&volume_name)
            .await
            .with_context(|| format!("failed to inspect volume '{volume_name}'"))?;
        *vol = Volume::from(local_volume);

        Ok(vol)
    })
}

/// Reconfigure a volume by uninstalling it when the config has changed
///
/// After uninstall, the planner will re-create the volume with the new config.
fn reconfigure_volume(
    vol: View<Volume>,
    Target(tgt): Target<Volume>,
    System(device): System<Device>,
    Args((app_uuid, rel_uuid, _)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let mut tasks = Vec::new();
    if !vol.matches(&tgt) {
        // set release.installed to false if a reconfiguration is needed
        if release_already_installed(&device, &app_uuid, &rel_uuid) {
            tasks.push(ensure_release_is_finalized.into_task());
        }
        tasks.push(remove_volume_when_requirements_are_met.into_task());
    }
    tasks
}

/// Uninstall a volume from Docker and the state tree
fn uninstall_volume(vol: View<Volume>, docker: Res<Docker>) -> IO<Option<Volume>, Error> {
    let oci_name = vol.oci_name().map(str::to_string);
    let vol = vol.delete();

    with_io(vol, async move |vol| {
        // external volumes are not removed by helios
        if let Some(oci_name) = oci_name {
            let docker = docker
                .as_ref()
                .expect("docker resource should be available");
            docker.volume().remove(&oci_name).await?;
        }
        Ok(vol)
    })
}

/// Stop and uninstall every service in `app_uuid` that depends on a resource
/// (per `depends_on`), along with the services with a `restart: true`
/// dependency on it. Returns an empty Vec when no services depend on the
/// resource — callers use this to know it's safe to remove the resource itself.
fn uninstall_services_depending_on(
    device: &Device,
    app_uuid: &Uuid,
    depends_on: impl Fn(&Service) -> bool,
) -> Vec<Task> {
    let Some(app) = device.apps.get(app_uuid) else {
        return Vec::new();
    };

    app.releases
        .iter()
        .flat_map(|(rel_uuid, rel)| {
            let using: Vec<&String> = rel
                .services
                .iter()
                .filter(|(_, svc)| svc.oci.is_some() && depends_on(svc))
                .map(|(svc_name, _)| svc_name)
                .collect();

            // a service restarting with another one using the resource is
            // uninstalled along with it
            let uninstalled_along: Vec<&String> = using
                .iter()
                .flat_map(|svc_name| services_restarting_with(device, app_uuid, rel_uuid, svc_name))
                .collect();

            using
                .into_iter()
                .filter(move |svc_name| !uninstalled_along.contains(svc_name))
                .map(move |svc_name| {
                    stop_service_when_requirements_are_met
                        .with_arg("commit", rel_uuid.as_str())
                        .with_arg("service_name", svc_name)
                        .with_target(StopTarget::Uninstalled)
                })
        })
        .collect()
}

/// Migrate or remove a network
///
/// If the same-named network exists in the target with identical config,
/// perform a state-only removal so the Docker network is reused. Otherwise
/// stop and uninstall any services using the network, then remove it.
fn remove_network_when_requirements_are_met(
    net: View<Network>,
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, net_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    // Migration path: same-named network in a future release with matching
    // config. Wait for the new release to register the network in state,
    // then perform a state-only removal — the Docker network is preserved
    // for the new release to adopt. Skip networks that have a different naming scheme.
    let oci_name = LocalNamespace::from(app_uuid.as_str()).to_identifier(&net_name);
    if let Some((t_rel_uuid, future_net)) =
        find_future_network(&t_device, &app_uuid, &rel_uuid, &net_name)
        && net.oci_name == oci_name
        && net.config == future_net.config
    {
        let new_release_has_network = device
            .apps
            .get(&app_uuid)
            .and_then(|app| app.releases.get(t_rel_uuid))
            .is_some_and(|rel| rel.networks.contains_key(&net_name));

        return if new_release_has_network {
            vec![remove_network.into_task()]
        } else {
            Vec::new()
        };
    }

    // Otherwise: stop and uninstall any services using the network, then
    // remove it on a subsequent retry once no dependents remain. Services
    // created by the legacy supervisor reference the network by its engine name
    let mut tasks = uninstall_services_depending_on(&device, &app_uuid, |svc| {
        svc.config.networks.contains_key(&net_name)
            || svc.config.networks.contains_key(&net.oci_name)
    });
    if tasks.is_empty() {
        tasks.push(uninstall_network.into_task());
    }
    tasks
}

/// Remove network from the current release state
fn remove_network(net: View<Network>) -> View<Option<Network>> {
    net.delete()
}

/// Migrate or remove a volume
///
/// If the same-named volume exists in the target with identical config,
/// perform a state-only removal so the Docker volume is reused. Otherwise
/// stop and uninstall any services using the volume, then remove it.
fn remove_volume_when_requirements_are_met(
    vol: View<Volume>,
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, vol_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    // Migration path: same-named volume in a future release with matching
    // config. Wait for the new release to register the volume in state,
    // then perform a state-only removal — the Docker volume is preserved
    // for the new release to adopt.
    if let Some((t_rel_uuid, future_vol)) =
        find_future_volume(&t_device, &app_uuid, &rel_uuid, &vol_name)
        && vol.matches(future_vol)
    {
        let new_release_has_volume = device
            .apps
            .get(&app_uuid)
            .and_then(|app| app.releases.get(t_rel_uuid))
            .is_some_and(|rel| rel.volumes.contains_key(&vol_name));

        return if new_release_has_volume {
            vec![remove_volume.into_task()]
        } else {
            Vec::new()
        };
    }

    // Otherwise: stop and uninstall any services mounting the volume, then
    // remove it on a subsequent retry once no dependents remain.
    let mut tasks = uninstall_services_depending_on(&device, &app_uuid, |svc| {
        svc.config
            .volumes
            .iter()
            .any(|m| matches!(m, Mount::Volume { source, .. } if source == &vol_name))
    });
    if tasks.is_empty() {
        tasks.push(uninstall_volume.into_task());
    }
    tasks
}

/// Remove volume from the current release state
fn remove_volume(vol: View<Volume>) -> View<Option<Volume>> {
    vol.delete()
}

/// Create the service in memory before initiating download
fn create_service(maybe_svc: View<Option<Service>>, Target(tgt): Target<Service>) -> View<Service> {
    let ServiceTarget {
        id,
        image,
        config,
        depends_on,
        ..
    } = tgt;
    maybe_svc.create(Service {
        id,
        image,
        installing: false,
        started: false,
        oci: None,
        config,
        depends_on,
        contract: None,
    })
}

/// Migrate a service to the current release from another location
fn migrate_service(
    maybe_svc: View<Option<Service>>,
    RawTarget((src_svc, tgt_img)): RawTarget<(Service, ImageRef)>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
    docker: Res<Docker>,
    store: Res<DocumentStore>,
) -> IO<Service, Error> {
    enforce!(
        src_svc.oci.is_some(),
        "source service must have a container"
    );
    let svc = maybe_svc.create(Service {
        image: tgt_img,
        ..src_svc
    });
    with_io(svc, async move |mut svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        let local_store = store.as_ref().expect("store should be available");

        let tgt_img = svc.image.clone();

        let container = svc.oci.as_ref().expect("container must be available");
        let container_id = docker
            .container()
            .migrate(&container.name, &svc_name, rel_uuid.as_str())
            .await?;

        // check that the container was created and generate the Service configuration
        // from the image config and container info
        let local_container = docker
            .container()
            .inspect(&container_id)
            .await
            .context("failed to inspect container for service")?;
        *svc = Service::from(local_container);

        // preserve the target image URI, this prevents the
        // engine image sha from being used spuriously during comparison
        svc.image = tgt_img;

        // store the image uri that corresponds to the current release service
        local_store
            .put(
                format!("apps/{app_uuid}/releases/{rel_uuid}/services/{svc_name}/image"),
                &svc.image,
            )
            .await?;

        Ok(svc)
    })
}

/// Emit `install_service` once the service is ready to install:
/// - the service is registered in state but has no container yet,
/// - the image has been pulled,
/// - every linked network and volume exists in the current release with
///   config matching the target,
/// - every service in its `depends_on`, including the one whose namespace it
///   joins, already has a container, matching its target if the dependency
///   is `restart: true`, and
/// - no identically-named service in another release could be migrated
///   here instead (that path is handled by `uninstall_service_when_requirements_are_met`).
fn install_service_when_requirements_are_met(
    svc: View<Service>,
    System(device): System<Device>,
    SystemTarget(tgt_device): SystemTarget<Device>,
    Target(tgt): Target<Service>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let mut tasks = Vec::new();
    if svc.oci.is_some() {
        return tasks;
    }

    let release = device
        .apps
        .get(&app_uuid)
        .and_then(|app| app.releases.get(&rel_uuid));
    let t_release = tgt_device
        .apps
        .get(&app_uuid)
        .and_then(|app| app.releases.get(&rel_uuid));

    // the service image has already been pulled
    let ImageRef::Uri(tgt_img) = &tgt.image else {
        return tasks;
    };
    let image_pulled = device.images.contains_key(tgt_img);

    // A linked resource is "ready" if it exists in the current release with
    // config matching its target.
    let network_ready = |name: &String| -> bool {
        matches!(
            (
                release.and_then(|r| r.networks.get(name)),
                t_release.and_then(|r| r.networks.get(name)),
            ),
            (Some(net), Some(t_net)) if net.config == t_net.config,
        )
    };
    let volume_ready = |name: &String| -> bool {
        matches!(
            (
                release.and_then(|r| r.volumes.get(name)),
                t_release.and_then(|r| r.volumes.get(name)),
            ),
            (Some(vol), Some(t_vol)) if vol.matches(t_vol),
        )
    };

    // Dependencies are created before the service. This also covers implicit dependencies
    // (network_mode, pid, ipc): the engine resolves a service
    // reference to a container id at create, but only if that container already
    // exists, so a later rename of the dependency leaves the reference intact.
    // A `restart: true` dependency must also match its target, as its container
    // is otherwise about to be replaced, taking the referenced namespace with it.
    let dependencies_created = tgt.depends_on.iter().all(|(dep_name, cond)| {
        let Some(dep) = release
            .and_then(|r| r.services.get(dep_name))
            .filter(|dep| dep.oci.is_some())
        else {
            return false;
        };
        !cond.restart
            || t_release
                .and_then(|r| r.services.get(dep_name))
                .is_some_and(|t_dep| {
                    dep.image.is_same_artifact(&t_dep.image)
                        && dep.config == t_dep.config
                        && dep.depends_on == t_dep.depends_on
                })
    });

    let networks_ready = tgt.config.networks.keys().all(network_ready);
    let volumes_ready = tgt.config.volumes.iter().all(|m| match m {
        Mount::Volume { source, .. } => volume_ready(source),
        _ => true,
    });

    // If an identically-named service exists in another release matching
    // image/started/config, the migration path in `uninstall_service_when_requirements_are_met`
    // will adopt it — skip a fresh install here.
    let no_migratable_predecessor =
        find_installed_service(&device, &app_uuid, &rel_uuid, &svc_name).is_none_or(|prev| {
            !prev.image.is_same_artifact(&tgt.image)
                || prev.started != tgt.started
                || prev.config != tgt.config
        });

    if networks_ready
        && volumes_ready
        && dependencies_created
        && image_pulled
        && no_migratable_predecessor
    {
        // set release.installed to false just in case the service is being recreated
        if let Some(rel) = release
            && rel.installed
        {
            tasks.push(ensure_release_is_finalized.into_task());
        }
        tasks.push(install_service.with_target(tgt));
    }
    tasks
}

/// Install the service
fn install_service(
    mut svc: View<Service>,
    Target(tgt): Target<Service>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
    docker: Res<Docker>,
    store: Res<DocumentStore>,
) -> IO<Service, Error> {
    enforce!(svc.oci.is_none(), "service container already exists");

    // volumes the release declares as external live outside the app namespace,
    // so their mount sources are used as-is when creating the container
    let external_volumes = external_volume_names(&t_device, &app_uuid, &rel_uuid);

    // simulate a service install by creating a mock container
    // the mock will never be seen by users
    svc.oci.replace(Container::mock());
    svc.started = false;
    svc.config = tgt.config;
    svc.depends_on = tgt.depends_on;
    with_io(svc, async move |mut svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let local_store = store.as_ref().expect("store should be available");
        svc.installing = true;
        let _ = svc.flush().await;

        let mut container_config = std::mem::take(&mut svc.config).into_oci_config(
            svc.id,
            &svc_name,
            &app_uuid,
            &svc.depends_on,
            &external_volumes,
        );

        // Extract networks to connect later
        let mut networks = std::mem::take(&mut container_config.networks);

        // remove only the first network so it can be used as the main container network,
        // the rest of the networks will be configured via connect() to ensure priority order
        // is preserved
        if let Some((net_name, net_config)) = networks.shift_remove_index(0) {
            container_config.networks.insert(net_name, net_config);
        }

        // create the container namespaced by release uuid
        let container_id = docker
            .container()
            .create(&svc_name, rel_uuid.as_str(), &svc.image, container_config)
            .await?;

        // Connect the container to each network in priority order
        for (net_name, endpoint_config) in networks {
            let endpoint_settings = endpoint_config.into();
            docker
                .network()
                .connect(&net_name, &container_id, endpoint_settings)
                .await?;
        }

        // check that the container was created and generate the Service configuration
        // from the image config and container info
        let local_container = docker
            .container()
            .inspect(&container_id)
            .await
            .context("failed to inspect container for service")?;
        *svc = Service::from(local_container);
        svc.image = tgt.image;

        // store the image uri that corresponds to the current release service
        local_store
            .put(
                format!("apps/{app_uuid}/releases/{rel_uuid}/services/{svc_name}/image"),
                &svc.image,
            )
            .await?;

        Ok(svc)
    })
}

/// Start a service when all the requirements have been met
///
/// A service can be started if:
/// - The container has been created and is not already running
/// - If updating between releases, there is no equally named service from a previous release of the same app
/// - Every `depends_on` dependency is satisfied per its condition
///
/// Under `hand-over` the service starts alongside the one it replaces instead,
/// see [`start_service_for_handover`]
fn start_service_when_requirements_are_met(
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Target(tgt_svc): Target<Service>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    // can't start while other services still need stopping unless the app is
    // locked, or while a same-named service from a previous release is installed
    let ready_to_start = (!services_need_stopping(&app_uuid, &device, &t_device)
        || device.apps.get(&app_uuid).is_some_and(|app| app.locked))
        && find_installed_service(&device, &app_uuid, &rel_uuid, &svc_name).is_none();
    if !ready_to_start {
        return Vec::new();
    }

    // dependencies satisfied: start the service
    if dependencies_satisfied(&device, &app_uuid, &rel_uuid, &tgt_svc.depends_on) {
        return vec![start_service.with_target(tgt_svc)];
    }

    // otherwise emit an await per unmet required health/completion dependency, so
    // this service gates on its own conditions independently of other dependents
    // of the same service
    await_runtime_dependencies(&device, &app_uuid, &rel_uuid, &tgt_svc.depends_on)
}

/// Start a service while the one it replaces is still running, per `hand-over`.
/// Waits for every image of the app, as an uninstall would.
fn start_service_for_handover(
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Target(tgt_svc): Target<Service>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let Some((prev_rel_uuid, prev_svc)) =
        find_installed_service_with_release(&device, &app_uuid, &rel_uuid, &svc_name)
    else {
        return Vec::new();
    };
    if !hands_over(
        &device,
        &t_device,
        &app_uuid,
        prev_rel_uuid,
        prev_svc,
        &rel_uuid,
        &tgt_svc,
    ) || any_images_are_pending_download(&device, &t_device, &app_uuid, prev_rel_uuid)
    {
        return Vec::new();
    }

    if !dependencies_satisfied(&device, &app_uuid, &rel_uuid, &tgt_svc.depends_on) {
        return await_runtime_dependencies(&device, &app_uuid, &rel_uuid, &tgt_svc.depends_on);
    }

    let mut tasks = Vec::new();
    if device.apps.get(&app_uuid).is_some_and(|app| !app.locked) {
        tasks.push(take_locks.into_task());
    }
    tasks.push(clear_handover_signal.into_task());
    tasks.push(start_service.with_target(tgt_svc));
    tasks
}

/// Check if a service start should be skipped because one of its dependencies cannot be met
///
/// Used as a planning exception to abort in this scenario instead of failing to find a plan
fn start_is_blocked_by_a_failed_dependency(
    Target(started): Target<bool>,
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> bool {
    // only a start is gated on dependencies
    if !started {
        return false;
    }

    target_release_services(&t_device, &app_uuid, &rel_uuid)
        .and_then(|svcs| svcs.get(&svc_name))
        .is_some_and(|tgt_svc| {
            any_dependency_failed(&device, &app_uuid, &rel_uuid, &tgt_svc.depends_on)
        })
}

/// Start the service if it is not running yet
fn start_service(
    mut svc: View<Service>,
    Target(tgt_svc): Target<Service>,
    docker: Res<Docker>,
) -> IO<Service, OciError> {
    enforce!(
        svc.oci
            .as_ref()
            .is_some_and(|c| c.status != ContainerStatus::Running),
        "service container should exist and should not be running"
    );

    // creating the container will not fail if the container already exists, however
    // that doesn't guarantee the configuration will be the same. In that case we'll
    // need to loop again to re-create the container
    enforce!(
        svc.config == tgt_svc.config,
        "service configuration should match the target before start, diff: {}",
        json::diff(&svc.config, &tgt_svc.config)
    );

    svc.started = true;
    with_io(svc, async move |mut svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        // this is guaranteed by the enforce above
        let container_id = svc
            .oci
            .as_ref()
            .map(|c| &c.name)
            .expect("container should be available");

        // start the container
        docker
            .container()
            .start(container_id)
            .await
            .context("failed to start container for service")?;

        // re-read container state
        let local_container = docker
            .container()
            .inspect(container_id)
            .await
            .context("failed to inspect container for service")?;

        *svc = Service::from(local_container);
        svc.image = tgt_svc.image;

        Ok(svc)
    })
}

/// Await tasks for the unmet `service_healthy` / `service_completed_successfully`
/// dependencies in `depends_on`, optional ones included.
///
/// Only started dependencies are awaited, so the `oci` subfield an await scopes
/// to resolves. `service_started` is driven by its own start instead.
///
/// An optional dependency gets an await of its own, which warns and carries on
/// where a required one fails the run.
fn await_runtime_dependencies(
    device: &Device,
    app_uuid: &Uuid,
    rel_uuid: &Uuid,
    depends_on: &DependsOn,
) -> Vec<Task> {
    let services = release_services(device, app_uuid, rel_uuid);

    // emit in a stable order so the plan is reproducible — `depends_on` is a
    // HashMap whose iteration order is otherwise non-deterministic
    let mut deps: Vec<_> = depends_on.iter().collect();
    deps.sort_by(|a, b| a.0.cmp(b.0).then(a.1.condition.cmp(&b.1.condition)));

    deps.into_iter()
        // await only a started dependency that may still reach its condition.
        .filter(|(dep_name, spec)| {
            services
                .and_then(|s| s.get(*dep_name))
                .is_some_and(|dep| dep.started && depends_on_condition_pending(dep, spec.condition))
        })
        // each arm names its job directly: coercing them to a common fn pointer
        // would erase the identity the jobs are registered under
        .filter_map(|(dep_name, spec)| match (spec.condition, spec.required) {
            (DependsOnCondition::ServiceHealthy, true) => {
                Some(await_healthy.with_arg("service_name", dep_name))
            }
            (DependsOnCondition::ServiceHealthy, false) => {
                Some(await_optional_healthy.with_arg("service_name", dep_name))
            }
            (DependsOnCondition::ServiceCompletedSuccessfully, true) => {
                Some(await_completed.with_arg("service_name", dep_name))
            }
            (DependsOnCondition::ServiceCompletedSuccessfully, false) => {
                Some(await_optional_completed.with_arg("service_name", dep_name))
            }
            // started deps are driven by their own start
            (DependsOnCondition::ServiceStarted, _) => None,
        })
        .collect()
}

/// Wait for a started service container to report healthy. Scoped to the
/// service container (`oci` subfield).
fn await_healthy(mut container: View<Container>, docker: Res<Docker>) -> IO<Container, OciError> {
    enforce!(
        container.health != Health::Healthy,
        "container already healthy"
    );

    // what the planner takes the wait to achieve
    container.health = Health::Healthy;

    with_io(container, async move |mut container| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let timeout = container.health_timeout;
        match await_condition(docker, &container.name, evaluate_health, timeout).await? {
            WaitOutcome::Met(observed) => *container = observed,
            WaitOutcome::Unmet(reason, _) => return Err(reason.into()),
        }
        Ok(container)
    })
}

/// Wait for a started service container to report healthy, carrying on with a
/// warning once it no longer can. Scoped to the service container (`oci`
/// subfield).
fn await_optional_healthy(
    mut container: View<Container>,
    docker: Res<Docker>,
) -> IO<Container, OciError> {
    enforce!(
        container.health != Health::Healthy,
        "container already healthy"
    );

    // what the planner takes the wait to achieve
    container.health = Health::Healthy;

    with_io(container, async move |mut container| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let timeout = container.health_timeout;
        let outcome = await_condition(docker, &container.name, evaluate_health, timeout).await?;
        warn_if_unmet(&outcome);
        *container = outcome.into();
        Ok(container)
    })
}

/// Wait for a started service container to exit with status 0. Scoped to the
/// service container (`oci` subfield).
fn await_completed(mut container: View<Container>, docker: Res<Docker>) -> IO<Container, OciError> {
    enforce!(
        container.status != ContainerStatus::Stopped(0),
        "container already completed"
    );
    // satisfied and failed are both `Stopped`, so folding this into the check
    // above would lose the reason
    enforce!(
        !matches!(container.status, ContainerStatus::Stopped(_)),
        "container exited with non-zero code"
    );

    // what the planner takes the wait to achieve
    container.status = ContainerStatus::Stopped(0);

    with_io(container, async move |mut container| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        match await_condition(docker, &container.name, evaluate_completion, None).await? {
            WaitOutcome::Met(observed) => *container = observed,
            WaitOutcome::Unmet(reason, _) => return Err(reason.into()),
        }
        Ok(container)
    })
}

/// Wait for a started service container to exit with status 0, carrying on with
/// a warning once it no longer can. Scoped to the service container (`oci`
/// subfield).
fn await_optional_completed(
    mut container: View<Container>,
    docker: Res<Docker>,
) -> IO<Container, OciError> {
    enforce!(
        !matches!(container.status, ContainerStatus::Stopped(_)),
        "container already exited"
    );

    // what the planner takes the wait to achieve
    container.status = ContainerStatus::Stopped(0);

    with_io(container, async move |mut container| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let outcome = await_condition(docker, &container.name, evaluate_completion, None).await?;
        warn_if_unmet(&outcome);
        *container = outcome.into();
        Ok(container)
    })
}

/// Warn if an optional wait ended with its condition unmet. Compose starts a
/// dependent regardless, so the run carries on either way.
fn warn_if_unmet(outcome: &WaitOutcome) {
    if let WaitOutcome::Unmet(reason, _) = outcome {
        warn!("carrying on without this dependency: {reason}");
    }
}

/// How a wait on a container condition ended.
enum WaitOutcome {
    /// the condition was met, with the container as observed
    Met(Container),
    /// the condition can no longer be met, with the reason and the container as
    /// last observed
    Unmet(String, Container),
}

impl From<WaitOutcome> for Container {
    fn from(outcome: WaitOutcome) -> Self {
        match outcome {
            WaitOutcome::Met(observed) | WaitOutcome::Unmet(_, observed) => observed,
        }
    }
}

/// Wait until `evaluate` reports the container condition resolved, either met
/// or terminally failed, rather than waiting forever.
///
/// The container state is read up front and re-read on every state change the
/// engine reports for it, as an event names the change but not the state it
/// leaves the container in.
///
/// `timeout` caps the wait, measured from here rather than from container start,
/// or `None` to wait as long as it takes. Running out counts as unmet, so an
/// optional dependency warns where a required one fails.
async fn await_condition(
    docker: &Docker,
    container_id: &str,
    evaluate: ConditionEvaluator,
    timeout: Option<Duration>,
) -> Result<WaitOutcome, OciError> {
    let containers = docker.container();

    // watch before the first read, so a change in between is not missed
    let mut events = std::pin::pin!(containers.watch(container_id));

    let mut inspected = containers.inspect(container_id).await?;

    let wait = async {
        loop {
            let observed = Container::from(&inspected);
            match evaluate(&observed) {
                DependsOnConditionOutcome::Satisfied => return Ok(WaitOutcome::Met(observed)),
                DependsOnConditionOutcome::Failed(reason) => {
                    return Ok(WaitOutcome::Unmet(reason, observed));
                }
                DependsOnConditionOutcome::Pending => {}
            }

            let Some(action) = events.next().await else {
                return Err("engine closed the event stream".into());
            };
            trace!(container_id, "container reported '{}'", action?);

            inspected = containers.inspect(container_id).await?;
        }
    };

    let Some(limit) = timeout else {
        return wait.await;
    };

    match tokio::time::timeout(limit, wait).await {
        Ok(outcome) => outcome,
        Err(_) => {
            let observed = Container::from(&containers.inspect(container_id).await?);
            Ok(WaitOutcome::Unmet(
                format!("gave up after {}s", limit.as_secs()),
                observed,
            ))
        }
    }
}

/// Change a service configuration by uninstalling and re-installing the service
fn reconfigure_service(
    svc: View<Service>,
    Target(tgt): Target<Service>,
    System(device): System<Device>,
    Args((app_uuid, rel_uuid, _)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let mut tasks = Vec::new();
    // depends_on is stored as a container label, so changing it requires a re-create
    if svc.config != tgt.config || svc.depends_on != tgt.depends_on {
        // set release.installed to false if a reconfiguration is needed
        if release_already_installed(&device, &app_uuid, &rel_uuid) {
            tasks.push(ensure_release_is_finalized.into_task());
        }

        // the service is re-created with the target configuration once removed
        if svc.oci.is_some() {
            tasks.push(
                stop_service_when_requirements_are_met.with_target(StopTarget::ContainerRemoved),
            );
        }
    }

    tasks
}

#[derive(serde::Serialize, serde::Deserialize)]
/// Where a stopped service and its dependents end up
enum StopTarget {
    /// containers are stopped and kept
    Stopped,
    /// containers are removed, the services stay in state to be re-installed
    ContainerRemoved,
    /// the services are removed from state along with their containers
    Uninstalled,
}

/// Stop a service and its dependents when all the requirements are met, then
/// remove them according to the given target
///
/// A service can be stopped if:
/// - Locks are taken
/// - Any services depending on it that have `restart: true` are stopped
///
/// Removing the dependents too covers a service joining the network namespace
/// of the one being removed, as it holds a reference to its container.
fn stop_service_when_requirements_are_met(
    System(device): System<Device>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
    RawTarget(stop_target): RawTarget<StopTarget>,
) -> Vec<Task> {
    let mut tasks = Vec::new();
    let Some(services) = release_services(&device, &app_uuid, &rel_uuid) else {
        return tasks;
    };

    // a service cannot be stopped until the app is locked
    let mut needs_locks = device.apps.get(&app_uuid).is_some_and(|app| !app.locked);

    // dependents come before the services they depend on, so each is stopped
    // and removed before anything it depends on
    let dependents = services_restarting_with(&device, &app_uuid, &rel_uuid, &svc_name);
    for name in dependents.into_iter().chain([&svc_name]) {
        let Some(container) = services.get(name).and_then(|svc| svc.oci.as_ref()) else {
            continue;
        };
        if container.status == ContainerStatus::Running {
            if needs_locks {
                tasks.push(take_locks.into_task());
                needs_locks = false;
            }
            tasks.push(stop_service.with_arg("service_name", name));
        }
        match stop_target {
            StopTarget::Stopped => {}
            StopTarget::ContainerRemoved => {
                tasks.push(remove_service_container.with_arg("service_name", name))
            }
            StopTarget::Uninstalled => tasks.push(uninstall_service.with_arg("service_name", name)),
        }
    }

    tasks
}

/// Stop a running service
fn stop_service(mut svc: View<Service>, docker: Res<Docker>) -> IO<Service, OciError> {
    let container_id = if let Some(container) = svc.oci.as_mut()
        && container.status == ContainerStatus::Running
    {
        // the real exit code is read back from the engine after the stop below
        container.status = ContainerStatus::Stopped(0);
        container.name.clone()
    } else {
        return IO::abort("service container should exist and should be running");
    };

    with_io(svc, async move |mut svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        if let Some(container) = svc.oci.as_mut() {
            // set the container status before stopping
            container.status = ContainerStatus::Stopping;
        }
        let _ = svc.flush().await;

        // stop the container
        docker
            .container()
            .stop(&container_id)
            .await
            .context("failed to stop container for service")?;

        // re-read container state
        let local_container = docker
            .container()
            .inspect(&container_id)
            .await
            .context("failed to inspect container for service")?;

        svc.oci.replace(Container::from(&local_container));

        Ok(svc)
    })
}

/// Stop a service if running and remove it, with a fast-path that migrates
/// the running container to a future release instead of recreating it.
///
/// The planner picks this task when:
/// - all target images for *other* releases of the app have already been
///   pulled (so uninstalling the current state won't strand a future install),
///   unless its replacement is killed before the download, and
/// - either a matching future service exists and a migration is safe, or
/// - the service can be stopped (if running) and uninstalled.
///
/// The update strategy of the target service takes precedence over that of the
/// current one, see [`UpdateStrategy`]. A handover needs both to have the
/// `hand-over` strategy, and then [`uninstall_service_for_handover`]
/// uninstalls the service instead.
fn uninstall_service_when_requirements_are_met(
    svc: View<Service>,
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let future = find_future_service(&t_device, &app_uuid, &rel_uuid, &svc_name);
    if future.is_some_and(|(t_rel_uuid, t_svc)| {
        hands_over(
            &device, &t_device, &app_uuid, &rel_uuid, &svc, t_rel_uuid, t_svc,
        )
    }) {
        return Vec::new();
    }

    // Defer uninstall until future-release images are pulled. Removing now
    // could free networks/volumes that pending installs depend on. A service
    // killed before the download can't wait for it.
    let kills_first =
        future.is_some_and(|(_, t_svc)| t_svc.config.update_strategy().kills_before_download());
    if !kills_first && any_images_are_pending_download(&device, &t_device, &app_uuid, &rel_uuid) {
        return Vec::new();
    }

    if let Some((t_rel_uuid, t_svc)) = future {
        let can_migrate_as_is = service_matches_target(
            &device, &t_device, &app_uuid, &rel_uuid, &svc, t_rel_uuid, t_svc,
        );
        // Migration path: a future release expects the same service with
        // matching image/config/started state. State-only remove from the
        // current release, then migrate the container into the future release.
        let target_release_exists = device
            .apps
            .get(&app_uuid)
            .is_some_and(|app| app.releases.contains_key(t_rel_uuid));
        // Either no service in the app needs stopping (lock-free), or locks
        // were already taken upstream.
        let locks_satisfied = !services_need_stopping(&app_uuid, &device, &t_device)
            || device.apps.get(&app_uuid).is_some_and(|app| app.locked);

        if target_release_exists && can_migrate_as_is {
            // the migration waits for the services that need stopping to take the
            // locks, so failing to take them leaves every service in the current
            // release, rather than falling back to re-creating this one
            if !locks_satisfied {
                return Vec::new();
            }
            return vec![
                remove_service.into_task(),
                migrate_service
                    .with_arg("commit", t_rel_uuid.as_str())
                    .with_target((&*svc, &*t_svc.image)),
            ];
        }
    }

    // Fallback: stop the service if it is still running, then uninstall it
    // along with its `restart: true` dependents
    let mut tasks =
        vec![stop_service_when_requirements_are_met.with_target(StopTarget::Uninstalled)];

    // the old image goes before the new one is pulled, which waits for this
    // service to be removed
    let strategy = future
        .map_or(&svc.config, |(_, t_svc)| &t_svc.config)
        .update_strategy();
    if strategy == UpdateStrategy::DeleteThenDownload
        && let ImageRef::Uri(image) = &svc.image
    {
        tasks.push(remove_unused_image.with_arg("image_name", image.clone()));
    }
    tasks
}

/// Hand over from a running service to the one replacing it, then uninstall it
/// along with its `restart: true` dependents
///
/// The planner picks this task once every target image of the app is pulled
/// and the service replacing this one has started.
fn uninstall_service_for_handover(
    svc: View<Service>,
    System(device): System<Device>,
    SystemTarget(t_device): SystemTarget<Device>,
    Args((app_uuid, rel_uuid, svc_name)): Args<(Uuid, Uuid, String)>,
) -> Vec<Task> {
    let Some((t_rel_uuid, t_svc)) = find_future_service(&t_device, &app_uuid, &rel_uuid, &svc_name)
    else {
        return Vec::new();
    };
    let UpdateStrategy::HandOver { timeout } = t_svc.config.update_strategy() else {
        return Vec::new();
    };
    if !hands_over(
        &device, &t_device, &app_uuid, &rel_uuid, &svc, t_rel_uuid, t_svc,
    ) || any_images_are_pending_download(&device, &t_device, &app_uuid, &rel_uuid)
    {
        return Vec::new();
    }

    // `started` rather than the container status, which a planned start does
    // not update
    let Some(new_svc) = release_services(&device, &app_uuid, t_rel_uuid)
        .and_then(|svcs| svcs.get(&svc_name))
        .filter(|new_svc| new_svc.started && new_svc.oci.is_some())
    else {
        return Vec::new();
    };

    vec![
        await_handover.with_target((timeout, &new_svc.config)),
        stop_service_when_requirements_are_met.with_target(StopTarget::Uninstalled),
    ]
}

/// Wait for the service replacing this one to signal the handover is complete,
/// or for the timeout to pass
///
/// The signal is read from the `/tmp/balena` of the new service, which is
/// where it writes it. The restart policy is cleared first, so the old service
/// does not come back if the device reboots mid-handover.
fn await_handover(
    svc: View<Service>,
    RawTarget((timeout, new_config)): RawTarget<(Duration, ServiceConfig)>,
    host_runtime_dir: Res<HostRuntimeDir>,
    docker: Res<Docker>,
) -> IO<Service, Error> {
    let Some(container_id) = svc
        .oci
        .as_ref()
        .filter(|c| c.status == ContainerStatus::Running)
        .map(|c| c.name.clone())
    else {
        return IO::abort("service container should exist and should be running");
    };

    with_io(svc, async move |svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");
        let host_runtime_dir = host_runtime_dir
            .as_ref()
            .expect("host_runtime_dir resource should be available");

        docker
            .container()
            .clear_restart_policy(&container_id)
            .await?;

        info!("waiting for handover to complete");
        let signal = service_runtime_dir(&new_config, host_runtime_dir)
            .map(|dir| dir.join(HANDOVER_SIGNAL_FILE));
        let completed = match signal {
            Some(signal) => await_handover_signal(&signal, timeout).await,
            None => {
                tokio::time::sleep(timeout).await;
                false
            }
        };
        if completed {
            info!("handover complete");
        } else {
            info!(
                "handover timeout of {}ms has passed, assuming the handover is complete",
                timeout.as_millis()
            );
        }
        Ok(svc)
    })
}

/// Wait for the handover `signal`, consuming it, and return false if the
/// timeout passes first.
///
/// As in the legacy supervisor, anything at the path is the signal, and an
/// error checking for it is retried until the timeout, so the wait always ends.
async fn await_handover_signal(signal: &Path, timeout: Duration) -> bool {
    let watch_signal_fut = async {
        while !tokio::fs::try_exists(signal).await.unwrap_or(false) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Err(e) = remove_handover_signal(signal).await {
            warn!("failed to remove handover signal {}: {e}", signal.display());
        }
    };
    tokio::time::timeout(timeout, watch_signal_fut)
        .await
        .is_ok()
}

/// Remove the handover `signal`, which a service may have created as a
/// directory. A missing signal is not an error.
async fn remove_handover_signal(signal: &Path) -> io::Result<()> {
    let res = match tokio::fs::symlink_metadata(signal).await {
        Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(signal).await,
        Ok(_) => tokio::fs::remove_file(signal).await,
        Err(e) => Err(e),
    };
    match res {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        res => res,
    }
}

/// Clear any handover signal left in `/tmp/balena` before a service starts,
/// e.g. one an earlier handover in the app got after its timeout
fn clear_handover_signal(
    svc: View<Service>,
    host_runtime_dir: Res<HostRuntimeDir>,
) -> IO<Service, io::Error> {
    with_io(svc, async move |svc| {
        let host_runtime_dir = host_runtime_dir
            .as_ref()
            .expect("host_runtime_dir resource should be available");
        if let Some(dir) = service_runtime_dir(&svc.config, host_runtime_dir) {
            remove_handover_signal(&dir.join(HANDOVER_SIGNAL_FILE)).await?;
        }
        Ok(svc)
    })
}

/// Remove service from the current release state
///
/// NOTE: this does not remove the container, is an in-memory only operation
/// that is used when migrating a service
fn remove_service(svc: View<Service>) -> View<Option<Service>> {
    svc.delete()
}

/// Remove a stopped service container
///
/// NOTE: This doesn't remove the service from the current state
fn remove_service_container(mut svc: View<Service>, docker: Res<Docker>) -> IO<Service, Error> {
    let container_id = if let Some(container) = svc.oci.take()
        && container.status != ContainerStatus::Running
    {
        container.name
    } else {
        return IO::abort("service container should exist and be stopped");
    };

    svc.started = false;
    with_io(svc, async move |svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        // remove the container
        docker
            .container()
            .remove(&container_id)
            .await
            .context("failed to remove container for service")?;

        Ok(svc)
    })
}

/// Remove a stopped service and its container
fn uninstall_service(mut svc: View<Service>, docker: Res<Docker>) -> IO<Option<Service>, Error> {
    let container_id = if let Some(container) = svc.oci.take()
        && container.status != ContainerStatus::Running
    {
        container.name
    } else {
        return IO::abort("service container should exist and be stopped");
    };

    let svc = svc.delete();
    with_io(svc, async move |svc| {
        let docker = docker
            .as_ref()
            .expect("docker resource should be available");

        // remove the container
        docker
            .container()
            .remove(&container_id)
            .await
            .context("failed to remove container for service")?;

        Ok(svc)
    })
}

/// Update a service image metadata in local storage
fn store_service_image_uri(
    mut img: View<ImageRef>,
    Target(tgt): Target<ImageUri>,
    Args((app_uuid, commit, svc_name)): Args<(Uuid, Uuid, String)>,
    store: Res<DocumentStore>,
) -> IO<ImageRef, store::Error> {
    *img = ImageRef::Uri(tgt);

    with_io(img, async move |img| {
        let local_store = store.as_ref().expect("store should be available");
        // store the image uri that corresponds to the current release service
        local_store
            .put(
                format!("apps/{app_uuid}/releases/{commit}/services/{svc_name}/image"),
                &*img,
            )
            .await?;
        Ok(img)
    })
}

/// Update worker with user app tasks
pub fn with_userapp_tasks<O>(worker: Worker<O, Uninitialized>) -> Worker<O, Uninitialized> {
    worker
        .jobs("/apps", [job::update(fetch_apps_images)])
        .jobs(
            "/apps/{app_uuid}",
            [
                job::create(create_app).with_description(|Args(uuid): Args<Uuid>| {
                    format!("initialize app with uuid '{uuid}'")
                }),
                job::none(take_locks).with_description(|Args(uuid): Args<Uuid>| {
                    format!("take locks for app with uuid '{uuid}'")
                }),
                job::update(release_locks).with_description(|Args(uuid): Args<Uuid>| {
                    format!("release locks for app with uuid '{uuid}'")
                }),
                job::delete(release_locks).with_description(|Args(uuid): Args<Uuid>| {
                    format!("release locks for app with uuid '{uuid}'")
                }),
                job::delete(remove_app).with_description(|Args(uuid): Args<Uuid>| {
                    format!("remove app with uuid '{uuid}'")
                }),
            ],
        )
        .jobs(
            "/apps/{app_uuid}/name",
            [
                job::create(store_app_name).with_description(|Args(uuid): Args<Uuid>| {
                    format!("store name for app with uuid '{uuid}'")
                }),
                job::update(store_app_name).with_description(|Args(uuid): Args<Uuid>| {
                    format!("store name for app with uuid '{uuid}'")
                }),
            ],
        )
        .job(
            "/apps/{app_uuid}/id",
            job::update(store_app_id).with_description(|Args(uuid): Args<Uuid>| {
                format!("store id for app with uuid '{uuid}'")
            }),
        )
        .jobs(
            "/apps/{app_uuid}/rejected_release",
            [job::any(set_rejected_release).with_description(
                |Args(uuid): Args<Uuid>, Target(commit): Target<Option<Uuid>>| {
                    format!(
                        "set rejected target release for app '{uuid}' to {}",
                        commit.as_ref().map(|c| c.as_str()).unwrap_or("none")
                    )
                },
            )],
        )
        .jobs(
            "/apps/{app_uuid}/releases/{commit}",
            [
                job::create(create_release).with_description(
                    |Args((uuid, commit)): Args<(Uuid, Uuid)>| {
                        format!("initialize release '{commit}' for app with uuid '{uuid}'")
                    },
                ),
                job::none(ensure_release_is_finalized).with_description(
                    |Args((uuid, commit)): Args<(Uuid, Uuid)>| {
                        format!("prepare release '{commit}' for app with uuid '{uuid}'")
                    },
                ),
                job::update(finish_release).with_description(
                    |Args((uuid, commit)): Args<(Uuid, Uuid)>| {
                        format!("finish release '{commit}' for app with uuid '{uuid}'")
                    },
                ),
                job::delete(remove_release).with_description(
                    |Args((uuid, commit)): Args<(Uuid, Uuid)>| {
                        format!("remove release '{commit}' for app with uuid '{uuid}'")
                    },
                ),
            ],
        )
        .jobs(
            "/apps/{app_uuid}/releases/{commit}/networks/{network_name}",
            [
                job::create(create_network_when_requirements_are_met),
                job::none(create_network).with_description(
                    |Args((app_uuid, _, network_name)): Args<(Uuid, Uuid, String)>| {
                        format!("setup network '{network_name}' for app '{app_uuid}'")
                    },
                ),
                job::update(reconfigure_network),
                job::none(uninstall_network).with_description(
                    |Args((app_uuid, _, network_name)): Args<(Uuid, Uuid, String)>| {
                        format!("remove network '{network_name}' for app '{app_uuid}'")
                    },
                ),
                job::delete(remove_network_when_requirements_are_met),
                job::none(remove_network).with_description(
                    |Args((_, commit, network_name)): Args<(Uuid, Uuid, String)>| {
                        format!("remove data for network '{network_name}' from release '{commit}'")
                    },
                ),
            ],
        )
        .jobs(
            "/apps/{app_uuid}/releases/{commit}/volumes/{volume_name}",
            [
                job::create(create_volume_when_requirements_are_met),
                job::none(create_volume).with_description(
                    |Args((app_uuid, _, volume_name)): Args<(Uuid, Uuid, String)>| {
                        format!("setup volume '{volume_name}' for app '{app_uuid}'")
                    },
                ),
                job::update(reconfigure_volume),
                job::none(uninstall_volume).with_description(
                    |Args((app_uuid, _, volume_name)): Args<(Uuid, Uuid, String)>| {
                        format!("remove volume '{volume_name}' for app '{app_uuid}'")
                    },
                ),
                job::delete(remove_volume_when_requirements_are_met),
                job::none(remove_volume).with_description(
                    |Args((_, commit, volume_name)): Args<(Uuid, Uuid, String)>| {
                        format!("remove data for volume '{volume_name}' from release '{commit}'")
                    },
                ),
            ],
        )
        .jobs(
            "/apps/{app_uuid}/releases/{commit}/services/{service_name}",
            [
                job::create(create_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("initialize service '{service_name}' for release '{commit}'")
                    },
                ),
                job::update(install_service_when_requirements_are_met),
                job::none(install_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("install service '{service_name}' for release '{commit}'")
                    },
                ),
                job::update(start_service_when_requirements_are_met),
                job::update(start_service_for_handover),
                job::none(start_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("start service '{service_name}' for release '{commit}'")
                    },
                ),
                job::none(stop_service_when_requirements_are_met),
                job::none(stop_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("stop service '{service_name}' for release '{commit}'")
                    },
                ),
                job::delete(uninstall_service_when_requirements_are_met),
                job::delete(uninstall_service_for_handover),
                job::none(clear_handover_signal).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("clear handover signal for service '{service_name}' for release '{commit}'")
                    },
                ),
                job::none(await_handover).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("hand over service '{service_name}' for release '{commit}'")
                    },
                ),
                job::none(uninstall_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("uninstall service '{service_name}' for release '{commit}'")
                    },
                ),
                job::none(remove_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("remove data for '{service_name}' for release '{commit}'")
                    },
                ),
                job::none(migrate_service).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("migrate service '{service_name}' to release '{commit}'")
                    },
                ),
                job::none(remove_service_container).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!(
                            "remove container for service '{service_name}' for release '{commit}'"
                        )
                    },
                ),
                job::update(reconfigure_service),
            ],
        )
        .job(
            "/apps/{app_uuid}/releases/{commit}/services/{service_name}/image",
            job::update(store_service_image_uri).with_description(
                |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                    format!(
                        "update image metadata for service '{service_name}' of release '{commit}'"
                    )
                },
            ),
        )
        .jobs(
            "/apps/{app_uuid}/releases/{commit}/services/{service_name}/oci",[
                job::none(await_healthy).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("wait until service '{service_name}' for release '{commit}' is healthy")
                    },
                ),
                job::none(await_optional_healthy).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!(
                            "optionally wait until service '{service_name}' for release '{commit}' is healthy"
                        )
                    },
                ),
                job::none(await_completed).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!("wait until service '{service_name}' for release '{commit}' has completed")
                    },
                ),
                job::none(await_optional_completed).with_description(
                    |Args((_, commit, service_name)): Args<(Uuid, Uuid, String)>| {
                        format!(
                            "optionally wait until service '{service_name}' for release '{commit}' has completed"
                        )
                    },
                )
            ]
        )
        .exception(
            "/apps/{app_uuid}/releases/{commit}",
            exception::delete(
                |SystemTarget(device): SystemTarget<Device>,
                 Args((app_uuid, _)): Args<(Uuid, Uuid)>| {
                    device
                        .apps
                        .get(&app_uuid)
                        .and_then(|t_app| t_app.rejected_release.as_ref())
                        .is_some()
                },
            )
            .with_description(|| "app has an invalid target release"),
        )
        .exception(
            "/apps/{app_uuid}/releases/{commit}/services/{service_name}/started",
            exception::update(start_is_blocked_by_a_failed_dependency).with_description(
                |Args((_, _, service_name)): Args<(Uuid, Uuid, String)>| {
                    format!(
                        "service '{service_name}' depends on a service that can no longer meet its condition"
                    )
                },
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_millis(400);

    #[tokio::test]
    async fn a_signal_completes_the_handover_and_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let signal = dir.path().join(HANDOVER_SIGNAL_FILE);
        std::fs::write(&signal, "").unwrap();

        assert!(await_handover_signal(&signal, WAIT).await);
        assert!(!signal.exists());
    }

    #[tokio::test]
    async fn a_signal_written_during_the_wait_completes_the_handover() {
        let dir = tempfile::tempdir().unwrap();
        let signal = dir.path().join(HANDOVER_SIGNAL_FILE);

        let writer = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::fs::write(&signal, "").unwrap();
        };
        let (completed, _) = tokio::join!(
            await_handover_signal(&signal, Duration::from_secs(2)),
            writer
        );
        assert!(completed);
    }

    #[tokio::test]
    async fn the_handover_times_out_without_a_signal() {
        let dir = tempfile::tempdir().unwrap();
        let signal = dir.path().join(HANDOVER_SIGNAL_FILE);
        assert!(!await_handover_signal(&signal, WAIT).await);
    }

    #[tokio::test]
    async fn a_signal_directory_completes_the_handover_and_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let signal = dir.path().join(HANDOVER_SIGNAL_FILE);
        std::fs::create_dir_all(signal.join("nested")).unwrap();

        assert!(await_handover_signal(&signal, WAIT).await);
        assert!(!signal.exists());
    }
}
