use std::path::Path;

use wings_runtime::{
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig, SchedulerSupervisor,
    StackPool,
};

type Extensions = [std::sync::Arc<dyn wings_runtime::AsyncHostCapability>];

use crate::cli::{
    self, args as cli_args, drivers::Drivers, io as cli_io, report as cli_report,
    serve as cli_serve,
};

pub fn execute(embedded: Option<cli_args::Embedded>, extensions: &Extensions) -> u8 {
    execute_linked(embedded, extensions, Drivers::full())
}

pub fn execute_linked(
    embedded: Option<cli_args::Embedded>,
    extensions: &Extensions,
    drivers: Drivers,
) -> u8 {
    let limits = Resources {
        bytes: 16 << 20,
        processes: 1,
        messages: 0,
        requests: 0,
    };
    let runtime = match ResourceAccount::runtime_accounted(limits) {
        Ok(runtime) => runtime,
        Err(_) => {
            cli_report::startup_failed();
            return 1;
        }
    };
    let mut reporter = match cli_report::Reporter::new(&runtime) {
        Ok(reporter) => reporter,
        Err(_) => {
            cli_report::startup_failed();
            return 1;
        }
    };
    match start(&runtime, &mut reporter, embedded, extensions, drivers) {
        Ok(code) => code,
        Err(error) => {
            reporter.report(format_args!("wings-runtime: {error}"));
            1
        }
    }
}

fn start(
    runtime: &ResourceAccount,
    reporter: &mut cli_report::Reporter,
    embedded: Option<cli_args::Embedded>,
    extensions: &Extensions,
    drivers: Drivers,
) -> Result<u8, String> {
    let limits = runtime.limit();
    let tenant = runtime.tenant_accounted(limits)?;
    let account = tenant.process_accounted(limits)?;
    let startup = match cli_args::Startup::new(&account, embedded) {
        Ok(startup) => startup,
        Err(error) => {
            reporter.report(format_args!("{error}"));
            return Ok(2);
        }
    };
    match startup.command() {
        cli_args::Command::Help => {
            reporter
                .help(embedded.is_some())
                .map_err(|error| error.to_string())?;
        }
        cli_args::Command::Inspect { addr, token, json } => {
            cli::inspect::run(*addr, token.as_deref(), *json)?;
        }
        cli_args::Command::Run {
            directory,
            max_steps,
            heap_records,
        } => {
            run(
                runtime,
                &tenant,
                &account,
                Path::new(directory),
                *max_steps,
                *heap_records,
            )?;
        }
        cli_args::Command::Serve {
            application,
            workers,
            max_spin,
            max_steps,
            heap_records,
            spawn_heaps,
            actors,
            messages,
            requests,
            transfer_budget,
            entry_instances,
            rpc,
            http_route,
            route_messages,
            listen,
            admin,
            inbound_max_sockets,
            io_workers,
            host_io,
            tcp_allow,
            store_dir,
            config_env,
            secrets_dir,
            virtual_time,
            hash_seed,
            trace_out,
            trace_capacity,
        } => {
            serve(
                &account,
                ServeConfig {
                    application,
                    workers: usize::from(*workers),
                    max_spin: *max_spin,
                    max_steps: *max_steps,
                    heap_records: *heap_records,
                    spawn_heaps,
                    actors: *actors,
                    messages: *messages,
                    requests: *requests,
                    transfer_budget: *transfer_budget,
                    entry_instances: *entry_instances,
                    rpc: rpc.as_deref(),
                    http_route: http_route.as_deref(),
                    route_messages: *route_messages,
                    listen: *listen,
                    admin: admin.as_ref(),
                    inbound_max_sockets: *inbound_max_sockets,
                    io_workers: usize::from(*io_workers),
                    host_io,
                    tcp_allow: tcp_allow.as_ref(),
                    store_dir: store_dir.as_deref().map(Path::new),
                    config_env: config_env.as_deref(),
                    secrets_dir: secrets_dir.as_deref().map(Path::new),
                    virtual_time: *virtual_time,
                    hash_seed: *hash_seed,
                    trace_out: trace_out.as_deref().map(Path::new),
                    trace_capacity: *trace_capacity,
                },
                extensions,
                drivers,
            )?;
        }
    }
    Ok(0)
}

