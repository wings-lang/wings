use crate::ScalarProcess;

impl ScalarProcess {
    /// Returns the committed scalar map entries for map-typed state fields.
    #[doc(hidden)]
    pub fn committed_map_entries(&self) -> Vec<(usize, Vec<(i64, i64)>)> {
        self.heap.as_deref().map_or_else(Vec::new, |heap| {
            heap.committed_map_entries(self.module.manifest().state)
        })
    }
}
