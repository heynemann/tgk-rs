use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}

pub fn count_f64(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    let per_mille = part.saturating_mul(1000) / whole;
    f64::from(u32::try_from(per_mille).unwrap_or(u32::MAX)) / 10.0
}

pub fn parse_duration(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("invalid duration `{s}` (use e.g. 30s, 5m, 1h)"))?;
    let unit_ms = match unit {
        "ms" => 1,
        "" | "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(format!("invalid duration unit in `{s}` (ms, s, m, h, d)")),
    };
    n.checked_mul(unit_ms)
        .ok_or_else(|| format!("duration `{s}` too large"))
}

pub fn fmt_duration(ms: u64) -> String {
    let units = [
        ("d", 86_400_000),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1_000),
    ];
    units
        .into_iter()
        .find(|&(_, size)| ms > 0 && ms.is_multiple_of(size))
        .map_or_else(
            || format!("{ms}ms"),
            |(unit, size)| format!("{}{unit}", ms / size),
        )
}

pub fn fmt_elapsed(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0 => format!("{ms}ms"),
        1..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        3600..86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{:02}h", s / 86400, s % 86400 / 3600),
    }
}

pub fn fmt_bytes(b: u64) -> String {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    match b {
        0..MIB => format!("{}K", b >> 10),
        MIB..GIB => format!("{}M", b >> 20),
        _ => format!("{}.{}G", b >> 30, (b % GIB) * 10 / GIB),
    }
}

pub fn valid_group(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Text for one row: line breaks, tabs and runs of spaces become single spaces.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `max` characters, the last one `…` if anything was cut.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            let plain = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c));
            if plain {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_round_trip() {
        assert_eq!(parse_duration("1500ms"), Ok(1500));
        assert_eq!(parse_duration("30"), Ok(30_000));
        assert_eq!(parse_duration("5m"), Ok(300_000));
        assert_eq!(parse_duration("2d"), Ok(172_800_000));
        assert!(parse_duration("5x").is_err());
        assert!(parse_duration("m").is_err());
        assert_eq!(fmt_duration(300_000), "5m");
        assert_eq!(fmt_duration(90_000), "90s");
        assert_eq!(fmt_duration(1500), "1500ms");
        assert_eq!(fmt_elapsed(241_000), "4m01s");
    }

    #[test]
    fn multi_line_commands_fit_a_row() {
        let command = "gh release edit v1 --notes '**Fix**\n\n- one\n\t- two'";
        let line = one_line(command);
        assert_eq!(line, "gh release edit v1 --notes '**Fix** - one - two'");
        assert_eq!(clip(&line, 200), line);
        assert_eq!(clip("ação longa", 5), "ação…");
        assert_eq!(
            clip("ação longa", 6),
            "ação…",
            "no space before the ellipsis"
        );
    }

    #[test]
    fn group_slugs() {
        assert!(valid_group("e2e-chrome"));
        assert!(!valid_group("E2E"));
        assert!(!valid_group("a.b"));
        assert!(!valid_group("-x"));
    }

    #[test]
    fn sizes_and_ratios() {
        assert_eq!(fmt_bytes(512 << 10), "512K");
        assert_eq!(fmt_bytes(3 << 20), "3M");
        assert_eq!(fmt_bytes((3 << 30) + (1 << 29)), "3.5G");
        assert!((percent(1, 4) - 25.0).abs() < f64::EPSILON);
        assert!(percent(1, 0).abs() < f64::EPSILON);
    }
}