struct ServeConfig<'a> {
    application: &'a cli_args::Application,
    workers: usize,
    max_spin: std::time::Duration,
    max_steps: u64,
    heap_records: Option<usize>,
    spawn_heaps: &'a [(String, usize)],
    actors: usize,
    messages: usize,
    requests: usize,
    transfer_budget: wings_runtime::MessageTransferBudget,
    entry_instances: usize,
    rpc: Option<&'a str>,
    http_route: Option<&'a str>,
    route_messages: Option<usize>,
    listen: Option<cli_args::Network>,
    admin: Option<&'a cli_args::AdminConfig>,
    inbound_max_sockets: usize,
    io_workers: usize,
    host_io: &'a [String],
    tcp_allow: Option<&'a wings_runtime::OutboundTcpPolicy>,
    store_dir: Option<&'a Path>,
    config_env: Option<&'a [String]>,
    secrets_dir: Option<&'a Path>,
    virtual_time: bool,
    hash_seed: Option<u64>,
    trace_out: Option<&'a Path>,
    trace_capacity: usize,
}

fn select_listener(
    listen: Option<cli_args::Network>,
    drivers: &Drivers,
) -> Result<Option<crate::cli::drivers::Listener>, String> {
    listen
        .map(|network| match network.endpoint {
            cli_args::ListenEndpoint::Http(_) => drivers
                .http
                .ok_or_else(|| "HTTP listener not linked; build with --listen http".to_string()),
            cli_args::ListenEndpoint::Tcp(_) => drivers
                .tcp
                .ok_or_else(|| "TCP listener not linked; build with --listen tcp".to_string()),
        })
        .transpose()
}

fn check_linked_capabilities(host_io: &[String], drivers: &Drivers) -> Result<(), String> {
    for name in host_io {
        if (name == crate::TCP_IO_CAPABILITY && drivers.host.scheduler.network.is_none())
            || (name == crate::TCP_LISTEN_CAPABILITY && drivers.host.scheduler.inbound.is_none())
            || (matches!(name.as_str(), "clock.now_ms" | "clock.monotonic_ms")
                && drivers.host.scheduler.clock.is_none())
            || (name == crate::RANDOM_CAPABILITY && drivers.host.scheduler.random.is_none())
            || (name == crate::LOG_CAPABILITY && drivers.host.log.is_none())
        {
            return Err(format!("host capability {name} not linked"));
        }
    }
    Ok(())
}

