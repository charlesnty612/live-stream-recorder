//! STT (Serialized Text Transfer) codec for Douyu.
//!
//! STT is a simple text-based serialization format used by Douyu:
//! - Key-value pairs: `key@=value/`
//! - Nested structures use recursive parsing
//! - Special characters: `@A` -> `@`, `@S` -> `/`

use std::collections::HashMap;

const MAX_DECODE_DEPTH: usize = 64;

/// Decode STT format to a nested structure.
pub fn decode(input: &str) -> SttValue {
    decode_at_depth(input, 0)
}

fn decode_at_depth(input: &str, depth: usize) -> SttValue {
    // Repeated `@=` separators can otherwise exhaust the thread stack.
    if depth >= MAX_DECODE_DEPTH {
        return SttValue::String(decode_string(input));
    }

    if input.contains('/') {
        let items: Vec<&str> = input.split('/').filter(|s| !s.is_empty()).collect();
        let mut dict = HashMap::new();
        let mut list = Vec::new();

        for item in items {
            let decoded = decode_at_depth(item, depth + 1);
            if let SttValue::Map(map) = decoded {
                dict.extend(map);
            } else {
                list.push(decoded);
            }
        }

        if !list.is_empty() && !dict.is_empty() {
            // M35: mixed content used to return only the List and silently
            // drop every map entry. Keep both halves instead.
            SttValue::Mixed { map: dict, list }
        } else if !list.is_empty() {
            SttValue::List(list)
        } else {
            SttValue::Map(dict)
        }
    } else if input.contains("@=") {
        if let Some((key, value)) = input.split_once("@=") {
            let mut map = HashMap::new();
            let key_decoded = decode_string(key);
            let value_decoded = decode_at_depth(value, depth + 1);
            map.insert(key_decoded, value_decoded);
            SttValue::Map(map)
        } else {
            SttValue::String(decode_string(input))
        }
    } else {
        SttValue::String(decode_string(input))
    }
}

/// Decode special characters in STT string.
fn decode_string(s: &str) -> String {
    s.replace("@S", "/").replace("@A", "@")
}

/// Encode a string for STT format.
#[allow(dead_code)]
fn encode_string(s: &str) -> String {
    s.replace("@", "@A").replace("/", "@S")
}

/// STT value types.
#[derive(Debug, Clone)]
pub enum SttValue {
    String(String),
    Map(HashMap<String, SttValue>),
    List(Vec<SttValue>),
    /// Content that mixes map entries and bare string items. `get` /
    /// `get_str` read the map half; `as_list` reads the list half.
    Mixed {
        map: HashMap<String, SttValue>,
        list: Vec<SttValue>,
    },
}

impl SttValue {
    /// Get as string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            SttValue::String(s) => Some(s),
            _ => None,
        }
    }

    /// Get the list half of a `List` or `Mixed` value.
    pub fn as_list(&self) -> Option<&[SttValue]> {
        match self {
            SttValue::List(list) => Some(list),
            SttValue::Mixed { list, .. } => Some(list),
            _ => None,
        }
    }

    /// Get value from map by key.
    pub fn get(&self, key: &str) -> Option<&SttValue> {
        match self {
            SttValue::Map(map) => map.get(key),
            SttValue::Mixed { map, .. } => map.get(key),
            _ => None,
        }
    }

    /// Get string value from map by key.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_simple() {
        let input = "type@=chatmsg/txt@=hello/";
        let result = decode(input);

        assert_eq!(result.get_str("type"), Some("chatmsg"));
        assert_eq!(result.get_str("txt"), Some("hello"));
    }

    #[test]
    fn test_decode_special_chars() {
        let input = "txt@=hello@Aworld@Stest/";
        let result = decode(input);

        assert_eq!(result.get_str("txt"), Some("hello@world/test"));
    }

    #[test]
    fn test_decode_nested() {
        let input = "type@=chatmsg/nn@=user1/txt@=test message/col@=1/";
        let result = decode(input);

        assert_eq!(result.get_str("type"), Some("chatmsg"));
        assert_eq!(result.get_str("nn"), Some("user1"));
        assert_eq!(result.get_str("txt"), Some("test message"));
        assert_eq!(result.get_str("col"), Some("1"));
    }

    #[test]
    fn mixed_map_and_string_content_keeps_both_halves() {
        // M35: previously the map was silently dropped when any bare
        // string item existed.
        let result = decode("type@=chatmsg/plain-note/");
        assert_eq!(result.get_str("type"), Some("chatmsg"));
        let list = result.as_list().expect("mixed content keeps its list half");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].as_str(), Some("plain-note"));

        // Pure shapes are unchanged.
        assert!(matches!(decode("a@=1/b@=2/"), SttValue::Map(_)));
        assert!(matches!(decode("x/y/"), SttValue::List(_)));
    }

    #[test]
    fn escaped_literal_escape_sequences_round_trip() {
        let text = "literal @S and @A / @";
        let input = format!("txt@={}/", encode_string(text));
        assert_eq!(decode(&input).get_str("txt"), Some(text));
    }

    #[test]
    fn deeply_nested_values_do_not_overflow_the_stack() {
        let input = "key@=".repeat(100_000);
        let _ = decode(&input);
    }
}
