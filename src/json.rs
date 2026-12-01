use std::io;

use serde_json::{Map, Number, Value, value::RawValue};

/// Deserialize without losing duplicate names or changing numeric lexemes.
///
/// Laravel enables serde_json's arbitrary-precision numbers. Going through
/// `deserialize_any` would confuse a real object with serde's internal number
/// representation; dispatch on JSON syntax before decoding individual scalars.
pub fn decode(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    let mut parser = Parser(bytes);
    let value = parser.value(0)?;
    if parser.peek().is_some() {
        return Err(invalid("Trailing JSON content"));
    }
    Ok(value)
}

struct Parser<'a>(&'a [u8]);

impl Parser<'_> {
    fn value(&mut self, depth: u8) -> Result<Value, serde_json::Error> {
        if depth == 128 {
            return Err(invalid("JSON nesting exceeds supported depth"));
        }
        match self.peek() {
            Some(b'{') => {
                self.0 = &self.0[1..];
                let mut entries = Map::new();
                if !self.take(b'}') {
                    loop {
                        if self.peek() != Some(b'"') {
                            return Err(invalid("Expected a JSON member name"));
                        }
                        let key: String = serde_json::from_str(self.scalar()?.get())?;
                        if entries.contains_key(&key) {
                            return Err(invalid("duplicate JSON member"));
                        }
                        if !self.take(b':') {
                            return Err(invalid("Expected ':' after JSON member name"));
                        }
                        entries.insert(key, self.value(depth + 1)?);
                        if self.take(b'}') {
                            break;
                        }
                        if !self.take(b',') {
                            return Err(invalid("Expected ',' or '}'"));
                        }
                    }
                }
                Ok(Value::Object(entries))
            }
            Some(b'[') => {
                self.0 = &self.0[1..];
                let mut entries = Vec::new();
                if !self.take(b']') {
                    loop {
                        entries.push(self.value(depth + 1)?);
                        if self.take(b']') {
                            break;
                        }
                        if !self.take(b',') {
                            return Err(invalid("Expected ',' or ']'"));
                        }
                    }
                }
                Ok(Value::Array(entries))
            }
            Some(b'-' | b'0'..=b'9') => Ok(Value::Number(serde_json::from_str::<Number>(
                self.scalar()?.get(),
            )?)),
            _ => serde_json::from_str(self.scalar()?.get()),
        }
    }

    fn peek(&mut self) -> Option<u8> {
        while matches!(self.0.first(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.0 = &self.0[1..];
        }
        self.0.first().copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.0 = &self.0[1..];
            return true;
        }
        false
    }

    fn scalar(&mut self) -> Result<&RawValue, serde_json::Error> {
        let mut reader = serde_json::Deserializer::from_slice(self.0).into_iter::<&RawValue>();
        let value = reader
            .next()
            .ok_or_else(|| invalid("Expected a JSON value"))??;
        self.0 = &self.0[reader.byte_offset()..];
        Ok(value)
    }
}

fn invalid(message: &'static str) -> serde_json::Error {
    serde_json::Error::io(io::Error::new(io::ErrorKind::InvalidData, message))
}

#[cfg(test)]
mod tests {
    use super::decode;

    #[test]
    fn numeric_values_and_literal_object_names_stay_distinct() {
        let input = br#"[1.0, 123456789012345678901234, {"$serde_json::private::Number":"42"}]"#;
        let value = decode(input).unwrap();
        assert!(value[0].is_number());
        assert_eq!(value[0].to_string(), "1.0");
        assert_eq!(value[1].to_string(), "123456789012345678901234");
        assert_eq!(value[2]["$serde_json::private::Number"], "42");
        assert!(decode(br#"{"mode":{"\u0061":1,"a":2}}"#).is_err());
        assert!(decode(br#"{"value":1,}"#).is_err());
        assert!(decode(br#"[0 1]"#).is_err());
    }
}
