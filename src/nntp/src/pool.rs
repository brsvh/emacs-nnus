// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Per-server bounded NNTP connection pool with idle eviction and
//! transparent single-retry reconnection on stale disconnects.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use nnus_core::CredentialSource;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{NntpConn, NntpConnectConfig, NntpError, ReadOnly};

/// Boxed `Send` future returned by [`ServerPool::with_retry`]
/// operation closures.
pub type PoolFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, NntpError>> + Send + 'a>>;

#[derive(Debug)]
struct IdleConn {
    conn: NntpConn<ReadOnly>,
    last_used: Instant,
}

#[derive(Debug)]
struct PoolInner {
    config: NntpConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    semaphore: Arc<Semaphore>,
    idle: StdMutex<Vec<IdleConn>>,
    idle_timeout: Duration,
    max_conns: usize,
}

/// Bounded read-only NNTP connection pool for one upstream server.
#[derive(Clone)]
pub struct ServerPool {
    inner: Arc<PoolInner>,
}

impl fmt::Debug for ServerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerPool")
            .field("server_name", &self.inner.config.server_name)
            .field("endpoint", &self.inner.config.endpoint())
            .field("max_conns", &self.inner.max_conns)
            .field("idle_timeout", &self.inner.idle_timeout)
            .finish()
    }
}

impl ServerPool {
    /// Create a pool enforcing at most `max_conns` concurrent live
    /// connections and retiring idle sockets after `idle_timeout`.
    #[must_use]
    pub fn new(
        config: NntpConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
        max_conns: usize,
        idle_timeout: Duration,
    ) -> Self {
        let cap = max_conns.max(1);
        Self {
            inner: Arc::new(PoolInner {
                config,
                auth,
                semaphore: Arc::new(Semaphore::new(cap)),
                idle: StdMutex::new(Vec::new()),
                idle_timeout,
                max_conns: cap,
            }),
        }
    }

    /// Return the underlying connection configuration.
    #[must_use]
    pub fn config(&self) -> &NntpConnectConfig {
        &self.inner.config
    }

    /// Return the configured maximum concurrency limit.
    #[must_use]
    pub fn max_conns(&self) -> usize {
        self.inner.max_conns
    }

    /// Return the current number of cached idle connections.
    #[must_use]
    pub fn idle_count(&self) -> usize {
        let guard = match self.inner.idle.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.len()
    }

    /// Return the current number of checked-out active connections.
    #[must_use]
    pub fn in_use_count(&self) -> usize {
        self.inner
            .max_conns
            .saturating_sub(self.inner.semaphore.available_permits())
    }

    /// Acquire a pooled read-only connection, reusing a non-expired
    /// idle socket when available or opening a new connection.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future before completion releases
    /// the semaphore permit and closes any partially opened socket
    /// without polluting the idle pool.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if acquiring a permit or establishing a
    /// new connection fails.
    pub async fn acquire(&self) -> Result<PooledConn, NntpError> {
        self.acquire_inner(false).await
    }

    /// Force a brand-new connection (skipping idle reuse).
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the semaphore permit
    /// and drops the half-connected socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if acquiring a permit or establishing a
    /// new connection fails.
    pub async fn acquire_fresh(
        &self,
    ) -> Result<PooledConn, NntpError> {
        self.acquire_inner(true).await
    }

    /// Return true when `err` indicates a dropped idle socket that is
    /// safe to recover via one fresh reconnect.
    #[must_use]
    pub fn is_retryable_error(err: &NntpError) -> bool {
        is_retryable_disconnect(err)
    }

    async fn acquire_inner(
        &self,
        force_fresh: bool,
    ) -> Result<PooledConn, NntpError> {
        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| NntpError::ConnectionPoisoned)?;

        if !force_fresh && let Some(conn) = self.pop_valid_idle() {
            return Ok(PooledConn {
                conn: Some(conn),
                reused: true,
                _permit: permit,
                inner: Arc::clone(&self.inner),
            });
        }

        let conn = NntpConn::connect_readonly_configured(
            self.inner.config.clone(),
            self.inner.auth.clone(),
        )
        .await?;
        Ok(PooledConn {
            conn: Some(conn),
            reused: false,
            _permit: permit,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Run an idempotent read-only operation against a pooled
    /// connection, transparently reconnecting and retrying at most
    /// once if the remote server dropped an idle connection.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: if dropped mid-command, [`PooledConn`]'s `Drop`
    /// guard detects the in-flight dirty flag on [`NntpConn`] and
    /// discards the socket instead of returning it to the idle pool.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if the operation fails with a non-
    /// retryable error or still fails after one reconnect attempt.
    pub async fn with_retry<F, T>(
        &self,
        mut op: F,
    ) -> Result<T, NntpError>
    where
        F: for<'a> FnMut(
                &'a mut NntpConn<ReadOnly>,
            ) -> PoolFuture<'a, T>
            + Send,
    {
        let mut pooled = self.acquire().await?;
        let first = match pooled.conn_mut() {
            Some(c) => op(c).await,
            None => Err(NntpError::ConnectionPoisoned),
        };
        match first {
            Ok(val) => Ok(val),
            Err(err) if is_retryable_disconnect(&err) => {
                pooled.discard();
                drop(pooled);
                let mut fresh = self.acquire_fresh().await?;
                match fresh.conn_mut() {
                    Some(c) => op(c).await,
                    None => Err(NntpError::ConnectionPoisoned),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Evict all idle connections immediately.
    pub fn evict_all_idle(&self) {
        let dropped: Vec<IdleConn> = {
            let mut guard = match self.inner.idle.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *guard)
        };
        drop(dropped);
    }

    fn pop_valid_idle(&self) -> Option<NntpConn<ReadOnly>> {
        let now = Instant::now();
        let mut stale = Vec::new();
        let chosen = {
            let mut guard = match self.inner.idle.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let mut result = None;
            while let Some(item) = guard.pop() {
                if item.conn.is_poisoned()
                    || now.duration_since(item.last_used)
                        >= self.inner.idle_timeout
                {
                    stale.push(item);
                } else {
                    result = Some(item.conn);
                    break;
                }
            }
            result
        };
        drop(stale);
        chosen
    }
}

/// Guard holding a checked-out read-only NNTP connection.
///
/// Unpoisoned connections are returned to the idle pool on drop.
#[derive(Debug)]
pub struct PooledConn {
    conn: Option<NntpConn<ReadOnly>>,
    reused: bool,
    _permit: OwnedSemaphorePermit,
    inner: Arc<PoolInner>,
}

impl PooledConn {
    /// Borrow the underlying connection immutably.
    #[must_use]
    pub fn conn(&self) -> Option<&NntpConn<ReadOnly>> {
        self.conn.as_ref()
    }

    /// Borrow the underlying connection mutably.
    pub fn conn_mut(&mut self) -> Option<&mut NntpConn<ReadOnly>> {
        self.conn.as_mut()
    }

    /// Return whether this connection came from the idle pool.
    #[must_use]
    pub const fn was_reused(&self) -> bool {
        self.reused
    }

    /// Drop the underlying socket without returning it to the pool.
    pub fn discard(&mut self) {
        let _ = self.conn.take();
    }
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        if conn.is_poisoned() {
            return;
        }
        let mut guard = match self.inner.idle.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.len() < self.inner.max_conns {
            guard.push(IdleConn {
                conn,
                last_used: Instant::now(),
            });
        }
    }
}

fn is_retryable_disconnect(err: &NntpError) -> bool {
    match err {
        NntpError::UnexpectedEof => true,
        NntpError::Io(io_err) => matches!(
            io_err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
        ),
        _ => false,
    }
}
