use super::*;
use wings_syntax::TemplateShape;
use wings_syntax::ast::{Parameter, TypeExpr};

pub fn public_api_with<F>(
    entry: &Path,
    project: &dyn ProjectView,
    loader: F,
) -> (ModuleAnalysis, Vec<String>)
where
    F: FnMut(&Path) -> Result<String, String>,
{
    let mut signatures = Vec::new();
    let result = analyze_project(
        entry,
        project,
        loader,
        None,
        None,
        None,
        Some(&mut signatures),
    );
    (result, signatures)
}

impl LoaderState<'_> {
    pub(super) fn public_signatures(&self, path: &Path) -> Vec<String> {
        let Some(entry) = self.modules.get(path) else {
            return Vec::new();
        };
        let mut signatures = Vec::new();
        for (name, binding) in &entry.bindings {
            if !binding.public {
                continue;
            }
            let owner = self.owner(binding.id.source);
            let program = &owner.parsed.program;
            let spelling =
                |ty: &TypeExpr| owner.text.get(ty.span.start..ty.span.end).unwrap_or("?");
            let function = |params: &[Parameter], result: Option<&TypeExpr>| {
                let params = params
                    .iter()
                    .map(|param| format!("{}: {}", param.name.text, spelling(&param.ty)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({params}) -> {}", result.map_or("()", spelling))
            };
            let signature = match binding.id.kind {
                ExportKind::Function(index) => {
                    let decl = &program.functions[index];
                    format!(
                        "fn {name}{}",
                        function(&decl.parameters, decl.result.as_ref())
                    )
                }
                ExportKind::Template(index) => {
                    let original = &owner.generics.declarations[index].0.text;
                    let Some((params, _)) = owner.generics.signature(original) else {
                        signatures.push(format!("protocol {name}"));
                        continue;
                    };
                    let params = params
                        .iter()
                        .map(|(param, bound)| match bound {
                            Some(bound) => format!("{}: {}", param.text, bound.text),
                            None => param.text.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    match owner.generics.shape(original) {
                        Some(TemplateShape::Function(arguments, result)) => format!(
                            "fn {name}<{params}>{}",
                            function(arguments, result.as_ref())
                        ),
                        Some(TemplateShape::Enum(variants)) => {
                            let variants = variants
                                .iter()
                                .map(|variant| variant.name.text.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!("enum {name}<{params}> {{ {variants} }}")
                        }
                        None => continue,
                    }
                }
                ExportKind::Actor(_) => format!("actor {name}"),
                ExportKind::Service(_) => format!("service {name}"),
                ExportKind::Supervisor(_) => format!("supervisor {name}"),
                ExportKind::TypeAlias(_) => format!("type {name}"),
                ExportKind::Struct(_) => format!("struct {name}"),
                ExportKind::Enum(_) => format!("enum {name}"),
                ExportKind::Const(_) => format!("const {name}"),
            };
            signatures.push(signature);
        }
        signatures.sort();
        signatures
    }
}
