#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(p0und_agent::main_entry(std::env::args().collect()));
}
