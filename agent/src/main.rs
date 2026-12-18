#![windows_subsystem = "windows"]

mod camera;
mod gui;
mod service;
mod settings;
mod tuning;
mod vision;
mod worker;

fn main() {
    let command = std::env::args_os().nth(1);
    let result = match command.as_deref().and_then(std::ffi::OsStr::to_str) {
        // 服务没有交互桌面，错误通过服务状态报告。
        Some("--service") => {
            if service::dispatch().is_err() {
                std::process::exit(1);
            }
            return;
        }
        Some("--uninstall") => settings::uninstall(),
        _ => gui::run(),
    };
    if let Err(error) = result {
        gui::show_error(&format!("{error:#}"));
    }
}
