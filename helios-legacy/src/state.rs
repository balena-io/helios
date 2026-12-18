use serde::Deserialize;
use serde_json::json;
use std::future::Future;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, field, info, instrument, trace, warn};

use crate::util::http::Uri;
use crate::util::interrupt::Interrupt;
use crate::util::types::ApiKey;

use super::client;
use super::error::UpstreamError;

#[derive(Debug, Error)]
pub enum StateUpdateError {
    #[error(transparent)]
    Upstream(#[from] UpstreamError),

    #[error("operation was interrupted")]
    Interrupted,
}

/// Run the future until it completes or the interrupt is triggered
async fn interruptible<F>(fut: F, interrupt: &Interrupt) -> Result<(), StateUpdateError>
where
    F: Future<Output = Result<(), UpstreamError>>,
{
    tokio::select! {
        biased;
        _ = interrupt.wait() => Err(StateUpdateError::Interrupted),
        res = fut => res.map_err(StateUpdateError::from),
    }
}

#[derive(Debug, Deserialize)]
struct StateStatusResponse {
    #[serde(rename = "appState")]
    app_state: String,
}

/// Poll the status endpoint until appState is 'applied'
async fn poll_state_status(
    client: &reqwest::Client,
    legacy_api_endpoint: Uri,
    legacy_api_key: &ApiKey,
) -> Result<(), UpstreamError> {
    let status_url = Uri::from_parts(legacy_api_endpoint, "/v2/state/status", None)?.to_string();

    loop {
        trace!("waiting for legacy Supervisor state to settle");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let response = client
            .get(&status_url)
            .header("Authorization", format!("Bearer {legacy_api_key}"))
            .send()
            .await?;
        if response.status().is_success() {
            let status: StateStatusResponse = response.json().await?;
            if status.app_state == "applied" {
                return Ok(());
            }
        }
    }
}

pub async fn wait_for_state_settle(
    legacy_api_endpoint: Uri,
    legacy_api_key: ApiKey,
    interrupt: Interrupt,
) -> Result<(), StateUpdateError> {
    let client = client::build();
    interruptible(
        poll_state_status(&client, legacy_api_endpoint, &legacy_api_key),
        &interrupt,
    )
    .await
}

/// Post the update request, retrying on error responses, then wait for
/// the state to settle
async fn post_update(
    client: &reqwest::Client,
    legacy_api_endpoint: Uri,
    legacy_api_key: &ApiKey,
    force: bool,
    cancel: bool,
) -> Result<(), UpstreamError> {
    let update_url = Uri::from_parts(legacy_api_endpoint.clone(), "/v1/update", None)?.to_string();

    let payload = json!({
        "force": force,
        "cancel": cancel
    });

    info!("calling legacy Supervisor");
    let response = loop {
        let res = client
            .post(&update_url)
            .header("Authorization", format!("Bearer {legacy_api_key}"))
            .json(&payload)
            .send()
            .await?;
        if res.status().is_success() {
            break res;
        }
        warn!(
            response = field::display(res.status()),
            "received error response, retrying in 5s"
        );

        // Back-off for a bit in case the supervisor is restarting
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    debug!(response = field::display(response.status()), "success");

    poll_state_status(client, legacy_api_endpoint, legacy_api_key).await
}

/// Trigger an update on the legacy supervisor
#[instrument(skip_all, err)]
pub async fn trigger_update(
    legacy_api_endpoint: Uri,
    legacy_api_key: ApiKey,
    force: bool,
    cancel: bool,
    interrupt: Interrupt,
) -> Result<(), StateUpdateError> {
    let client = client::build();
    interruptible(
        post_update(&client, legacy_api_endpoint, &legacy_api_key, force, cancel),
        &interrupt,
    )
    .await
}

#[cfg(test)]
mod tests {
    use mockito::Server;
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;

    /// Start a peer that accepts connections and never responds
    async fn silent_peer() -> Uri {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut conns = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                conns.push(conn);
            }
        });
        format!("http://{addr}").parse().unwrap()
    }

    /// Assert that the future returns `Interrupted` once the interrupt
    /// is triggered after `delay`
    async fn assert_interrupted<F>(fut: F, interrupt: Interrupt, delay: Duration)
    where
        F: Future<Output = Result<(), StateUpdateError>>,
    {
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            interrupt.trigger();
        });
        let res = timeout(delay + Duration::from_secs(1), fut)
            .await
            .expect("operation should return after the interrupt");
        assert!(matches!(res, Err(StateUpdateError::Interrupted)));
    }

    fn trigger_update_at(
        endpoint: Uri,
        interrupt: Interrupt,
    ) -> impl Future<Output = Result<(), StateUpdateError>> {
        trigger_update(endpoint, "key".to_string().into(), false, false, interrupt)
    }

    #[tokio::test]
    async fn test_trigger_update_retry_is_interruptible() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("POST", "/v1/update")
            .with_status(503)
            .expect_at_least(1)
            .create_async()
            .await;

        let interrupt = Interrupt::new();
        let fut = trigger_update_at(server.url().parse().unwrap(), interrupt.clone());
        assert_interrupted(fut, interrupt, Duration::from_millis(200)).await;
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_trigger_update_request_is_interruptible() {
        let interrupt = Interrupt::new();
        let fut = trigger_update_at(silent_peer().await, interrupt.clone());
        assert_interrupted(fut, interrupt, Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn test_wait_for_state_settle_request_is_interruptible() {
        let interrupt = Interrupt::new();
        let fut = wait_for_state_settle(
            silent_peer().await,
            "key".to_string().into(),
            interrupt.clone(),
        );
        // The first request starts after the 1s poll delay
        assert_interrupted(fut, interrupt, Duration::from_millis(1500)).await;
    }
}