fn serve(
    cli_account: &ResourceAccount,
    config: ServeConfig<'_>,
    extensions: &Extensions,
    drivers: Drivers,
) -> Result<(), String> {
    let ServeConfig {
        application,
        workers,
        max_spin,
        max_steps,
        heap_records,
        spawn_heaps,
        actors,
        messages,
        requests,
        transfer_budget,
        entry_instances,
        rpc,
        http_route,
        route_messages,
        listen,
        admin,
        inbound_max_sockets,
        io_workers,
        host_io,
        tcp_allow,
        store_dir,
        config_env,
        secrets_dir,
        virtual_time,
        hash_seed,
        trace_out,
        trace_capacity,
    } = config;
    let listener = select_listener(listen, &drivers)?;
    check_linked_capabilities(host_io, &drivers)?;
    let actor_cap = actors as u64;
    let inbound_slots = if host_io
        .iter()
        .any(|name| name == crate::TCP_LISTEN_CAPABILITY)
    {
        inbound_max_sockets as u64
    } else {
        0
    };
    let app_limits = Resources {
        bytes: (256u64 << 20)
            .max(actor_cap.saturating_mul(2048))
            .max(inbound_slots * 16_384),
        processes: actor_cap,
        messages: 4096u64.max(actor_cap.saturating_mul(16)).max(inbound_slots),
        requests: requests as u64,
    };
    let app_runtime = ResourceAccount::runtime_accounted(app_limits)?;
    let app_tenant = app_runtime.tenant_accounted(app_limits)?;
    let (modules, entry_idx) = match application {
        // SAFETY: Linked actor entries were compiled and linked directly into this executable by `wings build-exe`.
        cli_args::Application::Embedded(data) => unsafe {
            ScalarModule::load_linked_accounted(
                data.manifest,
                data.actors,
                data.image_bytes,
                &app_runtime,
            )?
        },
        // SAFETY: CLI `--trusted` contract guarantees `directory` holds a trusted Wings artifact.
        cli_args::Application::Directory(directory) => unsafe {
            ScalarModule::load_bundle_accounted(Path::new(directory), &app_runtime)?
        },
    };
    let effective_trace_capacity = if trace_capacity > 0 {
        trace_capacity
    } else if trace_out.is_some() {
        4096
    } else {
        0
    };
    let config = SchedulerConfig {
        workers,
        max_spin,
        capacity: actors,
        requests,
        inbound_max_sockets,
        io_workers,
        virtual_time,
        map_hash_seed: hash_seed.or(virtual_time.then_some(0)),
        trace_capacity: effective_trace_capacity,
        transfer_budget,
        ..SchedulerConfig::with_drivers(drivers.host.scheduler)
    };
    let entry_module = &modules[entry_idx];
    for (name, _) in spawn_heaps {
        if !modules
            .iter()
            .any(|module| module.manifest().process == *name)
        {
            return Err(format!("unknown --spawn-heap actor {name}"));
        }
    }
    let allowlist = cli_serve::RpcAllowlist::select(rpc, entry_module)?;
    let route = if listen
        .is_some_and(|network| matches!(network.endpoint, cli_args::ListenEndpoint::Http(_)))
    {
        cli_serve::HttpRoute::select(http_route, entry_module, &modules, cli_account)?
    } else {
        None
    };
    if route.is_some() && entry_instances > 1 && !listen.is_some_and(|network| network.keyed) {
        return Err("multiple routed entries require --http-partition first-int".into());
    }
    if route_messages.is_some() && route.is_none() {
        return Err("--route-messages requires an HTTP route".into());
    }
    let actor_limits = Resources {
        bytes: 16 << 20,
        processes: 256,
        messages: messages as u64,
        requests: requests as u64,
    };
    let heap = entry_module
        .manifest()
        .uses_heap
        .then_some(heap_records.unwrap_or(256));
    let store = if let Some(path) = store_dir {
        let open = drivers.host.store.ok_or("io.store not linked")?;
        Some(open(path).map_err(|error| format!("--store-dir: {error}"))?)
    } else {
        None
    };
    let config_cap = if config_env.is_some() || secrets_dir.is_some() {
        let load = drivers.host.config.ok_or("config.get not linked")?;
        Some(load(config_env, secrets_dir)?)
    } else {
        None
    };
    let routed = route.as_ref().map(|route| route.target).zip(route_messages);
    let grants = |handle: &wings_runtime::SchedulerHandle| -> Result<(), String> {
        let mut names = std::collections::HashSet::new();
        for extension in extensions {
            let name = extension.name();
            if matches!(
                name,
                wings_runtime::TCP_IO_CAPABILITY
                    | wings_runtime::TCP_LISTEN_CAPABILITY
                    | wings_runtime::STORE_CAPABILITY
                    | "clock.now_ms"
                    | "clock.monotonic_ms"
                    | wings_runtime::RANDOM_CAPABILITY
                    | wings_runtime::CONFIG_CAPABILITY
                    | crate::LOG_CAPABILITY
            ) || !names.insert(name)
            {
                return Err(format!("reserved or duplicate extension: {name}"));
            }
            handle.register_async_capability(extension.clone());
            handle.grant_default_capability(name);
        }
        if let Some(store) = store {
            handle.register_async_capability(store);
            handle.grant_default_capability(wings_runtime::STORE_CAPABILITY);
        }
        if let Some(config_cap) = config_cap {
            handle.register_host_capability(config_cap);
            handle.grant_default_capability(wings_runtime::CONFIG_CAPABILITY);
        }
        if let Some(policy) = tcp_allow {
            handle.set_outbound_tcp_policy(policy.clone())?;
        }
        for capability in host_io {
            if capability == crate::LOG_CAPABILITY {
                let create = drivers.host.log.ok_or("log driver not linked")?;
                handle.register_async_capability(create());
            }
            if capability.starts_with("native.") || capability.starts_with("port.") {
                let requested = capability.split('=').next().unwrap_or_default();
                if !modules.iter().any(|module| {
                    module
                        .manifest()
                        .capabilities
                        .iter()
                        .any(|(name, asynchronous)| *asynchronous && name == requested)
                }) {
                    return Err(format!("application does not require {requested}"));
                }
                let directory = match application {
                    cli_args::Application::Directory(path) => Some(Path::new(path)),
                    cli_args::Application::Embedded(_) => None,
                };
                let create = drivers.host.port.ok_or("process port not linked")?;
                let config = create(capability, directory)?;
                let name = config.name.clone();
                handle.register_port(config)?;
                handle.grant_default_capability(&name);
                continue;
            }
            handle.grant_default_capability(capability);
        }
        for module in &modules {
            handle.validate_capabilities(module)?;
            let records = spawn_heaps
                .iter()
                .find(|(name, _)| *name == module.manifest().process)
                .map(|(_, records)| *records);
            let mut policy = wings_runtime::ActorSpawnPolicy {
                heap_records: records,
                limits: None,
                outbound_tcp_policy: None,
            };
            if let Some((target, quota)) = routed
                && std::ptr::eq(target, module)
            {
                policy.limits = Some(Resources {
                    messages: quota as u64,
                    ..wings_runtime::ActorSpawnPolicy::bounded_child_limits(actor_limits)
                });
            }
            if module
                .manifest()
                .capabilities
                .iter()
                .any(|(name, asynchronous)| {
                    *asynchronous && name == wings_runtime::TCP_LISTEN_CAPABILITY
                })
            {
                policy.heap_records = records.or(heap_records).or(Some(256));
                policy.limits = Some(Resources {
                    bytes: 16 << 20,
                    messages: (messages as u64).min(1024),
                    requests: (requests as u64).min(1024),
                    ..wings_runtime::ActorSpawnPolicy::bounded_child_limits(actor_limits)
                });
            }
            if policy.heap_records.is_some() || policy.limits.is_some() {
                handle.set_actor_policy(module, policy)?;
            }
        }
        Ok(())
    };
    let Some((network, serve_network)) = listen.zip(listener) else {
        let scheduler = Scheduler::new(&app_tenant, config)?;
        let handle = scheduler.handle();
        let _admin_server = admin
            .map(|cfg| cli_serve::AdminServer::start(cfg, handle.clone(), None))
            .transpose()?;
        handle.register_modules(&modules)?;
        grants(&handle)?;
        let pid = match heap {
            Some(records) => handle.spawn_with_heap(entry_module, actor_limits, records)?,
            None => handle.spawn(entry_module, actor_limits)?,
        };
        let result = cli_serve::serve_stdio(
            cli_account,
            entry_module,
            pid,
            allowlist,
            &handle,
            max_steps,
        );
        if let Some(path) = trace_out
            && let Some(trace) = handle.trace_snapshot()
        {
            let json = serde_json::to_vec(&trace).map_err(|e| format!("serialize trace: {e}"))?;
            std::fs::write(path, json)
                .map_err(|e| format!("write trace {}: {e}", path.display()))?;
        }
        return result;
    };
    let run = |supervisor: &mut SchedulerSupervisor,
               local: Option<&mut wings_runtime::LocalWorker>| {
        let handle = supervisor.handle();
        let _admin_server = admin
            .map(|cfg| cli_serve::AdminServer::start(cfg, handle.clone(), None))
            .transpose()?;
        let admin_addr = _admin_server.as_ref().map(cli_serve::AdminServer::addr);
        handle.register_modules(&modules)?;
        grants(&handle)?;
        serve_network(cli_serve::NetworkServeRequest {
            network,
            admin_addr,
            tenant: &app_tenant,
            module: entry_module,
            instances: entry_instances,
            limits: actor_limits,
            heap,
            allowlist,
            route,
            supervisor,
            local,
            max_steps,
        })
    };
    if network.local {
        SchedulerSupervisor::run_local(&app_tenant, config, entry_instances, |supervisor, local| {
            run(supervisor, Some(local))
        })
    } else {
        let mut supervisor =
            SchedulerSupervisor::with_child_capacity(&app_tenant, config, entry_instances)?;
        run(&mut supervisor, None)
    }
}

