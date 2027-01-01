//! The Druckwerk server: `druckwerk bridge` runs the printer cloud bridge on port 8098.
mod bridge;
mod client;
mod externals;
mod http;
mod py;
mod sync;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("bridge") => bridge::main(),
        _ => {
            eprintln!("usage: druckwerk bridge");
            std::process::exit(2);
        }
    }
}
