// Capability word layout (always positive as an `i64`):
//
// | bits   | actor capability        | request capability       |
// |--------|-------------------------|--------------------------|
// | 63     | 0                       | 0                        |
// | 62     | 0                       | 1                        |
// | 50..62 | scheduler instance tag  | scheduler instance tag   |
// | ..50   | generation 29 / slot 21 | generation 36 / slot 14  |
//
// Actor slots get 21 bits so one scheduler can address about two million
// actors; requests keep 14 slot bits and spend the rest on generation, since
// request slots churn far faster than actor slots. A generation of zero is
// never minted; the runtime retires a slot permanently when its generation
// would exceed the field instead of wrapping into reuse.
const CAPABILITY_REQUEST_BIT: u64 = 1 << 62;
const CAPABILITY_INSTANCE_SHIFT: u32 = 50;
const CAPABILITY_INSTANCE_MASK: u64 = 0xFFF;
pub const ACTOR_CAPABILITY_SLOT_BITS: u32 = 21;
pub const MAX_ACTOR_SLOTS: u32 = 1 << ACTOR_CAPABILITY_SLOT_BITS;
pub const MAX_ACTOR_GENERATION: u32 =
    (1 << (CAPABILITY_INSTANCE_SHIFT - ACTOR_CAPABILITY_SLOT_BITS)) - 1;
pub const REQUEST_CAPABILITY_SLOT_BITS: u32 = 14;
pub const MAX_REQUEST_SLOTS: u32 = 1 << REQUEST_CAPABILITY_SLOT_BITS;
pub const MAX_REQUEST_GENERATION: u64 =
    (1 << (CAPABILITY_INSTANCE_SHIFT - REQUEST_CAPABILITY_SLOT_BITS)) - 1;

#[inline]
const fn capability_tag(instance: u64) -> u64 {
    (instance & CAPABILITY_INSTANCE_MASK) << CAPABILITY_INSTANCE_SHIFT
}

pub const fn encode_capability(instance: u64, slot: u32, generation: u32) -> Option<i64> {
    if slot >= MAX_ACTOR_SLOTS || generation == 0 || generation > MAX_ACTOR_GENERATION {
        return None;
    }
    let raw = capability_tag(instance)
        | ((generation as u64) << ACTOR_CAPABILITY_SLOT_BITS)
        | (slot as u64);
    Some(raw as i64)
}

pub const fn is_request_handle(value: i64) -> bool {
    value > 0 && (value as u64 & CAPABILITY_REQUEST_BIT) != 0
}

pub const fn encode_request_capability(instance: u64, slot: u32, generation: u64) -> Option<i64> {
    if slot >= MAX_REQUEST_SLOTS || generation == 0 || generation > MAX_REQUEST_GENERATION {
        return None;
    }
    let raw = CAPABILITY_REQUEST_BIT
        | capability_tag(instance)
        | (generation << REQUEST_CAPABILITY_SLOT_BITS)
        | (slot as u64);
    Some(raw as i64)
}

#[inline]
const fn capability_matches(instance: u64, raw: u64, request: bool) -> bool {
    ((raw & CAPABILITY_REQUEST_BIT) != 0) == request
        && (raw >> CAPABILITY_INSTANCE_SHIFT) & CAPABILITY_INSTANCE_MASK
            == instance & CAPABILITY_INSTANCE_MASK
}

pub const fn decode_capability(instance: u64, encoded: i64) -> Option<(usize, u32)> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, false) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    let generation = (field >> ACTOR_CAPABILITY_SLOT_BITS) as u32;
    if generation == 0 {
        return None;
    }
    Some(((field & (MAX_ACTOR_SLOTS as u64 - 1)) as usize, generation))
}

pub const fn decode_request_capability(instance: u64, encoded: i64) -> Option<(usize, u64)> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, true) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    let generation = field >> REQUEST_CAPABILITY_SLOT_BITS;
    if generation == 0 {
        return None;
    }
    Some((
        (field & (MAX_REQUEST_SLOTS as u64 - 1)) as usize,
        generation,
    ))
}

const HANDLE_SUBKIND_SHIFT: u32 = 46;
const HANDLE_SUBKIND_TIMER: u64 = 1;
const HANDLE_SUBKIND_MONITOR: u64 = 2;
const HANDLE_SUBKIND_REPLY: u64 = 3;
const TIMER_SHARD_SHIFT: u32 = 42;
const TIMER_SHARD_MASK: u64 = 0xF;
const TIMER_SEQ_MASK: u64 = (1u64 << TIMER_SHARD_SHIFT) - 1;
const MONITOR_ID_MASK: u64 = (1u64 << HANDLE_SUBKIND_SHIFT) - 1;

pub const fn encode_timer_handle(instance: u64, shard: usize, seq: u64) -> Option<i64> {
    if shard > TIMER_SHARD_MASK as usize || seq == 0 || seq > TIMER_SEQ_MASK {
        return None;
    }
    let raw = CAPABILITY_REQUEST_BIT
        | capability_tag(instance)
        | (HANDLE_SUBKIND_TIMER << HANDLE_SUBKIND_SHIFT)
        | ((shard as u64) << TIMER_SHARD_SHIFT)
        | seq;
    Some(raw as i64)
}

pub const fn decode_timer_handle(instance: u64, encoded: i64) -> Option<(usize, u64)> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, true) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    if (field >> HANDLE_SUBKIND_SHIFT) != HANDLE_SUBKIND_TIMER {
        return None;
    }
    let shard = ((field >> TIMER_SHARD_SHIFT) & TIMER_SHARD_MASK) as usize;
    let seq = field & TIMER_SEQ_MASK;
    if seq == 0 {
        return None;
    }
    Some((shard, seq))
}

pub const fn encode_monitor_handle(instance: u64, id: u64) -> Option<i64> {
    if id == 0 || id > MONITOR_ID_MASK {
        return None;
    }
    let raw = CAPABILITY_REQUEST_BIT
        | capability_tag(instance)
        | (HANDLE_SUBKIND_MONITOR << HANDLE_SUBKIND_SHIFT)
        | id;
    Some(raw as i64)
}

pub const fn decode_monitor_handle(instance: u64, encoded: i64) -> Option<u64> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, true) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    if (field >> HANDLE_SUBKIND_SHIFT) != HANDLE_SUBKIND_MONITOR {
        return None;
    }
    let id = field & MONITOR_ID_MASK;
    if id == 0 {
        return None;
    }
    Some(id)
}

pub const fn encode_reply_handle(instance: u64, id: u64) -> Option<i64> {
    if id == 0 || id > MONITOR_ID_MASK {
        return None;
    }
    let raw = CAPABILITY_REQUEST_BIT
        | capability_tag(instance)
        | (HANDLE_SUBKIND_REPLY << HANDLE_SUBKIND_SHIFT)
        | id;
    Some(raw as i64)
}

pub const fn decode_reply_handle(instance: u64, encoded: i64) -> Option<u64> {
    if encoded <= 0 {
        return None;
    }
    let raw = encoded as u64;
    if !capability_matches(instance, raw, true) {
        return None;
    }
    let field = raw & ((1 << CAPABILITY_INSTANCE_SHIFT) - 1);
    if (field >> HANDLE_SUBKIND_SHIFT) != HANDLE_SUBKIND_REPLY {
        return None;
    }
    let id = field & MONITOR_ID_MASK;
    if id == 0 {
        return None;
    }
    Some(id)
}
