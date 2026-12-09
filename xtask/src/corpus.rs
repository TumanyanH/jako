// SPDX-License-Identifier: GPL-2.0-only
//! The M7 corpus: a deterministic notes collection with links, session
//! scripts, and the ustar disk image they go into (`/docs` in the guest).
//!
//! # Notes
//! `notes` notes named `<adjective>-<noun>.md` (no digit runs, so the
//! learner's templating keeps every name concrete). Sizes are log-uniform
//! between `min_kb` and `max_kb`. Notes fall into topics of 20. Each has 3–8
//! links, about 70% to its own topic and the rest anywhere. Links appear in
//! a "Related" line at the top, in a fixed order: a key's code is the
//! index of the link it follows.
//!
//! # Sessions
//! Every session starts at the most recently used note (`jdocs.conf`) and
//! takes `steps` key presses, each after a think time of 150–350 ms.
//! - **Realistic:** at each note the user takes that note's habitual link
//!   65% of the time (one per note, fixed when the corpus is made), and
//!   otherwise a Zipf-distributed link (s = 1.2), so earlier links are
//!   likelier. People revisit the same paths; this models that.
//! - **Random (the control):** every link with equal probability.
//!
//! The script file has one session per line: `code:think_ms` pairs.

use std::fmt::Write as _;

/// Corpus parameters.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// PRNG seed.
    pub seed: u64,
    /// Number of notes.
    pub notes: usize,
    /// Smallest note, in KiB.
    pub min_kb: f64,
    /// Largest note, in KiB.
    pub max_kb: f64,
    /// Realistic sessions.
    pub sessions: usize,
    /// Random-control sessions.
    pub random_sessions: usize,
    /// Key presses per session.
    pub steps: usize,
}

impl Config {
    /// The M7 demo corpus (ROADMAP M7: 500 notes of 1–200 KB).
    pub fn demo() -> Self {
        Self {
            seed: 0x4A41_4B4F_4D37,
            notes: 500,
            min_kb: 1.0,
            max_kb: 200.0,
            sessions: 100,
            random_sessions: 30,
            steps: 8,
        }
    }

    /// A small corpus for the boot tests.
    pub fn smoke() -> Self {
        Self {
            seed: 7,
            notes: 40,
            min_kb: 1.0,
            max_kb: 32.0,
            sessions: 6,
            random_sessions: 2,
            steps: 5,
        }
    }
}

/// One key press: the link index, and the think time before it.
#[cfg(test)]
pub type Step = (u16, u32);

