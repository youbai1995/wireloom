// Always hide the console window, debug builds included — a debug/release
// split here just meant every debug test run looked like a regression
// ("double window") when it never was. Use `eprintln!`/logs via a debugger
// or `cargo run` from an existing terminal if console output is needed.
#![windows_subsystem = "windows"]

fn main() {
    agent_hub_gui_lib::run();
}
