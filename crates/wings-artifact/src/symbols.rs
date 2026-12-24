pub fn handler_symbol(index: usize) -> String {
    format!("wings_scalar_handler_{index}")
}

pub fn direct_handler_symbol(index: usize) -> String {
    format!("wings_direct_handler_{index}")
}

pub fn bundle_initializer_symbol(actor_index: usize) -> String {
    format!("wings_actor_{actor_index}_init")
}

pub fn bundle_handler_symbol(actor_index: usize, handler_index: usize) -> String {
    format!("wings_actor_{actor_index}_handler_{handler_index}")
}

pub fn bundle_direct_handler_symbol(actor_index: usize, handler_index: usize) -> String {
    format!("wings_actor_{actor_index}_direct_{handler_index}")
}

pub fn bundle_direct_meta_symbol(actor_index: usize) -> String {
    format!("wings_actor_{actor_index}_direct_meta")
}

pub fn library_name() -> &'static str {
    "program.o"
}
