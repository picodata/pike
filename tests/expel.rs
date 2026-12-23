mod helpers;

use helpers::{
    get_picodata_query_output, is_instance_running, pike, run_cluster, wait_instance_offline,
    CmdArguments, CLUSTER_DIR, PLUGIN_NAME,
};
use std::{fs, path::Path, time::Duration};

const TOTAL_INSTANCES: i32 = 4;
const CLUSTER_START_TIMEOUT: Duration = Duration::from_secs(120);

fn instance_name(dir_name: &str) -> String {
    let cluster_dir = Path::new(CLUSTER_DIR);

    fs::read_dir(cluster_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| fs::read_link(path).is_ok_and(|target| target == Path::new(dir_name)))
        .unwrap_or_else(|| panic!("no picodata name of '{dir_name}'"))
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

fn assert_instance_expelled(instance_name: &str) {
    let state = get_picodata_query_output(
        Path::new(CLUSTER_DIR),
        &format!("SELECT current_state FROM _pico_instance WHERE name = '{instance_name}';"),
    );
    assert!(
        state.contains("Expelled"),
        "instance '{instance_name}' is not expelled: {state}"
    );
}

#[test]
fn test_pike_expel_running_instance_with_force() {
    let target_instance = "i2";
    let cluster_dir = Path::new(CLUSTER_DIR);

    let _cluster_handle = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let expel_args = [
        "expel",
        target_instance,
        "--force",
        "--plugin-path",
        PLUGIN_NAME,
    ];

    pike(expel_args).run_ok();

    assert!(!is_instance_running(&cluster_dir.join(target_instance)));

    for instance_name in ["i1", "i3", "i4"] {
        assert!(
            is_instance_running(&cluster_dir.join(instance_name)),
            "instance '{instance_name}' was stopped by expel of '{target_instance}'"
        );
    }

    assert_instance_expelled(&instance_name(target_instance));
}

#[test]
fn test_pike_expel_running_instance_without_force_fails() {
    let target_instance = "i2";
    let cluster_dir = Path::new(CLUSTER_DIR);

    let _cluster_handle = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    // Running instance can only be expelled forcibly. Short timeout, since
    // picodata waits for the whole period before giving up.
    let expel_args = [
        "expel",
        target_instance,
        "--timeout",
        "5",
        "--plugin-path",
        PLUGIN_NAME,
    ];

    let output = pike(expel_args).run();

    assert!(
        !output.status.success(),
        "expel of a running instance without --force must fail"
    );

    assert!(is_instance_running(&cluster_dir.join(target_instance)));
}

#[test]
fn test_pike_expel_stopped_instance() {
    let target_instance = "i3";

    let _cluster_handle = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let stop_args = ["stop", "-i", target_instance, "--plugin-path", PLUGIN_NAME];
    pike(stop_args).run_ok();

    let instance_name = instance_name(target_instance);
    wait_instance_offline(&instance_name);

    pike(["expel", target_instance, "--plugin-path", PLUGIN_NAME]).run_ok();

    assert_instance_expelled(&instance_name);
}

#[test]
fn test_pike_expel_invalid_instance() {
    let cluster_dir = Path::new(CLUSTER_DIR);

    let _cluster_handle = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    // There is no such instance.
    let output = pike(["expel", "unknown_instance", "--plugin-path", PLUGIN_NAME]).run();

    assert!(!output.status.success());

    // The cluster is not affected.
    for instance_name in ["i1", "i2", "i3", "i4"] {
        assert!(is_instance_running(&cluster_dir.join(instance_name)));
    }
}
