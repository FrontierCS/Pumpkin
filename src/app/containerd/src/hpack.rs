//! Minimal [RFC 7541](https://www.rfc-editor.org/rfc/rfc7541.html) HPACK encoder and decoder for
//! gRPC over HTTP/2.
//!
//! Outgoing headers use static table indices and literal-without-indexing fields so the client
//! maintains no outgoing dynamic table. Incoming headers support the full static table, canonical
//! Huffman decoding with strict EOS padding checks, and a bounded dynamic table for servers that
//! index headers before applying our `SETTINGS_HEADER_TABLE_SIZE = 0`.

use std::collections::VecDeque;
use std::time::Duration;

// Default maximum dynamic table size (`SETTINGS_HEADER_TABLE_SIZE`) before peer applies SETTINGS:
// https://www.rfc-editor.org/rfc/rfc9113.html#section-6.5.2
const DEFAULT_HEADER_TABLE_SIZE: usize = 4096;

// Per-entry overhead added to name and value byte lengths:
// https://www.rfc-editor.org/rfc/rfc7541.html#section-4.1
const ENTRY_OVERHEAD: usize = 32;

// Upper bound on total decoded header bytes in one HEADERS + CONTINUATION block.
const MAX_DECODED_HEADER_BYTES: usize = 64 * 1024;

// Static table indices used by outgoing gRPC request headers (1-based):
// https://www.rfc-editor.org/rfc/rfc7541.html#appendix-A
const STATIC_AUTHORITY: usize = 1;
const STATIC_METHOD_POST: usize = 3;
const STATIC_PATH: usize = 4;
const STATIC_SCHEME_HTTP: usize = 6;
const STATIC_CONTENT_TYPE: usize = 31;

/// Encodes HTTP/2 gRPC request headers for `path`, `namespace`, optional `lease`, and `timeout`.
pub fn encode_request_headers(
    path: &str,
    namespace: &str,
    lease: Option<&str>,
    timeout: Duration,
) -> Vec<u8> {
    let extra = lease.map_or(0, |id| 24 + id.len());
    let mut out = Vec::with_capacity(128 + path.len() + namespace.len() + extra);
    encode_indexed(&mut out, STATIC_METHOD_POST);
    encode_indexed(&mut out, STATIC_SCHEME_HTTP);
    encode_literal_indexed_name(&mut out, STATIC_PATH, path);
    encode_literal_indexed_name(&mut out, STATIC_AUTHORITY, "localhost");
    encode_literal_indexed_name(&mut out, STATIC_CONTENT_TYPE, "application/grpc");
    encode_literal_new_name(&mut out, "te", "trailers");
    encode_literal_new_name(&mut out, "containerd-namespace", namespace);
    if let Some(lease_id) = lease {
        encode_literal_new_name(&mut out, "containerd-lease", lease_id);
    }
    let formatted = format_grpc_timeout(timeout);
    encode_literal_new_name(&mut out, "grpc-timeout", &formatted);
    out
}

/// Formats a duration into gRPC `grpc-timeout` wire syntax (at most 8 digits plus unit):
/// <https://github.com/grpc/grpc/blob/785ff9afd6410c535a44690e7cca1f81228d8851/doc/PROTOCOL-HTTP2.md#L31-L39>.
fn format_grpc_timeout(duration: Duration) -> String {
    const MAX_VALUE: u128 = 99_999_999;
    let micros = duration.as_micros();
    if micros < 1_000_000 {
        return format!("{}u", micros.max(1));
    }
    let millis = duration.as_millis();
    if millis <= MAX_VALUE {
        return format!("{millis}m");
    }
    let secs = u128::from(duration.as_secs());
    if secs <= MAX_VALUE {
        return format!("{secs}S");
    }
    let hours = (secs / 3_600).min(MAX_VALUE);
    format!("{hours}H")
}

fn encode_indexed(out: &mut Vec<u8>, index: usize) {
    encode_integer(out, 0x80, 7, index);
}

fn encode_literal_indexed_name(out: &mut Vec<u8>, name_index: usize, value: &str) {
    encode_integer(out, 0x00, 4, name_index);
    encode_plain_string(out, value);
}

