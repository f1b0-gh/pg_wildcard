// Copyright 2026 The pg_wildcard Authors
// SPDX-License-Identifier: Apache-2.0
use crate::Error;
use serde_json::Value;
use std::io::{self, Write};

const MAX_CONTAINERS: usize = 64;

enum Children<'a> {
    Array(std::slice::Iter<'a, Value>),
    Object(serde_json::map::Iter<'a>),
}

fn charge(left: &mut usize, bytes: usize) -> Result<(), Error> {
    *left = left.checked_sub(bytes).ok_or(Error::Size)?;
    Ok(())
}

/// Bound input traversal, the number of open containers and unescaped scalar bytes.
/// Advance only one child per level even if a hostile array contains millions of values.
fn preflight(value: &Value, limit: usize) -> Result<usize, Error> {
    let mut left = limit;
    let mut stack = Vec::new();
    let mut current = value;
    loop {
        let container = match current {
            Value::Array(values) => Some((values.len(), Children::Array(values.iter()))),
            Value::Object(map) => Some((map.len(), Children::Object(map.iter()))),
            Value::String(s) => {
                charge(&mut left, 2)?;
                charge(&mut left, s.len())?;
                None
            }
            _ => {
                charge(&mut left, 1)?;
                None
            }
        };
        if let Some((count, children)) = container {
            if stack.len() == MAX_CONTAINERS {
                return Err(Error::Size);
            }
            charge(&mut left, 2)?;
            charge(&mut left, count.saturating_sub(1))?;
            stack.push(children);
        }
        loop {
            let Some(frame) = stack.last_mut() else {
                return Ok(limit - left);
            };
            let next = match frame {
                Children::Array(iter) => iter.next(),
                Children::Object(iter) => {
                    if let Some((key, child)) = iter.next() {
                        charge(&mut left, 3)?; // Quotes and colon.
                        charge(&mut left, key.len())?;
                        Some(child)
                    } else {
                        None
                    }
                }
            };
            if let Some(next) = next {
                current = next;
                break;
            }
            stack.pop();
        }
    }
}

/// Catch JSON escapes and number formatting that exceed the preflight lower bound.
struct Capped {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Capped {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("JSON size limit"));
        }
        let needed = self.bytes.len() + data.len();
        if needed > self.bytes.capacity() {
            let target = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes
                .try_reserve_exact(target - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(value: &Value, limit: usize) -> Result<String, Error> {
    let minimum = preflight(value, limit)?;
    let mut output = Capped {
        bytes: Vec::new(),
        limit,
    };
    output
        .bytes
        .try_reserve_exact(minimum)
        .map_err(|_| Error::Size)?;
    serde_json::to_writer(&mut output, value).map_err(|_| Error::Size)?;
    String::from_utf8(output.bytes).map_err(|_| Error::Size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_encoded_size_includes_key_and_value_escapes_and_numbers() {
        for value in [
            Value::Null,
            json!({"\u{0}\n": [null, true, "é🌍", "\\\"\r", i64::MIN]}),
        ] {
            let reference = value.to_string();
            assert_eq!(encode(&value, reference.len()).unwrap(), reference);
            assert!(matches!(
                encode(&value, reference.len() - 1),
                Err(Error::Size)
            ));
        }
        assert!(matches!(
            encode(&json!("\u{0}".repeat(50)), 100),
            Err(Error::Size)
        ));
        assert!(matches!(
            encode(&json!("x".repeat(1 << 20)), 4096),
            Err(Error::Size)
        ));
        assert!(matches!(
            encode(&Value::Array(vec![Value::Null; 65536]), 64),
            Err(Error::Size)
        ));
    }

    #[test]
    fn rejects_deep_input_before_recursive_serialization() {
        let mut value = Value::Null;
        for _ in 0..MAX_CONTAINERS {
            value = Value::Array(vec![value]);
        }
        assert!(encode(&value, 4096).is_ok());
        for _ in 0..4096 {
            value = Value::Array(vec![value]);
        }
        assert!(matches!(encode(&value, 1 << 20), Err(Error::Size)));
        // Dismantle this intentionally over-deep caller-owned Value iteratively.
        while let Value::Array(mut a) = value {
            value = a.pop().unwrap();
        }
    }
}
