#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Headless worker / elevated task helper modes must not start Tauri or open a window.
    // Task Scheduler invokes this executable blindly, so these flags are handled first.
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = boxfuture_lib::mail::task::cli(&args) {
        std::process::exit(code);
    }
    boxfuture_lib::run()
}
