//! Compilation optimization controls for `wings-codegen` and differential
//! testing (`WINGS_OPT=none|default|full`).

/// Controls both Wings mid-end passes and LLVM backend optimization passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptimizationLevel {
    /// Disable Wings mid-end passes (`inline`, `constfold`, `value_flow`, SRA
    /// forwarding/elision/reuse/in-place mutation, `json_scalar`, superblocks,
    /// guarded-read elision, inline-leaf candidates, and direct fast paths) and
    /// emit LLVM code at `O0` without running LLVM optimization passes.
    None,
    /// Default build-profile behavior: run all Wings mid-end passes, paired
    /// with lightweight LLVM passes in debug builds and `default<O3>` in
    /// release builds.
    #[default]
    Default,
    /// Force all Wings mid-end passes together with full LLVM `default<O3>`
    /// and aggressive machine code generation even in debug or test builds.
    Full,
}

impl OptimizationLevel {
    pub(crate) const fn run_midend_passes(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) const fn emit_direct_fast_paths(self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "default" => Ok(Self::Default),
            "none" | "0" | "o0" => Ok(Self::None),
            "full" | "3" | "o3" => Ok(Self::Full),
            other => Err(format!(
                "invalid WINGS_OPT value '{other}': expected none, default, or full"
            )),
        }
    }
}

/// Code generation options passed to [`crate::compile_single_with_options`] and
/// [`crate::compile_app_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodegenOptions {
    pub optimization: OptimizationLevel,
}

impl CodegenOptions {
    pub const fn unoptimized() -> Self {
        Self {
            optimization: OptimizationLevel::None,
        }
    }

    pub const fn full() -> Self {
        Self {
            optimization: OptimizationLevel::Full,
        }
    }

    /// Reads optional overrides from `WINGS_OPT` (`none` | `default` | `full`).
    pub fn from_env() -> Result<Self, String> {
        match std::env::var("WINGS_OPT") {
            Ok(value) => Ok(Self {
                optimization: OptimizationLevel::parse(&value)?,
            }),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err("invalid WINGS_OPT value: must be valid UTF-8".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_optimization_levels() {
        assert_eq!(OptimizationLevel::parse(""), Ok(OptimizationLevel::Default));
        assert_eq!(
            OptimizationLevel::parse("default"),
            Ok(OptimizationLevel::Default)
        );
        assert_eq!(
            OptimizationLevel::parse("none"),
            Ok(OptimizationLevel::None)
        );
        assert_eq!(OptimizationLevel::parse("O0"), Ok(OptimizationLevel::None));
        assert_eq!(OptimizationLevel::parse("0"), Ok(OptimizationLevel::None));
        assert_eq!(
            OptimizationLevel::parse("full"),
            Ok(OptimizationLevel::Full)
        );
        assert_eq!(OptimizationLevel::parse("O3"), Ok(OptimizationLevel::Full));
        assert_eq!(OptimizationLevel::parse("3"), Ok(OptimizationLevel::Full));
        assert!(OptimizationLevel::parse("bogus").is_err());
    }
}
