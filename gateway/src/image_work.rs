//! Admission and blocking work for the Images API.

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::openai::Refusal;

const KIB: usize = 1024;
const MIB: usize = KIB * KIB;
/// Budget for parsing, retained attachments, generated data and HTTP responses. The single
/// renderer has a separate working allowance governed by its decoder and pixel limits.
const MEMORY_BYTES: usize = 512 * MIB;
const REQUESTS: usize = 4;
const WORKERS: u32 = 4;
pub(crate) const MAX_CLI_LINE: usize = MIB;
pub(crate) const MAX_DIAGNOSTIC: usize = 64 * KIB;
static BLOCKING: Semaphore = Semaphore::const_new(WORKERS as usize);

pub(crate) struct Budget {
    memory: Arc<Semaphore>,
    requests: Arc<Semaphore>,
}

pub(crate) struct Request {
    _memory: OwnedSemaphorePermit,
    _place: OwnedSemaphorePermit,
}

pub(crate) struct Lease {
    _request: Arc<Request>,
    _output: OwnedSemaphorePermit,
    pub max_bytes: usize,
}

impl Budget {
    pub fn new() -> Self {
        Self { memory: Arc::new(Semaphore::new(MEMORY_BYTES / KIB)), requests: Arc::new(Semaphore::new(REQUESTS)) }
    }

    fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, Refusal> {
        let kib = u32::try_from(bytes.div_ceil(KIB)).map_err(|_| Refusal::Busy)?;
        self.memory.clone().try_acquire_many_owned(kib).map_err(|_| Refusal::Busy)
    }

    pub fn begin(&self, body_bytes: usize, max_values: usize) -> Result<Arc<Request>, Refusal> {
        let place = self.requests.clone().try_acquire_owned().map_err(|_| Refusal::Busy)?;
        // Charge the request bytes and their copies plus container/JSON value overhead.
        let bytes = body_bytes.saturating_mul(6).saturating_add(max_values.saturating_mul(64));
        Ok(Arc::new(Request { _memory: self.reserve(bytes)?, _place: place }))
    }

    pub fn finish_admission(
        &self,
        request: Arc<Request>,
        count: usize,
        max_bytes: usize,
    ) -> Result<Arc<Lease>, Refusal> {
        // The retained base64, the serialized response (including its allocation headroom),
        // one generated source with its base64 copy, and the bounded CLI lines and diagnostics.
        let bytes = max_bytes.saturating_mul(5 * count + 4).saturating_add(8 * MAX_CLI_LINE);
        Ok(Arc::new(Lease { _request: request, _output: self.reserve(bytes)?, max_bytes }))
    }
}

impl Lease {
    pub fn hold(self: Arc<Self>, bytes: Bytes) -> Bytes {
        struct Output {
            bytes: Bytes,
            _lease: Arc<Lease>,
        }
        impl AsRef<[u8]> for Output {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }
        // Hyper can move the frame out of the body before it writes it to the socket.
        Bytes::from_owner(Output { bytes, _lease: self })
    }
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, Refusal> {
    let permit = BLOCKING.try_acquire().map_err(|_| Refusal::Busy)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| Refusal::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn response_bytes_keep_the_capacity_until_the_last_reference_drops() {
        use http_body_util::BodyExt;

        let budget = Budget::new();
        let request = budget.begin(1, 0).unwrap();
        let lease = budget.finish_admission(request, 4, 16 * MIB).unwrap();
        let mut response = crate::http::Body::full("{}");
        response.hold_image(lease);
        let in_socket = response.frame().await.unwrap().unwrap().into_data().unwrap();
        drop(response);
        assert_eq!(budget.requests.available_permits(), REQUESTS - 1);
        assert!(matches!(budget.finish_admission(budget.begin(1, 0).unwrap(), 4, 16 * MIB), Err(Refusal::Busy)));
        drop(in_socket);
        assert_eq!(budget.requests.available_permits(), REQUESTS);
        assert_eq!(budget.memory.available_permits(), MEMORY_BYTES / KIB);
    }

    #[test]
    fn admission_bounds_the_number_of_requests_that_can_wait_to_render() {
        let budget = Budget::new();
        let requests: Vec<_> = (0..REQUESTS).map(|_| budget.begin(1, 0).unwrap()).collect();
        assert!(matches!(budget.begin(1, 0), Err(Refusal::Busy)));
        drop(requests);
        assert!(budget.begin(1, 0).is_ok());
    }

    #[tokio::test]
    async fn blocking_image_jobs_refuse_when_workers_are_full() {
        let workers = BLOCKING.acquire_many(WORKERS).await.unwrap();
        assert_eq!(blocking(|| ()).await, Err(Refusal::Busy));
        drop(workers);
        assert_eq!(blocking(|| ()).await, Ok(()));
    }
}
