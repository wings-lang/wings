use std::collections::{BTreeMap, BTreeSet, HashMap};

use wings_abi::{MapSchema, RecordSchema, ValueType};
use wings_sema::{FunctionSignature, Type};
use wings_syntax::ast::{Function, Handler, Name};

use crate::lower::actors::dispatch;
use crate::lower::context::Lowerer;
use crate::lower::schema::sema_type_to_value_type_mut;
use wings_ir::{Operation, Register};

#[derive(Clone, Debug)]
pub(crate) struct ClosureVariant {
    pub(crate) function: String,
    pub(crate) tag: i64,
    pub(crate) key: String,
    pub(crate) schema: u16,
    /// Capture position order with the payload slot (zero-based after `$tag`).
    pub(crate) captures: Vec<(usize, ValueType)>,
}

#[derive(Clone, Default)]
pub(crate) struct ClosureTable {
    pub(crate) schemas: HashMap<String, u16>,
    pub(crate) signatures: BTreeMap<String, (Vec<ValueType>, ValueType)>,
    pub(crate) variants: HashMap<String, ClosureVariant>,
}

impl ClosureTable {
    pub(crate) fn variant(&self, function: &str) -> Option<&ClosureVariant> {
        self.variants.get(function)
    }
}

struct RawVariant {
    function: String,
    node: String,
    capture_types: Vec<Type>,
}

fn type_key(ty: &Type) -> String {
    if let Type::Function { parameters, result } = ty {
        let parameters = parameters
            .iter()
            .map(|(_, ty)| type_key(ty))
            .collect::<Vec<_>>()
            .join(",");
        return format!("fn({parameters})->{}", type_key(result));
    }
    format!("{ty:?}")
}

