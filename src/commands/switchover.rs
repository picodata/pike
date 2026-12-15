use crate::commands::lib::{
    find_active_socket_path, get_cluster_dir, instance_info::InstanceSocketClient,
    timeout::Timeout, DEFAULT_DATA_DIR,
};
use anyhow::{bail, Context, Result};
use derive_builder::Builder;
use log::info;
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
    let mut client = InstanceSocketClient::with_socket_path(socket_path, picodata_path);

    let replicaset_uuid = client.replicaset_uuid_by_name(replicaset_name)?;

    let target = client
        .find_available_non_master_instance(&replicaset_uuid)?
        .context("not found available instance in replicaset")?;

    // Устанавливаем target_master_name
    client.set_target_master(&replicaset_uuid, &target)?;

    // Ожидаем завершения переключения (current_master_name == target)
    let start = Instant::now();
    loop {
        match client.current_master_of_replicaset(&replicaset_uuid) {
            Ok(current) if current == target => break,
            Ok(_) => {}
            Err(err) if !client.is_running() => {
                info!("admin socket unavailable ({err:#}), trying to reconnect");
                // Пробуем найти другой живой сокет.
                let Some(new_socket_path) = find_active_socket_path(&cluster_dir)? else {
                    bail!(
                        "lost connection to cluster while waiting for switchover of replicaset \
                         '{replicaset_name}' to '{target}'; no running instance found"
                    );
                };
                client = InstanceSocketClient::with_socket_path(new_socket_path, picodata_path);
            }
            Err(err) => return Err(err),
        }

        if start.elapsed() > *timeout {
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
