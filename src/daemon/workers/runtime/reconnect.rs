//! Only the daemon that registered a listener may reconnect it. This path
//! owns no start, turn, or admission writes; it refreshes one native route.

use tokio::sync::watch;

use super::*;
use crate::daemon::workers::bridge::wait_for_close;

const RECONNECT_DELAY: Duration = Duration::from_millis(250);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

impl State {
    pub(super) fn watch_loss(self: &Arc<Self>, workspace: &str, slot: &Slot, running: &Running) {
        let Some(stream) = &running.stream else {
            return;
        };
        let mut observed = stream.observation();
        // Only a confirmed stream takes over the passive link observation.
        // Until then its previous, closed channel still records the loss.
        slot.publish_link(Some(ObservedLink {
            route: Route {
                placement: running.placement.clone(),
                attempt: Some(running.attempt),
            },
            attestation: observed.clone(),
        }));
        let expected = running.attempt;
        let owner = Arc::downgrade(self);
        let slot = Arc::downgrade(slot);
        let workspace = workspace.to_owned();
        tokio::spawn(async move {
            wait_for_close(&mut observed).await;
            // Debounce a lost socket. A successful new stream gets its own
            // watcher; a failed probe never schedules another background try.
            sleep(RECONNECT_DELAY).await;
            if let (Some(owner), Some(slot)) = (owner.upgrade(), slot.upgrade()) {
                owner.on_loss(&workspace, &slot, expected, &observed).await;
            }
        });
    }

    async fn on_loss(
        self: &Arc<Self>,
        workspace: &str,
        slot: &Slot,
        attempt: Attempt,
        observed: &watch::Receiver<bool>,
    ) {
        let mut active = slot.running.lock().await;
        let Some(running) = active.as_mut().filter(|running| {
            running.attempt == attempt
                && running.stream.as_ref().is_some_and(|stream| {
                    stream.observation().same_channel(observed) && !stream.live()
                })
        }) else {
            // Stop, or a more recent explicit probe, already owns this loss.
            return;
        };
        if self.reconnect(workspace, slot, running).await.is_err() {
            tracing::debug!(
                workspace_id = workspace,
                "worker execution reconnect unconfirmed"
            );
        }
    }

    /// Call with the exact workspace slot held, also required by both stop
    /// paths. A successful probe wins over a concurrent checked stop; a stop
    /// that removed this owner first leaves nothing that can reconnect.
    pub(super) async fn reconnect(
        self: &Arc<Self>,
        workspace: &str,
        slot: &Slot,
        running: &mut Running,
    ) -> Result<()> {
        ensure!(
            self.enabled
                && self.client.server_version() == Some(NATIVE_VERSION)
                && running.attempt.stage == Stage::Registered
                && !running.ready()
                && self
                    .store
                    .remote_route(workspace)?
                    .is_some_and(|route| running.matches(&route)),
            "recorded remote executor is no longer attached; confirm its stop before continuing"
        );
        self.verify_checkout(
            slot,
            workspace,
            &running.environment.cwd,
            &running.placement,
        )
        .await?;
        // Clear the old watch even on failure. Only a later explicit use can
        // try again after an unconfirmed automatic recovery.
        running.stream = None;
        let stream = running.bridge.grant()?;
        confirm_recovery(&self.client, &running.environment, &stream).await?;
        running.stream = Some(stream);
        self.watch_loss(workspace, slot, running);
        tracing::debug!(
            workspace_id = workspace,
            "worker execution transport restored"
        );
        Ok(())
    }
}

pub(super) async fn confirm_registration(
    client: &CodexClient,
    environment: &WorkerExecutionEnvironment,
    stream: &Stream,
) -> Result<()> {
    let params = json!({"environmentId": environment.environment_id});
    confirm_stream(stream, async {
        client
            .request("environment/info", params.clone())
            .await
            .is_ok()
            && client
                .request("environment/status", params)
                .await
                .is_ok_and(|result| result["status"] == "ready")
    })
    .await
}

async fn confirm_recovery(
    client: &CodexClient,
    environment: &WorkerExecutionEnvironment,
    stream: &Stream,
) -> Result<()> {
    let params = json!({"environmentId": environment.environment_id});
    confirm_stream(stream, async {
        // Codex resumes its existing exec RPC session on its own. Do not
        // call environment/info here: it can wait for recovery inside the
        // App Server after our request times out, obstructing environment/add
        // for a later, properly stopped and replaced generation.
        if stream
            .observation()
            .wait_for(|attested| *attested)
            .await
            .is_err()
        {
            return false;
        }
        loop {
            let Ok(reply) = client.request("environment/status", params.clone()).await else {
                return false;
            };
            match reply["status"].as_str() {
                Some("ready") => return true,
                Some("disconnected" | "pending") => sleep(Duration::from_millis(100)).await,
                _ => return false,
            }
        }
    })
    .await
}

async fn confirm_stream(stream: &Stream, probe: impl Future<Output = bool>) -> Result<()> {
    let mut observed = stream.observation();
    let ready = tokio::select! {
        biased;
        _ = wait_for_close(&mut observed) => false,
        result = timeout(PROBE_TIMEOUT, probe) => result.unwrap_or(false),
    };
    // Suppress native error bodies (they can contain connection details).
    // Neither a worker greeting nor cached native readiness alone suffices.
    ensure!(
        ready && stream.live(),
        "could not confirm the remote Codex environment"
    );
    Ok(())
}
