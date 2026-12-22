use crate::codec::REPLY_BYTES;
use serde_json::{Value, json};
use std::collections::VecDeque;

const ENTRY_BYTES: usize = 1024 * 1024;
const TOTAL_BYTES: usize = 2 * ENTRY_BYTES;
const ENTRIES: usize = 64;
const LINE_BYTES: usize = 4096;
const INVALID: &str = "recall reference unavailable";

struct Entry {
    key: String,
    text: Box<str>,
    source: Option<Value>,
    size: usize,
}

/// Process-local snapshots, ordered from least to most recently used.
#[derive(Default)]
pub struct Recall {
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Recall {
    pub fn store(&mut self, text: String) -> Result<Value, String> {
        self.store_source(text, None)
    }

    pub fn store_source(&mut self, text: String, source: Option<Value>) -> Result<Value, String> {
        let source_bytes = source
            .as_ref()
            .map_or(0, |s| serde_json::to_vec(s).expect("JSON value").len());
        let size = text.len().saturating_add(source_bytes);
        if size > ENTRY_BYTES {
            return Err("recall snapshot exceeds 1 MiB".into());
        }
        let key = loop {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(|_| "cannot generate recall reference")?;
            const HEX: &[u8; 16] = b"0123456789abcdef";
            let mut key = String::with_capacity(32);
            for b in random {
                key.push(HEX[(b >> 4) as usize] as char);
                key.push(HEX[(b & 15) as usize] as char);
            }
            if !self.entries.iter().any(|entry| entry.key == key) {
                break key;
            }
        };
        let bytes = text.len();
        let mut result = json!({"ref": key, "bytes": bytes});
        if let Some(source) = &source {
            result["source"] = source.clone();
        }
        if serde_json::to_vec(&result).expect("JSON value").len() > REPLY_BYTES {
            return Err("recall response exceeds limit".into());
        }
        while self.entries.len() >= ENTRIES || self.bytes + size > TOTAL_BYTES {
            let old = self.entries.pop_front().expect("nonempty recall");
            self.bytes -= old.size;
        }
        self.bytes += size;
        self.entries.push_back(Entry {
            key: key.clone(),
            text: text.into_boxed_str(),
            source,
            size,
        });
        Ok(result)
    }

    pub fn page(
        &mut self,
        key: &str,
        offset: usize,
        budget: Option<usize>,
        seek: Option<&str>,
    ) -> Result<Value, String> {
        let index = self
            .entries
            .iter()
            .position(|e| e.key == key)
            .ok_or(INVALID)?;
        let text = &self.entries[index].text;
        if !text.is_char_boundary(offset) {
            return Err("invalid UTF-8 byte offset".into());
        }
        if budget == Some(0) {
            return Err("budget must be positive".into());
        }
        let offset = match seek {
            Some("") => return Err("seek must be nonempty".into()),
            Some(needle) => match text[offset..].find(needle) {
                Some(relative) => offset + relative,
                None => {
                    let mut result = json!({"matched": false, "bytes": text.len()});
                    if let Some(source) = &self.entries[index].source {
                        result["source"] = source.clone();
                    }
                    let entry = self.entries.remove(index).expect("recall entry");
                    self.entries.push_back(entry);
                    return Ok(result);
                }
            },
            None => offset,
        };
        let target = budget.unwrap_or(REPLY_BYTES);
        // Reserve the largest possible metadata for this snapshot, including next.
        let mut metadata =
            json!({"text": "", "offset": offset, "bytes": text.len(), "next": text.len()});
        if seek.is_some() {
            metadata["matched"] = json!(true);
        }
        if let Some(source) = &self.entries[index].source {
            metadata["source"] = source.clone();
        }
        let room = (REPLY_BYTES - 128)
            .checked_sub(
                serde_json::to_vec(&metadata)
                    .map_err(|e| e.to_string())?
                    .len(),
            )
            .ok_or("recall response limit too small")?;
        let mut end = offset;
        let mut escaped = 0;
        let mut line_start = offset;
        for ch in text[offset..].chars() {
            let width = ch.len_utf8();
            let cost = match ch {
                '"' | '\\' | '\n' | '\r' | '\t' | '\u{0008}' | '\u{000c}' => 2,
                '\u{0000}'..='\u{001f}' => 6,
                _ => width,
            };
            if (budget.is_none() && end + width - line_start > LINE_BYTES)
                || escaped + cost > room
                || (end > offset && end + width - offset > target)
            {
                break;
            }
            end += width;
            escaped += cost;
            if ch == '\n' {
                line_start = end;
            }
        }
        let mut result = if end < text.len() {
            json!({"text": &text[offset..end], "offset": offset, "bytes": text.len(), "next": end})
        } else {
            json!({"text": &text[offset..end], "offset": offset, "bytes": text.len()})
        };
        if seek.is_some() {
            result["matched"] = json!(true);
        }
        if let Some(source) = &self.entries[index].source {
            result["source"] = source.clone();
        }
        let entry = self.entries.remove(index).expect("recall entry");
        self.entries.push_back(entry);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(recall: &mut Recall, text: &str) -> String {
        let result = recall.store(text.into()).unwrap();
        assert_eq!(result["bytes"], text.len());
        result["ref"].as_str().unwrap().to_owned()
    }

    #[test]
    fn empty_and_offsets() {
        let mut r = Recall::default();
        let empty = key(&mut r, "");
        assert_eq!(
            r.page(&empty, 0, None, None).unwrap(),
            json!({"text":"","offset":0,"bytes":0})
        );
        let k = key(&mut r, "中🙂\r\n");
        assert!(r.page(&k, 1, None, None).is_err());
        assert!(r.page(&k, 99, None, None).is_err());
        assert!(r.page(&k, 0, Some(0), None).is_err());
        assert_eq!(r.page(&k, 0, Some(1), None).unwrap()["text"], "中");
        assert!(r.page(&k, 9, None, None).unwrap().get("next").is_none());
    }

    #[test]
    fn pages_reassemble_with_escaping() {
        let text = "\"\\\r\n\t\u{0001}中文🙂".repeat(4000);
        let mut r = Recall::default();
        let k = key(&mut r, &text);
        let mut out = String::new();
        let mut offset = 0;
        loop {
            let page = r.page(&k, offset, None, None).unwrap();
            assert!(serde_json::to_vec(&page).unwrap().len() <= REPLY_BYTES - 128);
            assert_eq!(page["offset"], offset);
            out.push_str(page["text"].as_str().unwrap());
            match page.get("next") {
                Some(n) => {
                    let next = n.as_u64().unwrap() as usize;
                    assert!(next > offset && text.is_char_boundary(next));
                    offset = next;
                }
                None => break,
            }
        }
        assert_eq!(out, text);
        let long = "🙂".repeat(4000);
        let k = key(&mut r, &long);
        assert_eq!(r.page(&k, 0, None, None).unwrap()["next"], LINE_BYTES);
    }

    #[test]
    fn explicit_budget_can_read_past_default_line_limit() {
        let mut r = Recall::default();
        let line = format!("{}a", "中".repeat(2333));
        assert_eq!(line.len(), 7000);
        let text = format!("{line}\n尾");
        let k = key(&mut r, &text);
        let default = r.page(&k, 0, None, None).unwrap();
        assert_eq!(default["next"], 4095);
        assert_eq!(default["text"], &line[..4095]);
        let explicit = r.page(&k, 0, Some(7000), None).unwrap();
        assert_eq!(explicit["text"], line);
        assert_eq!(explicit["next"], 7000);
        let sought = r.page(&k, 0, Some(7001), Some("中")).unwrap();
        assert_eq!(sought["matched"], true);
        assert_eq!(sought["next"], 7001);
        assert_eq!(sought["text"], format!("{line}\n"));
        let tail = r.page(&k, 7001, Some(10), None).unwrap();
        assert_eq!(tail["text"], "尾");
        assert!(tail.get("next").is_none());
        let escaped = key(&mut r, &"\"🙂".repeat(3000));
        let page = r.page(&escaped, 0, Some(100000), None).unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() <= REPLY_BYTES - 128);
        assert!(page["next"].as_u64().is_some());
    }

    #[test]
    fn eviction_and_isolation() {
        let mut r = Recall::default();
        let a = key(&mut r, &"a".repeat(ENTRY_BYTES));
        let b = key(&mut r, &"b".repeat(ENTRY_BYTES));
        assert!(r.store("x".repeat(ENTRY_BYTES + 1)).is_err());
        assert!(r.page(&a, 0, Some(1), None).is_ok());
        let _c = key(&mut r, "c");
        assert!(r.page(&b, 0, None, None).is_err());
        assert!(r.page(&a, 0, None, None).is_ok());
        assert_eq!(
            Recall::default().page(&a, 0, None, None).unwrap_err(),
            INVALID
        );
        assert_eq!(r.page("invalid", 0, None, None).unwrap_err(), INVALID);
        let mut r = Recall::default();
        let first = key(&mut r, "");
        for _ in 0..ENTRIES {
            key(&mut r, "");
        }
        assert!(r.page(&first, 0, None, None).is_err());
    }

    #[test]
    fn seek_returns_only_matching_pages() {
        let mut r = Recall::default();
        let text = "前言🙂\r\n错误一\r\n中间\r\n错误二";
        let k = key(&mut r, text);
        let first = r
            .page(&k, 0, Some("错误一\r\n".len()), Some("错误"))
            .unwrap();
        let start = text.find("错误").unwrap();
        assert_eq!(first["matched"], true);
        assert_eq!(first["offset"], start);
        assert_eq!(first["text"], "错误一\r\n");
        let next = first["next"].as_u64().unwrap() as usize;
        let second = r.page(&k, next, None, Some("错误")).unwrap();
        assert_eq!(second["offset"], text.rfind("错误").unwrap());
        assert_eq!(second["text"], "错误二");
        assert!(second.get("next").is_none());
        assert_eq!(
            r.page(&k, 0, None, Some("不存在")).unwrap(),
            json!({"matched":false,"bytes":text.len()})
        );
        assert!(r.page(&k, 0, None, Some("")).is_err());
        assert!(r.page(&k, 1, None, Some("错误")).is_err());
        assert_eq!(
            r.page("invalid", 0, None, Some("错误")).unwrap_err(),
            INVALID
        );
    }
}