fn encode_literal_new_name(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(0x00);
    encode_plain_string(out, name);
    encode_plain_string(out, value);
}

fn encode_plain_string(out: &mut Vec<u8>, value: &str) {
    encode_integer(out, 0x00, 7, value.len());
    out.extend_from_slice(value.as_bytes());
}

fn encode_integer(out: &mut Vec<u8>, prefix_mask: u8, prefix_bits: u8, value: usize) {
    let max_prefix = (1_usize << prefix_bits) - 1;
    if value < max_prefix {
        let low = u8::try_from(value).unwrap_or(0);
        out.push(prefix_mask | low);
        return;
    }
    let max_u8 = u8::try_from(max_prefix).unwrap_or(0xff);
    out.push(prefix_mask | max_u8);
    let mut rem = value - max_prefix;
    while rem >= 128 {
        let byte = u8::try_from(rem & 0x7f).unwrap_or(0);
        out.push(byte | 0x80);
        rem >>= 7;
    }
    let last = u8::try_from(rem).unwrap_or(0);
    out.push(last);
}

/// Stateful HPACK header block decoder bound to one HTTP/2 connection.
pub struct Decoder {
    dynamic: VecDeque<(String, String)>,
    dynamic_size: usize,
    max_size: usize,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            dynamic: VecDeque::new(),
            dynamic_size: 0,
            // Pre-SETTINGS fallback cap until the peer applies SETTINGS_HEADER_TABLE_SIZE = 0.
            max_size: DEFAULT_HEADER_TABLE_SIZE,
        }
    }

    /// Decodes a complete HPACK header block into `(name, value)` pairs.
    pub fn decode(&mut self, block: &[u8]) -> Result<Vec<(String, String)>, String> {
        let mut headers = Vec::new();
        let mut total_bytes = 0_usize;
        let mut pos = 0_usize;
        let mut allow_size_update = true;

        while pos < block.len() {
            let first = block[pos];
            if first & 0x80 != 0 {
                allow_size_update = false;
                let index = decode_integer(block, &mut pos, 7)?;
                let (name, value) = self.lookup(index)?;
                record_header(&mut headers, &mut total_bytes, name, value)?;
            } else if first & 0x40 != 0 {
                allow_size_update = false;
                let (name, value) = self.decode_literal(block, &mut pos, 6, total_bytes)?;
                self.insert_dynamic(name.clone(), value.clone());
                record_header(&mut headers, &mut total_bytes, name, value)?;
            } else if first & 0x20 != 0 {
                if !allow_size_update {
                    return Err(
                        "HPACK dynamic table size update appeared after a header field".to_owned(),
                    );
                }
                let new_size = decode_integer(block, &mut pos, 5)?;
                if new_size > DEFAULT_HEADER_TABLE_SIZE {
                    return Err(format!(
                        "HPACK dynamic table size update {new_size} exceeds limit \
                         {DEFAULT_HEADER_TABLE_SIZE}"
                    ));
                }
                self.max_size = new_size;
                self.evict_to(new_size);
            } else {
                allow_size_update = false;
                let (name, value) = self.decode_literal(block, &mut pos, 4, total_bytes)?;
                record_header(&mut headers, &mut total_bytes, name, value)?;
            }
        }
        Ok(headers)
    }

    fn decode_literal(
        &self,
        block: &[u8],
        pos: &mut usize,
        prefix_bits: u8,
        total_bytes: usize,
    ) -> Result<(String, String), String> {
        let budget = MAX_DECODED_HEADER_BYTES.saturating_sub(total_bytes);
        let name_index = decode_integer(block, pos, prefix_bits)?;
        let name = if name_index == 0 {
            decode_string(block, pos, budget)?
        } else {
            self.lookup(name_index)?.0
        };
        let value_budget = budget.saturating_sub(name.len());
        let value = decode_string(block, pos, value_budget)?;
        Ok((name, value))
    }

    fn lookup(&self, index: usize) -> Result<(String, String), String> {
        if index == 0 {
            return Err("HPACK header index 0 is invalid".to_owned());
        }
        if let Some(&(name, value)) = STATIC_TABLE.get(index - 1) {
            return Ok((name.to_owned(), value.to_owned()));
        }
        let dyn_index = index - STATIC_TABLE.len() - 1;
        self.dynamic
            .get(dyn_index)
            .cloned()
            .ok_or_else(|| format!("HPACK header index {index} is out of range"))
    }

    fn insert_dynamic(&mut self, name: String, value: String) {
        let entry_size = name
            .len()
            .saturating_add(value.len())
            .saturating_add(ENTRY_OVERHEAD);
        if entry_size > self.max_size {
            self.dynamic.clear();
            self.dynamic_size = 0;
            return;
        }
        self.evict_to(self.max_size - entry_size);
        self.dynamic.push_front((name, value));
        self.dynamic_size = self.dynamic_size.saturating_add(entry_size);
    }

    fn evict_to(&mut self, target_size: usize) {
        while self.dynamic_size > target_size {
            let Some((old_name, old_value)) = self.dynamic.pop_back() else {
                break;
            };
            let old_size = old_name
                .len()
                .saturating_add(old_value.len())
                .saturating_add(ENTRY_OVERHEAD);
            self.dynamic_size = self.dynamic_size.saturating_sub(old_size);
        }
    }
}

