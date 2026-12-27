//! The same program without a console window. This is the one that starts at sign-in.
#![windows_subsystem = "windows"]
fn main() {
    steadysync::start(true)
}
