use super::*;

fn missing_capability_error(process: &str, name: &str, asynchronous: bool) -> String {
    let option = match name {
        crate::STORE_CAPABILITY => "--store-dir <directory>".to_owned(),
        crate::TCP_IO_CAPABILITY => "--host-io io.tcp --tcp-allow <rule,...>".to_owned(),
        crate::TCP_LISTEN_CAPABILITY
        | "clock.now_ms"
        | "clock.monotonic_ms"
        | crate::LOG_CAPABILITY => format!("--host-io {name}"),
        _ if name.starts_with("native.") => format!("--native {}[=<config>]", &name[7..]),
        _ if name.starts_with("port.") => format!("--port {}=<absolute-executable>", &name[5..]),
        _ => "register and grant a matching host driver".into(),
    };
    let mode = if asynchronous { "async" } else { "sync" };
    format!("{process} requires {mode} capability {name}: {option}")
}

impl ActorSpawnPolicy {
    pub fn bounded_child_limits(parent: Resources) -> Resources {
        Resources {
            bytes: parent.bytes.min(CHILD_DEFAULT_BYTES),
            processes: 1,
            messages: parent.messages.min(CHILD_DEFAULT_MESSAGES),
            requests: parent.requests.min(CHILD_DEFAULT_REQUESTS),
        }
    }
}

/// Initializer argument slices passed when spawning an actor.
#[derive(Clone, Copy)]
pub(super) struct SpawnInitArgs<'a> {
    pub(super) arguments: &'a [i64],
    pub(super) lists: &'a ListPayload,
    pub(super) bytes: &'a BytePayload,
}

impl SpawnInitArgs<'static> {
    pub(super) fn empty(bytes: &BytePayload) -> SpawnInitArgs<'_> {
        SpawnInitArgs {
            arguments: &[],
            lists: ListPayload::empty_ref(),
            bytes,
        }
    }
}

/// Resource, stack-pool, supervision, and nesting options for actor spawn.
pub(super) struct SpawnOptions<'a> {
    pub(super) limits: Resources,
    pub(super) heap_records: Option<usize>,
    pub(super) pool: Option<&'a StackPool>,
    pub(super) termination: Option<supervisor::ExitPublisher>,
    pub(super) depth: usize,
}

impl Shared {
    pub(super) fn module_grant(
        &self,
        module: &ScalarModule,
    ) -> Result<Option<crate::CapabilityGrant>, String> {
        let manifest = module.manifest();
        if manifest.capabilities.is_empty() {
            return Ok(None);
        }
        let mut grant = crate::CapabilityGrant::default();
        let policy = self
            .default_capability_grant
            .read()
            .map_err(|_| "capability policy unavailable")?;
        let actor_policy = self.actor_policy(module);
        let tcp_narrow = actor_policy
            .as_ref()
            .and_then(|p| p.outbound_tcp_policy.as_ref());
        for (name, asynchronous) in &manifest.capabilities {
            if !policy.allows(name) {
                return Err(missing_capability_error(
                    manifest.process.as_str(),
                    name,
                    *asynchronous,
                ));
            }
            let registered = if *asynchronous {
                self.async_driver.bind(name, &mut grant, tcp_narrow)?
            } else {
                self.host_capabilities.contains(name)
            };
            if !registered {
                return Err(missing_capability_error(
                    manifest.process.as_str(),
                    name,
                    *asynchronous,
                ));
            }
            grant = grant.allow(name);
        }
        Ok(Some(grant))
    }

