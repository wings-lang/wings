use std::sync::atomic::AtomicU32;

use wings_abi::{
    HEAP_BYTES_SLICE, HEAP_CONCAT_BYTES, HEAP_FILL_BYTES, HEAP_MAP_CONTAINS, HEAP_MAP_EMPTY,
    HEAP_MAP_GET, HEAP_MAP_KEY_AT, HEAP_MAP_LEN, HEAP_MAP_REMOVE, HEAP_MAP_SET, HEAP_MAP_VAL_AT,
    HEAP_STRING_LITERAL, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_BYTES, STATUS_INVALID_ROOT,
    STATUS_OK, ScalarContext, ShadowFrame, ValueType,
};

use crate::aot_heap::{AotHeap, heap_call};
use crate::heap::map::{MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF};
use crate::{ResourceAccount, Resources};

struct TestHeap<'a> {
    heap: &'a mut Box<AotHeap>,
    ctx: ScalarContext,
}

impl<'a> TestHeap<'a> {
    fn new(heap: &'a mut Box<AotHeap>, control: &'a AtomicU32) -> Self {
        let mut ctx = ScalarContext {
            control: control as *const AtomicU32,
            remaining_steps: 100_000,
            slice_remaining: 100_000,
            slow_path: None,
            data: std::ptr::null_mut(),
            stack_limit: 0,
            roots: std::ptr::null(),
            heap_call: Some(heap_call),
            heap_data: std::ptr::null_mut(),
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            heap_inline_reuses: 0,
            heap_empty_list: 0,
            self_pid: 0,
            effect_call: None,
            output: wings_abi::ScalarOutput::default(),
            fault_stack: wings_abi::FaultStack::default(),
        };
        heap.sync_to_context(&mut ctx);
        Self { heap, ctx }
    }

    fn call_scalar(&mut self, op: u32, arg: u64) -> (u32, u64) {
        let mut out = 0u64;
        self.ctx.heap_data = std::ptr::from_mut(&mut **self.heap).cast();
        // SAFETY: `self.ctx.heap_data` points exclusively to `self.heap` for this call,
        // `self.ctx.control` outlives `Self`, and `out` is a writable output slot.
        let status = unsafe { heap_call(&mut self.ctx, op, arg, &mut out) };
        self.ctx.heap_data = std::ptr::null_mut();
        (status, out)
    }

    fn call_triple(&mut self, op: u32, args: [i64; 3]) -> (u32, u64) {
        let mut out = 0u64;
        self.ctx.heap_data = std::ptr::from_mut(&mut **self.heap).cast();
        // SAFETY: `self.ctx.heap_data` points exclusively to `self.heap`, `args` is a live
        // stack `[i64; 3]` for triple-arg heap ops, and `out` is writable.
        let status =
            unsafe { heap_call(&mut self.ctx, op, args.as_ptr() as usize as u64, &mut out) };
        self.ctx.heap_data = std::ptr::null_mut();
        (status, out)
    }

    fn make_string(&mut self, text: &str) -> u64 {
        let (status, r) = self.call_triple(
            HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        );
        assert_eq!(status, STATUS_OK);
        r
    }

    fn commit_typed(&mut self, ty: ValueType, value: i64) {
        self.heap.commit_typed(ty, value).unwrap();
        self.heap.sync_to_context(&mut self.ctx);
    }

    fn with_roots<R>(&mut self, roots: &[u64], f: impl FnOnce(&mut Self) -> R) -> R {
        let frame = ShadowFrame {
            previous: self.ctx.roots,
            slots: roots.as_ptr(),
            count: roots.len(),
        };
        self.ctx.roots = &frame;
        let result = f(self);
        self.ctx.roots = frame.previous;
        result
    }
}

