//! P1-2 acceptance tests: segmented `IoBuf` limits/compaction/dedup,
//! cross-segment short vectored writes and bounded TLS chunked writes,
//! first-send vs repeated-fanout zero-copy comparison, slow-client backpressure
//! with inflight write ceilings, and full lifecycle cleanup across completion,
//! timeout, cancellation, peer disconnect, and actor exit.

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use wings_abi::{
    EFFECT_ASYNC_HOSTCALL, EffectRequest, HEAP_CONCAT_BYTES, HEAP_FILL_BYTES, HEAP_STRING_LITERAL,
    HandlerKind, STATUS_INVALID_CONTROL, STATUS_OK, ScalarContext, ScalarEntry, ScalarOutput,
    ShadowFrame, ValueType,
};
use wings_artifact::Handler;

use super::*;
use crate::heap::SharedBytes;
use crate::host::async_driver::NetworkRequest;
use crate::host::io_buf::{
    InflightWriteLimiter, IoBufBuilder, IoBufLimits, MAX_IO_BUF_SEGMENTS, TLS_COPY_CHUNK_BYTES,
    write_iobuf_chunked, write_iobuf_vectored,
};
use crate::host::tcp_io::Sessions;

fn patterned_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5) ^ usize::from(seed)) & 0xFF) as u8)
        .collect()
}

fn p99_micros(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() as f64) * 0.99).ceil() as usize;
    samples[idx.saturating_sub(1).min(samples.len() - 1)]
}

