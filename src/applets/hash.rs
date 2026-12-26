use super::{
    checkpoint_work, invalid, io_error, optional_bool, optional_string, required_string,
    AppletError, ExecutionContext,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256, Sha512};
use std::io::Read;
use std::path::Path;

/// Chunk between budget checks so hashing or recoding a large input stops
/// promptly on cancellation or deadline. Each chunk is plain CPU work; no
/// helper thread is spawned.
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const HMAC_BLOCK_BYTES: usize = 64;

#[cfg(test)]
pub(super) fn run(
    operation: &str,
    args: &Map<String, Value>,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let cwd = if args.contains_key("path") {
        std::env::current_dir()
            .map_err(|error| io_error(error, "getting the process working directory"))?
    } else {
        std::path::PathBuf::new()
    };
    run_in_cwd(operation, args, input, &cwd, context)
}

pub(super) fn run_in_cwd(
    operation: &str,
    args: &Map<String, Value>,
    input: &[u8],
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    match operation {
        "hash.sha256" => {
            let digest = match hash_source(args, input)? {
                HashSource::Bytes(bytes) => digest_sha256(bytes, context)?,
                HashSource::Path(path) => stream_sha256(path, cwd, context)?,
            };
            Ok(Value::String(hex(&digest)))
        }
        "hash.sha512" => {
            let digest = match hash_source(args, input)? {
                HashSource::Bytes(bytes) => digest_sha512(bytes, context)?,
                HashSource::Path(path) => stream_sha512(path, cwd, context)?,
            };
            Ok(Value::String(hex(&digest)))
        }
        "hash.hmac_sha256" => hmac_sha256(args, input, cwd, context),
        "encode.hex" => Ok(Value::String(hex_chunked(
            inline_bytes(args, input)?,
            context,
        )?)),
        "decode.hex" => {
            let output_encoding = parse_output_encoding(args)?;
            let decoded = decode_hex_with_context(required_string(args, "text")?, context)?;
            encode_decoded(decoded, output_encoding, "hex input is not UTF-8", context)
        }
        "encode.base64" => {
            let mut encoded = base64(inline_bytes(args, input)?, context)?;
            if optional_bool(args, "url_safe", false)? {
                encoded = encoded.replace('+', "-").replace('/', "_");
            }
            if !optional_bool(args, "padding", true)? {
                encoded.truncate(encoded.trim_end_matches('=').len());
            }
            Ok(Value::String(encoded))
        }
        "decode.base64" => {
            let text = required_string(args, "text")?;
            let url_safe = optional_bool(args, "url_safe", false)?;
            let padding = optional_bool(args, "padding", true)?;
            let output_encoding = parse_output_encoding(args)?;
            let mut normalized = if url_safe {
                text.replace('-', "+").replace('_', "/")
            } else {
                text.to_owned()
            };
            if !padding {
                if normalized.len() % 4 == 1 {
                    return Err(invalid("base64 input has an impossible unpadded length"));
                }
                while !normalized.len().is_multiple_of(4) {
                    normalized.push('=');
                }
            }
            let decoded = decode_base64(&normalized, context)?;
            encode_decoded(
                decoded,
                output_encoding,
                "base64 input is not UTF-8",
                context,
            )
        }
        "encode.url" | "encode.form" => Ok(Value::String(url_encode(
            operation,
            args,
            inline_bytes(args, input)?,
            context,
        )?)),
        "decode.url" => Ok(Value::String(url_decode(
            required_string(args, "text")?,
            optional_bool(args, "form", false)?,
            context,
        )?)),
        _ => Err(invalid("unsupported hash or encoding operation")),
    }
}

pub(super) fn hmac_sha256(
    args: &Map<String, Value>,
    input: &[u8],
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let key = resolve_hmac_key(args, context)?;
    let digest = match hash_source(args, input)? {
        HashSource::Bytes(bytes) => digest_hmac_sha256(&key, bytes, context)?,
        HashSource::Path(path) => stream_hmac_sha256(&key, path, cwd, context)?,
    };
    Ok(Value::String(hex(&digest)))
}

#[cfg(test)]
pub(super) fn compute_hmac_sha256(key: &[u8], data: &[u8]) -> String {
    let mut hmac = HmacSha256::new(key);
    hmac.update(data);
    hex(&hmac.finalize())
}

