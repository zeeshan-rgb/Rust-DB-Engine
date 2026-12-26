//! Changes good input at random.

pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }

    fn pick<'a, T>(&mut self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }
}

/// Numbers that lie at the edge of something.
const EDGES: [u64; 12] = [
    0,
    1,
    7,
    0x7f,
    0xff,
    0x7fff,
    0xffff,
    4095,
    4096,
    0x7fff_ffff,
    0xffff_ffff,
    u64::MAX,
];

/// A changed copy of one of `seeds`.
pub fn bytes(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut data = rng.pick(seeds).clone();
    for _ in 0..=rng.below(4) {
        let at = rng.below(data.len() + 1);
        let some = rng.below(40);
        let end = (at + some).min(data.len());
        match rng.below(8) {
            0 => data.truncate(at),
            1 => drop(data.drain(at..end)),
            2 => {
                let other = rng.pick(seeds).clone();
                let from = rng.below(other.len());
                data.splice(at..at, other[from..].iter().take(some * 4).copied());
            }
            3 => {
                let edge = rng.pick(&EDGES).to_le_bytes();
                let size = [1, 2, 4, 8][rng.below(4)];
                let end = (at + size).min(data.len());
                data.splice(at..end, edge[..size].iter().copied());
            }
            4 => {
                let new: Vec<u8> = (0..some).map(|_| rng.below(256) as u8).collect();
                data.splice(at..at, new);
            }
            5 => {
                let part = data[at..end].to_vec();
                data.splice(at..at, part);
            }
            _ if at < data.len() => data[at] ^= 1 << rng.below(8),
            _ => {}
        }
    }
    data
}

/// Words, numbers, signs and texts of SQL.
fn tokens(sql: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut rest = sql;
    while let Some(first) = rest.chars().next() {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let len = if first == '\'' {
            rest[1..].find('\'').map_or(rest.len(), |i| i + 2)
        } else if ["<>", "<=", ">="].iter().any(|two| rest.starts_with(two)) {
            2
        } else if first.is_ascii_digit() {
            let number = |c: char| word(c) || c == '.';
            rest.find(|c| !number(c)).unwrap_or(rest.len())
        } else if word(first) {
            rest.find(|c| !word(c)).unwrap_or(rest.len())
        } else {
            first.len_utf8()
        };
        if !first.is_whitespace() {
            all.push(rest[..len].to_string());
        }
        rest = &rest[len..];
    }
    all
}

/// SQL made of the pieces of `seeds`: more of it is understood than of changed bytes.
pub fn sql(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    const MORE: [&str; 22] = [
        "NULL",
        "0",
        "-1",
        "9223372036854775807",
        "-9223372036854775808",
        "1e308",
        "0.1",
        "''",
        "'\u{1f600}'",
        "(",
        ")",
        ",",
        "TRUE",
        "NOT",
        "*",
        ";",
        "SELECT",
        "UNION",
        "||",
        "AND",
        "'[1]'",
        "?",
    ];
    let split = |seed: &Vec<u8>| tokens(&String::from_utf8_lossy(seed));
    let mut words = split(rng.pick(seeds));
    let edits = [1, 1, 1, 2, 2, 5][rng.below(6)];
    for _ in 0..edits {
        let at = rng.below(words.len() + 1);
        let end = (at + rng.below(6)).min(words.len());
        let other = split(rng.pick(seeds));
        let word = match rng.below(3) {
            0 => rng.pick(&MORE).to_string(),
            _ => rng.pick(&other).clone(),
        };
        match rng.below(16) {
            0 => drop(words.drain(at..end)),
            1 => words.insert(at, word),
            2 => {
                let from = rng.below(other.len());
                let len = rng.below(12);
                words.splice(at..end, other[from..].iter().take(len).cloned());
            }
            3 if rng.below(4) == 0 => {
                // Deep and long.
                let times = 1 + rng.below(300);
                let part = words[at..end].to_vec();
                words.splice(at..at, std::iter::repeat_n(part, times).flatten());
            }
            4 => words.extend([";".to_string()].into_iter().chain(other)),
            5 if at < words.len() => {
                // An expression around it.
                let old = std::mem::take(&mut words[at]);
                let ways = [
                    format!("( {old} + {word} )"),
                    format!("( SELECT MAX ( {old} ) FROM notes )"),
                    format!("COALESCE ( {old} , {word} )"),
                    format!("NOT {old} = {word}"),
                    format!("CAST ( {old} AS REAL )"),
                ];
                words[at] = rng.pick(&ways).clone();
            }
            _ if at < words.len() => {
                // One of the same kind, which mostly is still a sentence.
                let same = |w: &&String| kind(w) == kind(&words[at]);
                let all: Vec<&String> = other.iter().filter(same).collect();
                words[at] = if all.is_empty() {
                    word
                } else {
                    rng.pick(&all).to_string()
                };
            }
            _ => words.push(word),
        }
    }
    words.join(" ").into_bytes()
}

fn kind(word: &str) -> u8 {
    match word.chars().next().unwrap_or(' ') {
        '\'' => 0,
        c if c.is_ascii_digit() => 1,
        _ if word.len() > 1 && word.chars().all(|c| c.is_ascii_uppercase()) => 2,
        c if c.is_alphabetic() => 3,
        '=' | '<' | '>' | '+' | '-' | '*' | '/' => 4,
        _ => 5,
    }
}