fn tcp_accounts(bytes: u64) -> (ResourceAccount, ResourceAccount, ResourceAccount) {
    let limits = Resources {
        bytes,
        processes: 8,
        messages: 32,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let actor = tenant.process_accounted(limits).unwrap();
    (runtime, tenant, actor)
}

#[test]
fn iobuf_limits_compaction_dedup_and_cursor_boundaries() {
    let (runtime, _tenant, actor) = tcp_accounts(8 << 20);
    let baseline = runtime.used();

    // 1. Segment ceiling (16 allowed, 17th rejected).
    let mut b = IoBufBuilder::new(IoBufLimits::for_hostcall());
    for i in 0..MAX_IO_BUF_SEGMENTS {
        b.push_bytes(&[i as u8]).unwrap();
    }
    assert!(matches!(
        b.push_bytes(&[0xFF]),
        Err(HostcallError::PayloadTooLarge)
    ));
    let full_seg_buf = b.build(&actor).unwrap();
    assert_eq!(full_seg_buf.segment_count(), MAX_IO_BUF_SEGMENTS);
    assert_eq!(full_seg_buf.len(), MAX_IO_BUF_SEGMENTS);
    drop(full_seg_buf);
    assert_eq!(runtime.used(), baseline);

    // 2. Max bytes & max retained backing bytes limits.
    let mut over_bytes = IoBufBuilder::new(IoBufLimits::custom(16, 100, 1024));
    over_bytes.push_bytes(&[1u8; 60]).unwrap();
    assert!(matches!(
        over_bytes.push_bytes(&[2u8; 41]),
        Err(HostcallError::PayloadTooLarge)
    ));

    let big_shared = SharedBytes::try_from_slice(&patterned_bytes(4096, 1)).unwrap();
    let mut over_retained = IoBufBuilder::new(IoBufLimits::custom(16, 8192, 2048));
    assert!(matches!(
        over_retained.push_shared_slice(big_shared.clone(), 0, 4096),
        Err(HostcallError::PayloadTooLarge)
    ));

    // 3. Deduplication: two disjoint slices of the SAME SharedBytes retain its
    //    backing length once and copy 0 bytes.
    let mut dedup = IoBufBuilder::new(IoBufLimits::custom(16, 8192, 8192));
    dedup
        .push_shared_slice(big_shared.clone(), 0, 2500)
        .unwrap();
    dedup
        .push_shared_slice(big_shared.clone(), 2500, 1596)
        .unwrap();
    let dedup_buf = dedup.build(&actor).unwrap();
    assert_eq!(dedup_buf.segment_count(), 2);
    assert_eq!(dedup_buf.len(), 4096);
    assert_eq!(dedup_buf.retained_backing_bytes(), 4096);
    assert_eq!(dedup_buf.owned_bytes(), 0);
    assert_eq!(big_shared.strong_count(), 3);
    drop(dedup_buf);
    assert_eq!(big_shared.strong_count(), 1);

    // 4. Tiny-slice compaction: slicing 64 B out of a 32 KiB SharedBytes compacts
    //    into Inline without retaining the 32 KiB backing!
    let huge = SharedBytes::try_from_slice(&patterned_bytes(32 * 1024, 9)).unwrap();
    let mut compact = IoBufBuilder::new(IoBufLimits::for_hostcall());
    compact.push_shared_slice(huge.clone(), 123, 64).unwrap();
    let compact_buf = compact.build(&actor).unwrap();
    assert_eq!(compact_buf.len(), 64);
    assert_eq!(compact_buf.retained_backing_bytes(), 0);
    assert_eq!(compact_buf.owned_bytes(), 64);
    assert_eq!(
        huge.strong_count(),
        1,
        "compacted tiny slice must not pin the 32 KiB SharedBytes backing"
    );
    drop(compact_buf);

    // 5. Cursor boundary stepping across 5 mixed segments.
    let s1 = SharedBytes::try_from_slice(&patterned_bytes(1024, 2)).unwrap();
    let s2 = SharedBytes::try_from_slice(&patterned_bytes(700, 3)).unwrap();
    let mut mixed = IoBufBuilder::new(IoBufLimits::for_hostcall());
    mixed.push_bytes(b"HEAD:").unwrap();
    mixed.push_shared_slice(s1.clone(), 0, 1024).unwrap();
    mixed.push_bytes(&[0xABu8; 100]).unwrap();
    mixed.push_shared_slice(s2.clone(), 0, 700).unwrap();
    mixed.push_bytes(b":TAIL").unwrap();
    let mixed_buf = mixed.build(&actor).unwrap();
    assert_eq!(mixed_buf.segment_count(), 5);
    assert_eq!(mixed_buf.len(), 5 + 1024 + 100 + 700 + 5);

    let mut expected = Vec::new();
    expected.extend_from_slice(b"HEAD:");
    expected.extend_from_slice(s1.as_slice());
    expected.extend_from_slice(&[0xABu8; 100]);
    expected.extend_from_slice(s2.as_slice());
    expected.extend_from_slice(b":TAIL");

    let mut cursor = mixed_buf.cursor();
    let mut reconstructed = Vec::new();
    let mut scratch = [0u8; 17];
    while !cursor.is_empty() {
        let before_rem = cursor.remaining();
        let n = cursor.copy_chunk(&mut scratch);
        assert!(n > 0);
        assert_eq!(cursor.remaining(), before_rem - n);
        reconstructed.extend_from_slice(&scratch[..n]);
    }
    assert_eq!(cursor.position(), (5, 0));
    assert_eq!(reconstructed, expected);

    // 6. InflightWriteLimiter enforces exact ceiling and refunds on drop.
    let limiter = InflightWriteLimiter::new(1024);
    assert_eq!(limiter.limit(), 1024);
    let g1 = limiter.try_acquire(600).unwrap();
    let g2 = limiter.try_acquire(424).unwrap();
    assert_eq!(limiter.current_bytes(), 1024);
    assert!(matches!(
        limiter.try_acquire(1),
        Err(HostcallError::ResourceExhausted(_))
    ));
    drop(g1);
    assert_eq!(limiter.current_bytes(), 424);
    drop(g2);
    assert_eq!(limiter.current_bytes(), 0);

    drop(mixed_buf);
    assert_eq!(runtime.used(), baseline);
}

/// Mock `AsyncWrite` that injects `Poll::Pending` backpressure and short
/// vectored writes (`1, 2, 3, 5, 7, 13, 29, 61` bytes) across segment
/// boundaries so every `(seg_index, seg_offset)` transition is exercised.
struct ShortVectoredWriter {
    out: Vec<u8>,
    steps: &'static [usize],
    step_idx: usize,
    pending_next: bool,
    vectored_calls: usize,
    multi_slice_calls: usize,
    return_zero: bool,
}

impl ShortVectoredWriter {
    fn new(steps: &'static [usize]) -> Self {
        Self {
            out: Vec::new(),
            steps,
            step_idx: 0,
            pending_next: true,
            vectored_calls: 0,
            multi_slice_calls: 0,
            return_zero: false,
        }
    }
}

impl AsyncWrite for ShortVectoredWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        panic!("write_iobuf_vectored must use poll_write_vectored");
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.pending_next {
            self.pending_next = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.pending_next = true;
        self.vectored_calls += 1;
        if bufs.len() >= 2 {
            self.multi_slice_calls += 1;
        }
        if self.return_zero {
            return Poll::Ready(Ok(0));
        }
        let max_take = self.steps[self.step_idx % self.steps.len()];
        self.step_idx += 1;
        let mut remaining = max_take;
        let mut written = 0usize;
        for slice in bufs {
            if remaining == 0 {
                break;
            }
            let take = slice.len().min(remaining);
            self.out.extend_from_slice(&slice[..take]);
            written += take;
            remaining -= take;
        }
        Poll::Ready(Ok(written))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Mock contiguous writer for `write_iobuf_chunked` (TLS path) enforcing
/// chunk ceiling (`<= TLS_COPY_CHUNK_BYTES`), short writes, and flush check.
struct ShortChunkedWriter {
    out: Vec<u8>,
    max_chunk_seen: usize,
    flushed: bool,
    step: usize,
    pending_next: bool,
}

impl AsyncWrite for ShortChunkedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.pending_next {
            self.pending_next = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.pending_next = true;
        self.max_chunk_seen = self.max_chunk_seen.max(buf.len());
        assert!(
            buf.len() <= TLS_COPY_CHUNK_BYTES,
            "TLS chunked writer received {} bytes > {TLS_COPY_CHUNK_BYTES}",
            buf.len()
        );
        let take = ((self.step * 97 + 13) % 511 + 1).min(buf.len());
        self.step += 1;
        self.out.extend_from_slice(&buf[..take]);
        Poll::Ready(Ok(take))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushed = true;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn iobuf_cross_segment_short_vectored_writes_and_tls_chunked_writes_are_exact() {
    let (runtime, _tenant, actor) = tcp_accounts(8 << 20);
    let baseline = runtime.used();

    let header = b"POST /ingest HTTP/1.1\r\nContent-Length: 49168\r\n\r\n";
    let body_a = SharedBytes::try_from_slice(&patterned_bytes(32 * 1024, 11)).unwrap();
    let mid = b"\r\n--boundary--\r\n";
    let body_b = SharedBytes::try_from_slice(&patterned_bytes(16 * 1024, 29)).unwrap();
    let trailer = b"\r\n0\r\n\r\n";

    let mut expected = Vec::new();
    expected.extend_from_slice(header);
    expected.extend_from_slice(body_a.as_slice());
    expected.extend_from_slice(mid);
    expected.extend_from_slice(body_b.as_slice());
    expected.extend_from_slice(trailer);

    let mut builder = IoBufBuilder::new(IoBufLimits::custom(16, 128 * 1024, 128 * 1024));
    builder.push_bytes(header).unwrap();
    builder
        .push_shared_slice(body_a.clone(), 0, body_a.len())
        .unwrap();
    builder.push_bytes(mid).unwrap();
    builder
        .push_shared_slice(body_b.clone(), 0, body_b.len())
        .unwrap();
    builder.push_bytes(trailer).unwrap();
    let buf = builder.build(&actor).unwrap();
    assert_eq!(buf.segment_count(), 5);
    assert_eq!(buf.len(), expected.len());
    assert_eq!(buf.owned_bytes(), header.len() + mid.len() + trailer.len());
    assert_eq!(buf.retained_backing_bytes(), body_a.len() + body_b.len());

    // 1. Cross-segment short vectored writes with Poll::Pending backpressure.
    let mut vw = ShortVectoredWriter::new(&[1, 2, 3, 5, 7, 13, 29, 61, 257]);
    write_iobuf_vectored(&mut vw, &buf).await.unwrap();
    assert!(vw.vectored_calls > 100);
    assert!(
        vw.multi_slice_calls > 0,
        "expected scatter-gather calls passing multiple IoSlices"
    );
    assert_eq!(
        vw.out.len(),
        expected.len(),
        "vectored short write byte count mismatch"
    );
    assert_eq!(
        vw.out, expected,
        "vectored short write byte-for-byte mismatch"
    );

    // 2. WriteZero fails cleanly.
    let mut zero_w = ShortVectoredWriter::new(&[1]);
    zero_w.return_zero = true;
    let err = write_iobuf_vectored(&mut zero_w, &buf).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WriteZero);

    // 3. Bounded TLS chunked writes across the same 5-segment IoBuf.
    let mut cw = ShortChunkedWriter {
        out: Vec::new(),
        max_chunk_seen: 0,
        flushed: false,
        step: 0,
        pending_next: true,
    };
    write_iobuf_chunked(&mut cw, &buf).await.unwrap();
    assert!(cw.flushed, "TLS chunked write must flush");
    assert_eq!(cw.max_chunk_seen, TLS_COPY_CHUNK_BYTES);
    assert_eq!(cw.out, expected, "TLS chunked write byte-for-byte mismatch");

    drop(buf);
    assert_eq!(body_a.strong_count(), 1);
    assert_eq!(body_b.strong_count(), 1);
    assert_eq!(runtime.used(), baseline);
}

// --- End-to-end actor fixtures for `io.tcp` first-send vs repeated-fanout and actor-exit ---

static ACTOR_IO_DONE: AtomicUsize = AtomicUsize::new(0);
static ACTOR_IO_LAST_STATUS: AtomicUsize = AtomicUsize::new(999);

unsafe extern "C" fn tcp_actor_init(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let fill = [0i64, 0, 0];
        let mut empty = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            fill.as_ptr() as usize as u64,
            &mut empty,
        );
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: empty as i64,
            reply: 0,
        };
    }
    STATUS_OK
}

