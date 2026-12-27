use std::fmt;

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ResourceLevel {
    Runtime,
    Tenant,
    Process,
}

impl ResourceLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Runtime => "Runtime",
            Self::Tenant => "Tenant",
            Self::Process => "Process",
        }
    }
}

impl fmt::Display for ResourceLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDimension {
    Bytes,
    Processes,
    Messages,
    Requests,
}

impl ResourceDimension {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bytes => "bytes",
            Self::Processes => "processes",
            Self::Messages => "messages",
            Self::Requests => "requests",
        }
    }
}

impl fmt::Display for ResourceDimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ResourceExhaustion {
    pub level: ResourceLevel,
    pub dimension: ResourceDimension,
    pub requested: u64,
    pub limit: u64,
    pub used: Option<u64>,
}

impl ResourceExhaustion {
    pub const fn new(
        level: ResourceLevel,
        dimension: ResourceDimension,
        requested: u64,
        limit: u64,
        used: Option<u64>,
    ) -> Self {
        Self {
            level,
            dimension,
            requested,
            limit,
            used,
        }
    }

    pub const fn hint(self) -> &'static str {
        match self.dimension {
            ResourceDimension::Bytes => {
                "reduce message/heap footprint or raise runtime/actor byte limits"
            }
            ResourceDimension::Processes => {
                "increase process quota or bound concurrent actor spawns"
            }
            ResourceDimension::Messages => {
                "increase message quota or apply backpressure to producers"
            }
            ResourceDimension::Requests => {
                "increase request quota or bound concurrent in-flight asks"
            }
        }
    }

    pub(crate) fn format_string(&self) -> String {
        use std::fmt::Write as _;

        let exact_len = "resource_exhausted at ".len()
            + self.level.as_str().len()
            + " account (".len()
            + self.dimension.as_str().len()
            + ": requested ".len()
            + decimal_len(self.requested)
            + self
                .used
                .map_or(0, |used| ", used ".len() + decimal_len(used))
            + ", limit ".len()
            + decimal_len(self.limit)
            + ")".len();
        let mut out = String::with_capacity(exact_len);
        let _ = write!(&mut out, "{self}");
        out
    }
}

fn decimal_len(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

impl fmt::Display for ResourceExhaustion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.used {
            Some(used) => write!(
                f,
                "resource_exhausted at {} account ({}: requested {}, used {}, limit {})",
                self.level, self.dimension, self.requested, used, self.limit
            ),
            None => write!(
                f,
                "resource_exhausted at {} account ({}: requested {}, limit {})",
                self.level, self.dimension, self.requested, self.limit
            ),
        }
    }
}
