mod helpers;

use helpers::{
    default_run_params, get_picodata_table, init_plugin_workspace, pike, run_cluster, Cluster,
    CmdArguments, CLUSTER_DIR, DATA_DIR, PLUGIN_DIR, TESTS_DIR,
};
use rstest::rstest;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use pike::cluster::Plugin;
use pike::cluster::Tier;
use pike::cluster::Topology;
use pike::config::ApplyParamsBuilder;

const TOTAL_INSTANCES: i32 = 4;

#[rstest]
// Default configuration.
#[case(
    ApplyParamsBuilder::default()
        .plugin_path(PathBuf::from(PLUGIN_DIR))
        .clone()
)]
// Explicitly specified file path.
#[case(
    ApplyParamsBuilder::default()
        .plugin_path(PathBuf::from(PLUGIN_DIR))
        .config_path(PathBuf::from("plugin_config.yaml"))
        .clone()
)]
// Pass config map directly.
#[case(
    ApplyParamsBuilder::default()
        .plugin_path(PathBuf::from(PLUGIN_DIR))
        .config_map(HashMap::from([(
            "example_service".to_string(),
            [(
                "value".to_string(),
                serde_norway::to_value("changed").unwrap(),
            )].iter().cloned().collect(),
        )]))
        .clone()
)]
fn test_config_apply(#[case] params_builder: ApplyParamsBuilder) {
    let _cluster_handle = run_cluster(
        Duration::from_secs(120),
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let params = params_builder
        .build()
        .expect("Failed to build config apply parameters");

    pike::config::apply(&params).expect("Failed to apply plugin configuration");

    let start = Instant::now();
    while Instant::now().duration_since(start) < Duration::from_secs(60) {
        let pico_plugin_config = get_picodata_table(Path::new(CLUSTER_DIR), "_pico_plugin_config");
        if pico_plugin_config.contains("value") && pico_plugin_config.contains("changed") {
            return;
        }
    }

    panic!("Timeouted while trying to apply cluster config, value hasn't changed");
}

#[test]
fn test_corrupted_config() {
    let _cluster_handle = run_cluster(
        Duration::from_secs(120),
        TOTAL_INSTANCES,
        &CmdArguments::default(),
    )
    .unwrap();

    let _ = fs::remove_file(Path::new(PLUGIN_DIR).join("plugin_config.yaml"));
    fs::copy(
        Path::new(TESTS_DIR).join("../assets/corrupted_config.yaml"),
        Path::new(PLUGIN_DIR).join("plugin_config.yaml"),
    )
    .unwrap();

    let mut invalid_yaml = false;
    let check_yaml =
        |line: &str| invalid_yaml |= line.contains("could not find expected ':' at line");

    let output = pike(["config", "apply"])
        .current_dir(PLUGIN_DIR)
        .on_stderr(check_yaml)
        .run();

    assert_eq!(output.status.code(), Some(1));
    assert!(invalid_yaml, "missing YAML error");
}

#[test]
#[allow(clippy::too_many_lines)]
fn test_workspace_config_apply() {
    let tests_dir = Path::new(TESTS_DIR);
    let workspace_path = tests_dir.join("workspace_plugin");
    let cluster_dir = workspace_path.join(DATA_DIR).join("cluster");

    init_plugin_workspace("workspace_plugin");

    let add_args = [
        "plugin",
        "add",
        "sub_plugin",
        "--plugin-path",
        "workspace_plugin",
    ];

    pike(add_args).run_ok();

    let plugins = BTreeMap::from([
        ("workspace_plugin".to_string(), Plugin::default()),
        ("sub_plugin".to_string(), Plugin::default()),
    ]);

    let tiers = BTreeMap::from([(
        "default".to_string(),
        Tier {
            replicasets: 2,
            replication_factor: 2,
        },
    )]);

    let topology = Topology {
        tiers,
        plugins,
        ..Default::default()
    };

    let _cluster = Cluster::run(&default_run_params(&workspace_path, topology)).unwrap();

    let start = Instant::now();
    let mut is_cluster_valid = false;
    while Instant::now().duration_since(start) < Duration::from_secs(60) {
        let pico_instance = get_picodata_table(&cluster_dir, "_pico_instance");
        let pico_plugin = get_picodata_table(&cluster_dir, "_pico_plugin");

        // Compare with 8, because table gives current state and target state
        // both of them should be online
        // Also check that both of the plugins were enabled
        if pico_instance.matches("Online").count() == 8 && pico_plugin.matches("true").count() == 2
        {
            is_cluster_valid = true;
            break;
        }
    }
    assert!(is_cluster_valid, "Cluster didn't start successfully");

    // Test all possibilities with applying cofnig to workspace
    // 1) Apply config in all plugins

    // Change config for one plugin
    let _ = fs::remove_file(workspace_path.join("sub_plugin/plugin_config.yaml"));
    fs::copy(
        tests_dir.join("../assets/plugin_config_1.yaml"),
        workspace_path.join("sub_plugin/plugin_config.yaml"),
    )
    .unwrap();

    pike(["config", "apply", "--plugin-path", "workspace_plugin"]).run_ok();

    is_cluster_valid = false;
    let start = Instant::now();
    while Instant::now().duration_since(start) < Duration::from_secs(60) {
        let pico_plugin_config = get_picodata_table(&cluster_dir, "_pico_plugin_config");

        if pico_plugin_config.contains("value")
            && pico_plugin_config.contains("changed")
            && pico_plugin_config.contains("config1")
        {
            is_cluster_valid = true;
            break;
        }
    }

    assert!(
        is_cluster_valid,
        "Config for all plugins was not applied successfullt"
    );

    // 2) Apply config in one plugin

    let _ = fs::remove_file(workspace_path.join("sub_plugin/plugin_config.yaml"));
    fs::copy(
        tests_dir.join("../assets/plugin_config_2.yaml"),
        workspace_path.join("sub_plugin/modified_config.yaml"),
    )
    .unwrap();

    let apply_args = [
        "config",
        "apply",
        "--plugin-path",
        "workspace_plugin",
        "--config-path",
        "modified_config.yaml",
        "--plugin-name",
        "sub_plugin",
    ];

    pike(apply_args).run_ok();

    is_cluster_valid = false;
    let start = Instant::now();
    while Instant::now().duration_since(start) < Duration::from_secs(60) {
        let pico_plugin_config = get_picodata_table(&cluster_dir, "_pico_plugin_config");

        if pico_plugin_config.contains("value")
            && pico_plugin_config.contains("changed")
            && pico_plugin_config.contains("config2")
        {
            is_cluster_valid = true;
            break;
        }
    }

    assert!(is_cluster_valid, "Failed to apply config for one plugin");
}

#[test]
fn test_plugin_apply_wrong_cmd_combination() {
    init_plugin_workspace("workspace_plugin");

    let add_args = [
        "plugin",
        "add",
        "sub_plugin",
        "--plugin-path",
        "workspace_plugin",
    ];

    pike(add_args).run_ok();

    let apply_args = [
        "config",
        "apply",
        "--config-path",
        "gangam_style",
        "--plugin-path",
        "workspace_plugin",
    ];

    let mut warned = false;

    let output = pike(apply_args)
        .on_stdout(|line: &str| warned |= line.contains("You are trying to apply config from"))
        .run();

    assert_eq!(output.status.code(), Some(1));
    assert!(warned, "missing config path warning");
}
