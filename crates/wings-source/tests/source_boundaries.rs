use wings_source::{Diagnostic, Position, Severity, SourceFile, SourceId, Span, line_starts};

#[test]
fn span_and_diagnostic_helpers() {
    let empty = Span::new(5, 5);
    assert!(!empty.contains(5));
    let span = Span::new(3, 7);
    assert!(!span.contains(2));
    assert!(span.contains(3));
    assert!(span.contains(6));
    assert!(!span.contains(7));

    let err = Diagnostic::error("E001", "boom", span).with_related(Span::new(0, 2));
    assert!(err.is_error());
    assert!(!err.is_warning());
    assert_eq!(err.severity, Severity::Error);
    assert_eq!(err.related_span, Some(Span::new(0, 2)));
    assert_eq!(err.source, None);

    let warn = Diagnostic::warning("W001", "careful", span);
    assert!(warn.is_warning());
    assert!(!warn.is_error());
    assert_eq!(warn.severity, Severity::Warning);
}

#[test]
fn source_file_handles_empty_crlf_trailing_newline_and_utf16_surrogates() {
    // Empty file.
    let empty = SourceFile::new(SourceId(0), "");
    assert_eq!(empty.text(), "");
    assert_eq!(line_starts(""), vec![0]);
    assert_eq!(
        empty.position(0),
        Some(Position {
            line: 0,
            character: 0
        })
    );
    assert_eq!(
        empty.offset(Position {
            line: 0,
            character: 0
        }),
        Some(0)
    );
    assert_eq!(empty.position(1), None);
    assert_eq!(
        empty.offset(Position {
            line: 0,
            character: 1
        }),
        None
    );
    assert_eq!(
        empty.offset(Position {
            line: 1,
            character: 0
        }),
        None
    );

    // Mixed CRLF, LF, BMP multibyte ('中', 3 bytes / 1 UTF-16 unit), and Astral emoji ('🚀', 4 bytes / 2 UTF-16 units).
    let text = "a中🚀b\r\nline2\n";
    let file = SourceFile::new(SourceId(7), text);
    assert_eq!(file.id, SourceId(7));
    assert_eq!(line_starts(text), vec![0, 11, 17]);

    // Every char boundary on line 0 (before \r\n) round-trips through position <-> offset.
    let line0_cases = [
        (0usize, 0u32), // 'a'
        (1, 1),         // '中' (3 bytes, 1 UTF-16 unit)
        (4, 2),         // '🚀' (4 bytes, 2 UTF-16 units)
        (8, 4),         // 'b'
        (9, 5),         // end of line 0 before \r\n
    ];
    for (byte_offset, utf16_col) in line0_cases {
        let pos = Position {
            line: 0,
            character: utf16_col,
        };
        assert_eq!(file.position(byte_offset), Some(pos));
        assert_eq!(file.offset(pos), Some(byte_offset));
    }

    // Offset pointing inside \r\n clamps to logical line end.
    assert_eq!(
        file.position(10),
        Some(Position {
            line: 0,
            character: 5
        })
    );

    // Non-char boundary inside multibyte characters returns None.
    assert_eq!(file.position(2), None);
    assert_eq!(file.position(5), None);
    assert_eq!(file.position(6), None);
    assert_eq!(file.position(7), None);

    // UTF-16 column landing in the middle of a surrogate pair returns None.
    assert_eq!(
        file.offset(Position {
            line: 0,
            character: 3
        }),
        None
    );
    // Out-of-range column or line returns None.
    assert_eq!(
        file.offset(Position {
            line: 0,
            character: 6
        }),
        None
    );
    assert_eq!(
        file.offset(Position {
            line: 3,
            character: 0
        }),
        None
    );

    // Line 1 and trailing empty line 2.
    assert_eq!(
        file.position(11),
        Some(Position {
            line: 1,
            character: 0
        })
    );
    assert_eq!(
        file.offset(Position {
            line: 1,
            character: 5
        }),
        Some(16)
    );
    assert_eq!(
        file.position(17),
        Some(Position {
            line: 2,
            character: 0
        })
    );
    assert_eq!(
        file.offset(Position {
            line: 2,
            character: 0
        }),
        Some(17)
    );
    assert_eq!(
        file.offset(Position {
            line: 2,
            character: 1
        }),
        None
    );
}
