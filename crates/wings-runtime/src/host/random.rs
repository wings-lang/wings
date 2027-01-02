//! Cryptographically secure and deterministic random byte host capability
//! (`rand.bytes`).

use std::sync::Mutex;

use crate::host::hostcall::{HostCapability, HostcallContext, HostcallError, HostcallResponse};

pub const RANDOM_CAPABILITY: &str = "rand.bytes";
pub const MAX_RANDOM_BYTES: usize = 1024;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

enum RandomSource {
    Secure,
    Deterministic(Mutex<SplitMix64>),
}

/// Host capability providing bounded random byte slices (`1..=1024` bytes).
///
/// Uses the OS CSPRNG via `rustls`'s `aws_lc_rs` provider in normal mode, or a
/// seeded deterministic generator for virtual-time / replay execution.
pub struct RandomCapability {
    source: RandomSource,
}

impl RandomCapability {
    pub fn secure() -> Self {
        Self {
            source: RandomSource::Secure,
        }
    }

    pub fn deterministic(seed: u64) -> Self {
        Self {
            source: RandomSource::Deterministic(Mutex::new(SplitMix64(seed))),
        }
    }

    fn fill(&self, buf: &mut [u8]) -> Result<(), HostcallError> {
        match &self.source {
            RandomSource::Secure => tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
                .secure_random
                .fill(buf)
                .map_err(|_| HostcallError::ExecutionFailed("CSPRNG failure".into())),
            RandomSource::Deterministic(state) => {
                let mut guard = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.fill(buf);
                Ok(())
            }
        }
    }
}

impl HostCapability for RandomCapability {
    fn name(&self) -> &str {
        RANDOM_CAPABILITY
    }

    fn invoke(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let [hi, lo] = *payload else {
            return Err(HostcallError::ExecutionFailed(
                "rand.bytes expects a 2-byte big-endian length (1..=1024)".into(),
            ));
        };
        let len = usize::from(u16::from_be_bytes([hi, lo]));
        if !(1..=MAX_RANDOM_BYTES).contains(&len) {
            return Err(HostcallError::ExecutionFailed(format!(
                "rand.bytes length must be in 1..={MAX_RANDOM_BYTES}, got {len}"
            )));
        }
        HostcallResponse::read_bounded(context, len, |buf| self.fill(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CancellationToken, CapabilityGrant, HostCapabilityRegistry, ResourceAccount, Resources,
    };
    use std::sync::Arc;
    use std::time::Duration;

    fn test_accounts(bytes: u64) -> (ResourceAccount, ResourceAccount) {
        let limits = Resources {
            bytes,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        let runtime = ResourceAccount::runtime(limits);
        let process = runtime.tenant(limits).unwrap().process(limits).unwrap();
        (runtime, process)
    }

    #[test]
    fn secure_random_enforces_bounds_accounting_and_uniqueness() {
        let (runtime, process) = test_accounts(2048);
        let registry = HostCapabilityRegistry::new();
        registry.register(Arc::new(RandomCapability::secure()));
        let grant = CapabilityGrant::new([RANDOM_CAPABILITY]);
        let cancel = CancellationToken::default();
        let call = |payload: &[u8]| {
            registry.call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                RANDOM_CAPABILITY,
                payload,
            )
        };

        for len in [1u16, 16, 32, 1024] {
            let res = call(&len.to_be_bytes()).unwrap();
            assert_eq!(res.as_slice().len(), usize::from(len));
            assert_eq!(runtime.used().bytes, u64::from(len));
            drop(res);
            assert_eq!(runtime.used(), Resources::default());
        }

        let a = call(&32u16.to_be_bytes()).unwrap();
        let b = call(&32u16.to_be_bytes()).unwrap();
        assert_ne!(a.as_slice(), b.as_slice());
        drop((a, b));
        assert_eq!(runtime.used(), Resources::default());

        // Invalid payloads fail cleanly without leaking bytes.
        for bad in [
            &[][..],
            &[0],
            &0u16.to_be_bytes(),
            &1025u16.to_be_bytes(),
            &[0, 16, 0],
        ] {
            assert!(matches!(call(bad), Err(HostcallError::ExecutionFailed(_))));
            assert_eq!(runtime.used(), Resources::default());
        }

        // Unauthorized grant is rejected.
        assert_eq!(
            registry
                .call(
                    &CapabilityGrant::default(),
                    &process,
                    &cancel,
                    Duration::from_secs(1),
                    RANDOM_CAPABILITY,
                    &16u16.to_be_bytes(),
                )
                .err(),
            Some(HostcallError::Unauthorized(RANDOM_CAPABILITY.into()))
        );
    }

    #[test]
    fn deterministic_random_replays_identically_and_respects_quota() {
        let (runtime, process) = test_accounts(32);
        let cancel = CancellationToken::default();
        let grant = CapabilityGrant::new([RANDOM_CAPABILITY]);

        let r1 = HostCapabilityRegistry::new();
        r1.register(Arc::new(RandomCapability::deterministic(42)));
        let r2 = HostCapabilityRegistry::new();
        r2.register(Arc::new(RandomCapability::deterministic(42)));

        let out1 = r1
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                RANDOM_CAPABILITY,
                &16u16.to_be_bytes(),
            )
            .unwrap();
        let out2 = r2
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                RANDOM_CAPABILITY,
                &16u16.to_be_bytes(),
            )
            .unwrap();
        assert_eq!(out1.as_slice(), out2.as_slice());
        drop((out1, out2));
        assert_eq!(runtime.used(), Resources::default());

        // Requesting 40 bytes when process quota is 32 bytes fails cleanly.
        assert!(matches!(
            r1.call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                RANDOM_CAPABILITY,
                &40u16.to_be_bytes(),
            ),
            Err(HostcallError::ResourceExhausted(_))
        ));
        assert_eq!(runtime.used(), Resources::default());
    }
}