/// A generated corpus.
pub struct Corpus {
    /// Archive paths and contents.
    pub files: Vec<(String, Vec<u8>)>,
    /// Total note bytes.
    pub note_bytes: u64,
    /// Number of notes.
    pub notes: usize,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

const ADJECTIVES: &[&str] = &[
    "amber", "brisk", "cedar", "dusky", "elder", "fable", "gilded", "hollow", "ivory", "jade",
    "kindled", "lunar", "mossy", "nimble", "opal", "pale", "quiet", "russet", "silver", "tidal",
    "umber", "velvet", "willow", "young", "zephyr", "ashen", "bright", "coral", "distant", "ember",
];
const NOUNS: &[&str] = &[
    "harbor", "meadow", "lantern", "orchard", "ridge", "canyon", "delta", "forge", "garden",
    "grove", "island", "journal", "kiln", "ledger", "marsh", "notebook", "outpost", "pavilion",
    "quarry", "river", "summit", "terrace", "valley", "wharf", "atlas", "beacon", "compass",
    "dune", "estuary", "fjord",
];
const WORDS: &[&str] = &[
    "the", "of", "and", "notes", "plan", "draft", "idea", "review", "design", "kernel", "graph",
    "branch", "commit", "cache", "page", "latency", "user", "session", "link", "topic", "write",
    "read", "open", "measure", "honest", "result", "budget", "memory", "learner", "predict",
    "trace", "file", "disk", "slow", "fast", "warm", "cold", "render", "markdown", "list",
];

fn title(name: &str) -> String {
    name.trim_end_matches(".md")
        .split('-')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn zipf(rng: &mut Rng, n: usize, s: f64) -> usize {
    let weights: Vec<f64> = (0..n).map(|i| 1.0 / ((i + 1) as f64).powf(s)).collect();
    let total: f64 = weights.iter().sum();
    let mut x = rng.unit() * total;
    for (i, w) in weights.iter().enumerate() {
        if x < *w {
            return i;
        }
        x -= w;
    }
    n.saturating_sub(1)
}

/// Generate the corpus and its session scripts.
pub fn generate(cfg: &Config) -> Result<Corpus, String> {
    if cfg.notes > ADJECTIVES.len() * NOUNS.len() || cfg.notes < 2 {
        return Err(format!("corpus: {} notes is out of range", cfg.notes));
    }
    let mut rng = Rng(cfg.seed);
    // Distinct names in a seeded order.
    let mut names: Vec<String> = ADJECTIVES
        .iter()
        .flat_map(|a| NOUNS.iter().map(move |n| format!("{a}-{n}.md")))
        .collect();
    for i in (1..names.len()).rev() {
        names.swap(i, rng.below(i + 1));
    }
    names.truncate(cfg.notes);
    let topic = |i: usize| i / 20;
    let topics = cfg.notes.div_ceil(20);
    // Links and habits.
    let mut links: Vec<Vec<usize>> = Vec::new();
    let mut habit: Vec<usize> = Vec::new();
    for i in 0..cfg.notes {
        let k = 3 + rng.below(6);
        let mut l: Vec<usize> = Vec::new();
        while l.len() < k {
            let j = if rng.unit() < 0.7 {
                let t = topic(i);
                let lo = t * 20;
                let hi = (lo + 20).min(cfg.notes);
                lo + rng.below(hi - lo)
            } else {
                rng.below(cfg.notes)
            };
            if j != i && !l.contains(&j) {
                l.push(j);
            }
        }
        habit.push(zipf(&mut rng, l.len(), 1.2));
        links.push(l);
    }
    let _ = topics;
    // Bodies.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut note_bytes = 0u64;
    let (lo, hi) = (cfg.min_kb.ln(), cfg.max_kb.ln());
    for i in 0..cfg.notes {
        let target = ((lo + rng.unit() * (hi - lo)).exp() * 1024.0) as usize;
        let mut b = String::new();
        let _ = writeln!(b, "# {}\n", title(&names[i]));
        let related: Vec<String> = links[i]
            .iter()
            .map(|&j| format!("[{}]({})", title(&names[j]), names[j]))
            .collect();
        let _ = writeln!(b, "Related: {}\n", related.join(", "));
        let mut section = 1;
        while b.len() < target {
            if rng.below(6) == 0 {
                let _ = writeln!(b, "## Section {}\n", word_name(section));
                section += 1;
            }
            if rng.below(5) == 0 {
                for _ in 0..(2 + rng.below(4)) {
                    let _ = writeln!(b, "- {}", sentence(&mut rng, 6));
                }
                b.push('\n');
            } else if rng.below(12) == 0 {
                let _ = writeln!(b, "```\n{}\n```\n", sentence(&mut rng, 8));
            } else {
                let n = 3 + rng.below(5);
                let para: Vec<String> = (0..n).map(|_| sentence(&mut rng, 12)).collect();
                let _ = writeln!(b, "{}\n", para.join(" "));
            }
        }
        note_bytes += b.len() as u64;
        files.push((format!("notes/{}", names[i]), b.into_bytes()));
    }
    let mru = rng.below(cfg.notes);
    files.push((
        String::from("jdocs.conf"),
        format!(
            "# jdocs configuration\nmru = notes/{}\ncols = 80\n",
            names[mru]
        )
        .into_bytes(),
    ));
    // Sessions.
    let mut script = |count: usize, realistic: bool| -> Vec<u8> {
        let mut out = String::new();
        for _ in 0..count {
            let mut at = mru;
            let mut steps = Vec::new();
            for _ in 0..cfg.steps {
                let l = &links[at];
                let idx = if !realistic {
                    rng.below(l.len())
                } else if rng.unit() < 0.65 {
                    habit[at]
                } else {
                    zipf(&mut rng, l.len(), 1.2)
                };
                let think = 150 + rng.below(201) as u32;
                steps.push(format!("{idx}:{think}"));
                at = l[idx];
            }
            out.push_str(&steps.join(" "));
            out.push('\n');
        }
        out.into_bytes()
    };
    let real = script(cfg.sessions, true);
    let random = script(cfg.random_sessions, false);
    files.push((String::from("sessions/real.txt"), real));
    files.push((String::from("sessions/random.txt"), random));
    Ok(Corpus {
        files,
        note_bytes,
        notes: cfg.notes,
    })
}

fn word_name(i: usize) -> String {
    let mut s = String::new();
    let mut i = i;
    loop {
        s.push(char::from(b'a' + (i % 26) as u8));
        i /= 26;
        if i == 0 {
            return s;
        }
    }
}

fn sentence(rng: &mut Rng, words: usize) -> String {
    let n = words / 2 + rng.below(words);
    let mut s: Vec<&str> = (0..n.max(1))
        .map(|_| WORDS[rng.below(WORDS.len())])
        .collect();
    if let Some(first) = s.first_mut() {
        *first = WORDS[rng.below(WORDS.len())];
    }
    let mut out = s.join(" ");
    out.push('.');
    out
}

/// Parse a session script back into steps.
#[cfg(test)]
pub fn parse_sessions(text: &str) -> Vec<Vec<Step>> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            l.split_whitespace()
                .filter_map(|p| {
                    let (c, t) = p.split_once(':')?;
                    Some((c.parse().ok()?, t.parse().ok()?))
                })
                .collect()
        })
        .collect()
}