fn run(
    runtime: &ResourceAccount,
    tenant: &ResourceAccount,
    account: &ResourceAccount,
    directory: &Path,
    max_steps: u64,
    heap_records: Option<usize>,
) -> Result<(), String> {
    let pool = StackPool::new_accounted(tenant, 1, 0)?.for_process(account)?;
    // SAFETY: CLI `run --trusted` contract guarantees `directory` holds a trusted Wings artifact.
    let module = unsafe { ScalarModule::load_accounted(directory, runtime) }?;
    if let Some((name, _)) = module.manifest().capabilities.first() {
        return Err(format!(
            "{} needs {name}; use serve with an explicit host grant",
            module.manifest().process
        ));
    }
    let mut adapter = cli::Adapter::new(account)?;
    let mut stdio = cli_io::Stdio::new(account)?;
    // Heap-using modules must never execute without a heap: codegen null-checks
    // the heap callback and would surface the misleading INVALID_CONTROL status.
    // Provision the bounded default automatically, matching language `spawn`.
    let capacity = if module.manifest().uses_heap {
        Some(heap_records.unwrap_or(256))
    } else {
        heap_records
    };
    let mut process = match capacity {
        None => module.instantiate_in_pool(&pool)?,
        Some(capacity) => module.instantiate_with_heap(&pool, account, capacity)?,
    };
    let (reader, writer) = stdio.streams();
    while let Some(request) = adapter.read_request(reader)? {
        let handler = process.module().handler(request.message.as_str())?;
        let schema = handler.schema();
        let arguments = request.arguments.scalars(&schema.parameters)?;
        let reply = process.invoke_value(
            &handler,
            &arguments[..schema.parameters.len()],
            max_steps,
            adapter.cancellation(),
        )?;
        adapter.write_reply_value(writer, reply.as_ref())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn network(endpoint: cli_args::ListenEndpoint) -> cli_args::Network {
        cli_args::Network {
            endpoint,
            reactors: 1,
            connections: cli_args::ConnectionLimits::default(),
            keyed: false,
            local: false,
        }
    }

    #[test]
    fn linked_listeners_and_host_capabilities_stay_independent() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let http = network(cli_args::ListenEndpoint::Http(addr));
        let tcp = network(cli_args::ListenEndpoint::Tcp(addr));

        let empty = Drivers::default();
        assert!(select_listener(None, &empty).unwrap().is_none());
        assert!(
            select_listener(Some(http), &empty)
                .unwrap_err()
                .contains("not linked")
        );
        assert!(
            select_listener(Some(tcp), &empty)
                .unwrap_err()
                .contains("not linked")
        );

        let mut http_only = Drivers::default();
        http_only.http_listener();
        assert!(select_listener(Some(http), &http_only).unwrap().is_some());
        assert!(
            select_listener(Some(tcp), &http_only)
                .unwrap_err()
                .contains("not linked")
        );
        assert!(http_only.host.scheduler.network.is_none());
        assert!(http_only.host.scheduler.inbound.is_none());
        assert!(
            check_linked_capabilities(&[crate::TCP_IO_CAPABILITY.to_string()], &http_only)
                .unwrap_err()
                .contains("not linked")
        );

        let mut outbound_only = Drivers::default();
        outbound_only.outbound();
        assert!(
            check_linked_capabilities(&[crate::TCP_IO_CAPABILITY.to_string()], &outbound_only)
                .is_ok()
        );
        assert!(
            check_linked_capabilities(&[crate::TCP_LISTEN_CAPABILITY.to_string()], &outbound_only)
                .unwrap_err()
                .contains("not linked")
        );
        assert!(
            check_linked_capabilities(&[crate::RANDOM_CAPABILITY.to_string()], &outbound_only)
                .unwrap_err()
                .contains("not linked")
        );
        assert!(outbound_only.host.config.is_none());

        let mut rand_and_cfg = Drivers::default();
        rand_and_cfg.random();
        rand_and_cfg.config();
        assert!(
            check_linked_capabilities(&[crate::RANDOM_CAPABILITY.to_string()], &rand_and_cfg)
                .is_ok()
        );
        assert!(rand_and_cfg.host.config.is_some());
        assert!(select_listener(Some(http), &outbound_only).is_err());
    }
}
