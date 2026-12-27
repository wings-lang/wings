use wings_syntax::ast::ByteIntWidth;

use crate::lower::*;

impl Lowerer<'_> {
    pub(crate) fn read_byte_int(
        &mut self,
        source: Register,
        offset: Register,
        width: ByteIntWidth,
    ) -> Result<Register, String> {
        match width {
            ByteIntWidth::U8 => self.push(ValueType::Int, Operation::ByteAt(source, offset)),
            ByteIntWidth::I64Be => self.push(ValueType::Int, Operation::ReadI64Be(source, offset)),
            ByteIntWidth::U16Be | ByteIntWidth::U16Le => {
                let b0 = self.push(ValueType::Int, Operation::ByteAt(source, offset))?;
                let one = self.push(ValueType::Int, Operation::Constant(1))?;
                let off1 = self.push(
                    ValueType::Int,
                    Operation::Binary(Operator::Add, offset, one),
                )?;
                let b1 = self.push(ValueType::Int, Operation::ByteAt(source, off1))?;
                let eight = self.push(ValueType::Int, Operation::Constant(8))?;
                let (hi, lo) = if width == ByteIntWidth::U16Be {
                    (b0, b1)
                } else {
                    (b1, b0)
                };
                let shifted =
                    self.push(ValueType::Int, Operation::Binary(Operator::Shl, hi, eight))?;
                self.push(
                    ValueType::Int,
                    Operation::Binary(Operator::BitOr, shifted, lo),
                )
            }
            ByteIntWidth::U32Be | ByteIntWidth::U32Le => {
                let b0 = self.push(ValueType::Int, Operation::ByteAt(source, offset))?;
                let c1 = self.push(ValueType::Int, Operation::Constant(1))?;
                let off1 =
                    self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, c1))?;
                let b1 = self.push(ValueType::Int, Operation::ByteAt(source, off1))?;
                let c2 = self.push(ValueType::Int, Operation::Constant(2))?;
                let off2 =
                    self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, c2))?;
                let b2 = self.push(ValueType::Int, Operation::ByteAt(source, off2))?;
                let c3 = self.push(ValueType::Int, Operation::Constant(3))?;
                let off3 =
                    self.push(ValueType::Int, Operation::Binary(Operator::Add, offset, c3))?;
                let b3 = self.push(ValueType::Int, Operation::ByteAt(source, off3))?;
                let (s0, s1, s2, s3) = if width == ByteIntWidth::U32Be {
                    (b0, b1, b2, b3)
                } else {
                    (b3, b2, b1, b0)
                };
                let c24 = self.push(ValueType::Int, Operation::Constant(24))?;
                let c16 = self.push(ValueType::Int, Operation::Constant(16))?;
                let c8 = self.push(ValueType::Int, Operation::Constant(8))?;
                let p0 = self.push(ValueType::Int, Operation::Binary(Operator::Shl, s0, c24))?;
                let p1 = self.push(ValueType::Int, Operation::Binary(Operator::Shl, s1, c16))?;
                let p2 = self.push(ValueType::Int, Operation::Binary(Operator::Shl, s2, c8))?;
                let t0 = self.push(ValueType::Int, Operation::Binary(Operator::BitOr, p0, p1))?;
                let t1 = self.push(ValueType::Int, Operation::Binary(Operator::BitOr, t0, p2))?;
                self.push(ValueType::Int, Operation::Binary(Operator::BitOr, t1, s3))
            }
        }
    }

    pub(crate) fn compare_bytes_literal(
        &mut self,
        source: Register,
        offset: Register,
        expected: &[u8],
    ) -> Result<Register, String> {
        let mut matched = self.push(ValueType::Bool, Operation::Constant(1))?;
        let mut pos = 0usize;
        while pos + 8 <= expected.len() {
            let chunk: [u8; 8] = expected[pos..pos + 8].try_into().unwrap();
            let want = i64::from_be_bytes(chunk);
            let delta = pos as i64;
            matched = self.lower_branch_with(
                matched,
                &[],
                |this| {
                    let idx = if delta == 0 {
                        offset
                    } else {
                        let d = this.push(ValueType::Int, Operation::Constant(delta))?;
                        this.push(ValueType::Int, Operation::Binary(Operator::Add, offset, d))?
                    };
                    let actual = this.push(ValueType::Int, Operation::ReadI64Be(source, idx))?;
                    let target = this.push(ValueType::Int, Operation::Constant(want))?;
                    this.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, actual, target),
                    )
                },
                |this| this.push(ValueType::Bool, Operation::Constant(0)),
            )?;
            pos += 8;
        }
        while pos < expected.len() {
            let byte = expected[pos];
            let delta = pos as i64;
            matched = self.lower_branch_with(
                matched,
                &[],
                |this| {
                    let idx = if delta == 0 {
                        offset
                    } else {
                        let d = this.push(ValueType::Int, Operation::Constant(delta))?;
                        this.push(ValueType::Int, Operation::Binary(Operator::Add, offset, d))?
                    };
                    let actual = this.push(ValueType::Int, Operation::ByteAt(source, idx))?;
                    let target = this.push(ValueType::Int, Operation::Constant(i64::from(byte)))?;
                    this.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, actual, target),
                    )
                },
                |this| this.push(ValueType::Bool, Operation::Constant(0)),
            )?;
            pos += 1;
        }
        Ok(matched)
    }
}
