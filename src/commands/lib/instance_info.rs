use crate::commands::lib::{run_query_in_picodata_admin, timeout::Timeout};
use anyhow::{bail, Context, Result};
use log::warn;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::os::unix::net::UnixStream;
use std::{
    path::{Path, PathBuf},
    str::FromStr,
};

/// Information from the `_pico_instance` system table for the `pike status` command
/// See <https://docs.picodata.io/picodata/26.2/architecture/system_tables/#_pico_instance>
#[derive(Debug, Deserialize)]
pub struct ClusterInstance {
    pub name: String,
    pub tier: String,
    pub replicaset_name: String,
    pub current_state: InstanceState,
    /// Computed by the Lua query (comparison of `raft_leader_id` with the `raft_id` column)
    pub is_leader: bool,
}

const ADMIN_SOCKET_FILENAME: &str = "admin.sock";

const GET_INSTANCE_NAME: &str = "\\lua\npico.instance_info().name";
const GET_INSTANCE_CURRENT_STATE: &str = "\\lua\npico.instance_info().current_state.variant";

// Get configured number of buckets in the instance tier.
const GET_TIER_BUCKET_COUNT: &str =
    "\\lua\nbox.space._pico_tier:get{pico.whoami().tier}.bucket_count";

// Get configured number of replicasets in the instance tier.
const GET_TIER_REPLICASET_COUNT: &str =
    "\\lua\npico.sql(\"select count(*) from _pico_replicaset where tier = ?\", {pico.whoami().tier}).rows[1][1]";

// Get the UUID of the instance's replicaset.
const GET_REPLICASET_UUID: &str =
    "\\lua\npico.sql(\"select replicaset_uuid from _pico_instance where name = ?\", {pico.whoami().instance_name}).rows[1][1]";

// Get current number of buckets located on the instance
const GET_INSTANCE_BUCKET_COUNT: &str = "\\lua\nbox.space._bucket:count()";

// Get map of [replicaset_uuid, bucket_count] obtained from
// vshard router for all tiers.
const GET_VSHARD_REPLICASET_MAP: &str = "\\lua\n\
local out = {}; \
for _, router in pairs(vshard.router.internal.routers) do \
    for uuid, rs in pairs(router.replicasets) do \
        out[uuid] = rs.bucket_count; \
    end; \
end; \
return require('json').encode(out)";

const REBALANCER_WAKEUP: &str = "\\lua\nvshard.storage.rebalancer_wakeup()";
const ROUTER_DISCOVERY_WAKEUP: &str = "\\lua\n\
for _, router in pairs(vshard.router.internal.routers) do \
    router:discovery_wakeup(); \
end";

// Get picodata instance rows with the raft leader marked.
// raft_leader_id = 0 means no leader
const GET_CLUSTER_INSTANCES: &str = "\\lua\n\
local json = require('json'); \
local raft_leader_id = pico.raft_status().leader_id or 0; \
local rows = setmetatable({}, json.array_mt); \
for _, instance in box.space._pico_instance:pairs() do \
    table.insert(rows, {name = instance.name, tier = instance.tier, \
                        replicaset_name = instance.replicaset_name, \
                        current_state = instance.current_state[1], \
                        is_leader = raft_leader_id == instance.raft_id}); \
end; \
return json.encode(rows)";

fn parse_lua_json<T: serde::de::DeserializeOwned>(lua_output: &str) -> Result<T> {
    let trimmed = lua_output.trim();

    // remove wrapping single quotes if present
    let json = if trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };

    Ok(serde_json::from_str(json)?)
}

/// Instance state as reported by `_pico_instance`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstanceState {
    Online,
    Offline,
    Expelled,
}

impl Display for InstanceState {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Online => "Online",
            Self::Offline => "Offline",
            Self::Expelled => "Expelled",
        })
    }
}

impl InstanceState {
    #[must_use]
    pub fn is_online(self) -> bool {
        matches!(self, InstanceState::Online)
    }

    #[must_use]
    pub fn is_expelled(self) -> bool {
        matches!(self, InstanceState::Expelled)
    }
}

impl FromStr for InstanceState {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let state = match s.to_ascii_lowercase().as_str() {
            "online" => Self::Online,
            "offline" => Self::Offline,
            "expelled" => Self::Expelled,
            unknown => bail!("Unknown instance state variant: '{unknown}'"),
        };

        Ok(state)
    }
}

/// Client for interacting with a Picodata
/// instance over its admin socket.
pub struct InstanceSocketClient<'a> {
    socket_path: PathBuf,
    picodata_path: &'a PathBuf,
}

impl<'a> InstanceSocketClient<'a> {
    pub fn new(instance_data_dir: &Path, picodata_path: &'a PathBuf) -> Self {
        Self {
            socket_path: instance_data_dir.join(ADMIN_SOCKET_FILENAME),
            picodata_path,
        }
    }

