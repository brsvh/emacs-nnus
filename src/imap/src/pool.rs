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

//! Per-server bounded read-only IMAP connection pool with idle
//! eviction, cancel-safe dirty discard, and 1-shot stale-disconnect
//! retry.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use nnus_core::CredentialSource;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    ImapConn, ImapConnectConfig, ImapError, ReadOnly, ReadWrite,
};

/// Boxed `Send` future returned by [`ImapPool::with_retry`]
/// operation closures.
pub type ImapPoolFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ImapError>> + Send + 'a>>;

/// Boxed `Send` future returned by [`ImapRwPool::with_retry`]
/// operation closures.
pub type ImapRwPoolFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ImapError>> + Send + 'a>>;

#[derive(Debug)]
struct IdleConn {
    conn: ImapConn<ReadOnly>,
    last_used: Instant,
}

#[derive(Debug)]
struct PoolInner {
    config: ImapConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    semaphore: Arc<Semaphore>,
    idle: StdMutex<Vec<IdleConn>>,
    idle_timeout: Duration,
    max_conns: usize,
}

/// Bounded read-only IMAP connection pool for one upstream server.
#[derive(Clone)]
pub struct ImapPool {
    inner: Arc<PoolInner>,
}

impl fmt::Debug for ImapPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapPool")
            .field("server_name", &self.inner.config.server_name)
            .field("endpoint", &self.inner.config.endpoint())
            .field("max_conns", &self.inner.max_conns)
            .field("idle_timeout", &self.inner.idle_timeout)
            .finish()
    }
}

