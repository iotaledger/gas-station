// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use arc_swap::ArcSwap;
use prometheus::IntCounter;
use redis::aio::{ConnectionLike, ConnectionManager};
use redis::{Client, Cmd, ErrorKind, Pipeline, RedisFuture, RedisResult, Value};
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::timeout;
use tracing::{error, warn};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

/// Also reconnects on slow or replica replies, since `ConnectionManager` only reconnects once the socket breaks.
#[derive(Clone)]
pub(crate) struct ReconnectingConnection {
    client: Client,
    current: Arc<ArcSwap<ConnectionManager>>,
    reconnecting: Arc<Mutex<()>>,
    reconnects: IntCounter,
    response_timeout: Duration,
}

impl ReconnectingConnection {
    pub(crate) fn new(
        client: Client,
        connection: ConnectionManager,
        reconnects: IntCounter,
    ) -> Self {
        Self {
            client,
            current: Arc::new(ArcSwap::from_pointee(connection)),
            reconnecting: Arc::new(Mutex::new(())),
            reconnects,
            response_timeout: RESPONSE_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_response_timeout(&mut self, response_timeout: Duration) {
        self.response_timeout = response_timeout;
    }

    /// Gives up after the response timeout, so only use it for commands that are safe to drop.
    pub(crate) async fn query_or_give_up(&self, cmd: &Cmd) -> RedisResult<()> {
        self.send(
            move |mut connection| async move { connection.req_packed_command(cmd).await },
            false,
        )
        .await
        .map(|_| ())
    }

    async fn send<T, F, Fut>(&self, request: F, wait_after_timeout: bool) -> RedisResult<T>
    where
        F: FnOnce(ConnectionManager) -> Fut,
        Fut: Future<Output = RedisResult<T>>,
    {
        let used = self.current.load_full();
        let request = request((*used).clone());
        tokio::pin!(request);
        let result = match timeout(self.response_timeout, &mut request).await {
            Ok(result) => result,
            Err(_) => {
                self.reconnect(&used, "Redis did not respond in time".to_string());
                if !wait_after_timeout {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Redis did not respond in time",
                    )
                    .into());
                }
                // The command may already have run, and callers retry errors.
                request.await
            }
        };
        if let Err(err) = &result {
            if matches!(
                err.kind(),
                ErrorKind::ReadOnly | ErrorKind::BusyLoadingError | ErrorKind::MasterDown
            ) {
                self.reconnect(&used, err.to_string());
            }
        }
        result
    }

    fn reconnect(&self, failed: &Arc<ConnectionManager>, reason: String) {
        // Throttled so a burst of failures or a loading primary does not open a connection per request.
        let Ok(guard) = self.reconnecting.clone().try_lock_owned() else {
            return;
        };
        if !Arc::ptr_eq(&*self.current.load(), failed) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            warn!("Reconnecting to Redis: {reason}");
            match timeout(CONNECT_TIMEOUT, ConnectionManager::new(this.client.clone())).await {
                Ok(Ok(connection)) => {
                    this.current.store(Arc::new(connection));
                    this.reconnects.inc();
                }
                Ok(Err(err)) => error!("Failed to reconnect to Redis: {err}"),
                Err(_) => error!("Failed to reconnect to Redis: timed out"),
            }
            tokio::time::sleep(MIN_RECONNECT_INTERVAL).await;
            drop(guard);
        });
    }
}

