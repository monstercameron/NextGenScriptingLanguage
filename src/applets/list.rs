//! Bounded list operations and the shared item-limit contract.
//!
//! # Item-limit vs byte-bound contract
//!
//! [`ITEM_LIMIT`] (10,000,000 items) is shared by the list, CSV, glob, and JSON
//! applets. It replaces the earlier 100,000-item ceiling so large array and
//! tabular pipelines are governed by the byte budget (`super::shared::MAX_BYTES`,
//! 16 MiB) and cooperative cancellation rather than an arbitrary row count.
//! [`ITEM_LIMIT`] remains as a DoS backstop against inputs that pack extreme
//! counts of tiny elements (such as empty arrays or single-digit integers) to
//! exhaust memory before hitting the byte cap.

use super::{checkpoint_work, invalid, AppletError, ExecutionContext};
use serde_json::{Map, Value};

/// The item bound shared by the list, CSV, glob and JSON applets. It is generous on
/// purpose: the output byte limit still applies, and the bound only stops hostile input
/// from exhausting memory.
pub(super) const ITEM_LIMIT: usize = 10_000_000;

fn list<'a>(
    args: &'a Map<String, Value>,
    name: &str,
    context: &ExecutionContext<'_>,
) -> Result<&'a [Value], AppletError> {
    let values = args
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| invalid(format!("args.{name} must be a list")))?;
    if values.len() > ITEM_LIMIT {
        return Err(invalid(format!("list exceeds {ITEM_LIMIT} items")));
    }
    super::shared::check_values(values, context)?;
    Ok(values)
}

fn index(value: i64, len: usize) -> Result<usize, AppletError> {
    let index = if value < 0 {
        (len as i64).checked_add(value)
    } else {
        Some(value)
    }
    .ok_or_else(|| invalid("list index is out of range"))?;
    usize::try_from(index)
        .ok()
        .filter(|index| *index <= len)
        .ok_or_else(|| invalid("list index is out of range"))
}

/// Narrows an unsigned JSON magnitude to `usize`, returning `None` instead of
/// wrapping when it exceeds `max`. Callers pass `usize::MAX as u64`; tests pass
/// smaller maxima to exercise 32-bit limits on any host.
pub(super) fn usize_within(value: u64, max: u64) -> Option<usize> {
    if value <= max {
        usize::try_from(value).ok()
    } else {
        None
    }
}