fn register_node(
    ty: &Type,
    nodes: &mut BTreeMap<String, Type>,
    dependencies: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<Option<String>, String> {
    let Type::Function { parameters, result } = ty else {
        if ty.contains_function() {
            return Err("function types cannot be nested inside other types".into());
        }
        return Ok(None);
    };
    let key = type_key(ty);
    nodes.entry(key.clone()).or_insert_with(|| ty.clone());
    let mut deps = BTreeSet::new();
    for (_, parameter) in parameters {
        if let Some(dep) = register_node(parameter, nodes, dependencies)? {
            deps.insert(dep);
        }
    }
    if let Some(dep) = register_node(result, nodes, dependencies)? {
        deps.insert(dep);
    }
    dependencies.entry(key.clone()).or_default().extend(deps);
    Ok(Some(key))
}

pub(crate) fn build(
    all_functions: &[(&Function, &FunctionSignature)],
    handlers: &[Handler],
    records: &mut Vec<RecordSchema>,
    list_schemas: &mut Vec<ValueType>,
    map_schemas: &mut Vec<MapSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<ClosureTable, String> {
    let signatures: HashMap<&str, &FunctionSignature> = all_functions
        .iter()
        .map(|(function, signature)| (function.name.text.as_str(), *signature))
        .collect();
    let mut nodes: BTreeMap<String, Type> = BTreeMap::new();
    let mut dependencies: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (_, signature) in all_functions {
        for (_, ty) in &signature.parameters {
            register_node(ty, &mut nodes, &mut dependencies)?;
        }
        register_node(&signature.result, &mut nodes, &mut dependencies)?;
    }

    let mut values = Vec::new();
    for (function, _) in all_functions {
        dispatch::collect_function_values_block(&function.body, &mut values);
    }
    for handler in handlers {
        dispatch::collect_function_values_block(&handler.body, &mut values);
    }
    let mut value_map = BTreeMap::new();
    for (name, capture_count) in values {
        if let Some(previous) = value_map.insert(name.clone(), capture_count)
            && previous != capture_count
        {
            return Err(format!("closure '{name}' has inconsistent capture count"));
        }
    }

    let mut raw_variants = Vec::new();
    for (name, capture_count) in value_map {
        let signature = signatures
            .get(name.as_str())
            .ok_or_else(|| format!("unknown function value '{name}'"))?;
        if capture_count > signature.parameters.len() {
            return Err(format!("closure '{name}' capture count exceeds parameters"));
        }
        let split = signature.parameters.len() - capture_count;
        let public = Type::Function {
            parameters: signature.parameters[..split].to_vec(),
            result: Box::new(signature.result.clone()),
        };
        let node = register_node(&public, &mut nodes, &mut dependencies)?
            .ok_or_else(|| format!("closure '{name}' has no function type"))?;
        let capture_types: Vec<Type> = signature.parameters[split..]
            .iter()
            .map(|(_, ty)| ty.clone())
            .collect();
        let mut capture_deps = BTreeSet::new();
        for ty in &capture_types {
            if let Some(dep) = register_node(ty, &mut nodes, &mut dependencies)? {
                capture_deps.insert(dep);
            } else if ty.contains_function() {
                return Err("closure captures must be values, not nested function types".into());
            }
        }
        dependencies
            .entry(node.clone())
            .or_default()
            .extend(capture_deps);
        raw_variants.push(RawVariant {
            function: name,
            node,
            capture_types,
        });
    }

    let mut order = Vec::new();
    let mut state = BTreeMap::new();
    for key in nodes.keys() {
        visit(key, &dependencies, &nodes, &mut state, &mut order)?;
    }

    let mut grouped: BTreeMap<String, Vec<RawVariant>> = BTreeMap::new();
    for raw in raw_variants {
        grouped.entry(raw.node.clone()).or_default().push(raw);
    }
    let mut table = ClosureTable::default();
    for node in order {
        let ty = nodes[&node].clone();
        let Type::Function { parameters, result } = ty else {
            unreachable!("closure nodes are function types")
        };
        let parameters = parameters
            .iter()
            .map(|(_, ty)| {
                sema_type_to_value_type_mut(ty, records, list_schemas, map_schemas, opt_schemas)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let result =
            sema_type_to_value_type_mut(&result, records, list_schemas, map_schemas, opt_schemas)?;
        let key = dispatch::signature_key(&parameters, result);
        table
            .signatures
            .entry(key.clone())
            .or_insert((parameters, result));

        let mut group = grouped.remove(&node).unwrap_or_default();
        group.sort_by(|left, right| left.function.cmp(&right.function));
        let mut slots: Vec<ValueType> = Vec::new();
        let mut layout = Vec::new();
        for (tag, raw) in group.into_iter().enumerate() {
            let mut used = vec![false; slots.len()];
            let mut captures = Vec::new();
            for ty in &raw.capture_types {
                let vty = sema_type_to_value_type_mut(
                    ty,
                    records,
                    list_schemas,
                    map_schemas,
                    opt_schemas,
                )?;
                let slot = if let Some(pos) =
                    slots.iter().enumerate().find_map(|(index, &existing)| {
                        (existing == vty && !used[index]).then_some(index)
                    }) {
                    used[pos] = true;
                    pos
                } else {
                    let pos = slots.len();
                    slots.push(vty);
                    used.push(true);
                    pos
                };
                captures.push((slot, vty));
            }
            layout.push((tag as i64, raw.function, captures));
        }
        if 1 + slots.len() > wings_abi::MAX_RECORD_FIELDS {
            return Err(format!(
                "closure capture layout for '{key}' exceeds field limit"
            ));
        }
        let mut fields = vec![("$tag".to_owned(), ValueType::Int)];
        fields.extend(
            slots
                .iter()
                .enumerate()
                .map(|(index, ty)| (format!("$p{index}"), *ty)),
        );
        let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
        records.push(RecordSchema {
            name: format!("$Closure${key}"),
            fields,
        });
        table.schemas.insert(key.clone(), schema);
        for (tag, function, captures) in layout {
            table.variants.insert(
                function.clone(),
                ClosureVariant {
                    function,
                    tag,
                    key: key.clone(),
                    schema,
                    captures,
                },
            );
        }
    }
    Ok(table)
}

fn visit(
    key: &str,
    dependencies: &BTreeMap<String, BTreeSet<String>>,
    nodes: &BTreeMap<String, Type>,
    state: &mut BTreeMap<String, u8>,
    order: &mut Vec<String>,
) -> Result<(), String> {
    match state.get(key) {
        Some(1) => return Err("recursive function value capture is not supported".into()),
        Some(2) => return Ok(()),
        _ => {}
    }
    if !nodes.contains_key(key) {
        return Err(format!("missing closure signature '{key}'"));
    }
    state.insert(key.to_owned(), 1);
    if let Some(deps) = dependencies.get(key) {
        for dep in deps {
            if dep == key {
                return Err(
                    "a closure cannot capture a function value of the same signature".into(),
                );
            }
            visit(dep, dependencies, nodes, state, order)?;
        }
    }
    state.insert(key.to_owned(), 2);
    order.push(key.to_owned());
    Ok(())
}

impl Lowerer<'_> {
    pub(crate) fn lower_function_value(
        &mut self,
        function: &Name,
        captures: &[Name],
    ) -> Result<Register, String> {
        let variant = self
            .dispatches
            .ok_or("function values require a dispatch table")?
            .closure(&function.text)
            .cloned()
            .ok_or_else(|| format!("unknown function value '{}'", function.text))?;
        let schema = variant.schema;
        let fields = self.records[usize::from(schema)].fields.clone();
        let mut arguments: Vec<Option<Register>> = vec![None; fields.len()];
        arguments[0] = Some(self.push(ValueType::Int, Operation::Constant(variant.tag))?);
        for (name, (slot, ty)) in captures.iter().zip(&variant.captures) {
            let capture = *self
                .bindings
                .get(&name.text)
                .ok_or_else(|| format!("unknown closure capture '{}'", name.text))?;
            arguments[slot + 1] = Some(self.coerce_value(capture, *ty)?);
        }
        let mut values = Vec::with_capacity(fields.len());
        for (index, (_, ty)) in fields.into_iter().enumerate() {
            if let Some(register) = arguments[index] {
                values.push(register);
            } else {
                values.push(self.default_value_for(ty)?);
            }
        }
        let register = self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: values,
            },
        )?;
        self.function_bindings.insert(register, variant.key);
        Ok(register)
    }
}
