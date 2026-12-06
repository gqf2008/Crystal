//! The Rust port of `Functions/`.
//!
//! Byte arrays cross the C# bridge as base64 strings (System.Text.Json's `byte[]` convention),
//! so every `byte[]` parameter and return is `String`/`Vec<String>` here and `decode_bytes` /
//! `encode_bytes` convert. `rust-anything refresh` regenerates the bindings from these signatures.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::sync::OnceLock;

use base64::Engine as _;
use serde_json::Value;

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

fn decode_bytes(s: &str) -> Result<Vec<u8>, String> {
    B64.decode(s)
        .map_err(|e| format!("System.FormatException: {e}"))
}

fn encode_bytes(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

/// Port of `CompareBytes` (`Functions/Functions.cs:7`).
pub fn compare_bytes(a: Option<String>, b: Option<String>) -> Result<bool, String> {
    match (a.as_deref(), b.as_deref()) {
        (None, None) => Ok(true),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (Some(a), Some(b)) => Ok(decode_bytes(a)? == decode_bytes(b)?),
    }
}

/// `double.ToString()` as .NET writes it (`G`-style shortest round-trip): fixed notation unless
/// the exponent is below -4, then `1E-07` / `5E-324` (uppercase, signed, at least two digits).
fn dotnet_f64_to_string(x: f64) -> String {
    if x == 0.0 {
        return "0".to_string();
    }
    if x < 0.0 {
        return format!("-{}", dotnet_f64_to_string(-x));
    }
    let sci = format!("{x:e}");
    let (mantissa, exponent) = sci.split_once('e').expect("scientific form");
    let exponent: i32 = exponent.parse().expect("exponent");
    if exponent < -4 {
        let mantissa = mantissa.strip_suffix(".0").unwrap_or(mantissa);
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{mantissa}E{sign}{:02}", exponent.unsigned_abs())
    } else {
        format!("{x}")
    }
}

/// .NET's custom format `##.##`: at most two decimals, no trailing zeros, `∞` for infinity.
///
/// A custom numeric format on `double` uses 15 significant digits by default: a huge ratio
/// prints its first 15 digits and then zeros (and rounds the second decimal from those digits),
/// which `{:.2}` on the exact binary value does not reproduce.
fn format_custom_2dp(x: f64) -> String {
    if x.is_infinite() {
        return if x.is_sign_negative() {
            "-∞".to_string()
        } else {
            "∞".to_string()
        };
    }
    let negative = x.is_sign_negative();
    let x = x.abs();

    // 15 significant digits, correctly rounded.
    let scientific = format!("{x:.14e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific form");
    let exponent: i32 = exponent.parse().expect("exponent");
    let digits: Vec<char> = mantissa.chars().filter(|c| *c != '.').collect();
    let point = exponent + 1; // digits before the decimal point

    let (mut int_digits, mut fraction) = if point >= 15 {
        (
            format!(
                "{}{}",
                digits.iter().collect::<String>(),
                "0".repeat((point - 15) as usize)
            ),
            String::new(),
        )
    } else if point <= 0 {
        (
            "0".to_string(),
            format!(
                "{}{}",
                "0".repeat((-point) as usize),
                digits.iter().collect::<String>()
            ),
        )
    } else {
        (
            digits[..point as usize].iter().collect(),
            digits[point as usize..].iter().collect(),
        )
    };

    // Round to two decimals (half away from zero, as .NET's custom format does).
    if fraction.len() > 2 {
        let round_up = fraction.as_bytes()[2] >= b'5';
        fraction.truncate(2);
        if round_up {
            let mut combined: Vec<u8> = int_digits.bytes().chain(fraction.bytes()).collect();
            let mut carry = true;
            for byte in combined.iter_mut().rev() {
                if !carry {
                    break;
                }
                if *byte == b'9' {
                    *byte = b'0';
                } else {
                    *byte += 1;
                    carry = false;
                }
            }
            if carry {
                combined.insert(0, b'1');
            }
            let split = combined.len() - 2;
            int_digits = String::from_utf8(combined[..split].to_vec()).expect("ascii");
            fraction = String::from_utf8(combined[split..].to_vec()).expect("ascii");
        }
    }

    let fraction = fraction.trim_end_matches('0');
    let mut out = int_digits;
    if !fraction.is_empty() {
        out.push('.');
        out.push_str(fraction);
    }
    if negative { format!("-{out}") } else { out }
}

/// Port of `ConvertByteSize` (`Functions/Functions.cs:18`).
pub fn convert_byte_size(byte_count: f64) -> Result<String, String> {
    let size = if byte_count >= 1_073_741_824.0 {
        format!("{} GB", format_custom_2dp(byte_count / 1_073_741_824.0))
    } else if byte_count >= 1_048_576.0 {
        format!("{} MB", format_custom_2dp(byte_count / 1_048_576.0))
    } else if byte_count >= 1024.0 {
        format!("{} KB", format_custom_2dp(byte_count / 1024.0))
    } else if byte_count > 0.0 && byte_count < 1024.0 {
        format!("{} Bytes", dotnet_f64_to_string(byte_count))
    } else {
        "0 Bytes".to_string()
    };
    Ok(size)
}

const TICKS_PER_SECOND: f64 = 10_000_000.0;
const TICKS_PER_MILLISECOND: f64 = 10_000.0;

fn ticks_from(value: f64, ticks_per_unit: f64) -> Result<i64, String> {
    if value.is_nan() {
        return Err("System.ArgumentException: TimeSpan is not a number.".to_string());
    }
    let ticks = value * ticks_per_unit;
    if ticks > i64::MAX as f64 || ticks < i64::MIN as f64 {
        return Err(
            "System.OverflowException: TimeSpan overflowed because the duration is too long."
                .to_string(),
        );
    }
    Ok(ticks as i64)
}

/// The parts of `System.TimeSpan` these two formatters read.
struct Span {
    ticks: i64,
}

impl Span {
    fn days(&self) -> i64 {
        self.ticks / 864_000_000_000
    }
    fn hours(&self) -> i64 {
        (self.ticks / 36_000_000_000) % 24
    }
    fn minutes(&self) -> i64 {
        (self.ticks / 600_000_000) % 60
    }
    fn seconds(&self) -> i64 {
        (self.ticks / 10_000_000) % 60
    }
    fn milliseconds(&self) -> i64 {
        (self.ticks / 10_000) % 1000
    }
    fn total_minutes(&self) -> f64 {
        self.ticks as f64 / 600_000_000.0
    }
    fn total_hours(&self) -> f64 {
        self.ticks as f64 / 36_000_000_000.0
    }
    fn total_days(&self) -> f64 {
        self.ticks as f64 / 864_000_000_000.0
    }
}

/// .NET's `{0:D2}`: at least two digits, keeping the minus sign in front.
fn d2(v: i64) -> String {
    if v < 0 {
        format!("-{:02}", -v)
    } else {
        format!("{v:02}")
    }
}

/// `accurate` is optional in C# (`= true`). The recorder passes a missing argument as `null`
/// and an omitted one as `{"$undefined": true}`; both mean the default.
fn accurate_default(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        _ => true,
    }
}