// Handler 0: BuildFrame(header: bytes, body_len: int) -> total_len
unsafe extern "C" fn tcp_actor_build_frame(
    _state: i64,
    header_ref: i64,
    body_len: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and rooted `header_ref`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let fill_args = [body_len, 0x5Au8 as i64, 0];
        let mut body_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            fill_args.as_ptr() as usize as u64,
            &mut body_ref,
        );
        if status != STATUS_OK {
            return status;
        }
        let roots = [header_ref as u64, body_ref];
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: roots.as_ptr(),
            count: 2,
        };
        (*context).roots = &frame;
        let concat_args = [header_ref, body_ref as i64, 0];
        let mut combined = 0u64;
        let status = heap_call(
            context,
            HEAP_CONCAT_BYTES,
            concat_args.as_ptr() as usize as u64,
            &mut combined,
        );
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: combined as i64,
            reply: body_len,
        };
    }
    STATUS_OK
}

// Handler 1: SendFrame(timeout_ms: int) -> req_id
unsafe extern "C" fn tcp_actor_send_frame(
    state: i64,
    timeout_ms: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and rooted bytes `state`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let cap = b"io.tcp";
        let str_args = [cap.as_ptr() as usize as i64, cap.len() as i64, 0];
        let mut cap_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_LITERAL,
            str_args.as_ptr() as usize as u64,
            &mut cap_ref,
        );
        if status != STATUS_OK {
            return status;
        }
        let roots = [state as u64, cap_ref];
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: roots.as_ptr(),
            count: 2,
        };
        (*context).roots = &frame;
        let eff_args = [cap_ref as i64, state];
        let req = EffectRequest {
            operation: EFFECT_ASYNC_HOSTCALL,
            handler: 0,
            target: 0,
            callback: 2, // IoDone
            timeout_ms,
            arguments: eff_args.as_ptr(),
            count: 2,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
        };
        let mut req_id = 0i64;
        let status = effect_call(context, &req, &mut req_id);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: req_id,
        };
    }
    STATUS_OK
}

