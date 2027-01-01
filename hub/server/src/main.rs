//! The Druckwerk server: `druckwerk bridge` runs the printer cloud bridge on port 8098,
//! `druckwerk hub` the queue, the slicing and the web pages on port 8099.
mod bridge;
mod client;
mod externals;
mod http;
mod hub;
mod py;
mod sync;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("bridge") => bridge::main(),
        Some("hub") => hub::main(),
        #[cfg(debug_assertions)]
        Some("testlink") => hub::testlink::main(),
        _ => {
            eprintln!("usage: druckwerk bridge|hub");
            std::process::exit(2);
        }
    }
}