impl ConnectionLike for ReconnectingConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(self.send(
            move |mut connection| async move { connection.req_packed_command(cmd).await },
            true,
        ))
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(self.send(
            move |mut connection| async move {
                connection.req_packed_commands(cmd, offset, count).await
            },
            true,
        ))
    }

    fn get_db(&self) -> i64 {
        self.current.load().get_db()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const REDIS_URL: &str = "redis://127.0.0.1:6379";

    async fn connect() -> (ReconnectingConnection, IntCounter) {
        let client = Client::open(REDIS_URL).unwrap();
        let connection = ConnectionManager::new(client.clone()).await.unwrap();
        let reconnects = IntCounter::new("test_reconnects", "test").unwrap();
        (
            ReconnectingConnection::new(client, connection, reconnects.clone()),
            reconnects,
        )
    }

    async fn client_id(connection: &mut ReconnectingConnection) -> i64 {
        redis::cmd("CLIENT")
            .arg("ID")
            .query_async(connection)
            .await
            .unwrap()
    }

    async fn error_reply(connection: &mut ReconnectingConnection, reply: &str) -> ErrorKind {
        redis::cmd("EVAL")
            .arg(format!("return redis.error_reply(\"{reply}\")"))
            .arg(0)
            .query_async::<_, ()>(connection)
            .await
            .unwrap_err()
            .kind()
    }

    pub(crate) async fn pause_writes(millis: u64) {
        let mut admin = ConnectionManager::new(Client::open(REDIS_URL).unwrap())
            .await
            .unwrap();
        redis::cmd("CLIENT")
            .arg("PAUSE")
            .arg(millis)
            .arg("WRITE")
            .query_async::<_, ()>(&mut admin)
            .await
            .unwrap();
    }

    /// Sending on the returned channel silences existing connections without closing them.
    pub(crate) async fn start_freezable_proxy() -> (String, tokio::sync::watch::Sender<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("redis://{}", listener.local_addr().unwrap());
        let (freeze, frozen) = tokio::sync::watch::channel(());
        tokio::spawn(async move {
            loop {
                let (mut inbound, _) = listener.accept().await.unwrap();
                let mut frozen = frozen.clone();
                frozen.borrow_and_update();
                tokio::spawn(async move {
                    let mut outbound = tokio::net::TcpStream::connect("127.0.0.1:6379")
                        .await
                        .unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = frozen.changed() => std::future::pending::<()>().await,
                    }
                });
            }
        });
        (url, freeze)
    }

    pub(crate) async fn wait_for_reconnect(reconnects: &IntCounter) {
        for _ in 0..100 {
            if reconnects.get() > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no reconnect happened");
    }

    #[tokio::test]
    async fn reconnects_after_replica_replies() {
        for (reply, expected) in [
            (
                "READONLY You can't write against a read only replica.",
                ErrorKind::ReadOnly,
            ),
            (
                "LOADING Redis is loading the dataset in memory",
                ErrorKind::BusyLoadingError,
            ),
            ("MASTERDOWN Link with MASTER is down", ErrorKind::MasterDown),
        ] {
            let (mut connection, reconnects) = connect().await;
            let before = client_id(&mut connection).await;

            assert_eq!(error_reply(&mut connection, reply).await, expected);

            wait_for_reconnect(&reconnects).await;
            assert_ne!(client_id(&mut connection).await, before, "{reply}");
        }
    }

    #[tokio::test]
    async fn slow_response_reconnects_but_still_returns_the_reply() {
        let (mut connection, reconnects) = connect().await;
        connection.set_response_timeout(Duration::from_millis(100));
        let before = client_id(&mut connection).await;
        let key = "test:slow_response_reconnects";
        pause_writes(500).await;

        let result = redis::cmd("INCR")
            .arg(key)
            .query_async::<_, i64>(&mut connection)
            .await;

        assert_eq!(result.unwrap(), 1);
        wait_for_reconnect(&reconnects).await;
        assert_ne!(client_id(&mut connection).await, before);
        let value: i64 = redis::cmd("GETDEL")
            .arg(key)
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(value, 1);
    }

    #[tokio::test]
    async fn reconnects_at_most_once_per_interval() {
        let (mut connection, reconnects) = connect().await;
        let reply = "READONLY You can't write against a read only replica.";

        error_reply(&mut connection, reply).await;
        wait_for_reconnect(&reconnects).await;
        error_reply(&mut connection, reply).await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(reconnects.get(), 1);
    }

    #[tokio::test]
    async fn keeps_connection_after_other_errors() {
        let (mut connection, reconnects) = connect().await;
        let before = client_id(&mut connection).await;

        let kind = error_reply(&mut connection, "ERR business rejection").await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(kind, ErrorKind::ResponseError);
        assert_eq!(client_id(&mut connection).await, before);
        assert_eq!(reconnects.get(), 0);
    }
}
