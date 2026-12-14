pub use workers_core::paths::{
    home_path, opencode_config_path, registered_mcp_command, registered_server, LocalPaths,
    BRIDGE_BIN,
};

pub(super) fn check_migrated(paths: &LocalPaths) -> Result<(), String> {
    if let Some(old) = paths.unmigrated() {
        return Err(format!(
            "This PC still has the bridge's settings from before version 4.0.0 in {}. Run the setup on the Bridge page first: it moves them to {}. Nothing was saved or started.",
            old.display(),
            paths.settings_dir.display()
        ));
    }
    Ok(())
}