enum HashSource<'a> {
    Bytes(&'a [u8]),
    Path(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputEncoding {
    Utf8,
    Bytes,
    Base64,
    Hex,
}

fn inline_bytes<'a>(
    args: &'a Map<String, Value>,
    input: &'a [u8],
) -> Result<&'a [u8], AppletError> {
    match args.get("text") {
        Some(Value::String(text)) => Ok(text.as_bytes()),
        Some(_) => Err(invalid("args.text must be a string")),
        None => Ok(input),
    }
}

fn hash_source<'a>(
    args: &'a Map<String, Value>,
    input: &'a [u8],
) -> Result<HashSource<'a>, AppletError> {
    let has_text = args.contains_key("text");
    let has_path = args.contains_key("path");
    if has_text && has_path {
        return Err(invalid("args.text and args.path are mutually exclusive"));
    }
    if let Some(value) = args.get("path") {
        let path = value
            .as_str()
            .ok_or_else(|| invalid("args.path must be a string"))?;
        if path.is_empty() || path.contains('\0') {
            return Err(invalid("args.path must be nonempty and contain no NUL"));
        }
        return Ok(HashSource::Path(path));
    }
    Ok(HashSource::Bytes(inline_bytes(args, input)?))
}

fn resolve_hmac_key(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    match (args.get("key"), args.get("key_hex")) {
        (Some(_), Some(_)) => Err(invalid("args.key and args.key_hex are mutually exclusive")),
        (None, None) => Err(invalid(
            "hash.hmac_sha256 requires args.key or args.key_hex",
        )),
        (Some(Value::String(text)), None) => Ok(text.as_bytes().to_vec()),
        (Some(_), None) => Err(invalid("args.key must be a string")),
        (None, Some(Value::String(hex_key))) => decode_hex_with_context(hex_key, context),
        (None, Some(_)) => Err(invalid("args.key_hex must be a string")),
    }
}

fn parse_output_encoding(args: &Map<String, Value>) -> Result<OutputEncoding, AppletError> {
    match optional_string(args, "output_encoding", "utf8")? {
        "utf8" => Ok(OutputEncoding::Utf8),
        "bytes" => Ok(OutputEncoding::Bytes),
        "base64" => Ok(OutputEncoding::Base64),
        "hex" => Ok(OutputEncoding::Hex),
        _ => Err(invalid(
            "args.output_encoding must be one of \"utf8\", \"bytes\", \"base64\", or \"hex\"",
        )),
    }
}

fn encode_decoded(
    decoded: Vec<u8>,
    encoding: OutputEncoding,
    utf8_error: &str,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    match encoding {
        OutputEncoding::Utf8 => Ok(Value::String(
            String::from_utf8(decoded).map_err(|_| invalid(utf8_error))?,
        )),
        OutputEncoding::Bytes => {
            let mut out = Vec::with_capacity(decoded.len());
            for (index, byte) in decoded.into_iter().enumerate() {
                out.push(Value::from(byte));
                checkpoint_work(context, index)?;
            }
            context.checkpoint()?;
            Ok(Value::Array(out))
        }
        OutputEncoding::Base64 => Ok(Value::String(base64(&decoded, context)?)),
        OutputEncoding::Hex => Ok(Value::String(hex_chunked(&decoded, context)?)),
    }
}

/// RFC 2104 HMAC-SHA256 built directly on `sha2::Sha256`.
struct HmacSha256 {
    inner: Sha256,
    outer_pad: [u8; HMAC_BLOCK_BYTES],
}

impl HmacSha256 {
    fn new(key: &[u8]) -> Self {
        let mut block = [0u8; HMAC_BLOCK_BYTES];
        if key.len() > HMAC_BLOCK_BYTES {
            let digest = Sha256::digest(key);
            block[..digest.len()].copy_from_slice(&digest);
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut inner_pad = [0u8; HMAC_BLOCK_BYTES];
        let mut outer_pad = [0u8; HMAC_BLOCK_BYTES];
        for i in 0..HMAC_BLOCK_BYTES {
            inner_pad[i] = block[i] ^ 0x36;
            outer_pad[i] = block[i] ^ 0x5c;
        }
        let mut inner = Sha256::new();
        inner.update(inner_pad);
        Self { inner, outer_pad }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.inner.update(bytes);
    }

    fn finalize(self) -> [u8; 32] {
        let inner_digest = self.inner.finalize();
        let mut outer = Sha256::new();
        outer.update(self.outer_pad);
        outer.update(inner_digest);
        outer.finalize().into()
    }
}

fn stream_file_chunks(
    path: &str,
    cwd: &Path,
    context: &ExecutionContext<'_>,
    mut update: impl FnMut(&[u8]),
) -> Result<(), AppletError> {
    let resolved = super::filesystem::resolve_path(path, cwd);
    let mut file = super::open_regular_input(&resolved, &resolved, false, context)?;
    let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
    loop {
        context.checkpoint()?;
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(io_error(error, format!("reading {}", resolved.display())));
            }
        };
        update(&buffer[..count]);
    }
    context.checkpoint()?;
    Ok(())
}