/// Port of `PrintTimeSpanFromSeconds` (`Functions/Functions.cs:86`).
pub fn print_time_span_from_seconds(secs: f64, accurate: Value) -> Result<String, String> {
    let accurate = accurate_default(&accurate);
    let t = Span {
        ticks: ticks_from(secs, TICKS_PER_SECOND)?,
    };
    let answer = if t.total_minutes() < 1.0 {
        format!("{}s", t.seconds())
    } else if t.total_hours() < 1.0 {
        if accurate {
            format!("{}m {}s", t.minutes(), d2(t.seconds()))
        } else {
            format!("{}m", t.minutes())
        }
    } else if t.total_days() < 1.0 {
        if accurate {
            format!("{}h {}m {}s", t.hours(), d2(t.minutes()), d2(t.seconds()))
        } else {
            format!("{}h {}m", t.total_hours() as i64, d2(t.minutes()))
        }
    } else if accurate {
        format!(
            "{}d {}h {}m {}s",
            t.days(),
            d2(t.hours()),
            d2(t.minutes()),
            d2(t.seconds())
        )
    } else {
        format!(
            "{}d {}h {}m",
            t.total_days() as i64,
            t.hours(),
            d2(t.minutes())
        )
    };
    Ok(answer)
}

/// Port of `PrintTimeSpanFromMilliSeconds` (`Functions/Functions.cs:110`).
pub fn print_time_span_from_milli_seconds(milli_seconds: f64) -> Result<String, String> {
    let t = Span {
        ticks: ticks_from(milli_seconds, TICKS_PER_MILLISECOND)?,
    };
    let answer = if t.total_minutes() < 1.0 {
        format!("{}.{}s", t.seconds(), t.milliseconds() / 100)
    } else if t.total_hours() < 1.0 {
        format!("{}m {}s", t.total_minutes(), d2(t.seconds()))
    } else if t.total_days() < 1.0 {
        format!(
            "{}h {}m {}s",
            t.total_hours() as i64,
            d2(t.minutes()),
            d2(t.seconds())
        )
    } else {
        format!(
            "{}d {}h {}m {}s",
            t.days(),
            t.hours(),
            d2(t.minutes()),
            d2(t.seconds())
        )
    };
    Ok(answer)
}

