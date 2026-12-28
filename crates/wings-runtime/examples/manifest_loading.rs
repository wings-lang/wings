use std::path::Path;

use wings_runtime::{ResourceAccount, Resources, ScalarModule, StackPool};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() >= 3 && arguments[0] == "--trusted");
    assert_eq!((arguments.len() - 1) % 2, 0);
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
    let baseline = runtime.used();
    let mut accepted = 0;
    let mut rejected = 0;
    for pair in arguments[1..].as_chunks::<2>().0 {
        let path = Path::new(&pair[0]);
        let expected = pair[1].as_str();
        let fill = runtime
            .reserve(Resources {
                bytes: runtime.limit().bytes - baseline.bytes,
                ..Resources::default()
            })
            .unwrap();
        let full = runtime.used();
        // SAFETY: `path` is a trusted or intentionally malformed test-harness
        // artifact; `runtime` is full so admission fails before loading code.
        let error = unsafe { ScalarModule::load_accounted(path, &runtime) }
            .err()
            .unwrap();
        assert!(error.contains("resource_exhausted at Runtime account"));
        assert_eq!(runtime.used(), full);
        drop(fill);
        for _ in 0..2 {
            // SAFETY: `path` is a test-harness artifact passed via `--trusted`:
            // valid cases contain trusted Wings code, and negative cases fail
            // manifest validation before executing native code.
            let result = unsafe { ScalarModule::load_accounted(path, &runtime) };
            if expected == "ok" {
                let module = result.unwrap();
                let tenant = runtime.tenant_accounted(limits).unwrap();
                let account = tenant.process_accounted(limits).unwrap();
                let pool = StackPool::new_accounted(&tenant, 1, 0)
                    .unwrap()
                    .for_process(&account)
                    .unwrap();
                let mut process = module.instantiate_in_pool(&pool).unwrap();
                assert_eq!(process.invoke("inc", &[7]).unwrap(), Some(7));
                assert_eq!(process.invoke("get", &[]).unwrap(), Some(7));
                drop((process, pool, module, account, tenant));
                accepted += 1;
            } else {
                let error = result.err().unwrap();
                assert!(error.contains(expected), "{error}");
                rejected += 1;
            }
            assert_eq!(runtime.used(), baseline);
            // SAFETY: Same test-harness artifact as above; valid cases honor
            // the Wings ABI and negative cases fail manifest validation.
            let tools = unsafe { ScalarModule::load_trusted(path) };
            if expected == "ok" {
                drop(tools.unwrap());
            } else {
                let error = tools.err().unwrap();
                assert!(error.contains(expected), "{error}");
            }
            assert_eq!(runtime.used(), baseline);
        }
    }
    println!(
        "{{\"status\":\"ok\",\"accepted\":{accepted},\"rejected\":{rejected},\"bootstrap_bytes\":{},\"remaining_bytes\":{},\"resources_released\":true}}",
        baseline.bytes,
        runtime.used().bytes
    );
}
