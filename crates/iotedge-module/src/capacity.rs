//! Outbound capacity: bounds what the client holds by message count and by bytes.
//!
//! A reservation is taken when the caller hands a message to the client and is
//! released only when the message leaves the client's responsibility: edgeHub
//! acknowledged it, its send timed out, or it was handed back at shutdown. The
//! limits therefore cover queued and in-flight messages together, which is
//! the memory the module actually pays for during an outage.

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

/// Limits on messages accepted by the client and not yet acknowledged by edgeHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// Maximum number of messages queued or in flight.
    pub max_messages: usize,
    /// Maximum total size, in bytes, of messages queued or in flight
    /// (payload plus topic and properties).
    pub max_bytes: usize,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            max_messages: 1_000,
            max_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ReserveError {
    #[error("message of {size} bytes can never fit in a {max_bytes} byte queue")]
    LargerThanQueue { size: usize, max_bytes: usize },
    #[error("outbound queue is full")]
    Full,
    #[error("client is closed")]
    Closed,
}

/// Capacity held by one accepted message. Dropping it frees the capacity.
#[derive(Debug)]
pub(crate) struct Reservation {
    _messages: OwnedSemaphorePermit,
    _bytes: Option<OwnedSemaphorePermit>,
}

#[derive(Debug, Clone)]
pub(crate) struct Capacity {
    messages: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
    limits: QueueLimits,
}

impl Capacity {
    pub(crate) fn new(limits: QueueLimits) -> Self {
        let max_bytes = limits.max_bytes.min(Semaphore::MAX_PERMITS);
        Self {
            messages: Arc::new(Semaphore::new(
                limits.max_messages.min(Semaphore::MAX_PERMITS),
            )),
            bytes: Arc::new(Semaphore::new(max_bytes)),
            limits,
        }
    }

    /// Waits until the message fits. Waiters are served in arrival order, so a
    /// large message is not starved by a stream of small ones and send order is
    /// preserved. Cancelling the wait releases anything already taken.
    pub(crate) async fn reserve(&self, size: usize) -> Result<Reservation, ReserveError> {
        let byte_permits = self.byte_permits(size)?;
        let messages = Arc::clone(&self.messages)
            .acquire_owned()
            .await
            .map_err(|_| ReserveError::Closed)?;
        let bytes = match byte_permits {
            0 => None,
            n => Some(
                Arc::clone(&self.bytes)
                    .acquire_many_owned(n)
                    .await
                    .map_err(|_| ReserveError::Closed)?,
            ),
        };
        Ok(Reservation {
            _messages: messages,
            _bytes: bytes,
        })
    }

    /// Takes capacity only if it is available now.
    pub(crate) fn try_reserve(&self, size: usize) -> Result<Reservation, ReserveError> {
        let byte_permits = self.byte_permits(size)?;
        let messages = Arc::clone(&self.messages)
            .try_acquire_owned()
            .map_err(ReserveError::from)?;
        let bytes = match byte_permits {
            0 => None,
            n => Some(
                Arc::clone(&self.bytes)
                    .try_acquire_many_owned(n)
                    .map_err(ReserveError::from)?,
            ),
        };
        Ok(Reservation {
            _messages: messages,
            _bytes: bytes,
        })
    }

    /// Messages and bytes currently held.
    pub(crate) fn in_use(&self) -> (usize, usize) {
        (
            self.limits
                .max_messages
                .saturating_sub(self.messages.available_permits()),
            self.limits
                .max_bytes
                .saturating_sub(self.bytes.available_permits()),
        )
    }

    /// Fails current and future waiters with [`ReserveError::Closed`].
    pub(crate) fn close(&self) {
        self.messages.close();
        self.bytes.close();
    }

    fn byte_permits(&self, size: usize) -> Result<u32, ReserveError> {
        let too_large = ReserveError::LargerThanQueue {
            size,
            max_bytes: self.limits.max_bytes,
        };
        if size > self.limits.max_bytes {
            return Err(too_large);
        }
        u32::try_from(size).map_err(|_| too_large)
    }
}

impl From<TryAcquireError> for ReserveError {
    fn from(error: TryAcquireError) -> Self {
        match error {
            TryAcquireError::Closed => Self::Closed,
            TryAcquireError::NoPermits => Self::Full,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn capacity(max_messages: usize, max_bytes: usize) -> Capacity {
        Capacity::new(QueueLimits {
            max_messages,
            max_bytes,
        })
    }

    #[test]
    fn count_limit_applies() {
        let capacity = capacity(2, 1_000);
        let first = capacity.try_reserve(10).unwrap();
        let _second = capacity.try_reserve(10).unwrap();
        assert_eq!(capacity.try_reserve(10).unwrap_err(), ReserveError::Full);
        drop(first);
        assert!(capacity.try_reserve(10).is_ok());
    }

    #[test]
    fn byte_limit_applies() {
        let capacity = capacity(100, 100);
        let _held = capacity.try_reserve(60).unwrap();
        assert_eq!(capacity.try_reserve(50).unwrap_err(), ReserveError::Full);
        let _fits = capacity.try_reserve(40).unwrap();
        assert_eq!(capacity.in_use(), (2, 100));
    }

    #[test]
    fn a_message_larger_than_the_queue_fails_immediately() {
        let capacity = capacity(10, 100);
        assert_eq!(
            capacity.try_reserve(101).unwrap_err(),
            ReserveError::LargerThanQueue {
                size: 101,
                max_bytes: 100
            }
        );
    }

    #[test]
    fn a_failed_byte_reservation_releases_the_count() {
        let capacity = capacity(2, 10);
        let _held = capacity.try_reserve(8).unwrap();
        // The count permit is available, the bytes are not: the attempt fails
        // and must hand the count permit back.
        assert_eq!(capacity.try_reserve(5).unwrap_err(), ReserveError::Full);
        assert_eq!(capacity.in_use(), (1, 8));
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_sender_resumes_when_capacity_frees() {
        let capacity = capacity(1, 100);
        let held = capacity.try_reserve(10).unwrap();
        let waiter = tokio::spawn({
            let capacity = capacity.clone();
            async move { capacity.reserve(10).await.map(|_| ()) }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            !waiter.is_finished(),
            "sender must wait while the queue is full"
        );
        drop(held);
        waiter.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn close_wakes_waiters_with_closed() {
        let capacity = capacity(1, 100);
        let _held = capacity.try_reserve(10).unwrap();
        let waiter = tokio::spawn({
            let capacity = capacity.clone();
            async move { capacity.reserve(10).await.map(|_| ()) }
        });
        tokio::task::yield_now().await;
        capacity.close();
        assert_eq!(waiter.await.unwrap().unwrap_err(), ReserveError::Closed);
    }
}
