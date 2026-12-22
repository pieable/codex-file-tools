use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// One shared UTF-8 text budget per tool response, including headers, errors and cursors.
// Leave room for the host's response envelope.
pub const REPLY_BYTES: usize = 11_776;

pub fn revision(raw: &[u8]) -> String {
    let hash = Sha256::digest(raw);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &b in &hash[..8] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

pub fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

pub fn check_text(s: &str) -> Result<(), String> {
    if s.bytes().any(|b| matches!(b, 0..=8 | 11 | 14..=31)) {
        Err("binary file".into())
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Codec {
    Utf8,
    Le,
    Be,
    Gbk,
    Gb18030,
}

#[derive(Clone, Copy, Debug)]
pub struct Format {
    codec: Codec,
    bom: &'static [u8],
}

fn gbk_valid(raw: &[u8]) -> bool {
    let mut i = 0;
    while i < raw.len() {
        if raw[i] < 0x80 {
            i += 1;
        } else {
            if !(0x81..=0xfe).contains(&raw[i])
                || i + 1 >= raw.len()
                || !(0x40..=0xfe).contains(&raw[i + 1])
                || raw[i + 1] == 0x7f
            {
                return false;
            }
            i += 2;
        }
    }
    true
}

pub fn decode<'a>(raw: &'a [u8], encoding: Option<&str>) -> Result<(Cow<'a, str>, Format), String> {
    let explicit = match encoding.map(str::to_ascii_lowercase).as_deref() {
        None => None,
        Some("utf-8" | "utf8") => Some(Codec::Utf8),
        Some("utf-16le" | "utf-16-le") => Some(Codec::Le),
        Some("utf-16be" | "utf-16-be") => Some(Codec::Be),
        Some("gbk") => Some(Codec::Gbk),
        Some("gb18030") => Some(Codec::Gb18030),
        _ => return Err("unsupported encoding".into()),
    };
    let markers: &[(&[u8], Codec)] = &[
        (b"\xef\xbb\xbf", Codec::Utf8),
        (b"\xff\xfe", Codec::Le),
        (b"\xfe\xff", Codec::Be),
    ];
    let (bom, codec) = markers
        .iter()
        .find(|(b, _)| raw.starts_with(b))
        .map(|(b, c)| (*b, *c))
        .unwrap_or((&[], explicit.unwrap_or(Codec::Utf8)));
    if explicit.is_some_and(|c| c != codec) {
        return Err("encoding conflicts with BOM".into());
    }
    let data = &raw[bom.len()..];
    let invalid = || "invalid text encoding; specify encoding if needed".to_string();
    let text: Cow<'a, str> = match codec {
        Codec::Utf8 => Cow::Borrowed(std::str::from_utf8(data).map_err(|_| invalid())?),
        Codec::Le | Codec::Be => {
            if !data.len().is_multiple_of(2) {
                return Err(invalid());
            }
            let units = data.as_chunks::<2>().0.iter().map(|&b| {
                if codec == Codec::Le {
                    u16::from_le_bytes(b)
                } else {
                    u16::from_be_bytes(b)
                }
            });
            Cow::Owned(
                char::decode_utf16(units)
                    .collect::<Result<String, _>>()
                    .map_err(|_| invalid())?,
            )
        }
        Codec::Gbk | Codec::Gb18030 => {
            if codec == Codec::Gbk && !gbk_valid(data) {
                return Err(invalid());
            }
            let enc = if codec == Codec::Gbk {
                encoding_rs::GBK
            } else {
                encoding_rs::GB18030
            };
            enc.decode_without_bom_handling_and_without_replacement(data)
                .ok_or_else(invalid)?
        }
    };
    check_text(&text)?;
    Ok((text, Format { codec, bom }))
}

impl Format {
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, String> {
        check_text(text)?;
        let mut out = self.bom.to_vec();
        match self.codec {
            Codec::Utf8 => out.extend_from_slice(text.as_bytes()),
            Codec::Le | Codec::Be => {
                for unit in text.encode_utf16() {
                    out.extend_from_slice(&if self.codec == Codec::Le {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    });
                }
            }
            Codec::Gbk | Codec::Gb18030 => {
                let enc = if self.codec == Codec::Gbk {
                    encoding_rs::GBK
                } else {
                    encoding_rs::GB18030
                };
                let (bytes, _, errors) = enc.encode(text);
                if errors || (self.codec == Codec::Gbk && !gbk_valid(&bytes)) {
                    return Err("text cannot be encoded in original encoding".into());
                }
                out.extend_from_slice(&bytes);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_round_trip() {
        for (raw, enc) in [
            (&b"\xef\xbb\xbfhello\r\n"[..], None),
            (&b"\xff\xfe\x2d\x4e"[..], None),
            (&b"\xfe\xff\x4e\x2d"[..], None),
            (&b"\xd6\xd0"[..], Some("gbk")),
            (&b"\xd6\xd0"[..], Some("gb18030")),
        ] {
            let (s, f) = decode(raw, enc).unwrap();
            assert_eq!(f.encode(&s).unwrap(), raw);
        }
        assert!(decode(b"\xff", None).is_err());
        assert!(decode(b"a\0b", None).is_err());
        assert!(decode(b"\xff\xfea\0", Some("utf-8")).is_err());
        assert!(decode(b"\x81\x30\x81\x30", Some("gbk")).is_err());
        assert_eq!(revision(b"hello"), "2cf24dba5fb0a30e");
    }

    #[test]
    fn chinese_encodings_are_strict() {
        let (_, gbk) = decode(b"\xba\xba", Some("gbk")).unwrap();
        assert_eq!(gbk.encode("汉").unwrap(), b"\xba\xba");
        assert!(gbk.encode("€").is_err());
        assert!(gbk.encode("𠀀").is_err());
        assert!(decode(b"\x80", Some("gbk")).is_err());
        let (text, gb18030) = decode(b"\x95\x32\x82\x36", Some("gb18030")).unwrap();
        assert_eq!(text, "𠀀");
        assert_eq!(gb18030.encode("𠀀").unwrap(), b"\x95\x32\x82\x36");
        let bytes = gb18030.encode("€").unwrap();
        assert_eq!(decode(&bytes, Some("gb18030")).unwrap().0, "€");
        assert!(decode(b"\x00\xd8", Some("utf-16le")).is_err());
    }
}
