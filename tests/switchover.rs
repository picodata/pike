mod helpers;

use helpers::{
    exec_pike, get_picodata_query_output, instance_name, is_instance_running, run_cluster,
    wait_instance_offline, CmdArguments, CLUSTER_DIR, PLUGIN_NAME, TESTS_DIR,
};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

const TOTAL_INSTANCES: i32 = 4;
const CLUSTER_START_TIMEOUT: Duration = Duration::from_secs(120);

fn try_switchover<const N: usize>(args: [&str; N]) -> (bool, String) {
    let root_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();

    let mut pike_child = Command::new(format!("{root_dir}/target/debug/cargo-pike"))
        .arg("pike")
        .arg("switchover")
        .args(args)
        .args(["--plugin-path", PLUGIN_NAME])
        .current_dir(TESTS_DIR)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to execute pike");

    // Wait for the exit status first and only then read the output to avoid hanging on pipes.
    let status = pike_child.wait().unwrap();

    let mut stderr = String::new();
    pike_child
        .stderr
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    (status.success(), stderr)
}

fn current_master(replicaset: &str) -> String {
    let query =
        format!("SELECT current_master_name FROM _pico_replicaset WHERE name = '{replicaset}';");
    let output = get_picodata_query_output(Path::new(CLUSTER_DIR), &query);

    output
        .lines()
        .map(|line| line.trim().trim_matches('|').trim())
        .find(|cell| cell.starts_with(replicaset))
        .unwrap_or_else(|| panic!("master for '{replicaset}' not found in:\n{output}"))
        .to_string()
}

#[test]
fn test_pike_switchover() {
    let target_replicaset = "default_1";

    let _cluster = run_cluster(
        CLUSTER_START_TIMEOUT,
        TOTAL_INSTANCES,
        CmdArguments::default(),
    )
    .unwrap();

    let master_before = current_master(target_replicaset);

    exec_pike([
        "switchover",
        target_replicaset,
        "--plugin-path",
        PLUGIN_NAME,
    ]);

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
        CmdArguments::default(),
    )
    .unwrap();

    let (ok, stderr) = try_switchover([target_replicaset]);
    assert!(
        !ok,
        "switchover for non-existing replicaset '{target_replicaset}' must fail"
    );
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
        CmdArguments::default(),
    )
    .unwrap();

    let stopped_instance = instance_name(target_dir);
    // #"default_1_2" -> default_1
    let target_replicaset = stopped_instance.rsplit_once('_').unwrap().0;

    exec_pike(["stop", "-i", target_dir, "--plugin-path", PLUGIN_NAME]);
    assert!(!is_instance_running(
        &Path::new(CLUSTER_DIR).join(target_dir)
    ));
    wait_instance_offline(&stopped_instance);

    let master_before = current_master(target_replicaset);

    let (ok, stderr) = try_switchover([target_replicaset, "--timeout", "5"]);

    assert!(
        !ok,
        "switchover must failed on replicaset with not avaible instances"
    );

    let master_after = current_master(target_replicaset);
    assert_eq!(
        master_before, master_after,
        "master of replicaset '{target_replicaset}' should not change when no replicas are online"
    );
    assert!(
        stderr.contains("not found available instance in replicaset"),
        "unexpected stderr:\n{stderr}"
    );
}