/// Port of `StringOverLines` (`Functions/Functions.cs:390`).
pub fn string_over_lines(
    line: String,
    max_words_per_line: i64,
    max_letters_per_line: i64,
) -> Result<String, String> {
    let mut new_string = String::new();
    let mut line_length: i64 = 0;
    for (i, word) in line.split(' ').enumerate() {
        let i = i as i64;
        // C# counts UTF-16 code units in `word.Length`.
        line_length += word.encode_utf16().count() as i64 + 1;
        new_string.push_str(word);
        new_string.push(' ');
        // `i > 0 &&` short-circuits before the modulo, so a one-word line never divides by zero.
        if i > 0 && max_words_per_line == 0 {
            return Err("System.DivideByZeroException: Attempted to divide by zero.".to_string());
        }
        if i > 0 && i % max_words_per_line == 0 && line_length > max_letters_per_line {
            line_length = 0;
            new_string.push_str("\r\n");
        }
    }
    Ok(new_string)
}

/// Port of `SplitArray` (`Functions/Functions.cs:413`).
pub fn split_array(value: String, buffer_length: i64) -> Result<Vec<String>, String> {
    if buffer_length == 0 {
        return Err("System.DivideByZeroException: Attempted to divide by zero.".to_string());
    }
    let value = decode_bytes(&value)?;
    let len = value.len() as i64;
    let mut count = len / buffer_length;
    if len % buffer_length > 0 {
        count += 1;
    }
    let mut out = Vec::new();
    for i in 0..count {
        let start = (i * buffer_length) as usize;
        let end = (((i + 1) * buffer_length).min(len)) as usize;
        out.push(encode_bytes(&value[start..end]));
    }
    Ok(out)
}

/// Port of `CombineArray` (`Functions/Functions.cs:424`).
pub fn combine_array(arrays: Vec<String>) -> Result<String, String> {
    let mut out = Vec::new();
    for array in arrays {
        out.extend_from_slice(&decode_bytes(&array)?);
    }
    Ok(encode_bytes(&out))
}

/// Port of `CompressBytes` (`Functions/Functions.cs:486`).
///
/// .NET's `GZipStream` writes nothing at all for empty input, and its header is fixed:
/// `1f 8b 08 00` + mtime 0 + XFL 0 + OS 10, then raw deflate at level 6, CRC32 and ISIZE.
pub fn compress_bytes(raw: String) -> Result<String, String> {
    let raw = decode_bytes(&raw)?;
    if raw.is_empty() {
        return Ok(String::new());
    }
    let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
    encoder
        .write_all(&raw)
        .map_err(|e| format!("System.IO.IOException: {e}"))?;
    let deflated = encoder
        .finish()
        .map_err(|e| format!("System.IO.IOException: {e}"))?;

    let mut out = Vec::with_capacity(deflated.len() + 18);
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a]);
    out.extend_from_slice(&deflated);
    out.extend_from_slice(&crc32fast::hash(&raw).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    Ok(encode_bytes(&out))
}

/// Port of `DecompressBytes` (`Functions/Functions.cs:498`).
pub fn decompress_bytes(gzip: String) -> Result<String, String> {
    let bytes = decode_bytes(&gzip)?;
    let mut decoder = flate2::read::GzDecoder::new(bytes.as_slice());
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| format!("System.IO.InvalidDataException: {e}"))?;
    Ok(encode_bytes(&out))
}

/// Port of `SeperateCamelCase` (`Functions/RegexFunctions.cs:24`).
pub fn seperate_camel_case(value: String) -> Result<String, String> {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        fancy_regex::Regex::new(r"((?<=[a-z])[A-Z]|[A-Z](?=[a-z]))").expect("camel-case regex")
    });
    Ok(re.replace_all(&value, " $1").trim().to_string())
}

