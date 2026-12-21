use super::{as_bool, as_float, as_int, json_document, lookup, snapshot};
use wings_abi::{
    HEAP_JSON_AS_BOOL, HEAP_JSON_AS_FLOAT, HEAP_JSON_AS_INT, STATUS_INVALID_ROOT, ScalarContext,
};

pub(super) unsafe fn convert(
    context: &mut ScalarContext,
    [conversion, value, key]: [i64; 3],
) -> Result<(u64, u64), u32> {
    let storage;
    let text = if key == 0 {
        unsafe { json_document(context, value) }?.1
    } else {
        let key = unsafe { snapshot(context, key) }?;
        storage = unsafe { snapshot(context, value) }?;
        let Some(found) = (unsafe { lookup(context, value as u64, &storage, &key) })? else {
            return Ok((0, 0));
        };
        found
    };
    let bits = match conversion as u32 {
        HEAP_JSON_AS_INT => as_int(text).map(|number| number as u64),
        HEAP_JSON_AS_FLOAT => as_float(text).map(f64::to_bits),
        HEAP_JSON_AS_BOOL => as_bool(text).map(u64::from),
        _ => return Err(STATUS_INVALID_ROOT),
    };
    Ok(bits.map_or((1, 0), |bits| (3, bits)))
}
