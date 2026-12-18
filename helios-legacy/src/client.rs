use std::time::Duration;

/// Maximum time to establish a connection to the legacy Supervisor
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum time for a full request to the legacy Supervisor, including
/// reading the response body
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Build an HTTP client for requests to the legacy Supervisor API.
///
/// Every request made with this client has a finite deadline, so a peer that
/// accepts connections but never responds cannot block the caller indefinitely.
pub(crate) fn build() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("client should initialize")
}