    pub fn with_socket_path(socket_path: PathBuf, picodata_path: &'a PathBuf) -> Self {
        Self {
            socket_path,
            picodata_path,
        }
    }

    pub fn is_running(&self) -> bool {
        self.socket_path.exists() && UnixStream::connect(&self.socket_path).is_ok()
    }

    /// Runs input query in picodata admin.
    ///
    /// Only single line is extracted from returned STDOUT.
    fn get_lua_single_line_output(&self, lua_query: &str) -> Result<String> {
        let stdout = run_query_in_picodata_admin(self.picodata_path, &self.socket_path, lua_query)?;

        let Some(output) = stdout.lines().find_map(|line| line.strip_prefix("- ")) else {
            bail!("unable to extract single line from Lua query output '{stdout}'");
        };

        Ok(output.to_string())
    }

    /// Runs input query in picodata admin and expects empty output.
    fn get_lua_empty_output(&self, lua_query: &str) -> Result<()> {
        let stdout = run_query_in_picodata_admin(self.picodata_path, &self.socket_path, lua_query)?;

        let mut lines = stdout.lines();
        let Some(first) = lines.find_map(|line| line.strip_prefix("- error:")) else {
            return Ok(());
        };

        // The message continues until the end of the YAML document.
        let message = std::iter::once(first)
            .chain(lines.take_while(|line| *line != "..."))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" ");