    /// Looks up an explicit per-actor spawn policy for `target`, if registered.
    fn actor_policy(&self, target: &ScalarModule) -> Option<ActorSpawnPolicy> {
        self.actor_policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(module, _)| Arc::ptr_eq(&module.inner, &target.inner))
            .map(|(_, policy)| policy.clone())
    }

    /// Language-level `spawn`: derives the child's configuration from an
    /// explicit per-actor [`ActorSpawnPolicy`] when registered, or otherwise
    /// from bounded child defaults rather than inheriting wide parent ceilings.
    ///
    /// - heap: none when `target` never touches the heap; otherwise the policy's
    ///   `heap_records`, or the parent's capacity clamped to `CHILD_HEAP_RECORDS`
    ///   (falling back to `CHILD_HEAP_RECORDS` when the parent has no heap);
    /// - limits: the policy's `limits` (with `processes = 1`), or the parent's
    ///   ceilings clamped to bounded child defaults. `limits.messages` is the
    ///   child's mailbox bound: the mailbox itself has no capacity.
    pub(super) fn spawn_child(
        &self,
        target: &ScalarModule,
        parent: &SharedMailbox,
    ) -> Result<(SchedulerPid, i64), String> {
        self.spawn_child_with_args(
            target,
            parent,
            &[],
            ListPayload::empty_ref(),
            &BytePayload::default(),
        )
    }

    pub(super) fn spawn_child_with_args(
        &self,
        target: &ScalarModule,
        parent: &SharedMailbox,
        arguments: &[i64],
        lists: &ListPayload,
        bytes: &BytePayload,
    ) -> Result<(SchedulerPid, i64), String> {
        self.spawn_child_with_args_at_depth(
            target,
            parent,
            SpawnInitArgs {
                arguments,
                lists,
                bytes,
            },
            0,
        )
    }

    pub(super) fn spawn_child_with_args_at_depth(
        &self,
        target: &ScalarModule,
        parent: &SharedMailbox,
        init: SpawnInitArgs<'_>,
        depth: usize,
    ) -> Result<(SchedulerPid, i64), String> {
        let policy = self.actor_policy(target);
        let needs_heap = target.manifest().uses_heap
            || target.manifest().state.is_reference()
            || target
                .manifest()
                .init_parameters
                .iter()
                .any(|(_, ty)| ty.is_reference());
        let heap_records = needs_heap.then(|| {
            policy
                .as_ref()
                .and_then(|p| p.heap_records)
                .unwrap_or_else(|| {
                    parent
                        .inner
                        .heap_records()
                        .map_or(CHILD_HEAP_RECORDS, |records| {
                            (records.get() as usize).min(CHILD_HEAP_RECORDS)
                        })
                })
        });
        let limits = if let Some(custom) = policy.as_ref().and_then(|p| p.limits) {
            Resources {
                processes: 1,
                ..custom
            }
        } else {
            ActorSpawnPolicy::bounded_child_limits(parent.inner.account.limit())
        };
        self.spawn_actor_with_options(
            target,
            SpawnOptions {
                limits,
                heap_records,
                pool: None,
                termination: None,
                depth,
            },
            init,
        )
    }

    pub(super) fn spawn_actor(
        &self,
        module: &ScalarModule,
        limits: Resources,
        heap_records: Option<usize>,
        pool: Option<&StackPool>,
        termination: Option<supervisor::ExitPublisher>,
    ) -> Result<(SchedulerPid, i64), String> {
        let empty_bytes = BytePayload::default();
        self.spawn_actor_with_options(
            module,
            SpawnOptions {
                limits,
                heap_records,
                pool,
                termination,
                depth: 0,
            },
            SpawnInitArgs::empty(&empty_bytes),
        )
    }

    pub(super) fn spawn_actor_with_options(
        &self,
        module: &ScalarModule,
        options: SpawnOptions<'_>,
        init: SpawnInitArgs<'_>,
    ) -> Result<(SchedulerPid, i64), String> {
        let SpawnOptions {
            limits,
            heap_records,
            pool,
            termination,
            depth,
        } = options;
        let SpawnInitArgs {
            arguments,
            lists,
            bytes,
        } = init;
        if limits.messages == 0 {
            return Err("scheduler actor requires a message quota of at least 1".into());
        }
        if self.run_queues.closed.load(Ordering::Acquire) {
            return Err(crate::RuntimeError::SchedulerClosed.into());
        }
        module.validate_runtime(&self.tenant)?;
        let grant = self.module_grant(module)?;
        let (index, generation) = self.slot_pool.claim_slot()?;
        let pid = SchedulerPid {
            scheduler: self.identity,
            slot: index as u32,
            generation,
        };
        let result = (|| {
            // SAFETY: `&self` outlives `_gc_scope` for the duration of `spawn_actor_with_options`.
            let _gc_scope = unsafe { crate::latency::GcPauseScope::enter(&self.latency.gc_pause) };
            let account = self.tenant.process_accounted(limits)?;
            // The owner stages at most this many envelopes in its private stash;
            // a process that may hold one message at a time never stages any.
            let prefetch_limit = usize::try_from(limits.messages)
                .unwrap_or(usize::MAX)
                .clamp(1, CLAIM_PREFETCH);
            let charge = account
                .reserve_actor(
                    (std::mem::size_of::<Actor>()
                        + std::mem::size_of::<SharedMailboxInner>()
                        + SharedMailboxInner::ACTIVE_BYTES
                        + 2 * std::mem::size_of::<usize>()
                        // One chunk is pre-charged up front; additional chunks
                        // are charged on demand and refunded when consumed.
                        + std::mem::size_of::<mailbox::Chunk>()) as u64,
                )
                .map_err(String::from)?;
            let effective_heap_cap = heap_records.or_else(|| {
                (module.manifest().uses_heap || module.manifest().state.is_reference())
                    .then_some(crate::DEFAULT_HEAP_RECORDS)
            });
            let mut template_charge = None;
            let (image, template_state, committed_state) = if pool.is_none()
                && arguments.is_empty()
                && module.manifest().init_parameters.is_empty()
                && module.manifest().supervisor.is_none()
                && module.manifest().state.is_reference()
                && let Some(max_cap) = effective_heap_cap
                && let Ok(layouts) = module.shared_aot_layouts()
                && let Some(template) = layouts.init_template()
                && max_cap >= template.min_capacity()
            {
                template_charge = Some(account.reserve_bytes(template.prepaid_bytes())?);
                (None, Some(template.committed() as i64), None)
            } else if let Some(pool) = pool {
                let bound = pool.for_process(&account)?;
                let heap = heap_records
                    .map(|records| {
                        let shared_layouts = module.shared_aot_layouts()?;
                        crate::aot_heap::AotHeap::new_with_shared_layouts(
                            &account,
                            records,
                            &shared_layouts,
                        )
                    })
                    .transpose()?;
                let process = module.instantiate_owned_with_args_budget(
                    &bound,
                    heap,
                    arguments,
                    lists,
                    bytes,
                    crate::module::HeapLaunchConfig {
                        transfer_budget: self.config.transfer_budget,
                        map_hash_seed: self.mailbox_shared.map_hash_seed,
                    },
                )?;
                let committed_state =
                    (!module.manifest().state.is_reference()).then_some(process.state);
                (Some(process.detach()), None, committed_state)
            } else {
                let image = module.instantiate_detached_with_args_budget(
                    &account,
                    heap_records,
                    arguments,
                    lists,
                    bytes,
                    crate::module::HeapLaunchConfig {
                        transfer_budget: self.config.transfer_budget,
                        map_hash_seed: self.mailbox_shared.map_hash_seed,
                    },
                )?;
                let committed_state =
                    (!module.manifest().state.is_reference()).then_some(image.state());
                (Some(image), None, committed_state)
            };
            let capability = wings_abi::encode_capability(self.identity, pid.slot, pid.generation)
                .ok_or("scheduler actor capabilities exhausted")?;
            let heap_records_nz = heap_records
                .and_then(|n| u32::try_from(n).ok())
                .and_then(std::num::NonZeroU32::new);
            let charge_bytes =
                u32::try_from(charge.into_raw_actor_bytes()).expect("actor charge bytes fits");
            if let Some(reservation) = template_charge {
                let _ = reservation.into_raw_bytes();
            }
            let shared_mailbox = SharedMailbox::new(
                pid,
                module.clone(),
                account.clone(),
                self.mailbox_shared.clone(),
                mailbox::MailboxInit {
                    image,
                    template_state,
                    committed_state,
                    prefetch_limit,
                    heap_records: heap_records_nz,
                    actor_charge_bytes: charge_bytes,
                },
            );
            let sup_node = module
                .manifest()
                .supervisor
                .as_ref()
                .map(|spec| sup_tree::SupTree::build_node(&account, spec))
                .transpose()?;
            let meta = if grant.is_some() || termination.is_some() {
                Some(ActorMeta {
                    capability_grant: grant.map(Arc::new),
                    termination,
                })
            } else {
                None
            };
            Ok::<_, String>((
                Actor {
                    mailbox: ActorMailbox::new(shared_mailbox),
                },
                meta,
                capability,
                sup_node,
            ))
        })();
        let (actor, meta, capability, sup_node) = match result {
            Ok(built) => built,
            Err(error) => {
                self.slot_pool.release_uninstalled(index, generation);
                return Err(error);
            }
        };
        let fast_slot = self.fast_slots.ensure(index);
        let mut state = self.lock();
        let segment = if state.closed {
            Err(crate::RuntimeError::SchedulerClosed)
        } else {
            fast_slot.and_then(|fast| state.slots.ensure(index).map(|_| fast))
        };
        let fast_slot = match segment {
            Ok(fast) => fast,
            Err(error) => {
                drop(state);
                actor.mailbox.retire_clear();
                self.slot_pool.release_uninstalled(index, generation);
                drop(actor);
                drop(meta);
                return Err(error.into());
            }
        };
        {
            state.slots[index].generation = generation;
            state.slots[index].creating = false;
            let sup_boot = sup_node.map(|node| {
                state.sup_tree.insert_supervisor(pid, node);
                (*actor.mailbox).clone()
            });
            let displaced = fast_slot.set(generation, &actor.mailbox);
            state.slots[index].actor = Some(actor);
            if let Some(meta) = meta {
                state.actor_meta.insert(pid.slot, meta);
            }
            self.slot_pool.mark_installed(index);
            drop(state);
            if let Some(prev) = displaced {
                prev.reclaim(self.fast_slot_contention());
            }
            if let Some(sup_mailbox) = sup_boot {
                let spec = module
                    .manifest()
                    .supervisor
                    .as_ref()
                    .expect("supervisor manifest");
                self.boot_supervisor(pid, &sup_mailbox, capability, spec, depth)?;
            }
            Ok((pid, capability))
        }
    }
}
