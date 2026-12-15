mod helpers;

use helpers::{
    current_master, instance_name, is_instance_running, pike, run_cluster, wait_instance_offline,
    CmdArguments, CLUSTER_DIR, PLUGIN_NAME,
};
use std::path::Path;
use std::time::Duration;

const TOTAL_INSTANCES: i32 = 4;
const CLUSTER_START_TIMEOUT: Duration = Duration::from_secs(120);

#[test]
fn test_pike_switchover() {
    let target_replicaset = "default_1";

    let _cluster = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let master_before = current_master(target_replicaset);

    let switchover_args = [
        "switchover",
        target_replicaset,
        "--plugin-path",
        PLUGIN_NAME,
    ];

    pike(switchover_args).run_ok();

    let master_after = current_master(target_replicaset);
    assert_ne!(
        master_before, master_after,
        "master of replicaset '{target_replicaset}' did not change"
    );
}

#[test]
fn test_pike_switchover_not_existing_rs() {
    let target_replicaset = "d_1";

    let _cluster = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let switchover_args = [
        "switchover",
        target_replicaset,
        "--plugin-path",
        PLUGIN_NAME,
    ];

    let output = pike(switchover_args).capture_stderr().run();

    assert!(
        !output.status.success(),
        "switchover for non-existing replicaset '{target_replicaset}' must fail"
    );

    let stderr = output.stderr.unwrap_or_default();
    assert!(
        stderr.contains(&format!("unable to find replicaset '{target_replicaset}'")),
        "unexpected stderr:\n{stderr}"
    );
}

#[test]
fn test_pike_switchover_with_not_available_instance() {
    let target_dir = "i2";

    let _cluster = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let stopped_instance = instance_name(target_dir);
    // #"default_1_2" -> default_1
    let target_replicaset = stopped_instance.rsplit_once('_').unwrap().0;

    let stop_args = ["stop", "-i", target_dir, "--plugin-path", PLUGIN_NAME];

    pike(stop_args).run_ok();

    assert!(!is_instance_running(
        &Path::new(CLUSTER_DIR).join(target_dir)
    ));
    wait_instance_offline(&stopped_instance);

    let master_before = current_master(target_replicaset);

    let switchover_args = [
        "switchover",
        target_replicaset,
        "--timeout",
        "5",
        "--plugin-path",
        PLUGIN_NAME,
    ];

    let output = pike(switchover_args).capture_stderr().run();

    assert!(
        !output.status.success(),
        "switchover must fail on replicaset with unavailable instances"
    );

    let master_after = current_master(target_replicaset);
    assert_eq!(
        master_before, master_after,
        "master of replicaset '{target_replicaset}' should not change when no replicas are online"
    );

    let stderr = output.stderr.unwrap_or_default();
    assert!(
        stderr.contains("not found available instance in replicaset"),
        "unexpected stderr:\n{stderr}"
    );
}
