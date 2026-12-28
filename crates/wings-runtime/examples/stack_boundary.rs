use std::path::Path;
use std::sync::atomic::AtomicU32;

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult, Yielder};
use wings_abi::{STATUS_OK, STATUS_STACK_EXHAUSTED, ScalarContext, ScalarOutput};
use wings_artifact::Manifest;
use wings_runtime::ScalarModule;

fn stack_pointer() -> usize {
    let address: usize;
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: Reading `sp` into a register accesses no memory, leaves the
        // stack untouched, and preserves condition flags.
        unsafe {
            std::arch::asm!(
                "mov {}, sp",
                out(reg) address,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: Reading `rsp` into a register accesses no memory, leaves the
        // stack untouched, and preserves condition flags.
        unsafe {
            std::arch::asm!(
                "mov {}, rsp",
                out(reg) address,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
    address
}

unsafe extern "C" fn unexpected_slow_path(context: *mut ScalarContext) -> u32 {
    // SAFETY: Invoked only from `call_scalar_entry` in `verify`, where
    // `context` points to a live `ScalarContext` whose `data` points to the
    // coroutine-local `called: bool` exclusively accessible during this call.
    unsafe { *(*context).data.cast::<bool>() = true };
    STATUS_STACK_EXHAUSTED
}

fn verify(directory: &Path, name: &str, argument: i64, expected: i64) {
    let manifest = Manifest::read(directory).expect("matching ABI");
    let index = manifest
        .handlers
        .iter()
        .position(|handler| handler.name == name)
        .expect("handler");
    // SAFETY: `directory` is a trusted Wings artifact passed via `--trusted`
    // whose manifest was read above and whose entries honor the scalar ABI.
    let module = unsafe { ScalarModule::load_trusted(directory) }.expect("trusted module");
    let initializer = module.raw_initializer();
    let handler = module.raw_handler_entry(index).expect("handler");
    for (entry, reply) in [(initializer, 0), (handler, expected)] {
        for mode in 0..4 {
            let mut coroutine = Coroutine::with_stack(
                DefaultStack::new(256 * 1024).expect("guarded test stack"),
                move |_: &Yielder<(), ()>, ()| {
                    let control = AtomicU32::new(0);
                    let mut called = false;
                    let mut context = ScalarContext {
                        heap_slots: std::ptr::null_mut(),
                        heap_free_bits: std::ptr::null_mut(),
                        heap_capacity: 0,
                        heap_free_hint: 0,
                        heap_inline_allocs: 0,
                        heap_inline_reuses: 0,
                        heap_empty_list: 0,
                        self_pid: 0,
                        effect_call: None,
                        control: &control,
                        remaining_steps: 100_000,
                        slice_remaining: if mode == 3 { u64::MAX } else { 0 },
                        slow_path: Some(unexpected_slow_path),
                        data: std::ptr::addr_of_mut!(called).cast(),
                        stack_limit: match mode {
                            0 => 0,
                            1 => usize::MAX,
                            2 => stack_pointer() - 1024,
                            _ => stack_pointer() - 128 * 1024,
                        },
                        roots: std::ptr::null(),
                        heap_call: None,
                        heap_data: std::ptr::null_mut(),
                        output: ScalarOutput {
                            state: 71,
                            reply: 91,
                        },
                        fault_stack: wings_abi::FaultStack::default(),
                    };
                    // SAFETY: `entry` comes from the live `module`, `context`
                    // is exclusively borrowed with live `control` and `called`
                    // storage, and `mode == 3` leaves 128 KiB on this 256 KiB stack.
                    let status = unsafe {
                        wings_abi::call_scalar_entry(entry, 0, &[argument], &mut context)
                    };
                    let output = context.output;
                    (status, output, context.remaining_steps, called)
                },
            );
            let CoroutineResult::Return((status, output, remaining, called)) = coroutine.resume(())
            else {
                panic!("raw ABI entry must return");
            };
            assert!(!called);
            if mode == 3 {
                assert_eq!(status, STATUS_OK);
                assert_eq!(output.reply, reply);
                assert!(remaining < 100_000);
            } else {
                assert_eq!(status, STATUS_STACK_EXHAUSTED);
                assert_eq!((output.state, output.reply, remaining), (71, 91, 100_000));
            }
        }
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 3 && arguments[0] == "--trusted");
    verify(Path::new(&arguments[1]), "inc", 3, 3);
    verify(Path::new(&arguments[2]), "work", 2, 8384);
    println!(
        "Stack boundary verified: zero, wrapped/insufficient space and valid frames, no output or budget changes on rejection"
    );
}
