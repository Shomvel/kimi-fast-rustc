use std::fmt::Write as _;

pub(crate) fn push_json_string(json: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    json.push('"');
    for character in value.chars() {
        match character {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\u{08}' => json.push_str("\\b"),
            '\u{0c}' => json.push_str("\\f"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{00}'..='\u{1f}' => {
                let code = character as usize;
                json.push_str("\\u00");
                json.push(HEX[(code >> 4) & 0x0f] as char);
                json.push(HEX[code & 0x0f] as char);
            }
            _ => json.push(character),
        }
    }
    json.push('"');
}

pub(crate) fn push_optional_number(json: &mut String, value: Option<impl std::fmt::Display>) {
    match value {
        Some(value) => write!(json, "{value}").unwrap(),
        None => json.push_str("null"),
    }
}

pub(crate) fn push_finite_f64(json: &mut String, value: f64) {
    push_optional_number(json, value.is_finite().then_some(value));
}