impl ImapPool {
    /// Create a pool enforcing at most `max_conns` concurrent live
    /// connections and retiring idle sockets after `idle_timeout`.
    #[must_use]
    pub fn new(
        config: ImapConnectConfig,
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
    pub fn config(&self) -> &ImapConnectConfig {
        &self.inner.config
    }

    /// Return the configured maximum concurrency limit.
    #[must_use]
    pub fn max_conns(&self) -> usize {
        self.inner.max_conns
    }

    /// Return the current number of checked-out connections.
    #[must_use]
    pub fn in_use_count(&self) -> usize {
        self.inner
            .max_conns
            .saturating_sub(self.inner.semaphore.available_permits())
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

    /// Acquire a pooled read-only connection, reusing a non-expired
    /// idle socket when available or opening a new connection.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the semaphore permit
    /// and closes any partially opened socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] if acquiring a permit or establishing a
    /// new connection fails.
    pub async fn acquire(&self) -> Result<PooledImapConn, ImapError> {
        self.acquire_inner(false).await
    }

    /// Force a brand-new connection (skipping idle reuse).
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the semaphore permit
    /// and closes any partially established socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] if acquiring a permit or opening a
    /// connection fails.
    pub async fn acquire_fresh(
        &self,
    ) -> Result<PooledImapConn, ImapError> {
        self.acquire_inner(true).await
    }

    async fn acquire_inner(
        &self,
        force_fresh: bool,
    ) -> Result<PooledImapConn, ImapError> {
        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ImapError::ConnectionPoisoned)?;

        if !force_fresh && let Some(conn) = self.pop_valid_idle() {
            return Ok(PooledImapConn {
                conn: Some(conn),
                reused: true,
                _permit: permit,
                inner: Arc::clone(&self.inner),
            });
        }

        let conn = ImapConn::connect_readonly_configured(
            self.inner.config.clone(),
            self.inner.auth.clone(),
        )
        .await?;
        Ok(PooledImapConn {
            conn: Some(conn),
            reused: false,
            _permit: permit,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Run an idempotent read-only operation against a pooled
    /// connection, transparently reconnecting once on idle EOF/reset.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping mid-operation triggers
    /// [`PooledImapConn`]'s `Drop` guard which discards poisoned
    /// sockets instead of returning them to the pool.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on non-retryable failure or if retry
    /// also fails.
    pub async fn with_retry<F, T>(
        &self,
        mut op: F,
    ) -> Result<T, ImapError>
    where
        F: for<'a> FnMut(
                &'a mut ImapConn<ReadOnly>,
            ) -> ImapPoolFuture<'a, T>
            + Send,
    {
        let mut pooled = self.acquire().await?;
        let first = match pooled.conn_mut() {
            Some(c) => op(c).await,
            None => Err(ImapError::ConnectionPoisoned),
        };
        match first {
            Ok(val) => Ok(val),
            Err(err) if is_retryable_disconnect(&err) => {
                pooled.discard();
                drop(pooled);
                let mut fresh = self.acquire_fresh().await?;
                match fresh.conn_mut() {
                    Some(c) => op(c).await,
                    None => Err(ImapError::ConnectionPoisoned),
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

    fn pop_valid_idle(&self) -> Option<ImapConn<ReadOnly>> {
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

/// Guard holding a checked-out read-only IMAP connection.
///
/// Unpoisoned connections are returned to the idle pool on drop;
/// poisoned or cancelled connections are closed immediately.
#[derive(Debug)]
pub struct PooledImapConn {
    conn: Option<ImapConn<ReadOnly>>,
    reused: bool,
    _permit: OwnedSemaphorePermit,
    inner: Arc<PoolInner>,
}

impl PooledImapConn {
    /// Borrow the underlying connection immutably.
    #[must_use]
    pub fn conn(&self) -> Option<&ImapConn<ReadOnly>> {
        self.conn.as_ref()
    }

    /// Borrow the underlying connection mutably.
    #[must_use]
    pub fn conn_mut(&mut self) -> Option<&mut ImapConn<ReadOnly>> {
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

impl Drop for PooledImapConn {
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

#[derive(Debug)]
struct IdleRwConn {
    conn: ImapConn<ReadWrite>,
    last_used: Instant,
}

#[derive(Debug)]
struct RwPoolInner {
    config: ImapConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    semaphore: Arc<Semaphore>,
    idle: StdMutex<Vec<IdleRwConn>>,
    idle_timeout: Duration,
    max_conns: usize,
}

/// Bounded writable IMAP connection pool for background `sync_oplog`
/// write-back and folder lifecycle mutations.
#[derive(Clone)]
pub struct ImapRwPool {
    inner: Arc<RwPoolInner>,
}

impl fmt::Debug for ImapRwPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapRwPool")
            .field("server_name", &self.inner.config.server_name)
            .field("endpoint", &self.inner.config.endpoint())
            .field("max_conns", &self.inner.max_conns)
            .finish()
    }
}

impl ImapRwPool {
    /// Create a writable IMAP pool enforcing at most `max_conns`
    /// concurrent live sockets.
    #[must_use]
    pub fn new(
        config: ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
        max_conns: usize,
        idle_timeout: Duration,
    ) -> Self {
        let cap = max_conns.max(1);
        Self {
            inner: Arc::new(RwPoolInner {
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
    pub fn config(&self) -> &ImapConnectConfig {
        &self.inner.config
    }

    /// Return checked-out writable connection count.
    #[must_use]
    pub fn in_use_count(&self) -> usize {
        self.inner
            .max_conns
            .saturating_sub(self.inner.semaphore.available_permits())
    }

    /// Return cached idle writable connection count.
    #[must_use]
    pub fn idle_count(&self) -> usize {
        let guard = match self.inner.idle.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.len()
    }

    /// Acquire a pooled writable IMAP connection.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the semaphore permit
    /// and closes any partially established socket without returning
    /// it to the pool.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on semaphore or connection failure.
    pub async fn acquire(
        &self,
    ) -> Result<PooledImapRwConn, ImapError> {
        self.acquire_inner(false).await
    }

    /// Force a brand-new writable IMAP connection.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the semaphore permit
    /// and closes any partially established socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on semaphore or connection failure.
    pub async fn acquire_fresh(
        &self,
    ) -> Result<PooledImapRwConn, ImapError> {
        self.acquire_inner(true).await
    }

    async fn acquire_inner(
        &self,
        force_fresh: bool,
    ) -> Result<PooledImapRwConn, ImapError> {
        let permit = Arc::clone(&self.inner.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ImapError::ConnectionPoisoned)?;

        if !force_fresh && let Some(conn) = self.pop_valid_idle() {
            return Ok(PooledImapRwConn {
                conn: Some(conn),
                _permit: permit,
                inner: Arc::clone(&self.inner),
            });
        }

        let conn = ImapConn::connect_readwrite_configured(
            self.inner.config.clone(),
            self.inner.auth.clone(),
        )
        .await?;
        Ok(PooledImapRwConn {
            conn: Some(conn),
            _permit: permit,
            inner: Arc::clone(&self.inner),
        })
    }

    /// Run a writable IMAP operation with 1-shot retry on stale
    /// disconnect.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe at the pool layer: dropping mid-operation triggers
    /// [`PooledImapRwConn`]'s `Drop` guard, closing poisoned sockets
    /// instead of returning them to the idle pool.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on protocol or I/O failure.
    pub async fn with_retry<F, T>(
        &self,
        mut op: F,
    ) -> Result<T, ImapError>
    where
        F: for<'a> FnMut(
                &'a mut ImapConn<ReadWrite>,
            ) -> ImapRwPoolFuture<'a, T>
            + Send,
    {
        let mut pooled = self.acquire().await?;
        let first = match pooled.conn_mut() {
            Some(c) => op(c).await,
            None => Err(ImapError::ConnectionPoisoned),
        };
        match first {
            Ok(val) => Ok(val),
            Err(err) if is_retryable_disconnect(&err) => {
                pooled.discard();
                drop(pooled);
                let mut fresh = self.acquire_fresh().await?;
                match fresh.conn_mut() {
                    Some(c) => op(c).await,
                    None => Err(ImapError::ConnectionPoisoned),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Evict all cached idle writable connections immediately.
    pub fn evict_all_idle(&self) {
        let dropped: Vec<IdleRwConn> = {
            let mut guard = match self.inner.idle.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *guard)
        };
        drop(dropped);
    }

    fn pop_valid_idle(&self) -> Option<ImapConn<ReadWrite>> {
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

/// Guard holding a checked-out writable IMAP connection.
#[derive(Debug)]
pub struct PooledImapRwConn {
    conn: Option<ImapConn<ReadWrite>>,
    _permit: OwnedSemaphorePermit,
    inner: Arc<RwPoolInner>,
}

impl PooledImapRwConn {
    /// Borrow the underlying writable connection mutably.
    #[must_use]
    pub fn conn_mut(&mut self) -> Option<&mut ImapConn<ReadWrite>> {
        self.conn.as_mut()
    }

    /// Drop the socket without returning it to the idle pool.
    pub fn discard(&mut self) {
        let _ = self.conn.take();
    }
}

impl Drop for PooledImapRwConn {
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
            guard.push(IdleRwConn {
                conn,
                last_used: Instant::now(),
            });
        }
    }
}

fn is_retryable_disconnect(err: &ImapError) -> bool {
    match err {
        ImapError::UnexpectedEof => true,
        ImapError::Io(io_err) => matches!(
            io_err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
        ),
        _ => false,
    }
}