// Handler 2: IoDone(req, status, value: bytes)
unsafe extern "C" fn tcp_actor_io_done(
    state: i64,
    _req: i64,
    status: i64,
    _value: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    ACTOR_IO_LAST_STATUS.store(status as usize, Ordering::Release);
    ACTOR_IO_DONE.fetch_add(1, Ordering::AcqRel);
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        (*context).output = ScalarOutput { state, reply: 0 };
    }
    STATUS_OK
}

fn tcp_sender_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "TcpIoBufSender".into(),
        state: ValueType::BytesRef,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            Handler {
                public: true,
                source_line: None,
                name: "BuildFrame".into(),
                kind: HandlerKind::Request,
                parameters: vec![
                    ("header".into(), ValueType::BytesRef),
                    ("body_len".into(), ValueType::Int),
                ],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "SendFrame".into(),
                kind: HandlerKind::Request,
                parameters: vec![("timeout_ms".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: false,
                source_line: None,
                name: "IoDone".into(),
                kind: HandlerKind::Reply,
                parameters: vec![
                    ("req".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::BytesRef),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: Some(ValueType::BytesRef),
            },
        ],
        schemas: wings_abi::TypeSchemas::default(),
        uses_heap: true,
        capabilities: vec![(crate::TCP_IO_CAPABILITY.into(), true)],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: tcp_actor_init,
            entries: vec![
                tcp_actor_build_frame as ScalarEntry,
                tcp_actor_send_frame as ScalarEntry,
                tcp_actor_io_done as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

mod fanout;