#[test]
fn persistent_int_map_preserves_old_snapshots_and_iterates_entries() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 64).unwrap();
    let control = AtomicU32::new(0);
    let mut harness = TestHeap::new(&mut heap, &control);

    let (st, m0) = harness.call_scalar(HEAP_MAP_EMPTY, 0);
    assert_eq!(st, STATUS_OK);
    assert_eq!(harness.call_scalar(HEAP_MAP_LEN, m0), (STATUS_OK, 0));

    let (st, m1) = harness.call_triple(HEAP_MAP_SET, [m0 as i64, 10, 100]);
    assert_eq!(st, STATUS_OK);
    let (st, m2) = harness.call_triple(HEAP_MAP_SET, [m1 as i64, 20, 200]);
    assert_eq!(st, STATUS_OK);
    let (st, m3) = harness.call_triple(HEAP_MAP_SET, [m2 as i64, 10, 999]);
    assert_eq!(st, STATUS_OK);
    let (st, m4) = harness.call_triple(HEAP_MAP_REMOVE, [m3 as i64, 20, 0]);
    assert_eq!(st, STATUS_OK);

    // Old snapshots stay completely unchanged.
    assert_eq!(harness.call_scalar(HEAP_MAP_LEN, m0), (STATUS_OK, 0));
    assert_eq!(harness.call_scalar(HEAP_MAP_LEN, m1), (STATUS_OK, 1));
    assert_eq!(
        harness.call_triple(HEAP_MAP_GET, [m1 as i64, 10, 0]),
        (STATUS_OK, 100)
    );
    assert_eq!(
        harness.call_triple(HEAP_MAP_CONTAINS, [m1 as i64, 20, 0]),
        (STATUS_OK, 0)
    );
    assert_eq!(harness.call_scalar(HEAP_MAP_LEN, m2), (STATUS_OK, 2));
    assert_eq!(
        harness.call_triple(HEAP_MAP_GET, [m2 as i64, 10, 0]),
        (STATUS_OK, 100)
    );
    assert_eq!(
        harness.call_triple(HEAP_MAP_GET, [m3 as i64, 10, 0]),
        (STATUS_OK, 999)
    );
    assert_eq!(harness.call_scalar(HEAP_MAP_LEN, m4), (STATUS_OK, 1));
    assert_eq!(
        harness.call_triple(HEAP_MAP_CONTAINS, [m4 as i64, 20, 0]),
        (STATUS_OK, 0)
    );

    // Snapshot iteration visits all entries in m2.
    let mut pairs = Vec::new();
    for idx in 0..2 {
        let (ks, k) = harness.call_triple(HEAP_MAP_KEY_AT, [m2 as i64, idx, 0]);
        let (vs, v) = harness.call_triple(HEAP_MAP_VAL_AT, [m2 as i64, idx, 0]);
        assert_eq!(ks, STATUS_OK);
        assert_eq!(vs, STATUS_OK);
        pairs.push((k as i64, v as i64));
    }
    pairs.sort_unstable();
    assert_eq!(pairs, vec![(10, 100), (20, 200)]);

    // Full refund on drop.
    drop(heap);
    drop(account);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_keyed_ref_valued_map_retains_entries_across_gc_and_refunds_on_collect() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 64).unwrap();
    let control = AtomicU32::new(0);
    let mut harness = TestHeap::new(&mut heap, &control);

    let flags = u64::from(MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF);
    let (st, m0) = harness.call_scalar(HEAP_MAP_EMPTY, flags);
    assert_eq!(st, STATUS_OK);
    let k1 = harness.make_string("alpha");
    let v1 = harness.make_string("first-value");
    let (st, m1) = harness.call_triple(HEAP_MAP_SET, [m0 as i64, k1 as i64, v1 as i64]);
    assert_eq!(st, STATUS_OK);

    // Commit m1 as actor state; k1 and v1 are NOT directly rooted, only reachable via m1.
    harness.commit_typed(ValueType::MapRef(0), m1 as i64);
    let (st, _) = harness.call_scalar(wings_abi::HEAP_COLLECT, 0);
    assert_eq!(st, STATUS_OK);

    // Lookup with a freshly allocated equal string must match by content.
    let k1_copy = harness.make_string("alpha");
    assert_ne!(k1_copy, k1);
    harness.with_roots(&[k1_copy], |h| {
        assert_eq!(
            h.call_triple(HEAP_MAP_CONTAINS, [m1 as i64, k1_copy as i64, 0]),
            (STATUS_OK, 1)
        );
        let (st, got) = h.call_triple(HEAP_MAP_GET, [m1 as i64, k1_copy as i64, 0]);
        assert_eq!(st, STATUS_OK);
        assert_eq!(got, v1);
    });

    // Overwriting state with an empty map lets GC reclaim the old map and its strings.
    let (st, empty) = harness.call_scalar(HEAP_MAP_EMPTY, flags);
    assert_eq!(st, STATUS_OK);
    harness.commit_typed(ValueType::MapRef(0), empty as i64);
    let (st, _) = harness.call_scalar(wings_abi::HEAP_COLLECT, 0);
    assert_eq!(st, STATUS_OK);
    assert_eq!(heap.stats().allocated, 1);

    drop(heap);
    drop(account);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn map_quota_exhaustion_fails_cleanly_leaving_old_snapshot_intact() {
    let limits = Resources {
        bytes: 4096,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 32).unwrap();
    let control = AtomicU32::new(0);
    let mut harness = TestHeap::new(&mut heap, &control);

    let (st, mut current) = harness.call_scalar(HEAP_MAP_EMPTY, 0);
    assert_eq!(st, STATUS_OK);
    harness.commit_typed(ValueType::MapRef(0), current as i64);

    let mut hit_exhausted = false;
    let mut inserted = 0i64;
    for key in 0..200i64 {
        let (st, next) = harness.call_triple(HEAP_MAP_SET, [current as i64, key, key * 2]);
        if st == STATUS_HEAP_EXHAUSTED {
            hit_exhausted = true;
            break;
        }
        assert_eq!(st, STATUS_OK);
        current = next;
        harness.commit_typed(ValueType::MapRef(0), current as i64);
        inserted += 1;
    }
    assert!(
        hit_exhausted,
        "expected tight byte quota to reject map growth"
    );
    assert_eq!(
        harness.call_scalar(HEAP_MAP_LEN, current),
        (STATUS_OK, inserted as u64)
    );
    for key in 0..inserted {
        assert_eq!(
            harness.call_triple(HEAP_MAP_GET, [current as i64, key, 0]),
            (STATUS_OK, (key * 2) as u64)
        );
    }
    drop(heap);
    drop(account);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn bytes_slice_and_concat_enforce_bounds_and_max_cap() {
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 32).unwrap();
    let control = AtomicU32::new(0);
    let mut harness = TestHeap::new(&mut heap, &control);

    let (st, a) = harness.call_triple(HEAP_FILL_BYTES, [10, 65, 0]);
    assert_eq!(st, STATUS_OK);
    let (st, b) = harness.call_triple(HEAP_FILL_BYTES, [6, 66, 0]);
    assert_eq!(st, STATUS_OK);

    // Valid slice & concat.
    let (st, sliced) = harness.call_triple(HEAP_BYTES_SLICE, [a as i64, 2, 4]);
    assert_eq!(st, STATUS_OK);
    let (st, joined) = harness.call_triple(HEAP_CONCAT_BYTES, [sliced as i64, b as i64, 0]);
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        harness.call_triple(wings_abi::HEAP_BYTES_LEN, [joined as i64, 0, 0]),
        (STATUS_OK, 10)
    );
    assert_eq!(
        harness.call_triple(wings_abi::HEAP_BYTE_AT, [joined as i64, 0, 0]),
        (STATUS_OK, 65)
    );
    assert_eq!(
        harness.call_triple(wings_abi::HEAP_BYTE_AT, [joined as i64, 4, 0]),
        (STATUS_OK, 66)
    );

    // Out-of-bounds slice.
    assert_eq!(
        harness.call_triple(HEAP_BYTES_SLICE, [a as i64, -1, 2]).0,
        STATUS_INVALID_BYTES
    );
    assert_eq!(
        harness.call_triple(HEAP_BYTES_SLICE, [a as i64, 8, 5]).0,
        STATUS_INVALID_BYTES
    );

    // Concat above 64 KiB succeeds within the 4 MiB runtime ceiling.
    let (st, big1) = harness.call_triple(HEAP_FILL_BYTES, [40_000, 1, 0]);
    assert_eq!(st, STATUS_OK);
    let (st, big2) = harness.call_triple(HEAP_FILL_BYTES, [30_000, 2, 0]);
    assert_eq!(st, STATUS_OK);
    let (st, mid_joined) = harness.call_triple(HEAP_CONCAT_BYTES, [big1 as i64, big2 as i64, 0]);
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        harness.call_triple(wings_abi::HEAP_BYTES_LEN, [mid_joined as i64, 0, 0]),
        (STATUS_OK, 70_000)
    );

    // Concat exceeding the 4 MiB ceiling fails cleanly.
    let (st, half1) = harness.call_triple(HEAP_FILL_BYTES, [2_100_000, 1, 0]);
    assert_eq!(st, STATUS_OK);
    let (st, half2) = harness.call_triple(HEAP_FILL_BYTES, [2_100_000, 2, 0]);
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        harness
            .call_triple(HEAP_CONCAT_BYTES, [half1 as i64, half2 as i64, 0])
            .0,
        STATUS_INVALID_BYTES
    );
    assert_eq!(
        harness.call_triple(HEAP_MAP_GET, [a as i64, 0, 0]).0,
        STATUS_INVALID_ROOT
    );

    drop(heap);
    drop(account);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn state_record_layout_allows_request_id_while_user_record_rejects_it() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let state_record = wings_abi::RecordSchema {
        name: "$State".into(),
        fields: vec![
            ("worker".into(), ValueType::Pid),
            ("inflight".into(), ValueType::RequestId),
        ],
    };
    assert!(AotHeap::new_with_records(&account, 16, &[state_record]).is_ok());
    let user_record = wings_abi::RecordSchema {
        name: "BadUser".into(),
        fields: vec![("inflight".into(), ValueType::RequestId)],
    };
    assert!(AotHeap::new_with_records(&account, 16, &[user_record]).is_err());
}
