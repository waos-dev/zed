//! WaOS4 sandboxed port: runs without requiring a host `wasdk::machines` connection.
//!
//! Projects are opened directly via `wasdk:file-picker` (persistently mounted under `/mounts/...`),
//! and local shell / subprocess execution will plug into WaOS4's sandboxed process spawner.

use std::io;

pub async fn connect() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "external machine capability is not enabled in sandboxed WaOS4 mode",
    ))
}

pub fn login_shell() -> Option<String> {
    None
}
