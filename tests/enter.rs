mod helpers;

use helpers::{pike, run_cluster, CmdArguments, PLUGIN_NAME};
use std::time::Duration;

const TOTAL_INSTANCES: i32 = 4;

#[test]
fn test_enter_instance() {
    let _cluster_handle = run_cluster(
        Duration::from_secs(120),
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let mut connected = false;

    pike(["enter", "i1", "--plugin-path", PLUGIN_NAME])
        .input("SELECT 12345;")
        .on_stdout(|line: &str| connected |= line.contains("12345"))
        .run_ok();

    assert!(connected, "Failed to enter picodata instance");
}
