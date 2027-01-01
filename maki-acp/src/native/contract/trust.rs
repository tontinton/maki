//! The trust of a folder, granted over the wire. What a yes covers is tested at the host.

use maki_protocol::{ApiError, SessionApi, SessionId, TrustGrant};
use maki_server::HostSettings;
use maki_server::testing::scripted_host;
use tempfile::TempDir;

use super::{OPEN_FAILED, new_session, remote_host};
use crate::testing::{NO_LATENCY, Pipes};

const NO_SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";

#[tokio::test]
async fn a_typed_trust_crosses_the_wire() {
    let cwd = TempDir::new().unwrap();
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let remote = remote_host(&Pipes::new(host, NO_LATENCY)).await;
    let opened = remote.open(new_session(cwd.path())).await;
    let session = opened.expect(OPEN_FAILED).id;
    assert_eq!(remote.trust(session).await, Ok(TrustGrant::AlreadyTrusted));

    let session = SessionId(NO_SESSION.into());
    let refused = remote.trust(session.clone()).await;
    assert_eq!(refused, Err(ApiError::NotFound { session }));
}
