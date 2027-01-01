//! Managed SHA-256, HMAC-SHA-256, and constant-time byte equality over `HeapContext`.

use super::context::HeapContext;
use super::*;
use wings_stdlib::Runtime;
use wings_stdlib::crypto::{HmacKey, SHA256_LEN, Sha256, ct_xor_chunk};

const CRYPTO_CHUNK_BYTES: usize = 256;

fn reference(heap: &AotHeap, word: i64) -> Result<HeapRef, u32> {
    heap.heap
        .import_reference(word as u64)
        .map_err(|_| STATUS_INVALID_ROOT)
}

fn sha256(ctx: &mut HeapContext<'_>, source: HeapRef) -> Result<u64, u32> {
    let len = ctx
        .heap()
        .heap
        .bytes(source)
        .map_err(|_| STATUS_INVALID_ROOT)?
        .len();
    let mut hasher = Sha256::new();
    if len == 0 {
        ctx.checkpoint(true)?;
    } else {
        let mut offset = 0usize;
        while offset < len {
            ctx.checkpoint(true)?;
            let data = ctx
                .heap()
                .heap
                .bytes(source)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let end = (offset + CRYPTO_CHUNK_BYTES).min(len);
            hasher.update(&data[offset..end]);
            offset = end;
        }
    }
    let digest = hasher.finalize();
    let mut buf = ctx.acquire_buffer(SHA256_LEN)?;
    buf.as_mut_vec().extend_from_slice(&digest);
    ctx.commit_buffer(buf)
}

fn hmac_sha256(ctx: &mut HeapContext<'_>, source: HeapRef, key: HeapRef) -> Result<u64, u32> {
    let (data_len, key_len) = {
        let heap = ctx.heap();
        let data_len = heap
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        let key_len = heap.heap.bytes(key).map_err(|_| STATUS_INVALID_ROOT)?.len();
        (data_len, key_len)
    };

    let mut key_builder = HmacKey::new(key_len);
    if key_len == 0 {
        ctx.checkpoint(true)?;
    } else {
        let mut offset = 0usize;
        while offset < key_len {
            ctx.checkpoint(true)?;
            let key_bytes = ctx
                .heap()
                .heap
                .bytes(key)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let end = (offset + CRYPTO_CHUNK_BYTES).min(key_len);
            key_builder.update(&key_bytes[offset..end]);
            offset = end;
        }
    }

    let mut mac = key_builder.finish();
    if data_len == 0 {
        ctx.checkpoint(true)?;
    } else {
        let mut offset = 0usize;
        while offset < data_len {
            ctx.checkpoint(true)?;
            let data = ctx
                .heap()
                .heap
                .bytes(source)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let end = (offset + CRYPTO_CHUNK_BYTES).min(data_len);
            mac.update(&data[offset..end]);
            offset = end;
        }
    }

    let tag = mac.finalize();
    let mut buf = ctx.acquire_buffer(SHA256_LEN)?;
    buf.as_mut_vec().extend_from_slice(&tag);
    ctx.commit_buffer(buf)
}

fn constant_time_eq(ctx: &mut HeapContext<'_>, left: HeapRef, right: HeapRef) -> Result<u64, u32> {
    let (left_len, right_len) = {
        let heap = ctx.heap();
        let left_len = heap
            .heap
            .bytes(left)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        let right_len = heap
            .heap
            .bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        (left_len, right_len)
    };
    if left_len != right_len {
        ctx.checkpoint(true)?;
        return Ok(0);
    }
    if left_len == 0 {
        ctx.checkpoint(true)?;
        return Ok(1);
    }
    let mut diff: u8 = 0;
    let mut offset = 0usize;
    while offset < left_len {
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
        let a = heap.heap.bytes(left).map_err(|_| STATUS_INVALID_ROOT)?;
        let b = heap.heap.bytes(right).map_err(|_| STATUS_INVALID_ROOT)?;
        let end = (offset + CRYPTO_CHUNK_BYTES).min(left_len);
        diff |= ct_xor_chunk(&a[offset..end], &b[offset..end]);
        offset = end;
    }
    Ok(u64::from(diff == 0))
}

pub(super) fn call(
    ctx: &mut HeapContext<'_>,
    function: Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let source = reference(ctx.heap(), arguments[0])?;
    match function {
        Runtime::Sha256 => sha256(ctx, source),
        Runtime::HmacSha256 => {
            let key = reference(ctx.heap(), arguments[1])?;
            hmac_sha256(ctx, source, key)
        }
        Runtime::ConstantTimeEq => {
            let other = reference(ctx.heap(), arguments[1])?;
            constant_time_eq(ctx, source, other)
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}
