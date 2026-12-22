use std::path::Path;

// Compare paths relative to the search root. Punctuation delimits words.
pub(super) struct Query {
    literal: String,
    text: String,
    chars: Vec<char>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Rank {
    class: u8,
    missed_boundaries: usize,
    span: usize,
    length: usize,
    path_length: usize,
}

fn literal(s: &str) -> String {
    s.replace('\\', "/").to_lowercase()
}

fn normalized(s: &str) -> (String, Vec<bool>) {
    let mut text = String::new();
    let mut boundaries = Vec::new();
    let mut previous: Option<char> = None;
    for c in s.chars() {
        if c.is_alphanumeric() {
            let boundary = previous
                .is_none_or(|p| !p.is_alphanumeric() || (p.is_lowercase() && c.is_uppercase()));
            for (i, lower) in c.to_lowercase().enumerate() {
                text.push(lower);
                boundaries.push(boundary && i == 0);
            }
        }
        previous = Some(c);
    }
    (text, boundaries)
}

impl Query {
    pub(super) fn new(s: &str) -> Result<Self, String> {
        let (text, _) = normalized(s);
        if text.is_empty() {
            return Err("fuzzy must contain a letter or number".into());
        }
        Ok(Self {
            literal: literal(s),
            chars: text.chars().collect(),
            text,
        })
    }

    pub(super) fn rank(&self, path: &Path) -> Option<Rank> {
        let name = path.file_name()?.to_string_lossy();
        let full = path.to_string_lossy();
        let name_literal = literal(&name);
        let (name_text, name_boundaries) = normalized(&name);
        let name_class = if name_literal == self.literal {
            0
        } else if name_text == self.text {
            1
        } else if name_literal.contains(&self.literal) {
            2
        } else if name_text.contains(&self.text) {
            3
        } else {
            5
        };
        let (class, text, boundaries) = if name_class < 5 {
            (name_class, name_text, name_boundaries)
        } else {
            let (text, boundaries) = normalized(&full);
            let class = if literal(&full) == self.literal {
                0
            } else if text.contains(&self.text) {
                4
            } else {
                5
            };
            (class, text, boundaries)
        };
        // Greedy subsequence matching uses linear space and time.
        let needle = &self.chars;
        let mut matched = 0;
        let mut first = 0;
        let mut last = 0;
        let mut missed = 0;
        for (i, c) in text.chars().enumerate() {
            if c == needle[matched] {
                if matched == 0 {
                    first = i;
                }
                last = i;
                if !boundaries[i] {
                    missed += 1;
                }
                matched += 1;
                if matched == needle.len() {
                    break;
                }
            }
        }
        if matched != needle.len() {
            return None;
        }
        Some(Rank {
            class,
            missed_boundaries: missed,
            span: last - first + 1,
            length: boundaries.len(),
            path_length: full.chars().count(),
        })
    }
}