fn record_header(
    headers: &mut Vec<(String, String)>,
    total_bytes: &mut usize,
    name: String,
    value: String,
) -> Result<(), String> {
    let added = name
        .len()
        .saturating_add(value.len())
        .saturating_add(ENTRY_OVERHEAD);
    *total_bytes = total_bytes.saturating_add(added);
    if *total_bytes > MAX_DECODED_HEADER_BYTES {
        return Err(format!(
            "decoded HPACK headers exceed {MAX_DECODED_HEADER_BYTES}-byte cap"
        ));
    }
    headers.push((name, value));
    Ok(())
}

fn decode_integer(input: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<usize, String> {
    let Some(&first) = input.get(*pos) else {
        return Err("truncated HPACK integer".to_owned());
    };
    *pos += 1;
    let max_prefix = (1_usize << prefix_bits) - 1;
    let mut value = usize::from(first) & max_prefix;
    if value < max_prefix {
        return Ok(value);
    }
    let mut shift = 0_u32;
    loop {
        let Some(&byte) = input.get(*pos) else {
            return Err("truncated HPACK multi-byte integer".to_owned());
        };
        *pos += 1;
        if shift > 28 {
            return Err("HPACK integer overflow".to_owned());
        }
        let chunk = usize::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or_else(|| "HPACK integer overflow".to_owned())?;
        value = value
            .checked_add(chunk)
            .ok_or_else(|| "HPACK integer overflow".to_owned())?;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn decode_string(input: &[u8], pos: &mut usize, max_len: usize) -> Result<String, String> {
    let Some(&first) = input.get(*pos) else {
        return Err("truncated HPACK string length".to_owned());
    };
    let huffman = first & 0x80 != 0;
    let len = decode_integer(input, pos, 7)?;
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= input.len())
        .ok_or_else(|| "truncated HPACK string payload".to_owned())?;
    let raw = &input[*pos..end];
    *pos = end;
    let bytes = if huffman {
        decode_huffman(raw, max_len)?
    } else {
        if raw.len() > max_len {
            return Err(format!(
                "HPACK string exceeds {MAX_DECODED_HEADER_BYTES}-byte header cap"
            ));
        }
        raw.to_vec()
    };
    Ok(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    })
}

/// Decodes a canonical Huffman string
/// ([RFC 7541 Appendix B](https://www.rfc-editor.org/rfc/rfc7541.html#appendix-B)), rejecting EOS
/// and invalid padding.
fn decode_huffman(input: &[u8], max_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len().min(max_len));
    let mut code = 0_u32;
    let mut first = 0_u32;
    let mut offset = 0_usize;
    let mut bit_len = 0_usize;

    for &byte in input {
        for shift in (0..8).rev() {
            let bit = u32::from((byte >> shift) & 1);
            bit_len += 1;
            code = (code << 1) | bit;
            first <<= 1;
            let count = u32::from(HUFFMAN_COUNTS[bit_len]);
            if code < first + count {
                let index = offset + usize::try_from(code - first).unwrap_or(0);
                let Some(&sym) = HUFFMAN_SYMBOLS.get(index) else {
                    return Err("invalid HPACK Huffman symbol index".to_owned());
                };
                if out.len() >= max_len {
                    return Err(format!(
                        "decoded HPACK Huffman string exceeds {MAX_DECODED_HEADER_BYTES}-byte cap"
                    ));
                }
                out.push(sym);
                code = 0;
                first = 0;
                offset = 0;
                bit_len = 0;
            } else {
                if bit_len == 30 {
                    return Err("HPACK Huffman stream contains EOS or invalid code".to_owned());
                }
                first += count;
                offset += usize::from(HUFFMAN_COUNTS[bit_len]);
            }
        }
    }

    if bit_len > 7 {
        return Err("HPACK Huffman stream has overlong padding or incomplete symbol".to_owned());
    }
    if bit_len > 0 && code != (1_u32 << bit_len) - 1 {
        return Err("HPACK Huffman trailing padding is not an EOS prefix".to_owned());
    }
    Ok(out)
}

