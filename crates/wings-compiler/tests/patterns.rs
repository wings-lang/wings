use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempArtifactDir(PathBuf);

impl TempArtifactDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-patterns-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for TempArtifactDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn compiles_unified_patterns_general_if_let_or_patterns_and_guards() {
    let directory = TempArtifactDir::new();
    let source = r#"
    enum Token { Num(int), Alt(int), Empty }
    actor PatternDemo {
      on eval(xs: [int], tok: Token, threshold: int) -> int {
        let head_sum = match xs {
          [a, b, .._] if a + b > threshold => a + b,
          [0, .._] | [] => 0,
          [a, .._] => a,
        }
        let tok_val = if let Token::Num(n) | Token::Alt(n) = tok { n } else { -1 }
        let list_val = if let [first, .._] = xs { first } else { 0 }
        head_sum + tok_val + list_val
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}

#[test]
fn compiles_p0_byte_frames_with_fixed_prefix_widths_and_dynamic_lengths() {
    let directory = TempArtifactDir::new();
    let source = r#"
    const HEADER_LEN = 4
    enum Decode {
      TooLarge,
      Frame(int, bytes, bytes),
      NeedMore,
    }
    actor ByteFrames {
      on encode(kind: int, body: bytes) -> bytes {
        <<body.len():u32be, kind:u8, body:bytes>>
      }
      on encode_all(a: int, b: int, c: int, d: int, e: int, f: int, tail: bytes) -> bytes {
        <<b"WG", a:u8, b:u16be, c:u16le, d:u32be, e:u32le, f:i64be, tail:bytes>>
      }
      on route(raw: bytes) -> int {
        match raw {
          <<b"GET /events ", rest:bytes>> => 100 + rest.len()
          <<b"GET /health ", _:bytes>> => 200
          <<b"WG">> => 300
          _ => 404
        }
      }
      on decode_match(buf: bytes) -> int {
        let dec = match buf {
          <<len:u32be, _:bytes>> if len > 4096 => Decode::TooLarge
          <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> => Decode::Frame(kind, body, rest)
          _ => Decode::NeedMore
        }
        match dec {
          Decode::TooLarge => -2
          Decode::NeedMore => -1
          Decode::Frame(kind, body, rest) => kind * 10000 + body.len() * 100 + rest.len()
        }
      }
      on decode_if_let(buf: bytes) -> int {
        if let <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> = buf {
          kind * 10000 + body.len() * 100 + rest.len()
        } else {
          -1
        }
      }
      on decode_let_else(buf: bytes) -> int {
        let <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> = buf else { return -1 }
        kind * 10000 + body.len() * 100 + rest.len()
      }
      on decode_signed_len(buf: bytes) -> int {
        match buf {
          <<len:i64be, body:bytes(len), _:bytes>> => body.len()
          _ => -1
        }
      }
      on decode_const_len(buf: bytes) -> int {
        let <<hdr:bytes(HEADER_LEN), rest:bytes>> = buf else { return -1 }
        hdr.len() * 100 + rest.len()
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}
