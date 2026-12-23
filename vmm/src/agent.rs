//! Evaluates gdb's agent expressions: the conditions of breakpoints, which gdb
//! compiles to bytecode for the server to check itself (gdb's manual, "Agent
//! Expressions"). A condition that is seldom true then costs no exchange with
//! gdb each time it is not.

/// More steps than any condition takes: it loops.
const STEPS: usize = 10_000;

/// What an expression can look at.
pub trait Context {
    fn register(&self, number: u16) -> Option<u64>;
    fn read(&self, address: u64, buf: &mut [u8]) -> bool;
}

/// The value of an expression; none if it cannot be told here: it reads memory
/// that is not there, or needs what is not supported.
pub fn evaluate(code: &[u8], context: &impl Context) -> Option<u64> {
    let mut stack: Vec<u64> = Vec::new();
    let mut at = 0;
    for _ in 0..STEPS {
        let op = *code.get(at)?;
        at += 1;
        // The operand that follows the opcode, big-endian.
        let mut operand = |len: usize| {
            let bytes = code.get(at..at + len)?;
            at += len;
            Some(bytes.iter().fold(0u64, |value, b| value << 8 | u64::from(*b)))
        };
        let value = match op {
            // Two operands from the stack.
            0x02..=0x0b | 0x0f..=0x11 | 0x13..=0x15 => {
                let (b, a) = (stack.pop()?, stack.pop()?);
                let (signed_a, signed_b) = (a as i64, b as i64);
                match op {
                    0x02 => a.wrapping_add(b),
                    0x03 => a.wrapping_sub(b),
                    0x04 => a.wrapping_mul(b),
                    0x05 => signed_a.checked_div(signed_b)? as u64,
                    0x06 => a.checked_div(b)?,
                    0x07 => signed_a.checked_rem(signed_b)? as u64,
                    0x08 => a.checked_rem(b)?,
                    0x09 => a.checked_shl(b.try_into().ok()?).unwrap_or(0),
                    0x0a => (signed_a >> b.min(63)) as u64,
                    0x0b => a.checked_shr(b.try_into().ok()?).unwrap_or(0),
                    0x0f => a & b,
                    0x10 => a | b,
                    0x11 => a ^ b,
                    0x13 => u64::from(a == b),
                    0x14 => u64::from(signed_a < signed_b),
                    0x15 => u64::from(a < b),
                    _ => unreachable!("the arm's own range"),
                }
            }
            0x0e => u64::from(stack.pop()? == 0),
            0x12 => !stack.pop()?,
            // Sign- and zero-extension from a number of bits.
            0x16 | 0x2a => {
                let shift = 64u32.checked_sub(operand(1)? as u32).filter(|shift| *shift < 64)?;
                let value = stack.pop()? << shift;
                if op == 0x16 { ((value as i64) >> shift) as u64 } else { value >> shift }
            }
            // Memory, 1, 2, 4 or 8 bytes.
            0x17..=0x1a => {
                let mut bytes = [0u8; 8];
                let len = 1 << (op - 0x17);
                if !context.read(stack.pop()?, &mut bytes[..len]) {
                    return None;
                }
                u64::from_le_bytes(bytes)
            }
            0x20 => {
                let target = operand(2)?;
                if stack.pop()? != 0 {
                    at = target as usize;
                }
                continue;
            }
            0x21 => {
                at = operand(2)? as usize;
                continue;
            }
            0x22..=0x25 => operand(1 << (op - 0x22))?,
            0x26 => context.register(operand(2)? as u16)?,
            0x27 => return stack.pop(),
            0x28 => *stack.last()?,
            0x29 => {
                stack.pop()?;
                continue;
            }
            0x2b => {
                let (b, a) = (stack.pop()?, stack.pop()?);
                stack.push(b);
                a
            }
            0x32 => {
                let depth = operand(1)? as usize;
                *stack.iter().rev().nth(depth)?
            }
            0x33 => {
                let (c, b, a) = (stack.pop()?, stack.pop()?, stack.pop()?);
                stack.extend([c, a]);
                b
            }
            _ => return None,
        };
        stack.push(value);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;

    impl Context for Fixed {
        fn register(&self, number: u16) -> Option<u64> {
            (number < 17).then_some(u64::from(number) * 0x100)
        }

        fn read(&self, address: u64, buf: &mut [u8]) -> bool {
            buf.fill(address as u8);
            address < 0x1000
        }
    }

    #[test]
    fn it_evaluates_what_gdb_compiles() {
        let value = |code: &[u8]| evaluate(code, &Fixed);
        // turn == 50000, turn being a 32-bit variable in RSI (register 4).
        let turn = [0x26, 0, 4, 0x16, 32, 0x23, 0xc3, 0x50, 0x13, 0x27];
        assert_eq!(value(&turn), Some(0));
        assert_eq!(value(&[0x26, 0, 4, 0x16, 32, 0x23, 4, 0, 0x13, 0x27]), Some(1));
        // *(int *)(rbp - 4) < 0, rbp being register 6.
        assert_eq!(value(&[0x26, 0, 6, 0x22, 0x7c, 0x03, 0x19, 0x16, 32, 0x22, 0, 0x14, 0x27]), Some(1));
        // a && b, as jumps: 1 && 0.
        let and = [0x22, 1, 0x20, 0, 8, 0x21, 0, 13, 0x22, 0, 0x20, 0, 18, 0x22, 0, 0x21, 0, 20, 0x22, 1, 0x27];
        assert_eq!(value(&and), Some(0));
        assert_eq!(value(&[0x22, 0xff, 0x16, 8, 0x27]), Some(u64::MAX));
        assert_eq!(value(&[0x22, 0xff, 0x16, 8, 0x2a, 16, 0x27]), Some(0xffff));
        assert_eq!(value(&[0x22, 7, 0x22, 2, 0x2b, 0x03, 0x27]), Some(2u64.wrapping_sub(7)));
        assert_eq!(value(&[0x22, 1, 0x22, 2, 0x22, 3, 0x33, 0x29, 0x29, 0x27]), Some(3));
        assert_eq!(value(&[0x22, 1, 0x22, 2, 0x32, 1, 0x27]), Some(1));
    }

    #[test]
    fn what_it_cannot_tell_is_none() {
        let value = |code: &[u8]| evaluate(code, &Fixed);
        assert_eq!(value(&[0x23, 0x20, 0, 0x17, 0x27]), None); // no memory there
        assert_eq!(value(&[0x22, 1, 0x22, 0, 0x05, 0x27]), None); // a division by zero
        assert_eq!(value(&[0x26, 0, 99, 0x27]), None); // no such register
        assert_eq!(value(&[0x01, 0x27]), None); // floating point
        assert_eq!(value(&[0x21, 0, 0]), None); // forever
        assert_eq!(value(&[0x02, 0x27]), None);
        assert_eq!(value(&[0x22]), None);
        assert_eq!(value(&[]), None);
    }
}
