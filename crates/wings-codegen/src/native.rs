use std::collections::{BTreeMap, BTreeSet};
use std::{fs, path::Path, process::Command};
use wings_analysis::native::{Function, Library, Parameter, Return};
use wings_ir::Program;

fn bindings(programs: &[Program]) -> Result<BTreeMap<&str, &Library>, String> {
    let mut libraries = BTreeMap::new();
    for program in programs {
        for library in &program.native {
            library.validate()?;
            if !program
                .capabilities
                .contains(&(format!("native.{}", library.name), true))
            {
                continue;
            }
            if libraries
                .insert(library.name.as_str(), library)
                .is_some_and(|prior| prior != library)
            {
                return Err(format!(
                    "conflicting declarations for native alias {}",
                    library.name
                ));
            }
        }
    }
    if libraries.len() > 16 {
        return Err("application exceeds 16 native libraries".into());
    }
    Ok(libraries)
}

fn emit_function(source: &mut String, function: &Function) {
    source.push_str(&format!("if (!strcmp(method, \"{}\")) {{\n", function.name));
    let mut arguments = Vec::new();
    let mut finish = String::new();
    for (index, param) in function.parameters.iter().enumerate() {
        let arg = match param {
            Parameter::Int | Parameter::Int32 => {
                source.push_str(&format!(
                    "int64_t n{index}; if (!read_int(&data, &size, &n{index})) return 0;\n"
                ));
                if matches!(param, Parameter::Int32) {
                    source.push_str(&format!(
                        "if (n{index} < INT32_MIN || n{index} > INT32_MAX) return 0;\n"
                    ));
                    format!("(int32_t)n{index}")
                } else {
                    format!("n{index}")
                }
            }
            Parameter::Str | Parameter::Bytes | Parameter::Float => {
                source.push_str(&format!("const unsigned char *p{index}; int len{index}; if (!read_buffer(&data, &size, &p{index}, &len{index})) return 0;\n"));
                if matches!(param, Parameter::Float) {
                    source.push_str(&format!("double f{index}; if (!parse_real(p{index}, len{index}, &f{index})) return 0;\n"));
                    format!("f{index}")
                } else if matches!(param, Parameter::Str) {
                    source.push_str(&format!("if (memchr(p{index}, 0, len{index})) return 0;\n"));
                    format!("(const char *)p{index}")
                } else {
                    format!("p{index}")
                }
            }
            Parameter::Config => "config".into(),
            Parameter::Length => format!("len{}", index - 1),
            Parameter::Null => "NULL".into(),
            Parameter::Constant(name) => name.clone(),
            Parameter::Tail => {
                source.push_str("const char *tail = NULL;\n");
                finish.push_str("if (tail) { while (*tail && isspace((unsigned char)*tail)) tail++; if (*tail) return 0; }\n");
                "&tail".into()
            }
            Parameter::Out(name) => {
                source.push_str(&format!("if (slot_{name}) return 0;\n"));
                format!("&slot_{name}")
            }
            Parameter::Borrow(name) | Parameter::Take(name) => {
                source.push_str(&format!("if (!slot_{name}) return 0;\n"));
                if matches!(param, Parameter::Take(_)) {
                    finish.push_str(&format!("slot_{name} = NULL;\n"));
                }
                format!("slot_{name}")
            }
        };
        arguments.push(arg);
    }
    source.push_str("if (size) return 0;\n");
    let args = arguments.join(", ");
    let call = format!("{}({args});\n{finish}", function.symbol);
    source.push_str(&match &function.result {
        Return::Int => format!("int64_t result = {call}return integer(result);\n"),
        Return::Float => format!("double result = {call}return real(result);\n"),
        Return::Str => format!("const char *result = {call}return string_reply(result);\n"),
        Return::Bytes(length) => {
            format!("const void *result = {call}return reply(result, {length}({args}));\n")
        }
        Return::Void => format!("{call}return reply(NULL, 0);\n"),
    });
    source.push_str("}\n");
}

fn configure(
    libraries: BTreeMap<&str, &Library>,
    directory: &Path,
    command: &mut Command,
) -> Result<(), String> {
    let mut source = String::from(include_str!("native/port.c"));
    let mut links = BTreeSet::new();
    for library in libraries.values() {
        source.push_str(&format!("\n#include <{}.h>\n", library.header));
        links.insert(&library.link);
    }
    source.push_str("static int dispatch(const char *alias, const char *config, const char *method, const unsigned char *data, size_t size) {\n");
    for (alias, library) in libraries {
        source.push_str(&format!("if (!strcmp(alias, \"{alias}\")) {{\n"));
        for name in &library.resources {
            source.push_str(&format!("static {name} *slot_{name};\n"));
        }
        for function in &library.functions {
            emit_function(&mut source, function);
        }
        source.push_str("}\n");
    }
    source.push_str("return 0;\n}\n");
    fs::write(directory.join("port.c"), source)
        .map_err(|error| format!("write native port: {error}"))?;
    command.args([
        "-DWINGS_NATIVE",
        "-Werror=implicit-function-declaration",
        "-Werror=incompatible-pointer-types",
        "-Werror=int-conversion",
        "port.c",
    ]);
    for link in links {
        command.arg(format!("-l{link}"));
    }
    Ok(())
}

pub(super) fn link_port(
    programs: &[Program],
    directory: &Path,
    link: &mut Command,
) -> Result<(), String> {
    let libraries = bindings(programs)?;
    if !libraries.is_empty() {
        configure(libraries, directory, link)?;
    }
    Ok(())
}

pub(super) fn build_port(programs: &[Program], directory: &Path) -> Result<(), String> {
    let libraries = bindings(programs)?;
    if libraries.is_empty() {
        return Ok(());
    }
    let mut command = super::executable::host_cc()?;
    command
        .current_dir(directory)
        .args(["-DPORT_MAIN", "-o", "native-port"]);
    configure(libraries, directory, &mut command)?;
    let output = command
        .output()
        .map_err(|err| format!("run native port linker: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "native port link failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    fs::remove_file(directory.join("port.c")).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests;
