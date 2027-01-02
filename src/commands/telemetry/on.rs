use anyhow::Result;

use crate::cli::TelemetryOnArgs;
use crate::commands::ai::update_claude_hook;
use crate::telemetry::lifecycle;

pub fn on(args: TelemetryOnArgs) -> Result<()> {
    let config_path = args.config.path()?;
    let mut cfg = lifecycle::load_to_opt_in(&args.config)?;

    lifecycle::enroll(&mut cfg, &config_path)?;

    // Claude is always provisioned, so restore its Stop hook on the
    // off → on round trip, unless `telemetry hook uninstall` opted out.
    if let Err(in_store) = update_claude_hook(&cfg) {
        eprintln!("{in_store}");
    }
    Ok(())
}
