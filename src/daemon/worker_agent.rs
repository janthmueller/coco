//! Private worker-side process entry. Not reachable through workspace RPC or MCP.

pub(super) mod contract;
#[cfg(target_os = "linux")]
mod ledger;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod resources;
#[cfg(target_os = "linux")]
mod shared;
#[cfg(target_os = "linux")]
mod state;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(all(test, target_os = "linux"))]
mod tests;
pub(super) mod witness;

pub(super) const NATIVE_VERSION: &str = "0.171.0";
pub(super) const SSH_REQUEST: &str = "exec cocod --worker-mode request";
pub(super) const SSH_BRIDGE: &str = "exec cocod --worker-mode bridge";

#[doc(hidden)]
pub async fn run_from_env(mode: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    return linux::run(mode).await;
    #[cfg(not(target_os = "linux"))]
    {
        let _ = mode;
        anyhow::bail!("worker mode requires Linux")
    }
}
