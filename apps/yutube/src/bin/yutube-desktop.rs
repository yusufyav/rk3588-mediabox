//! YuTube masaüstü demosu: `yutube-desktop [dosya.webm]`. Medya hattı CLI çekirdeğinden (src/main.rs).
#![recursion_limit = "256"]
#[allow(dead_code)]
#[path = "../main.rs"]
mod core;

fn main() -> gtk::glib::ExitCode {
    core::desktop::run()
}
