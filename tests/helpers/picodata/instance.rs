use super::{get_picodata_query_output, CLUSTER_DIR};

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const INSTANCE_STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// Resolve the Picodata instance name from the symlink pointing to `i<N>`.
pub fn instance_name(dir_name: &str) -> String {
    let link = fs::read_dir(CLUSTER_DIR)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| fs::read_link(path).is_ok_and(|target| target == Path::new(dir_name)))
        .unwrap_or_else(|| panic!("no picodata name of '{dir_name}'"));

    link.file_name().unwrap().to_str().unwrap().to_owned()
}

/// Wait until the cluster reports the named instance as offline.
pub fn wait_instance_offline(instance_name: &str) {
    let query = format!("SELECT current_state FROM _pico_instance WHERE name = '{instance_name}';");
    let start = Instant::now();

    loop {
        let state = get_picodata_query_output(Path::new(CLUSTER_DIR), &query);
        if state.contains("Offline") {
            return;
        }

        assert!(
            start.elapsed() < INSTANCE_STOP_TIMEOUT,
            "Timeout has reached. Instance '{instance_name}' did not become offline: {state}"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

/// Wait until the instance stops accepting admin connections.
pub fn wait_instance_stopped(instance_dir: &Path) {
    let start = Instant::now();

    while is_instance_running(instance_dir) {
        assert!(
            start.elapsed() < INSTANCE_STOP_TIMEOUT,
            "Timeout has reached. Instance was not stopped."
        );
        thread::sleep(Duration::from_millis(200));
    }
}

/// Check whether the admin socket accepts connections.
pub fn is_instance_running(instance_dir: &Path) -> bool {
    let socket_path = instance_dir.join("admin.sock");
    socket_path.exists() && UnixStream::connect(&socket_path).is_ok()
}