pub(super) fn run(
    operation: &str,
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match operation {
        "list.range" => {
            let start = args
                .get("start")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid("args.start must be an integer"))?;
            let stop = args
                .get("stop")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid("args.stop must be an integer"))?;
            let step = match args.get("step") {
                None => {
                    if start <= stop {
                        1
                    } else {
                        -1
                    }
                }
                Some(value) => value
                    .as_i64()
                    .ok_or_else(|| invalid("args.step must be an integer"))?,
            };
            if step == 0 {
                return Err(invalid("args.step cannot be zero"));
            }
            let mut values = Vec::new();
            let mut current = start;
            while if step > 0 {
                current < stop
            } else {
                current > stop
            } {
                if values.len() == ITEM_LIMIT {
                    return Err(invalid(format!(
                        "list.range exceeds the {ITEM_LIMIT} item limit"
                    )));
                }
                checkpoint_work(context, values.len())?;
                values.push(Value::from(current));
                // A step beyond the integer domain is necessarily beyond the
                // representable stop in the same direction, so the range is done.
                match current.checked_add(step) {
                    Some(next) => current = next,
                    None => break,
                }
            }
            Ok(Value::Array(values))
        }
        "list.enumerate" => {
            let items = list(args, "items", context)?;
            let mut output = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                checkpoint_work(context, index)?;
                let mut entry = Map::new();
                entry.insert("index".to_owned(), Value::from(index));
                entry.insert("item".to_owned(), item.clone());
                output.push(Value::Object(entry));
            }
            Ok(Value::Array(output))
        }
        "list.slice" => {
            let values = list(args, "items", context)?;
            let offset = args
                .get("offset")
                .and_then(Value::as_i64)
                .ok_or_else(|| invalid("args.offset must be an integer"))?;
            let start = index(offset, values.len())?;
            let length = args
                .get("length")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("args.length must be nonnegative"))?;
            let length = usize_within(length, usize::MAX as u64)
                .ok_or_else(|| invalid("list.slice range is out of bounds"))?;
            let end = start
                .checked_add(length)
                .filter(|end| *end <= values.len())
                .ok_or_else(|| invalid("list.slice range is out of bounds"))?;
            Ok(Value::Array(values[start..end].to_vec()))
        }
        "list.first" | "list.last" | "list.rest" => {
            let values = list(args, "items", context)?;
            match operation {
                "list.first" => values
                    .first()
                    .cloned()
                    .ok_or_else(|| invalid("list.first requires a nonempty list")),
                "list.last" => values
                    .last()
                    .cloned()
                    .ok_or_else(|| invalid("list.last requires a nonempty list")),
                _ => Ok(Value::Array(values.get(1..).unwrap_or_default().to_vec())),
            }
        }
        "list.reverse" => {
            let mut result = list(args, "items", context)?.to_vec();
            result.reverse();
            Ok(Value::Array(result))
        }
        "list.concat" => {
            let lists = list(args, "items", context)?;
            let mut out = Vec::new();
            for (idx, sublist) in lists.iter().enumerate() {
                checkpoint_work(context, idx)?;
                let sublist = sublist
                    .as_array()
                    .ok_or_else(|| invalid(format!("args.items[{idx}] must be a list")))?;
                if out
                    .len()
                    .checked_add(sublist.len())
                    .is_none_or(|size| size > ITEM_LIMIT)
                {
                    return Err(invalid(format!(
                        "list.concat exceeds the {ITEM_LIMIT} item limit"
                    )));
                }
                out.extend(sublist.iter().cloned());
            }
            Ok(Value::Array(out))
        }
        "list.flatten" => {
            let depth = match args.get("depth") {
                None => u64::MAX,
                Some(value) => value
                    .as_u64()
                    .ok_or_else(|| invalid("args.depth must be a nonnegative integer"))?,
            };
            let mut out = Vec::new();
            let mut pending = list(args, "items", context)?
                .iter()
                .rev()
                .map(|value| (value, depth))
                .collect::<Vec<_>>();
            let mut work = 0usize;
            while let Some((value, remaining)) = pending.pop() {
                checkpoint_work(context, work)?;
                work += 1;
                if work > 1_000_000 {
                    return Err(invalid("list.flatten exceeds the traversal limit"));
                }
                if let Some(values) = value.as_array().filter(|_| remaining > 0) {
                    if pending
                        .len()
                        .checked_add(values.len())
                        .is_none_or(|size| size > 1_000_000)
                    {
                        return Err(invalid("list.flatten exceeds the traversal limit"));
                    }
                    pending.extend(values.iter().rev().map(|item| (item, remaining - 1)));
                } else {
                    if out.len() == ITEM_LIMIT {
                        return Err(invalid(format!(
                            "list.flatten exceeds the {ITEM_LIMIT} item limit"
                        )));
                    }
                    out.push(value.clone());
                }
            }
            Ok(Value::Array(out))
        }
        "list.zip" => {
            let left = list(args, "left", context)?;
            let right = list(args, "right", context)?;
            let mut output = Vec::with_capacity(left.len().min(right.len()));
            for (index, (a, b)) in left.iter().zip(right).enumerate() {
                checkpoint_work(context, index)?;
                output.push(Value::Array(vec![a.clone(), b.clone()]));
            }
            Ok(Value::Array(output))
        }
        "list.chunk" => {
            let values = list(args, "items", context)?;
            let size = args
                .get("size")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("args.size must be a positive integer"))?;
            let mut output = Vec::with_capacity(values.len().div_ceil(size));
            for (index, chunk) in values.chunks(size).enumerate() {
                checkpoint_work(context, index)?;
                output.push(Value::Array(chunk.to_vec()));
            }
            Ok(Value::Array(output))
        }
        _ => Err(invalid(format!("unknown list operation {operation:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const U32_MAX: u64 = u32::MAX as u64;

    #[test]
    fn usize_within_rejects_values_past_a_32_bit_width() {
        assert_eq!(usize_within(0, U32_MAX), Some(0));
        assert_eq!(usize_within(U32_MAX, U32_MAX), Some(u32::MAX as usize));
        assert_eq!(usize_within(U32_MAX + 1, U32_MAX), None);
        assert_eq!(usize_within(4_294_967_296, U32_MAX), None);
        assert_eq!(usize_within(u64::MAX, U32_MAX), None);
    }

    #[test]
    fn usize_within_matches_host_maximum() {
        assert_eq!(
            usize_within(u64::MAX, u64::MAX),
            usize::try_from(u64::MAX).ok()
        );
    }

    #[test]
    fn slice_length_past_usize_is_out_of_range_not_wrapped_to_empty() {
        let context = ExecutionContext::unrestricted();
        let args = |length: u64| {
            Map::from_iter([
                ("items".to_owned(), Value::Array(vec![Value::from(1)])),
                ("offset".to_owned(), Value::from(0)),
                ("length".to_owned(), Value::from(length)),
            ])
        };
        assert_eq!(
            run("list.slice", &args(1), &context).unwrap(),
            Value::Array(vec![Value::from(1)])
        );
        assert!(run("list.slice", &args(4_294_967_296), &context).is_err());
    }
}
