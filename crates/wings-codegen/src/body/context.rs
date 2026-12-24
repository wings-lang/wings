use super::*;

#[derive(Clone, Copy)]
pub(crate) enum BodyKind {
    Handler,
    LeafHandler,
    InlineLeafHandler {
        linkage: Linkage,
        declared_id: Option<FuncId>,
    },
    Procedure {
        index: usize,
        arity: usize,
    },
}

pub(crate) struct BodyContext<'a> {
    pub(crate) procedures: &'a [FuncId],
    pub(crate) literal_pool: &'a mut std::collections::HashMap<Vec<u8>, crate::llvm::DataId>,
    pub(crate) fault_frame: u32,
}
