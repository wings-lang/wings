use std::fs;
use std::io::Write;
use std::path::Path;

use wings_sema::project::{Project, read_source_bounded};

pub(super) fn file(input: &Path, check_only: bool) -> Result<(), String> {
    let mut dirty = Vec::new();
    for (path, source) in Project::local_inputs(input, false)? {
        let output = wings_syntax::format::format_source(&source)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if source == output {
            continue;
        }
        if check_only {
            dirty.push(format!("{}: needs formatting", path.display()));
        } else {
            replace(&path, &source, &output)?;
        }
    }
    if dirty.is_empty() {
        Ok(())
    } else {
        Err(dirty.join("\n"))
    }
}

fn replace(path: &Path, source: &str, output: &str) -> Result<(), String> {
    let metadata = path.symlink_metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("expected a regular file, not a symlink".into());
    }
    let mut staging = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
        .map_err(|error| error.to_string())?;
    staging
        .write_all(output.as_bytes())
        .map_err(|error| error.to_string())?;
    fs::set_permissions(staging.path(), metadata.permissions())
        .map_err(|error| error.to_string())?;
    if read_source_bounded(path)? != source {
        return Err("source changed during formatting".into());
    }
    staging.persist(path).map_err(|error| error.to_string())?;
    println!("formatted {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn delegates_to_syntax_formatter() {
        let input = "test  \"braces\"{\r\nlet  text=\"  {  }  \" // keep  spaces\r\n// {\r\ntext.len()==8\r\n}\r\n";
        let output = wings_syntax::format::format_source(input).unwrap();
        assert_eq!(
            output,
            "test \"braces\" {\n  let text = \"  {  }  \" // keep  spaces\n  // {\n  text.len() == 8\n}\n"
        );
        assert_eq!(
            wings_syntax::format::format_source(&output).unwrap(),
            output
        );
        assert!(wings_syntax::format::format_source("actor Bad {").is_err());
    }
}
