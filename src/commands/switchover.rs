use crate::commands::lib::{
    find_active_socket_path, get_cluster_dir, instance_info::InstanceSocketClient,
    timeout::Timeout, DEFAULT_DATA_DIR,
};
use anyhow::{bail, Context, Result};
use derive_builder::Builder;
use log::{info, warn};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

pub const DEFAULT_SWITCHOVER_TIMEOUT: Timeout = Timeout::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Builder)]
pub struct Params {
    #[builder(default = "PathBuf::from(DEFAULT_DATA_DIR)")]
    data_dir: PathBuf,
    #[builder(default = "PathBuf::from(\"./\")")]
    plugin_path: PathBuf,
    #[builder(default = "PathBuf::from(\"picodata\")")]
    picodata_path: PathBuf,
    replicaset_name: String,
    #[builder(default = DEFAULT_SWITCHOVER_TIMEOUT)]
    timeout: Timeout,
}

pub fn cmd(params: &Params) -> Result<()> {
    let Params {
        replicaset_name,
        data_dir,
        plugin_path,
        picodata_path,
        timeout,
    } = params;

    let cluster_dir = get_cluster_dir(plugin_path, data_dir);
    let socket_path = find_active_socket_path(&cluster_dir)?
        .context("no running instance found to perform switchover")?;
    let client = InstanceSocketClient::with_socket_path(socket_path, picodata_path);

    let replicaset_uuid = client.replicaset_uuid_by_name(replicaset_name)?;

    let target = client
        .find_available_non_master_instance(&replicaset_uuid)?
        .context("not found available instance in replicaset")?;

    let previous_master = client.current_master_of_replicaset(&replicaset_uuid)?;

    // Устанавливаем target_master_name
    client.set_target_master(&replicaset_uuid, &target)?;

    // Ожидаем завершения переключения (current_master_name == target)
    let start = Instant::now();
    loop {
        match client.master_of_replicaset_is_changed_on_target(&target, &replicaset_uuid) {
            Ok(true) => break,
            Ok(false) => {}
            Err(err) if !client.is_running() => {
                info!("admin socket unavailable, stop waiting: {err:#}");
                break;
            }
            Err(err) => return Err(err),
        }

        if start.elapsed() > *timeout {
            warn!("switchover timed out, rolling back target_master_name to '{previous_master}'");
            if let Err(rollback_err) = client.set_target_master(&replicaset_uuid, &previous_master)
            {
                warn!("failed to rollback target_master_name: {rollback_err:#}");
            }

            bail!(
                "master switchover for replicaset '{replicaset_name}' did not complete within {timeout:?}"
            );
        }
        sleep(POLL_INTERVAL);
    }

    info!(
        "master of replicaset '{replicaset_name}' switched to '{target}' in {:?}",
        start.elapsed()
    );

    Ok(())
}
