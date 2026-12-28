pub fn initializer_symbol(actor_index: usize) -> String {
    format!("wings_actor_{actor_index}_init")
}

pub fn handler_symbol(actor_index: usize, handler_index: usize) -> String {
    format!("wings_actor_{actor_index}_handler_{handler_index}")
}

pub fn direct_handler_symbol(actor_index: usize, handler_index: usize) -> String {
    format!("wings_actor_{actor_index}_direct_{handler_index}")
}

pub fn direct_meta_symbol(actor_index: usize) -> String {
    format!("wings_actor_{actor_index}_direct_meta")
}

pub fn resolve_bundle_entry<'a, I>(names: I, start: Option<&str>) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
    I::IntoIter: DoubleEndedIterator + Clone,
{
    let iter = names.into_iter();
    let target = start.unwrap_or("Main");
    iter.clone()
        .find(|name| *name == target)
        .or_else(|| iter.last().filter(|_| start.is_none()))
}

pub fn resolve_bundle_exports(
    exports: &[(String, String)],
    entry: Option<&str>,
) -> Vec<(String, String)> {
    let mut resolved = exports.to_vec();
    if let Some(entry) = entry
        && !resolved
            .iter()
            .any(|(name, actor)| name == entry && actor == entry)
    {
        resolved.push((entry.to_owned(), entry.to_owned()));
    }
    resolved.sort();
    resolved.dedup();
    resolved
}

pub fn library_name() -> &'static str {
    "program.o"
}
