use crate::{ResourceAccount, ScalarModule, ScalarProcess, StackPool, aot_heap::AotHeap};

pub struct DetachedProcess {
    image: Option<ProcessImage>,
}

struct ProcessImage {
    module: ScalarModule,
    account: Option<ResourceAccount>,
    state: i64,
    failed: bool,
    heap: Option<Box<AotHeap>>,
}

impl ScalarProcess {
    pub fn detach(self) -> DetachedProcess {
        let Self {
            module,
            account,
            state,
            failed,
            heap,
            pool,
        } = self;
        drop(pool);
        DetachedProcess {
            image: Some(ProcessImage {
                module,
                account,
                state,
                failed,
                heap,
            }),
        }
    }
}

impl DetachedProcess {
    pub(crate) fn from_initialized(
        module: ScalarModule,
        account: Option<ResourceAccount>,
        state: i64,
        heap: Option<Box<AotHeap>>,
    ) -> Self {
        Self {
            image: Some(ProcessImage {
                module,
                account,
                state,
                failed: false,
                heap,
            }),
        }
    }

    #[inline]
    pub(crate) fn into_parts(mut self) -> Option<(i64, bool, Option<Box<AotHeap>>)> {
        let image = self.image.take()?;
        Some((image.state, image.failed, image.heap))
    }

    #[inline]
    pub(crate) fn from_parts(
        module: ScalarModule,
        account: ResourceAccount,
        state: i64,
        failed: bool,
        heap: Option<Box<AotHeap>>,
    ) -> Self {
        Self {
            image: Some(ProcessImage {
                module,
                account: Some(account),
                state,
                failed,
                heap,
            }),
        }
    }

    pub(crate) fn state(&self) -> i64 {
        self.image.as_ref().map_or(0, |image| image.state)
    }

    pub fn attach(&mut self, pool: &StackPool) -> Result<ScalarProcess, String> {
        let image = self
            .image
            .as_ref()
            .ok_or("process image has already been attached")?;
        image.module.validate_pool(pool)?;
        if image
            .account
            .as_ref()
            .is_some_and(|account| !pool.is_for_process(account))
        {
            return Err(
                "process image requires its original process-accounted stack pool binding".into(),
            );
        }
        if image
            .heap
            .as_ref()
            .is_some_and(|heap| !pool.is_for_process(heap.account()))
        {
            return Err(
                "process image requires its original process-accounted stack pool binding".into(),
            );
        }
        let image = self
            .image
            .take()
            .ok_or_else(|| "detached process image already consumed".to_string())?;
        Ok(ScalarProcess {
            module: image.module,
            account: image.account,
            state: image.state,
            failed: image.failed,
            heap: image.heap,
            pool: Some(pool.clone()),
        })
    }

    #[inline]
    pub(crate) fn attach_trusted_scheduled(&mut self) -> Result<ScalarProcess, String> {
        let image = self
            .image
            .take()
            .ok_or("process image has already been attached")?;
        Ok(ScalarProcess {
            module: image.module,
            account: image.account,
            state: image.state,
            failed: image.failed,
            heap: image.heap,
            pool: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_images_and_managed_heap_storage_are_send_without_unsafe_impls() {
        fn assert_send<Value: Send>() {}
        assert_send::<DetachedProcess>();
        assert_send::<AotHeap>();
    }
}