// 61-entry static header table (1-based index = array index + 1):
// https://www.rfc-editor.org/rfc/rfc7541.html#appendix-A
const STATIC_TABLE: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

// Count of canonical Huffman symbols for each code bit length 0..=30:
// https://www.rfc-editor.org/rfc/rfc7541.html#appendix-B
const HUFFMAN_COUNTS: [u8; 31] = [
    0, 0, 0, 0, 0, 10, 26, 32, 6, 0, 5, 3, 2, 6, 2, 3, 0, 0, 0, 3, 8, 13, 26, 29, 12, 4, 15, 19,
    29, 0, 3,
];

// All 256 byte symbols sorted by canonical (bit_length, code):
// https://www.rfc-editor.org/rfc/rfc7541.html#appendix-B
const HUFFMAN_SYMBOLS: [u8; 256] = [
    48, 49, 50, 97, 99, 101, 105, 111, 115, 116, 32, 37, 45, 46, 47, 51, 52, 53, 54, 55, 56, 57,
    61, 65, 95, 98, 100, 102, 103, 104, 108, 109, 110, 112, 114, 117, 58, 66, 67, 68, 69, 70, 71,
    72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 89, 106, 107, 113, 118, 119,
    120, 121, 122, 38, 42, 44, 59, 88, 90, 33, 34, 40, 41, 63, 39, 43, 124, 35, 62, 0, 36, 64, 91,
    93, 126, 94, 125, 60, 96, 123, 92, 195, 208, 128, 130, 131, 162, 184, 194, 224, 226, 153, 161,
    167, 172, 176, 177, 179, 209, 216, 217, 227, 229, 230, 129, 132, 133, 134, 136, 146, 154, 156,
    160, 163, 164, 169, 170, 173, 178, 181, 185, 186, 187, 189, 190, 196, 198, 228, 232, 233, 1,
    135, 137, 138, 139, 140, 141, 143, 147, 149, 150, 151, 152, 155, 157, 158, 165, 166, 168, 174,
    175, 180, 182, 183, 188, 191, 197, 231, 239, 9, 142, 144, 145, 148, 159, 171, 206, 215, 225,
    236, 237, 199, 207, 234, 235, 192, 193, 200, 201, 202, 205, 210, 213, 218, 219, 238, 240, 242,
    243, 255, 203, 204, 211, 212, 214, 221, 222, 223, 241, 244, 245, 246, 247, 248, 250, 251, 252,
    253, 254, 2, 3, 4, 5, 6, 7, 8, 11, 12, 14, 15, 16, 17, 18, 19, 20, 21, 23, 24, 25, 26, 27, 28,
    29, 30, 31, 127, 220, 249, 10, 13, 22,
];

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::format_grpc_timeout;

    #[test]
    fn grpc_timeout_formats_within_eight_digits_and_unit() {
        assert_eq!(format_grpc_timeout(Duration::from_micros(500)), "500u");
        assert_eq!(format_grpc_timeout(Duration::ZERO), "1u");
        assert_eq!(format_grpc_timeout(Duration::from_millis(1_500)), "1500m");
        assert_eq!(format_grpc_timeout(Duration::from_hours(48)), "172800S");
        assert_eq!(format_grpc_timeout(Duration::MAX), "99999999H");
    }
}
