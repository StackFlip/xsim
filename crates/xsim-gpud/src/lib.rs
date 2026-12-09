//! Host-native GPU, `IOSurface`, and SFB daemon (`xsim-gpud`, ADR-0001, ADR-0003).
//!
//! `LGPL-3.0-or-later OR GPL-2.0-or-later` `metal2vulkan` dependencies and narrow `unsafe`
//! OS/Vulkan interop live strictly inside this crate.

#[expect(unsafe_code, reason = "Vulkan and metal2vulkan FFI interop")]
mod backend;
#[forbid(unsafe_code)]
mod command_buffer;
#[forbid(unsafe_code)]
mod config;
#[expect(
    unsafe_code,
    reason = "mmap frames.shm ring, dup dma-buf fd, and read Shared Vulkan staging buffer"
)]
mod display;
#[expect(unsafe_code, reason = "POSIX SCM_RIGHTS and mmap syscalls")]
mod protocol;
#[expect(
    unsafe_code,
    reason = "POSIX signal handlers and unquiesced _exit syscalls"
)]
mod server;
#[forbid(unsafe_code)]
mod wire;

pub use config::{
    BackendPreference, DAEMON_USAGE, DEFAULT_MAX_IN_FLIGHT_SUBMITS, DaemonArgs, DeviceSummary,
    GpudConfig, GpudConfigError, MAX_IN_FLIGHT_SUBMITS, VulkanBackend, parse_daemon_args,
};
pub use server::run_daemon;
