//! The host of `maki acp --attach`. An editor keeps its agent for days, and its
//! [`RemoteHost`] is gone with the one connection it has, which only ends as the host does.
//! So the next open dials anew.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, HostInfo, ListFilter, OpenSession, SessionApi,
    SessionId, SessionInfo, SessionSummary, SessionTotals, SubscribeRequest, Subscription,
    SubscriptionId,
};
use maki_server::HostSettings;
use tokio::sync::Mutex as AsyncMutex;

use crate::connection::lock;
use crate::remote_host::{Dialer, RemoteHost};

pub(crate) struct FreshHost {
    dialer: Arc<dyn Dialer>,
    host: Mutex<Arc<RemoteHost>>,
    dialing: AsyncMutex<()>,
}

impl FreshHost {
    pub(crate) async fn connect(dialer: Arc<dyn Dialer>) -> Result<Self, ApiError> {
        let host = dial(&dialer).await?;
        Ok(Self {
            dialer,
            host: Mutex::new(Arc::new(host)),
            dialing: AsyncMutex::default(),
        })
    }

    fn host(&self) -> Arc<RemoteHost> {
        Arc::clone(&lock(&self.host))
    }

    /// The host in reach, for a call that needs nothing of the last connection.
    async fn fresh(&self) -> Result<Arc<RemoteHost>, ApiError> {
        let _one_at_a_time = self.dialing.lock().await;
        if self.host().is_gone() {
            let fresh = Arc::new(dial(&self.dialer).await?);
            *lock(&self.host) = fresh;
        }
        Ok(self.host())
    }
}

async fn dial(dialer: &Arc<dyn Dialer>) -> Result<RemoteHost, ApiError> {
    let feed_capacity = HostSettings::default().feed_capacity;
    RemoteHost::connect(Arc::clone(dialer), feed_capacity).await
}

#[async_trait]
impl SessionApi for FreshHost {
    async fn open(&self, req: OpenSession) -> Result<SessionInfo, ApiError> {
        self.fresh().await?.open(req).await
    }

    async fn list(&self, filter: ListFilter) -> Result<Vec<SessionSummary>, ApiError> {
        self.fresh().await?.list(filter).await
    }

    async fn send(
        &self,
        sub: &SubscriptionId,
        key: CommandKey,
        cmd: Command,
    ) -> Result<CommandAck, ApiError> {
        self.host().send(sub, key, cmd).await
    }

    async fn subscribe(&self, req: SubscribeRequest) -> Result<Subscription, ApiError> {
        self.host().subscribe(req).await
    }

    async fn detach(&self, sub: &SubscriptionId) -> Result<(), ApiError> {
        self.host().detach(sub).await
    }

    async fn close(&self, id: SessionId) -> Result<SessionTotals, ApiError> {
        self.host().close(id).await
    }

    async fn delete(&self, id: SessionId) -> Result<(), ApiError> {
        self.host().delete(id).await
    }

    fn info(&self) -> HostInfo {
        self.host().info()
    }
}
