//! Bounded browser implementations of the pure in-process data applets.
use super::*;
use std::cmp::Ordering;

pub const CORE_APPLETS: &[&str] = &[
    "json.get",
    "json.keys",
    "json.length",
    "json.merge",
    "json.parse",
    "json.set",
    "json.stringify",
    "list.append",
    "list.make",
    "number.add",
    "number.compare",
    "record.make",
    "record.set",
    "text.format",
    "text.lower",
    "text.replace",
    "text.upper",
];

pub fn supported_applets() -> &'static [&'static str] {
    CORE_APPLETS
}

pub(super) fn supports_name(name: &str) -> bool {
    CORE_APPLETS.contains(&name)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn supports(call: &Invocation) -> bool {
    !call.direct && supports_name(call.operation.as_str())
}

pub(super) fn execute(
    operation: &str,
    call: &Invocation,
    bindings: &BTreeMap<String, Value>,
    input: &[u8],
) -> Result<Value> {
    let args = call
        .parameters
        .iter()
        .map(|(name, value)| Ok((name.as_str(), resolve(value, bindings)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let required = |name: &str| args.get(name).with_context(|| format!("missing {name}"));
    match operation {
        "json.stringify" => Ok(Value::String(String::from_utf8(
            crate::structured::encode(required("value")?, LIMIT)?,
        )?)),
        "json.parse" => {
            let text = match args.get("text") {
                Some(Value::String(text)) => text.as_bytes(),
                Some(_) => bail!("json.parse text must be text"),
                None => input,
            };
            if text.len() > LIMIT {
                bail!("JSON text exceeds 1 MiB browser limit");
            }
            crate::structured::parse(text)
        }
        "json.get" => {
            let document = json_document(&args, input)?;
            let pointers = if let Some(value) = args.get("pointers") {
                if args.contains_key("pointer") {
                    bail!("provide pointer or pointers, not both");
                }
                let Value::List(items) = value else {
                    bail!("args.pointers must be an array of JSON Pointer strings");
                };
                let mut list = Vec::with_capacity(items.len());
                for item in items {
                    let Value::String(pointer) = item else {
                        bail!("args.pointers entries must be strings");
                    };
                    check_pointer(pointer)?;
                    list.push(pointer.as_str());
                }
                list
            } else {
                let pointer = optional_pointer(&args)?;
                check_pointer(pointer)?;
                vec![pointer]
            };
            let mut saw_null = false;
            for pointer in pointers {
                if let Some(found) = json_lookup(&document, pointer)? {
                    if found.is_null() {
                        saw_null = true;
                        continue;
                    }
                    let value = crate::structured::from_json(found.clone());
                    crate::structured::encode(&value, LIMIT)?;
                    return Ok(value);
                }
            }
            if let Some(default) = args.get("default") {
                crate::structured::encode(default, LIMIT)?;
                return Ok(default.clone());
            }
            if saw_null {
                return Ok(Value::Null);
            }
            bail!("no JSON Pointer identifies a value")
        }
        "json.keys" => {
            let document = json_document(&args, input)?;
            let pointer = optional_pointer(&args)?;
            check_pointer(pointer)?;
            let Some(serde_json::Value::Object(fields)) = json_lookup(&document, pointer)? else {
                bail!("the selected JSON value must be an object");
            };
            let mut keys: Vec<String> = fields.keys().cloned().collect();
            keys.sort_unstable();
            let result = Value::List(keys.into_iter().map(Value::String).collect());
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "json.length" => {
            let document = json_document(&args, input)?;
            let pointer = optional_pointer(&args)?;
            check_pointer(pointer)?;
            let Some(target) = json_lookup(&document, pointer)? else {
                bail!("JSON Pointer does not identify a value");
            };
            let length = match target {
                serde_json::Value::Array(items) => items.len(),
                serde_json::Value::Object(fields) => fields.len(),
                serde_json::Value::String(text) => text.chars().count(),
                _ => bail!("json.length requires an array, object, or string"),
            };
            Ok(Value::Integer(
                i64::try_from(length).context("length exceeds integer range")?,
            ))
        }
        "json.merge" => {
            let Value::Record(left) = required("left")? else {
                bail!("args.left must be an object");
            };
            let Value::Record(right) = required("right")? else {
                bail!("args.right must be an object");
            };
            let mut merged = left.clone();
            for (key, value) in right {
                merged.insert(key.clone(), value.clone());
            }
            let result = Value::Record(merged);
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "json.set" => {
            let mut document = json_document(&args, input)?;
            let pointer = optional_pointer(&args)?;
            check_pointer(pointer)?;
            let value = crate::structured::to_json(required("value")?)?;
            if pointer.is_empty() {
                document = value;
            } else {
                let (parent, key) = pointer.rsplit_once('/').context("invalid JSON pointer")?;
                let key = key.replace("~1", "/").replace("~0", "~");
                let target = document
                    .pointer_mut(parent)
                    .context("JSON pointer parent is absent")?;
                match target {
                    serde_json::Value::Object(fields) => {
                        fields.insert(key, value);
                    }
                    serde_json::Value::Array(items) => {
                        let index = if key == "-" {
                            items.len()
                        } else {
                            parse_array_index(&key)?
                        };
                        if index == items.len() {
                            items.push(value);
                        } else {
                            *items.get_mut(index).context("JSON array index is absent")? = value;
                        }
                    }
                    _ => bail!("JSON pointer parent must be an object or array"),
                }
            }
            let value = crate::structured::from_json(document);
            crate::structured::encode(&value, LIMIT)?;
            Ok(value)
        }
        "record.make" => {
            let Value::Record(fields) = required("fields")? else {
                bail!("args.fields must be an object");
            };
            let result = Value::Record(fields.clone());
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "record.set" => {
            let Value::Record(record) = required("record")? else {
                bail!("args.record must be an object");
            };
            let Value::String(key) = required("key")? else {
                bail!("args.key must be a string");
            };
            let value = required("value")?;
            let mut updated = record.clone();
            updated.insert(key.clone(), value.clone());
            let result = Value::Record(updated);
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "list.make" => {
            if args.contains_key("flatten") {
                bail!("args.flatten is not implemented");
            }
            let Value::List(items) = required("items")? else {
                bail!("args.items must be an array");
            };
            let result = Value::List(items.clone());
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "list.append" => {
            let Value::List(list) = required("list")? else {
                bail!("args.list must be an array");
            };
            let mut extended = list.clone();
            match (args.get("item"), args.get("items")) {
                (Some(_), Some(_)) => bail!("args.item and args.items cannot both be set"),
                (Some(item), None) => extended.push(item.clone()),
                (None, Some(Value::List(items))) => extended.extend(items.iter().cloned()),
                (None, Some(_)) => bail!("args.items must be an array"),
                (None, None) => bail!("args.item is required"),
            }
            let result = Value::List(extended);
            crate::structured::encode(&result, LIMIT)?;
            Ok(result)
        }
        "text.upper" => {
            let text = text_input(&args, input)?;
            if text.len() > LIMIT {
                bail!("text input exceeds 1 MiB browser limit");
            }
            let output = text.to_uppercase();
            if output.len() > LIMIT {
                bail!("output exceeds 1 MiB browser limit");
            }
            Ok(Value::String(output))
        }
        "text.lower" => {
            let text = text_input(&args, input)?;
            if text.len() > LIMIT {
                bail!("text input exceeds 1 MiB browser limit");
            }
            let output = text.to_lowercase();
            if output.len() > LIMIT {
                bail!("output exceeds 1 MiB browser limit");
            }
            Ok(Value::String(output))
        }
        "text.replace" => {
            let text = text_input(&args, input)?;
            let Value::String(from) = required("old")? else {
                bail!("args.old must be a string");
            };
            let Value::String(to) = required("new")? else {
                bail!("args.new must be a string");
            };
            if from.is_empty() {
                bail!("args.old cannot be empty");
            }
            if text.len() > LIMIT || to.len() > LIMIT {
                bail!("text input exceeds 1 MiB browser limit");
            }
            let mut result = String::new();
            let mut copied = 0;
            for (offset, _) in text.match_indices(from.as_str()) {
                result.push_str(&text[copied..offset]);
                result.push_str(to);
                if result.len() > LIMIT {
                    bail!("output exceeds 1 MiB browser limit");
                }
                copied = offset + from.len();
            }
            result.push_str(&text[copied..]);
            if result.len() > LIMIT {
                bail!("output exceeds 1 MiB browser limit");
            }
            Ok(Value::String(result))
        }
        "text.format" => {
            let Value::String(template) = required("template")? else {
                bail!("template must be text");
            };
            let Value::Record(values) = required("values")? else {
                bail!("values must be a record");
            };
            if !matches!(required("escape")?, Value::String(mode) if mode == "plain") {
                bail!("browser text.format supports only escape plain");
            }
            let mut output = String::new();
            let mut rest = template.as_str();
            while let Some(start) = rest.find("{{") {
                let (before, brace) = rest.split_at(start);
                output.push_str(before);
                if let Some(tail) = brace.strip_prefix("{{{{") {
                    output.push_str("{{");
                    rest = tail;
                } else {
                    let body = &brace[2..];
                    let end = body.find("}}").context("unterminated placeholder")?;
                    let name = body[..end].trim_matches([' ', '\t']);
                    if name.is_empty()
                        || name.len() > 128
                        || !name.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                        })
                    {
                        bail!("invalid placeholder name");
                    }
                    match values
                        .get(name)
                        .with_context(|| format!("no value for placeholder {name:?}"))?
                    {
                        Value::String(text) => output.push_str(text),
                        Value::Integer(number) => output.push_str(&number.to_string()),
                        Value::Number(number) => output.push_str(&number.to_string()),
                        Value::Bool(flag) => output.push_str(if *flag { "true" } else { "false" }),
                        _ => bail!("placeholder must be text, a number or a boolean"),
                    }
                    rest = &body[end + 2..];
                }
                if output.len().saturating_add(rest.len()) > LIMIT {
                    bail!("formatted output exceeds 1 MiB browser limit");
                }
            }
            output.push_str(rest);
            if output.len() > LIMIT {
                bail!("formatted output exceeds 1 MiB browser limit");
            }
            Ok(Value::String(output))
        }
        "number.add" => {
            let left = as_json_number(required("left")?, "left")?;
            let right = as_json_number(required("right")?, "right")?;
            if let (Some(l), Some(r)) = (number_as_i128(&left), number_as_i128(&right)) {
                let sum = l.checked_add(r).context("integer arithmetic overflowed")?;
                let number = serde_json::Number::from_i128(sum)
                    .context("integer result exceeds JSON's supported range")?;
                return Ok(crate::structured::from_json(serde_json::Value::Number(
                    number,
                )));
            }
            let l = left.as_f64().context("args.left must be a finite number")?;
            let r = right
                .as_f64()
                .context("args.right must be a finite number")?;
            let sum = l + r;
            let number =
                serde_json::Number::from_f64(sum).context("numeric result is not finite")?;
            Ok(crate::structured::from_json(serde_json::Value::Number(
                number,
            )))
        }
        "number.compare" => {
            let left = as_json_number(required("left")?, "left")?;
            let right = as_json_number(required("right")?, "right")?;
            let ordering = numeric_order(&left, &right)?;
            Ok(Value::Integer(match ordering {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            }))
        }
        _ => bail!("unsupported browser data applet {operation:?}"),
    }
}

fn json_document(args: &BTreeMap<&str, Value>, input: &[u8]) -> Result<serde_json::Value> {
    match args.get("document") {
        Some(document) => crate::structured::to_json(document),
        None => {
            if input.len() > LIMIT {
                bail!("JSON input exceeds 1 MiB browser limit");
            }
            crate::structured::parse_json_value(input)
        }
    }
}

fn optional_pointer<'a>(args: &'a BTreeMap<&str, Value>) -> Result<&'a str> {
    match args.get("pointer") {
        Some(Value::String(pointer)) => Ok(pointer.as_str()),
        Some(_) => bail!("JSON pointer must be text"),
        None => Ok(""),
    }
}

fn check_pointer(pointer: &str) -> Result<()> {
    crate::structured::validate_pointer(pointer)?;
    if pointer.len() > 4096 || pointer.bytes().filter(|byte| *byte == b'/').count() > 256 {
        bail!("JSON pointer exceeds browser limit");
    }
    Ok(())
}

fn parse_array_index(key: &str) -> Result<usize> {
    if key.is_empty()
        || (key.len() > 1 && key.starts_with('0'))
        || !key.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("invalid JSON array index");
    }
    key.parse::<usize>().context("invalid JSON array index")
}

fn json_lookup<'a>(
    document: &'a serde_json::Value,
    pointer: &str,
) -> Result<Option<&'a serde_json::Value>> {
    if pointer.is_empty() {
        return Ok(Some(document));
    }
    let mut current = document;
    for part in pointer[1..].split('/') {
        let key = part.replace("~1", "/").replace("~0", "~");
        current = match current {
            serde_json::Value::Object(fields) => match fields.get(&key) {
                Some(value) => value,
                None => return Ok(None),
            },
            serde_json::Value::Array(items) => {
                if key == "-" {
                    return Ok(None);
                }
                let index = parse_array_index(&key)?;
                match items.get(index) {
                    Some(value) => value,
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
    }
    Ok(Some(current))
}

fn text_input<'a>(args: &'a BTreeMap<&str, Value>, input: &'a [u8]) -> Result<&'a str> {
    match args.get("text") {
        Some(Value::String(text)) => Ok(text.as_str()),
        Some(_) => bail!("args.text must be a string"),
        None => std::str::from_utf8(input).context("text input must be valid UTF-8"),
    }
}

fn as_json_number(value: &Value, name: &str) -> Result<serde_json::Number> {
    match value {
        Value::Integer(n) => Ok(serde_json::Number::from(*n)),
        Value::Number(n) => Ok(n.clone()),
        _ => bail!("args.{name} must be a finite number"),
    }
}

fn number_as_i128(number: &serde_json::Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

fn numeric_order(left: &serde_json::Number, right: &serde_json::Number) -> Result<Ordering> {
    match (number_as_i128(left), number_as_i128(right)) {
        (Some(a), Some(b)) => Ok(a.cmp(&b)),
        (Some(integer), None) => compare_integer_float(
            integer,
            right.as_f64().context("numeric value must be finite")?,
        ),
        (None, Some(integer)) => compare_integer_float(
            integer,
            left.as_f64().context("numeric value must be finite")?,
        )
        .map(Ordering::reverse),
        (None, None) => left
            .as_f64()
            .zip(right.as_f64())
            .and_then(|(a, b)| a.partial_cmp(&b))
            .context("numeric values must be finite"),
    }
}

fn compare_integer_float(integer: i128, float: f64) -> Result<Ordering> {
    if !float.is_finite() {
        bail!("numeric value must be finite");
    }
    if float >= 18_446_744_073_709_551_616.0 {
        return Ok(Ordering::Less);
    }
    if float < i64::MIN as f64 {
        return Ok(Ordering::Greater);
    }
    let truncated = float.trunc() as i128;
    Ok(match integer.cmp(&truncated) {
        Ordering::Equal if float > truncated as f64 => Ordering::Less,
        Ordering::Equal if float < truncated as f64 => Ordering::Greater,
        ordering => ordering,
    })
}
