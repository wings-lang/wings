use serde_json::{Value, json};
use wings_sema::SymbolKind;

use crate::range;
use crate::workspace::Document;

/// Builds the `textDocument/documentSymbol` outline for the open document.
pub(super) fn document_symbols(document: &Document) -> Value {
    let symbols: Vec<Value> = document
        .analysis
        .symbols
        .iter()
        .filter(|symbol| symbol.source == document.analysis.source)
        .filter(|symbol| {
            matches!(
                symbol.kind,
                SymbolKind::Actor
                    | SymbolKind::Service
                    | SymbolKind::Struct
                    | SymbolKind::Enum
                    | SymbolKind::TypeAlias
                    | SymbolKind::Const
                    | SymbolKind::Handler
                    | SymbolKind::Function
                    | SymbolKind::State
            )
        })
        .map(|symbol| {
            let lsp_kind = match symbol.kind {
                SymbolKind::Actor => 5,        // Class
                SymbolKind::Service => 11,     // Interface
                SymbolKind::Struct => 23,      // Struct
                SymbolKind::Enum => 10,        // Enum
                SymbolKind::EnumVariant => 22, // EnumMember
                SymbolKind::TypeAlias => 26,   // TypeParameter
                SymbolKind::Const => 14,       // Constant
                SymbolKind::Handler => 6,      // Method
                SymbolKind::Function => 12,    // Function
                SymbolKind::State => 8,        // Field
                _ => 13,                       // Variable
            };
            let sym_range = range(&document.source, symbol.span);
            json!({
                "name": symbol.name,
                "detail": document.analysis.type_detail(symbol),
                "kind": lsp_kind,
                "range": sym_range,
                "selectionRange": sym_range,
            })
        })
        .collect();
    Value::Array(symbols)
}
