//! Read-only smoke test: exercises `cli_manager::detect()` against whatever
//! is really installed on this machine. Unlike `smoke_test`, this never
//! writes to any config file.
use agent_hub_core::cli_manager;

fn main() {
    for tool in cli_manager::registry() {
        match tool.detect() {
            Some(info) => println!(
                "{}: v{} at {} (externally_managed={})",
                tool.display_name(),
                info.version,
                info.executable_path.display(),
                info.externally_managed
            ),
            None => println!("{}: not found", tool.display_name()),
        }
    }
    println!(
        "Antigravity Desktop: {:?}",
        agent_hub_core::desktop_apps::detect_antigravity_desktop()
    );
}
