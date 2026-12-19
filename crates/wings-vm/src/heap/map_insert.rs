use super::map::{
    FLAT_MAP_MAX_ENTRIES, HAMT_WIDTH, HamtNodeRef, HamtSlot, MapEntry, NodeKind, bucket, next_shift,
};
use crate::{Reservation, ResourceAccount, Resources};

pub(super) fn reserve_node_bytes(
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
    bytes: u64,
) -> Result<(), u32> {
    let res = account
        .reserve(Resources {
            bytes,
            ..Resources::default()
        })
        .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
    match charge {
        Some(existing) => existing.merge(res),
        None => *charge = Some(res),
    }
    Ok(())
}

fn merge_two_entries(
    first: MapEntry,
    second: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<HamtNodeRef, u32> {
    if shift >= 64 {
        return HamtNodeRef::new_collision(first.hash, &[first, second], account, charge);
    }
    let b1 = bucket(first.hash, shift);
    let b2 = bucket(second.hash, shift);
    if b1 == b2 {
        let sub = merge_two_entries(first, second, next_shift(shift), account, charge)?;
        HamtNodeRef::new_branch_from_init(1u32 << b1, 1, account, charge, |dst| {
            dst[0].write(HamtSlot::Sub(sub));
        })
    } else if b1 < b2 {
        HamtNodeRef::new_branch_from_init((1u32 << b1) | (1u32 << b2), 2, account, charge, |dst| {
            dst[0].write(HamtSlot::Entry(first));
            dst[1].write(HamtSlot::Entry(second));
        })
    } else {
        HamtNodeRef::new_branch_from_init((1u32 << b1) | (1u32 << b2), 2, account, charge, |dst| {
            dst[0].write(HamtSlot::Entry(second));
            dst[1].write(HamtSlot::Entry(first));
        })
    }
}

fn build_branch_from_entries(
    entries: &[MapEntry],
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<HamtNodeRef, u32> {
    if shift >= 64 {
        return HamtNodeRef::new_collision(entries[0].hash, entries, account, charge);
    }
    let mut bucket_counts = [0u8; HAMT_WIDTH];
    for &entry in entries {
        bucket_counts[bucket(entry.hash, shift) as usize] += 1;
    }
    let mut bitmap = 0u32;
    let mut child_count = 0usize;
    for (slot_idx, &cnt) in bucket_counts.iter().enumerate() {
        if cnt > 0 {
            bitmap |= 1u32 << slot_idx;
            child_count += 1;
        }
    }
    // Build children into a stack buffer (max 32 slots, zero heap allocation for staging).
    let mut staged: [Option<HamtSlot>; HAMT_WIDTH] = [const { None }; HAMT_WIDTH];
    let mut out_idx = 0usize;
    let mut tmp = [MapEntry {
        hash: 0,
        key: 0,
        value: 0,
    }; FLAT_MAP_MAX_ENTRIES + 1];
    for (nibble, &cnt) in bucket_counts.iter().enumerate() {
        if cnt == 0 {
            continue;
        }
        let mut len = 0usize;
        for &entry in entries {
            if bucket(entry.hash, shift) as usize == nibble {
                tmp[len] = entry;
                len += 1;
            }
        }
        if len == 1 {
            staged[out_idx] = Some(HamtSlot::Entry(tmp[0]));
        } else {
            let sub = build_branch_from_entries(&tmp[..len], next_shift(shift), account, charge)?;
            staged[out_idx] = Some(HamtSlot::Sub(sub));
        }
        out_idx += 1;
    }
    HamtNodeRef::new_branch_from_init(bitmap, child_count, account, charge, |dst| {
        for (d, s) in dst.iter_mut().zip(staged.iter_mut().take(child_count)) {
            d.write(s.take().expect("staged child"));
        }
    })
}

pub(super) fn insert_into_node(
    node: &HamtNodeRef,
    entry: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
    eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
) -> Result<(HamtNodeRef, bool), u32> {
    match node.kind() {
        NodeKind::Flat => {
            let entries = node.entries();
            let mut buf = [MapEntry {
                hash: 0,
                key: 0,
                value: 0,
            }; FLAT_MAP_MAX_ENTRIES + 1];
            let len = entries.len();
            buf[..len].copy_from_slice(entries);
            for slot in &mut buf[..len] {
                if slot.hash == entry.hash && eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNodeRef::new_flat(&buf[..len], account, charge)?;
                    return Ok((built, false));
                }
            }
            buf[len] = entry;
            let new_len = len + 1;
            let built = if new_len <= FLAT_MAP_MAX_ENTRIES {
                HamtNodeRef::new_flat(&buf[..new_len], account, charge)?
            } else {
                build_branch_from_entries(&buf[..new_len], shift, account, charge)?
            };
            Ok((built, true))
        }
        NodeKind::Branch => {
            let bitmap = node.bitmap();
            let children = node.children();
            let bit = 1u32 << bucket(entry.hash, shift);
            let idx = (bitmap & (bit - 1)).count_ones() as usize;
            if (bitmap & bit) == 0 {
                let new_len = children.len() + 1;
                let built = HamtNodeRef::new_branch_from_init(
                    bitmap | bit,
                    new_len,
                    account,
                    charge,
                    |dst| {
                        for i in 0..idx {
                            dst[i].write(children[i].clone());
                        }
                        dst[idx].write(HamtSlot::Entry(entry));
                        for i in idx..children.len() {
                            dst[i + 1].write(children[i].clone());
                        }
                    },
                )?;
                return Ok((built, true));
            }
            let (replacement, added) = match &children[idx] {
                HamtSlot::Entry(existing) => {
                    if existing.hash == entry.hash && eq(existing.key, entry.key)? {
                        (HamtSlot::Entry(entry), false)
                    } else {
                        let sub = merge_two_entries(
                            *existing,
                            entry,
                            next_shift(shift),
                            account,
                            charge,
                        )?;
                        (HamtSlot::Sub(sub), true)
                    }
                }
                HamtSlot::Sub(sub) => {
                    let (new_sub, added) =
                        insert_into_node(sub, entry, next_shift(shift), account, charge, eq)?;
                    (HamtSlot::Sub(new_sub), added)
                }
            };
            let built = HamtNodeRef::new_branch_from_init(
                bitmap,
                children.len(),
                account,
                charge,
                |dst| {
                    for (target, child) in dst[..idx].iter_mut().zip(&children[..idx]) {
                        target.write(child.clone());
                    }
                    dst[idx].write(replacement);
                    for (target, child) in dst[idx + 1..].iter_mut().zip(&children[idx + 1..]) {
                        target.write(child.clone());
                    }
                },
            )?;
            Ok((built, added))
        }
        NodeKind::Collision => {
            let node_hash = node.collision_hash();
            if node_hash != entry.hash {
                return Err(wings_abi::STATUS_INVALID_ROOT);
            }
            let entries = node.entries();
            let mut next = Vec::with_capacity(entries.len() + 1);
            next.extend_from_slice(entries);
            for slot in &mut next {
                if eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNodeRef::new_collision(node_hash, &next, account, charge)?;
                    return Ok((built, false));
                }
            }
            next.push(entry);
            let built = HamtNodeRef::new_collision(node_hash, &next, account, charge)?;
            Ok((built, true))
        }
    }
}
