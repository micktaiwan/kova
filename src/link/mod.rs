//! `kova link`: two Macs talking to each other's Kova, over a cable or Wi-Fi
//! (`docs/link.md`).
//!
//! One side listens (`server`, inside Kova.app or `kova link serve`), the other
//! dials (`client`). They find each other with Bonjour (`discovery`), and every
//! byte travels in a Noise session between two keys exchanged once, by an
//! invite the user carries from one Mac to the other (`store`, `wire`).
//!
//! A linked Mac can run commands here. That is what the socket already allows a
//! local process (`send-keys`, `new-tab`), so nothing is listened for until the
//! user has made an invite.

mod cli;
mod client;
mod discovery;
mod server;
mod store;
mod wire;

pub use cli::run as run_cli;
pub use server::{reload_app, start_app};