/// Port of `CleanChatString` (`Functions/RegexFunctions.cs:40`).
pub fn clean_chat_string(text: String) -> Result<String, String> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"<(.*?/.*?)>").expect("chat link regex"));
    let out = re.replace_all(&text, |caps: &regex::Captures<'_>| {
        caps.get(1)
            .map(|m| m.as_str().split('/').next().unwrap_or_default().to_string())
            .unwrap_or_default()
    });
    Ok(out.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(v: &str) -> Value {
        serde_json::from_str(v).unwrap()
    }

    #[test]
    fn dotnet_number_formatting() {
        assert_eq!(dotnet_f64_to_string(0.1), "0.1");
        assert_eq!(
            dotnet_f64_to_string(0.30000000000000004),
            "0.30000000000000004"
        );
        assert_eq!(dotnet_f64_to_string(1e-7), "1E-07");
        assert_eq!(dotnet_f64_to_string(5e-324), "5E-324");
        assert_eq!(format_custom_2dp(976.5625), "976.56");
        assert_eq!(format_custom_2dp(2.0), "2");
        assert_eq!(format_custom_2dp(f64::INFINITY), "∞");
    }

    #[test]
    fn byte_size_matches_recorded_examples() {
        assert_eq!(convert_byte_size(0.0).unwrap(), "0 Bytes");
        assert_eq!(convert_byte_size(1024.0).unwrap(), "1 KB");
        assert_eq!(convert_byte_size(1536.0).unwrap(), "1.5 KB");
        assert_eq!(convert_byte_size(123_456_789.0).unwrap(), "117.74 MB");
        assert_eq!(convert_byte_size(f64::INFINITY).unwrap(), "∞ GB");
        assert_eq!(convert_byte_size(f64::NAN).unwrap(), "0 Bytes");
    }

    #[test]
    fn time_spans_match_recorded_examples() {
        assert_eq!(
            print_time_span_from_seconds(60.0, value("null")).unwrap(),
            "1m 00s"
        );
        assert_eq!(
            print_time_span_from_seconds(90_061.0, value("false")).unwrap(),
            "1d 1h 01m"
        );
        assert_eq!(
            print_time_span_from_seconds(2_147_483_648.0, value("{\"$undefined\":true}")).unwrap(),
            "24855d 03h 14m 08s"
        );
        assert_eq!(print_time_span_from_milli_seconds(999.0).unwrap(), "0.9s");
        assert_eq!(
            print_time_span_from_milli_seconds(-1234.0).unwrap(),
            "-1.-2s"
        );
        assert_eq!(
            print_time_span_from_milli_seconds(1_000_000.0).unwrap(),
            "16.666666666666668m 40s"
        );
        assert_eq!(
            print_time_span_from_seconds(f64::NAN, value("null")).unwrap_err(),
            "System.ArgumentException: TimeSpan is not a number."
        );
    }

    #[test]
    fn strings_match_recorded_examples() {
        assert_eq!(
            string_over_lines("one two three four five".into(), 2, 10).unwrap(),
            "one two three \r\nfour five "
        );
        assert_eq!(string_over_lines("hello".into(), 0, 10).unwrap(), "hello ");
        assert!(string_over_lines("hello world".into(), 0, 10).is_err());
        assert_eq!(
            seperate_camel_case("XMLHttpRequest".into()).unwrap(),
            "XML Http Request"
        );
        assert_eq!(
            seperate_camel_case("Hello World".into()).unwrap(),
            "Hello  World"
        );
        assert_eq!(
            clean_chat_string("hi <a/b> and <c/d>".into()).unwrap(),
            "hi a and c"
        );
    }

    #[test]
    fn byte_functions_match_recorded_examples() {
        assert!(compare_bytes(None, None).unwrap());
        assert!(!compare_bytes(Some("".into()), None).unwrap());
        assert!(compare_bytes(Some("AQID".into()), Some("AQID".into())).unwrap());
        assert_eq!(
            split_array("AQIDBAU=".into(), 2).unwrap(),
            vec!["AQI=", "AwQ=", "BQ=="]
        );
        assert!(split_array("AQID".into(), 0).is_err());
        assert_eq!(
            combine_array(vec!["AQI=".into(), "Aw==".into()]).unwrap(),
            "AQID"
        );
        let compressed = compress_bytes("AQID".into()).unwrap();
        assert_eq!(compressed, "H4sIAAAAAAAACmNkYgYAHYC8VQMAAAA=");
        assert_eq!(decompress_bytes(compressed).unwrap(), "AQID");
        assert_eq!(compress_bytes("".into()).unwrap(), "");
        assert!(decompress_bytes("AQID".into()).is_err());
    }
}
