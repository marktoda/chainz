//! Small display helpers shared by the CLI, `serve` and the dashboard, so
//! a number, an uptime or an address reads the same everywhere.

/// `23481220` → `23,481,220`.
pub fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A latency in milliseconds: `48ms`, `1.2s`, `120s`.
pub fn latency(ms: u32) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 100_000 {
        format!("{:.1}s", f64::from(ms) / 1_000.0)
    } else {
        format!("{}s", ms / 1_000)
    }
}

/// An uptime: `42s`, `12m05s`, `2h03m`, `3d04h`.
pub fn uptime(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m{:02}s", secs / 60, secs % 60),
        3_600..=86_399 => format!("{}h{:02}m", secs / 3_600, secs % 3_600 / 60),
        _ => format!("{}d{:02}h", secs / 86_400, secs % 86_400 / 3_600),
    }
}

/// A coarse age (`top`, `ls CHAIN`): `4s`, `3m`, `2h`, `5d`.
pub fn age(secs: u64) -> String {
    match secs {
        0..=99 => format!("{secs}s"),
        100..=5_999 => format!("{}m", secs / 60),
        6_000..=172_799 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The [`age`] of something that happened at `at_ms`, as of `now_ms`
/// (both unix milliseconds); a time in the future reads `0s`.
pub fn age_since(now_ms: u64, at_ms: u64) -> String {
    age(now_ms.saturating_sub(at_ms) / 1_000)
}

/// `0x7E5F4552…` → `0x7E5F…5Bdf` (checksummed).
pub fn short_address(address: &crate::Address) -> String {
    let address = address.to_checksum();
    format!("{}…{}", &address[..6], &address[38..])
}

/// `n` and the noun, plural unless `n` is 1: `1 chain`, `3 chains`.
pub fn count(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        _ => format!("{n} {noun}s"),
    }
}

/// Where something applies: up to three names (`eth, base`), else a
/// [`count`] of `noun` (`17 chains`).
pub fn names_or_count<S: AsRef<str>>(names: &[S], noun: &str) -> String {
    match names.len() {
        0..=3 => names
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", "),
        n => count(n, noun),
    }
}

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// One cell of a sparkline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spark {
    /// No sample yet: the line is shorter than its width.
    Unseen,
    /// A sample: its bar and its latency in milliseconds.
    Bar(char, u32),
    /// A failed sample.
    Failed,
}

impl Spark {
    /// The cell as plain text: its bar, [`crate::style::UNSEEN`] or
    /// [`crate::style::FAILED`].
    pub fn glyph(self) -> char {
        match self {
            Spark::Unseen => crate::style::UNSEEN,
            Spark::Bar(bar, _) => bar,
            Spark::Failed => crate::style::FAILED,
        }
    }
}

/// The last `width` samples (`None` for a failure) as exactly `width`
/// sparkline cells, [`Spark::Unseen`] first while there are fewer.
///
/// The scale runs from the smallest sample to at least 2.5× it, so a steady
/// endpoint draws flat and only real spikes stand out.
pub fn sparkline(samples: &[Option<u32>], width: usize) -> Vec<Spark> {
    let tail = &samples[samples.len().saturating_sub(width)..];
    let ok = tail.iter().flatten().copied();
    let lo = f64::from(ok.clone().min().unwrap_or(0));
    let hi = f64::from(ok.max().unwrap_or(0)).max(lo * 2.5).max(lo + 1.0);
    let mut cells = vec![Spark::Unseen; width - tail.len()];
    cells.extend(tail.iter().map(|s| match s {
        Some(v) => {
            let level = ((f64::from(*v) - lo) / (hi - lo) * 7.0).round();
            Spark::Bar(BARS[(level as usize).min(7)], *v)
        }
        None => Spark::Failed,
    }));
    cells
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_few_names_or_a_count() {
        assert_eq!(count(1, "chain"), "1 chain");
        assert_eq!(count(0, "chain"), "0 chains");
        assert_eq!(names_or_count(&["eth", "base"], "chain"), "eth, base");
        let many: Vec<String> = (0..4).map(|i| format!("c{i}")).collect();
        assert_eq!(names_or_count(&many, "chain"), "4 chains");
    }

    #[test]
    fn sparklines_are_flat_when_steady_and_always_their_width() {
        let bars = |line: Vec<Spark>| -> String {
            line.iter()
                .map(|c| match c {
                    Spark::Unseen => '·',
                    Spark::Bar(bar, _) => *bar,
                    Spark::Failed => '×',
                })
                .collect()
        };
        let steady = [Some(50), Some(52), Some(49), Some(51)];
        assert_eq!(bars(sparkline(&steady, 6)), "··▁▁▁▁");
        assert_eq!(bars(sparkline(&[Some(50), None, Some(400)], 3)), "▁×█");
        assert_eq!(bars(sparkline(&[], 3)), "···");
    }

    #[test]
    fn latencies() {
        assert_eq!(latency(48), "48ms");
        assert_eq!(latency(1_240), "1.2s");
        assert_eq!(latency(120_000), "120s");
    }

    #[test]
    fn groups_thousands() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1_000), "1,000");
        assert_eq!(group(38_112_904), "38,112,904");
        assert_eq!(group(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn uptimes() {
        assert_eq!(uptime(0), "0s");
        assert_eq!(uptime(42), "42s");
        assert_eq!(uptime(125), "2m05s");
        assert_eq!(uptime(725), "12m05s");
        assert_eq!(uptime(7_380), "2h03m");
        assert_eq!(uptime(273_600), "3d04h");
    }

    #[test]
    fn ages() {
        assert_eq!(age(4), "4s");
        assert_eq!(age(99), "99s");
        assert_eq!(age(100), "1m");
        assert_eq!(age(7_200), "2h");
        assert_eq!(age(400_000), "4d");
    }

    #[test]
    fn short_addresses() {
        let address = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
            .parse()
            .unwrap();
        assert_eq!(short_address(&address), "0xf39F…2266");
    }
}
