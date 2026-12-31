use wings_artifact::direct_meta_symbol;

use crate::ENTRY_STACK_MARGIN;
use crate::direct::{DirectSummary, summarize_direct_function};
use crate::llvm::module::FrameHints;
use crate::prepare::PreparedActor;

pub(crate) struct HandlerMetaTarget {
    pub(crate) entry_symbol: String,
    pub(crate) direct_symbol: Option<String>,
}

pub(crate) struct ActorMetaPlan {
    pub(crate) actor_index: usize,
    pub(crate) proc_body_symbols: Vec<String>,
    pub(crate) handlers: Vec<HandlerMetaTarget>,
}

/// Recomputes each actor's `direct_meta` table using PEI-final measured stack
/// frames and patches the read-only `.rodata`/`__const` bytes in place.
pub(crate) fn patch_direct_meta(
    actors: &[PreparedActor],
    plans: &[ActorMetaPlan],
    frames: &FrameHints,
    object_bytes: &mut [u8],
) -> Result<(), String> {
    for (actor, plan) in actors.iter().zip(plans.iter()) {
        if actor.handlers.is_empty() || !actor.options.optimization.emit_direct_fast_paths() {
            continue;
        }
        let mut procedure_frames = Vec::with_capacity(plan.proc_body_symbols.len());
        for sym in &plan.proc_body_symbols {
            let body_frame = frames.get(sym).copied().unwrap_or(0);
            procedure_frames.push(body_frame.saturating_add(ENTRY_STACK_MARGIN));
        }
        let mut procedure_summaries = vec![DirectSummary::default(); actor.procedures.len()];
        for &index in &actor.callee_order {
            let procedure = &actor.procedures[index].body;
            procedure_summaries[index] = summarize_direct_function(
                &procedure.function,
                procedure_frames[index],
                &procedure_summaries,
                &procedure.analysis,
            );
        }
        let mut direct_meta_bytes = Vec::with_capacity(actor.handlers.len() * 16);
        for (handler, target) in actor.handlers.iter().zip(plan.handlers.iter()) {
            let summary_frame = if let Some(d_sym) = &target.direct_symbol
                && let Some(&direct_frame) = frames.get(d_sym)
            {
                direct_frame
            } else {
                frames
                    .get(&target.entry_symbol)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(ENTRY_STACK_MARGIN)
            };
            let summary = summarize_direct_function(
                &handler.function,
                summary_frame,
                &procedure_summaries,
                &handler.analysis,
            );
            let (word0, word1) = summary.encode();
            direct_meta_bytes.extend_from_slice(&word0.to_ne_bytes());
            direct_meta_bytes.extend_from_slice(&word1.to_ne_bytes());
        }
        let meta_sym = direct_meta_symbol(plan.actor_index);
        let (file_off, available) =
            wings_artifact::find_rodata_symbol_file_range(object_bytes, &meta_sym)?;
        if available < direct_meta_bytes.len() {
            return Err(format!(
                "emitted direct metadata symbol is shorter than expected: {meta_sym}"
            ));
        }
        object_bytes[file_off..file_off + direct_meta_bytes.len()]
            .copy_from_slice(&direct_meta_bytes);
    }
    Ok(())
}
