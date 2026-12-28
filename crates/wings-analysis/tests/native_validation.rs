use wings_analysis::native::{Function, Library, Parameter, Return};

fn valid_library() -> Library {
    Library {
        name: "sqlite".into(),
        link: "sqlite3".into(),
        header: "sqlite3_h".into(),
        resources: vec!["Db".into(), "Stmt".into()],
        functions: vec![
            Function {
                name: "open".into(),
                symbol: "sqlite3_open".into(),
                parameters: vec![
                    Parameter::Str,
                    Parameter::Length,
                    Parameter::Out("Db".into()),
                    Parameter::Tail,
                    Parameter::Config,
                    Parameter::Null,
                    Parameter::Constant("SQLITE_OPEN_READWRITE".into()),
                ],
                result: Return::Int,
            },
            Function {
                name: "read_blob".into(),
                symbol: "sqlite3_column_blob".into(),
                parameters: vec![
                    Parameter::Borrow("Stmt".into()),
                    Parameter::Int32,
                    Parameter::Int,
                    Parameter::Float,
                    Parameter::Bytes,
                    Parameter::Length,
                ],
                result: Return::Bytes("blob_len".into()),
            },
            Function {
                name: "close".into(),
                symbol: "sqlite3_close".into(),
                parameters: vec![Parameter::Take("Db".into())],
                result: Return::Void,
            },
        ],
    }
}

#[test]
fn valid_native_library_passes_all_checks() {
    assert!(valid_library().validate().is_ok());
}

#[test]
fn rejects_invalid_identifiers_and_collection_bounds() {
    let mut lib = valid_library();
    lib.name = String::new();
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.link = "3bad".into();
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.header = "bad-header".into();
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.name = "a".repeat(121);
    assert!(lib.validate().is_err());

    // 0 functions or > 64 functions.
    let mut lib = valid_library();
    lib.functions.clear();
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.functions = (0..65)
        .map(|i| Function {
            name: format!("fn_{i}"),
            symbol: format!("sym_{i}"),
            parameters: vec![],
            result: Return::Void,
        })
        .collect();
    assert!(lib.validate().is_err());

    // > 16 resources or duplicate/invalid resource name.
    let mut lib = valid_library();
    lib.resources = (0..17).map(|i| format!("Res{i}")).collect();
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.resources.push("Db".into());
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.resources.push("1Bad".into());
    assert!(lib.validate().is_err());
}

#[test]
fn rejects_invalid_function_signatures_resources_and_return_constraints() {
    // Duplicate function name.
    let mut lib = valid_library();
    lib.functions.push(Function {
        name: "close".into(),
        symbol: "other_sym".into(),
        parameters: vec![],
        result: Return::Void,
    });
    assert!(lib.validate().is_err());

    // Invalid C symbol.
    let mut lib = valid_library();
    lib.functions[0].symbol = "bad-sym".into();
    assert!(lib.validate().is_err());

    // More than 16 parameters.
    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Int; 17];
    assert!(lib.validate().is_err());

    // Undeclared resource.
    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Borrow("Unknown".into())];
    assert!(lib.validate().is_err());

    // Same resource used twice in one function.
    let mut lib = valid_library();
    lib.functions[0].parameters =
        vec![Parameter::Borrow("Db".into()), Parameter::Take("Db".into())];
    assert!(lib.validate().is_err());

    // Invalid constant identifier.
    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Constant("bad const".into())];
    assert!(lib.validate().is_err());

    // Length at index 0 or not preceded by Str/Bytes.
    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Length];
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Int, Parameter::Length];
    assert!(lib.validate().is_err());

    // Tail without preceding Str, or duplicated Tail.
    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Bytes, Parameter::Tail];
    assert!(lib.validate().is_err());

    let mut lib = valid_library();
    lib.functions[0].parameters = vec![Parameter::Str, Parameter::Tail, Parameter::Tail];
    assert!(lib.validate().is_err());

    // Return::Bytes with invalid length symbol or consuming/tail parameter.
    let mut lib = valid_library();
    lib.functions[1].result = Return::Bytes("bad-len".into());
    assert!(lib.validate().is_err());

    for forbidden in [
        Parameter::Out("Db".into()),
        Parameter::Take("Db".into()),
        Parameter::Tail,
    ] {
        let mut lib = valid_library();
        lib.functions[1].parameters = vec![Parameter::Str, forbidden];
        lib.functions[1].result = Return::Bytes("ok_len".into());
        assert!(lib.validate().is_err());
    }
}