/// The ustar image of the corpus.
pub fn image(c: &Corpus) -> Result<Vec<u8>, String> {
    let entries: Vec<jako_fs::tar::Entry<'_>> = c
        .files
        .iter()
        .map(|(p, d)| jako_fs::tar::Entry::file(p, d))
        .collect();
    let mut img = jako_fs::tar::write(&entries).map_err(|e| format!("corpus image: {e:?}"))?;
    // Whole sectors.
    img.resize(img.len().next_multiple_of(4096), 0);
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_is_deterministic_and_well_formed() {
        let a = generate(&Config::smoke()).unwrap();
        let b = generate(&Config::smoke()).unwrap();
        assert_eq!(a.files, b.files);
        let img = image(&a).unwrap();
        let fs = jako_fs::Fs::from_tar(&img).unwrap();
        let notes = fs.lookup(jako_fs::Ino::ROOT, "notes").unwrap();
        let mut n = 0;
        while fs.readdir(notes, n).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 40);
        let real = fs
            .contents(fs.lookup(jako_fs::Ino::ROOT, "sessions/real.txt").unwrap())
            .unwrap();
        let sessions = parse_sessions(std::str::from_utf8(real).unwrap());
        assert_eq!(sessions.len(), 6);
        assert!(sessions.iter().all(|s| s.len() == 5));
        assert!(
            sessions
                .iter()
                .flatten()
                .all(|&(_, t)| (150..=350).contains(&t))
        );
    }

    #[test]
    fn demo_corpus_matches_the_roadmap() {
        let c = generate(&Config::demo()).unwrap();
        assert_eq!(c.notes, 500);
        let sizes: Vec<usize> = c
            .files
            .iter()
            .filter(|(p, _)| p.starts_with("notes/"))
            .map(|(_, d)| d.len())
            .collect();
        assert!(sizes.iter().all(|&s| (1024..=210 * 1024).contains(&s)));
        assert!(sizes.iter().any(|&s| s > 150 * 1024));
    }
}