fn digest_sha256(bytes: &[u8], context: &ExecutionContext<'_>) -> Result<[u8; 32], AppletError> {
    let mut hasher = Sha256::new();
    for chunk in bytes.chunks(HASH_CHUNK_BYTES) {
        hasher.update(chunk);
        context.checkpoint()?;
    }
    Ok(hasher.finalize().into())
}

fn stream_sha256(
    path: &str,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<[u8; 32], AppletError> {
    let mut hasher = Sha256::new();
    stream_file_chunks(path, cwd, context, |chunk| hasher.update(chunk))?;
    Ok(hasher.finalize().into())
}

fn digest_sha512(bytes: &[u8], context: &ExecutionContext<'_>) -> Result<[u8; 64], AppletError> {
    let mut hasher = Sha512::new();
    for chunk in bytes.chunks(HASH_CHUNK_BYTES) {
        hasher.update(chunk);
        context.checkpoint()?;
    }
    Ok(hasher.finalize().into())
}

fn stream_sha512(
    path: &str,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<[u8; 64], AppletError> {
    let mut hasher = Sha512::new();
    stream_file_chunks(path, cwd, context, |chunk| hasher.update(chunk))?;
    Ok(hasher.finalize().into())
}

fn digest_hmac_sha256(
    key: &[u8],
    bytes: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<[u8; 32], AppletError> {
    let mut hmac = HmacSha256::new(key);
    for chunk in bytes.chunks(HASH_CHUNK_BYTES) {
        hmac.update(chunk);
        context.checkpoint()?;
    }
    Ok(hmac.finalize())
}

fn stream_hmac_sha256(
    key: &[u8],
    path: &str,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<[u8; 32], AppletError> {
    let mut hmac = HmacSha256::new(key);
    stream_file_chunks(path, cwd, context, |chunk| hmac.update(chunk))?;
    Ok(hmac.finalize())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

/// Hex-encode a digest or byte string, checking the budget for every
/// 64 KiB chunk so a large encoding stops promptly on cancellation or
/// deadline. Each chunk is plain CPU work; no helper thread is spawned.
fn hex_chunked(bytes: &[u8], context: &ExecutionContext<'_>) -> Result<String, AppletError> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for chunk in bytes.chunks(HASH_CHUNK_BYTES) {
        context.checkpoint()?;
        for b in chunk {
            out.push(DIGITS[(b >> 4) as usize] as char);
            out.push(DIGITS[(b & 15) as usize] as char);
        }
    }
    context.checkpoint()?;
    Ok(out)
}
fn decode_hex_with_context(
    text: &str,
    context: &ExecutionContext<'_>,
) -> Result<Vec<u8>, AppletError> {
    if !text.len().is_multiple_of(2) {
        return Err(invalid("hex input must have an even number of digits"));
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for (index, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hi = (pair[0] as char).to_digit(16);
        let lo = (pair[1] as char).to_digit(16);
        match (hi, lo) {
            (Some(a), Some(b)) => out.push(((a << 4) | b) as u8),
            _ => return Err(invalid("hex input contains a non-hex digit")),
        }
        checkpoint_work(context, index)?;
    }
    context.checkpoint()?;
    Ok(out)
}
fn base64(bytes: &[u8], context: &ExecutionContext<'_>) -> Result<String, AppletError> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for (index, chunk) in bytes.chunks(3).enumerate() {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(c & 63) as usize] as char
        } else {
            '='
        });
        checkpoint_work(context, index)?;
    }
    context.checkpoint()?;
    Ok(out)
}
fn decode_base64(text: &str, context: &ExecutionContext<'_>) -> Result<Vec<u8>, AppletError> {
    let clean = text.as_bytes();
    if !clean.len().is_multiple_of(4) {
        return Err(invalid("base64 input length must be a multiple of four"));
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for (idx, ch) in clean.as_chunks::<4>().0.iter().enumerate() {
        checkpoint_work(context, idx)?;
        let last = idx + 1 == clean.len() / 4;
        let val = |b: u8| -> Option<u8> {
            match b {
                b'A'..=b'Z' => Some(b - b'A'),
                b'a'..=b'z' => Some(b - b'a' + 26),
                b'0'..=b'9' => Some(b - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        };
        let a = val(ch[0]).ok_or_else(|| invalid("invalid base64 character"))?;
        let b = val(ch[1]).ok_or_else(|| invalid("invalid base64 character"))?;
        let c = if ch[2] == b'=' {
            None
        } else {
            Some(val(ch[2]).ok_or_else(|| invalid("invalid base64 character"))?)
        };
        let d = if ch[3] == b'=' {
            None
        } else {
            Some(val(ch[3]).ok_or_else(|| invalid("invalid base64 character"))?)
        };
        if (!last && (c.is_none() || d.is_none()))
            || (c.is_none() && d.is_some())
            || (c.is_none() && b & 15 != 0)
            || (d.is_none() && c.is_some_and(|v| v & 3 != 0))
        {
            return Err(invalid("invalid base64 padding"));
        }
        out.push((a << 2) | (b >> 4));
        if let Some(c) = c {
            out.push((b << 4) | (c >> 2));
            if let Some(d) = d {
                out.push((c << 6) | d);
            }
        }
    }
    context.checkpoint()?;
    Ok(out)
}
fn url_encode(
    op: &str,
    args: &Map<String, Value>,
    bytes: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    if op == "encode.form" {
        let object = args
            .get("value")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid("args.value must be an object"))?;
        let mut pairs = Vec::with_capacity(object.len());
        for (index, (k, v)) in object.iter().enumerate() {
            let value = match v {
                Value::String(s) => s.clone(),
                _ => v.to_string(),
            };
            pairs.push(format!(
                "{}={}",
                form_encode(k.as_bytes(), context)?,
                form_encode(value.as_bytes(), context)?
            ));
            checkpoint_work(context, index)?;
        }
        context.checkpoint()?;
        return Ok(pairs.join("&"));
    }
    let form = optional_bool(args, "form", false)?;
    percent_encode(bytes, form, context)
}
fn form_encode(bytes: &[u8], context: &ExecutionContext<'_>) -> Result<String, AppletError> {
    percent_encode(bytes, true, context)
}
fn percent_encode(
    bytes: &[u8],
    form: bool,
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let mut out = String::new();
    for (index, &b) in bytes.iter().enumerate() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char)
        } else if form && b == b' ' {
            out.push('+')
        } else {
            out.push('%');
            out.push(
                char::from_digit((b >> 4) as u32, 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit((b & 15) as u32, 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
        }
        checkpoint_work(context, index)?;
    }
    context.checkpoint()?;
    Ok(out)
}
fn url_decode(
    text: &str,
    form: bool,
    context: &ExecutionContext<'_>,
) -> Result<String, AppletError> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut work = 0usize;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() {
                return Err(invalid("incomplete percent escape"));
            }
            let h = (b[i + 1] as char).to_digit(16);
            let l = (b[i + 2] as char).to_digit(16);
            match (h, l) {
                (Some(h), Some(l)) => out.push(((h << 4) | l) as u8),
                _ => return Err(invalid("invalid percent escape")),
            }
            i += 3;
        } else if form && b[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
        work += 1;
        checkpoint_work(context, work)?;
    }
    context.checkpoint()?;
    String::from_utf8(out).map_err(|_| invalid("decoded URL value is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn unrestricted() -> ExecutionContext<'static> {
        ExecutionContext::unrestricted()
    }
    #[test]
    fn nist_hash_and_rfc_encodings() {
        let context = unrestricted();
        assert_eq!(
            run("hash.sha256", &Map::new(), b"abc", &context).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            run("hash.sha512", &Map::new(), b"abc", &context).unwrap(),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            run("encode.hex", &Map::new(), b"foo", &context).unwrap(),
            "666f6f"
        );
        assert_eq!(
            run("encode.base64", &Map::new(), b"foo", &context).unwrap(),
            "Zm9v"
        );
        assert_eq!(
            run(
                "decode.base64",
                &Map::from_iter([("text".into(), Value::String("Zm9v".into()))]),
                b"",
                &context,
            )
            .unwrap(),
            "foo"
        );
        assert_eq!(
            run("encode.url", &Map::new(), b"a b/~", &context).unwrap(),
            "a%20b%2F~"
        );
        assert_eq!(
            run(
                "decode.url",
                &Map::from_iter([("text".into(), Value::String("a+b%2Fc".into()))]),
                b"",
                &context,
            )
            .unwrap(),
            "a+b/c"
        );
        let url_args = Map::from_iter([
            ("text".into(), Value::String("Zm9v".into())),
            ("url_safe".into(), Value::Bool(true)),
            ("padding".into(), Value::Bool(false)),
        ]);
        assert_eq!(
            run("decode.base64", &url_args, b"", &context).unwrap(),
            "foo"
        );
    }
    #[test]
    fn malformed_encodings_return_errors() {
        let context = unrestricted();
        assert!(run(
            "decode.base64",
            &Map::from_iter([("text".into(), Value::String("A===".into()))]),
            b"",
            &context,
        )
        .is_err());
        assert!(run(
            "decode.hex",
            &Map::from_iter([("text".into(), Value::String("0g".into()))]),
            b"",
            &context,
        )
        .is_err());
    }

    #[test]
    fn rfc4231_hmac_sha256_vectors_and_boundaries() {
        let context = unrestricted();
        let cwd = Path::new(".");

        assert_eq!(
            compute_hmac_sha256(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            compute_hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            compute_hmac_sha256(&[0xaa; 20], &[0xdd; 50]),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );
        assert_eq!(
            compute_hmac_sha256(
                &[
                    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
                    0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
                ],
                &[0xcd; 50],
            ),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
        );
        assert_eq!(
            compute_hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First",
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert_eq!(
            compute_hmac_sha256(
                &[0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.",
            ),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
        assert_eq!(
            compute_hmac_sha256(b"", b""),
            "b613679a0814d9ec772f95d778c35fc5ff1697c493715653c6c712144292c5ad"
        );
        assert_eq!(
            compute_hmac_sha256(&[0x55; 64], b"exact block"),
            "24f157eb234f16eb3d3a462648728c92dc639f33e0a309b229343c231445531a"
        );
        assert_eq!(
            compute_hmac_sha256(&[0x55; 65], b"over block"),
            "ff79e630e8253a3219113b6b0eff7cc3bec876063451b72f6d0c580c866db8c3"
        );

        let args = Map::from_iter([
            ("key".into(), Value::String("secret-key".into())),
            ("text".into(), Value::String("hello world".into())),
        ]);
        assert_eq!(
            hmac_sha256(&args, b"", cwd, &context).unwrap(),
            "095d5a21fe6d0646db223fdf3de6436bb8dfb2fab0b51677ecf6441fcf5f2a67"
        );

        let hex_key_args = Map::from_iter([(
            "key_hex".into(),
            Value::String("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b".into()),
        )]);
        assert_eq!(
            run_in_cwd(
                "hash.hmac_sha256",
                &hex_key_args,
                b"Hi There",
                cwd,
                &context
            )
            .unwrap(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn raw_bytes_decode_preserves_binary_payloads_and_utf8_default() {
        let context = unrestricted();
        let bytes = [0x00u8, 0x01, 0x7f, 0x80, 0xfe, 0xff];
        let expected_bytes = Value::Array(bytes.iter().map(|&b| Value::from(b)).collect());

        assert_eq!(
            run(
                "decode.hex",
                &Map::from_iter([
                    ("text".into(), Value::String("00017f80feff".into())),
                    ("output_encoding".into(), Value::String("bytes".into())),
                ]),
                b"",
                &context,
            )
            .unwrap(),
            expected_bytes
        );
        assert_eq!(
            run(
                "decode.base64",
                &Map::from_iter([
                    ("text".into(), Value::String("AAF/gP7/".into())),
                    ("output_encoding".into(), Value::String("bytes".into())),
                ]),
                b"",
                &context,
            )
            .unwrap(),
            expected_bytes
        );
        assert_eq!(
            run(
                "decode.base64",
                &Map::from_iter([
                    ("text".into(), Value::String("AAF_gP7_".into())),
                    ("url_safe".into(), Value::Bool(true)),
                    ("padding".into(), Value::Bool(false)),
                    ("output_encoding".into(), Value::String("hex".into())),
                ]),
                b"",
                &context,
            )
            .unwrap(),
            "00017f80feff"
        );
        assert_eq!(
            run(
                "decode.hex",
                &Map::from_iter([
                    ("text".into(), Value::String("00017f80feff".into())),
                    ("output_encoding".into(), Value::String("base64".into())),
                ]),
                b"",
                &context,
            )
            .unwrap(),
            "AAF/gP7/"
        );

        assert!(run(
            "decode.hex",
            &Map::from_iter([("text".into(), Value::String("ff".into()))]),
            b"",
            &context,
        )
        .is_err());
        assert!(run(
            "decode.base64",
            &Map::from_iter([("text".into(), Value::String("/w==".into()))]),
            b"",
            &context,
        )
        .is_err());
    }
}