        bail!("Lua query failed: {message}");
    }

    fn get_parsed_lua_output<T>(&self, lua_query: &str) -> anyhow::Result<T>
    where
        T: FromStr,
        T::Err: Into<anyhow::Error>,
    {
        let raw = self
            .get_lua_single_line_output(lua_query)
            .context("failed to execute Lua query")?;

        raw.parse::<T>()
            .map_err(Into::<anyhow::Error>::into)
            .with_context(|| format!("failed to parse Lua output: {raw:?}"))
    }

    /// Fetches instance name from admin socket.
    pub fn instance_name(&self) -> Result<String> {
        self.get_parsed_lua_output(GET_INSTANCE_NAME)
    }

    /// Expels the instance with the given picodata name from the cluster.
    pub fn expel(&self, instance_name: &str, force: bool, timeout: Timeout) -> Result<()> {
        let expelled: bool = self.get_parsed_lua_output(&format!(
            "\\lua\nreturn pico.expel('{instance_name}', {{ force = {force}, timeout = {} }})",
            timeout.as_secs()
        ))?;
        if !expelled {
            bail!("picodata refused to expel instance '{instance_name}'");
        }

        Ok(())
    }

    /// Fetches state of the instance with the given picodata name
    pub fn state_of(&self, instance_name: &str) -> Result<InstanceState> {
        self.get_parsed_lua_output(&format!(
            "\\lua\nreturn box.space._pico_instance:get('{instance_name}').current_state[1]"
        ))
    }

    /// Fetches state of the instance from admin socket.
    pub fn current_state(&self) -> Result<InstanceState> {
        self.get_parsed_lua_output(GET_INSTANCE_CURRENT_STATE)
    }

    /// Fetches all picodata instance rows with the raft leader marked
    pub fn cluster_instances(&self) -> Result<Vec<ClusterInstance>> {
        self.get_lua_single_line_output(GET_CLUSTER_INSTANCES)
            .and_then(|output| parse_lua_json(&output))
    }

    // Fetches map of [replicaset_uuid, bucket_count] obtained from
    // vshard router for the instance tier.
    pub fn vshard_replicaset_map(&self) -> Result<HashMap<String, u32>> {
        self.get_lua_single_line_output(GET_VSHARD_REPLICASET_MAP)
            .and_then(|o| parse_lua_json(&o))
    }

    pub fn rebalancer_wakeup(&self) -> Result<()> {
        self.get_lua_empty_output(REBALANCER_WAKEUP)
    }

    pub fn router_discovery_wakeup(&self) -> Result<()> {
        self.get_lua_empty_output(ROUTER_DISCOVERY_WAKEUP)
    }

    /// Fetches configured number of buckets in the instance tier.
    pub fn tier_bucket_count(&self) -> Result<u32> {
        self.get_parsed_lua_output(GET_TIER_BUCKET_COUNT)
    }

    /// Fetches configured number of replicasets in the instance tier.
    pub fn tier_replicaset_count(&self) -> Result<u32> {
        self.get_parsed_lua_output(GET_TIER_REPLICASET_COUNT)
    }

    /// Fetches current number of buckets located on the instance
    pub fn bucket_count(&self) -> Result<u32> {
        self.get_parsed_lua_output(GET_INSTANCE_BUCKET_COUNT)
    }

    /// Fetches UUID of the instance's replicaset.
    pub fn replicaset_uuid(&self) -> Result<String> {
        self.get_parsed_lua_output(GET_REPLICASET_UUID)
            .context("unable to determine replicaset uuid")
    }

    /// Checks whether current instance is a master in replicaset
    /// according to `_pico_replicaset` table.
    pub fn is_master_of_replicaset(&self, replicaset_uuid: &str) -> Result<bool> {
        let error_context =
            || format!("unable to determine master of replicaset '{replicaset_uuid}'");

        let instance_name = self.instance_name().with_context(error_context)?;

        let current_master_name: String = self.get_parsed_lua_output(&format!(
            "\\lua\npico.sql(\"select current_master_name from _pico_replicaset where uuid = ?\", {{ \"{replicaset_uuid}\" }}).rows[1][1]",
        )).with_context(error_context)?;
        let target_master_name: String = self.get_parsed_lua_output(&format!(
            "\\lua\npico.sql(\"select target_master_name from _pico_replicaset where uuid = ?\", {{ \"{replicaset_uuid}\" }}).rows[1][1]",
        )).with_context(error_context)?;

        if current_master_name != target_master_name {
            warn!("Master change is in progress; using target master name");
        }

        Ok(instance_name == target_master_name)
    }
    /// Fetches UUID of the replicaset by its picodata name.
    pub fn replicaset_uuid_by_name(&self, replicaset_name: &str) -> Result<String> {
        let uuid = self.get_lua_single_line_output(&format!(
            "\\lua\n\
            (function() \
                local rows = pico.sql(\"SELECT uuid FROM _pico_replicaset WHERE name = ?\", {{ '{replicaset_name}' }}).rows; \
                return rows[1] and rows[1][1] or '' \
            end)()"
        ))?;

        if uuid.is_empty() {
            bail!("unable to find replicaset '{replicaset_name}'");
        }

        Ok(uuid)
    }

    /// Fetches the current master instance name of the replicaset by its UUID.
    pub fn current_master_of_replicaset(&self, replicaset_uuid: &str) -> Result<String> {
        let master = self.get_lua_single_line_output(&format!(
            "\\lua\n\
            (function() \
                local rows = pico.sql(\"SELECT current_master_name FROM _pico_replicaset WHERE uuid = ?\", {{ '{replicaset_uuid}' }}).rows; \
                return rows[1] and rows[1][1] or '' \
            end)()"
        ))?;

        if master.is_empty() {
            bail!("unable to find current master for replicaset '{replicaset_uuid}'");
        }

        Ok(master)
    }

    pub fn find_available_non_master_instance(
        &self,
        replicaset_uuid: &str,
    ) -> Result<Option<String>> {
        let name = self.get_lua_single_line_output(&format!(
            "\\lua\n\
            (function() \
                local insts = pico.sql(\"\
                    SELECT i.name, i.current_state, i.target_state \
                    FROM _pico_instance i \
                    JOIN _pico_replicaset r ON i.replicaset_uuid = r.uuid \
                    WHERE r.uuid = ? AND i.name != r.target_master_name\
                \", {{ '{replicaset_uuid}' }}).rows; \
                for _, row in ipairs(insts) do \
                    if row[2][1] == 'Online' and row[3][1] == 'Online' then \
                        return row[1] \
                    end \
                end; \
                return '' \
            end)()"
        ))?;

        Ok((!name.is_empty()).then_some(name))
    }

    pub fn set_target_master(&self, replicaset_uuid: &str, instance_name: &str) -> Result<()> {
        self.get_lua_empty_output(&format!(
            "\\lua\n\
            (function() \
                local res = pico.sql(\"UPDATE _pico_replicaset SET target_master_name = ? WHERE uuid = ?\", {{ '{instance_name}', '{replicaset_uuid}' }}); \
                if res.row_count == 0 then error('replicaset not found') end \
            end)()"

        ))
        .context("failed to set target master")
    }

    pub fn master_of_replicaset_is_changed_on_target(
        &self,
        instance_name: &str,
        replicaset_uuid: &str,
    ) -> Result<bool> {
        self.get_parsed_lua_output(&format!(
            "\\lua\n\
            (function() \
                local rows = pico.sql(\"\
                    SELECT 1 \
                    FROM _pico_replicaset \
                    WHERE uuid = ? AND current_master_name = ?\
                \", {{ '{replicaset_uuid}', '{instance_name}' }}).rows; \
                return #rows > 0 \
            end)()"
        ))
        .with_context(|| {
            format!(
                "unable to check whether instance '{instance_name}' is master of replicaset '{replicaset_uuid}'"
            )
        })
    }
}
