//! Minimal hex and JSON-RPC quantity helpers.
//!
//! Strict: a quantity is `0x` followed by hex digits only (no sign, no
//! whitespace), so `0x+f` is rejected rather than read as 15.

use crate::error::RpcError;

/// Encode bytes as a `0x`-prefixed lowercase hex string.
pub fn encode(data: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(2 + data.len() * 2);
    s.push_str("0x");
    for b in data {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 0xf) as usize] as char);
    }
    s
}

/// Decode a `0x`-prefixed (or bare) hex string into bytes.
pub fn decode(s: &str) -> Result<Vec<u8>, RpcError> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    if !s.len().is_multiple_of(2) {
        return Err(RpcError::InvalidResponse("odd-length hex data".into()));
    }
    let nibble = |c: u8| -> Result<u8, RpcError> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => Err(RpcError::InvalidResponse("invalid hex data".into())),
        }
    };
    s.as_bytes()
        .chunks(2)
        .map(|p| Ok((nibble(p[0])? << 4) | nibble(p[1])?))
        .collect()
}

/// The hex digits of a quantity: `0x` (or `0X`) and at least one hex digit.
fn quantity_digits(s: &str) -> Result<&str, RpcError> {
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or_else(|| RpcError::InvalidResponse("quantity is not 0x-prefixed".into()))?;
    if digits.is_empty() {
        return Err(RpcError::InvalidResponse("empty quantity".into()));
    }
    // `from_str_radix` accepts a leading sign: "+f" would parse as 15.
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RpcError::InvalidResponse("invalid quantity".into()));
    }
    Ok(digits)
}

/// Parse a JSON-RPC quantity (`0x`-prefixed hex, no leading-zero rule
/// enforced). A value past `u128::MAX` is an error.
pub fn parse_quantity(s: &str) -> Result<u128, RpcError> {
    u128::from_str_radix(quantity_digits(s)?, 16)
        .map_err(|_| RpcError::InvalidResponse("quantity out of range".into()))
}

/// What a saturating read returns for a `uint256` past `u128`: 2^128 - 1,
/// which only a broken or hostile endpoint reports, so not a figure to
/// show or trust.
pub const SATURATED: u128 = u128::MAX;

/// Parse a JSON-RPC quantity, saturating at [`SATURATED`].
pub fn parse_quantity_saturating(s: &str) -> Result<u128, RpcError> {
    let digits = quantity_digits(s)?.trim_start_matches('0');
    if digits.len() > 32 {
        return Ok(SATURATED);
    }
    if digits.is_empty() {
        return Ok(0);
    }
    u128::from_str_radix(digits, 16)
        .map_err(|_| RpcError::InvalidResponse("invalid quantity".into()))
}

/// Parse a JSON-RPC quantity that must fit in a `u64`.
pub(crate) fn parse_u64(s: &str) -> Result<u64, RpcError> {
    u64::try_from(parse_quantity(s)?)
        .map_err(|_| RpcError::InvalidResponse("quantity out of range".into()))
}

/// Parse a JSON value holding a quantity string into a `u64`.
pub(crate) fn value_u64(v: &serde_json::Value) -> Result<u64, RpcError> {
    match v.as_str() {
        Some(s) => parse_u64(s),
        None => Err(RpcError::InvalidResponse("expected a hex quantity".into())),
    }
}

/// Format a `u64` as a JSON-RPC quantity.
pub(crate) fn quantity(n: u64) -> String {
    format!("0x{n:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        assert_eq!(encode(&[0xde, 0xad, 0x01]), "0xdead01");
        assert_eq!(decode("0xDEad01").unwrap(), vec![0xde, 0xad, 0x01]);
        assert_eq!(decode("0x").unwrap(), Vec::<u8>::new());
        assert!(decode("0x1").is_err());
        assert!(decode("0xzz").is_err());
        assert_eq!(parse_quantity("0x10").unwrap(), 16);
        assert!(parse_quantity("10").is_err());
        assert!(parse_quantity("0x").is_err());
        assert!(parse_u64("0x1ffffffffffffffff").is_err());
        assert_eq!(quantity(255), "0xff");
    }

    #[test]
    fn signs_and_junk_are_rejected() {
        for bad in ["0x+f", "0x-1", "0x 1", "+0xf", "0xg", "12", "0x"] {
            assert!(parse_quantity(bad).is_err(), "{bad:?}");
            assert!(parse_quantity_saturating(bad).is_err(), "{bad:?}");
        }
        assert!(decode("0x+f").is_err());
        assert!(decode("+f-1").is_err());
        assert_eq!(decode("0x0a0B").unwrap(), vec![10, 11]);
    }

    #[test]
    fn saturating_quantities() {
        assert_eq!(parse_quantity_saturating("0x0").unwrap(), 0);
        assert_eq!(parse_quantity_saturating("0x000").unwrap(), 0);
        assert_eq!(parse_quantity_saturating("0X1b").unwrap(), 27);
        let big = format!("0x1{}", "0".repeat(40));
        assert_eq!(parse_quantity_saturating(&big).unwrap(), u128::MAX);
        assert!(parse_quantity(&big).is_err());
        let max = format!("0x{}", "f".repeat(32));
        assert_eq!(parse_quantity(&max).unwrap(), u128::MAX);
        // Leading zeros don't count towards the width.
        let padded = format!("0x{}1", "0".repeat(63));
        assert_eq!(parse_quantity_saturating(&padded).unwrap(), 1);
    }
}
