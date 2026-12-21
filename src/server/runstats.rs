//! Per-run facts derived from run intervals: a stable job key and the time-averaged
//! concurrency each run saw (Little's law in sample-path form: exact over any window).

use std::path::{Path, PathBuf};

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Stable hash of (group, checkout, normalized command). Git worktrees map to their main
/// checkout, and temp paths and digit runs of 4+ (seeds, ports, timestamps) are folded,
/// so reruns of one job share a key.
pub fn job_key(group: &str, cwd: &str, command: &str) -> String {
    let place = checkout_path(Path::new(cwd));
    let mut h = FNV_OFFSET;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    feed(group.as_bytes());
    feed(&[0]);
    feed(place.as_os_str().as_encoded_bytes());
    feed(&[0]);
    for (i, token) in command.split_whitespace().enumerate() {
        if i > 0 {
            feed(b" ");
        }
        if token.contains("/tmp/") || token.contains("/var/folders/") {
            feed(b"<tmp>");
            continue;
        }
        let mut rest = token.as_bytes();
        while !rest.is_empty() {
            let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            let n = digits.max(1);
            if digits >= 4 {
                feed(b"#");
            } else {
                feed(&rest[..n]);
            }
            rest = &rest[n..];
        }
    }
    format!("{h:016x}")
}

/// `cwd` with a linked worktree's root replaced by its main checkout's root. Anything
/// unresolvable (no repo, worktree gone) stays as given.
fn checkout_path(cwd: &Path) -> PathBuf {
    for root in cwd.ancestors() {
        let dot_git = root.join(".git");
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            break;
        }
        let main = std::fs::read_to_string(&dot_git).ok().and_then(|text| {
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim().to_owned();
            let (common, _) = gitdir.rsplit_once("/worktrees/")?;
            Some(Path::new(common).parent()?.to_path_buf())
        });
        if let (Some(main), Ok(rel)) = (main, cwd.strip_prefix(root)) {
            return main.join(rel);
        }
        break;
    }
    cwd.to_path_buf()
}

/// One run's interval: queued from `enq`, running from `start` (if it ever ran) to `end`.
#[derive(Clone, Copy)]
pub struct Span<'a> {
    pub group: &'a str,
    pub enq: u64,
    pub start: Option<u64>,
    pub end: u64,
}

/// Time-averaged counts over a run, the run itself included (alone = 1.0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Concurrency {
    /// Runs of the same group running.
    pub grp: f64,
    /// Runs of any group running.
    pub all: f64,
    /// Runs of the same group waiting in the queue.
    pub grp_waiting: f64,
}

/// Concurrency seen by a run of `group` running over `[start, end)`; `spans` must include
/// that run itself. `None` for zero-length runs.
pub fn concurrency<'a>(
    group: &str,
    start: u64,
    end: u64,
    spans: impl IntoIterator<Item = Span<'a>>,
) -> Option<Concurrency> {
    let len = end.checked_sub(start).filter(|l| *l > 0)?;
    let overlap = |from: u64, to: u64| to.min(end).saturating_sub(from.max(start));
    let (mut grp, mut all, mut waiting) = (0u64, 0u64, 0u64);
    for s in spans {
        let ran = s.start.map_or(0, |r| overlap(r, s.end));
        all += ran;
        if s.group == group {
            grp += ran;
            waiting += overlap(s.enq, s.start.unwrap_or(s.end));
        }
    }
    Some(Concurrency {
        grp: ratio(grp, len),
        all: ratio(all, len),
        grp_waiting: ratio(waiting, len),
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "summed overlaps stay far below 2^52 ms"
)]
fn ratio(part: u64, whole: u64) -> f64 {
    part as f64 / whole as f64
}

#[cfg(test)]
mod tests {
    use super::{Concurrency, Span, concurrency, job_key};

    #[test]
    fn job_key_folds_volatile_arguments_only() {
        let k = |cmd| job_key("g", "/repo", cmd);
        assert_eq!(k("pytest --seed 123456"), k("pytest  --seed 987654"));
        assert_eq!(k("run /tmp/tmp.Ab12/x.sock"), k("run /tmp/other/y.sock"));
        assert_ne!(k("make test-1"), k("make test-2"));
        assert_ne!(k("make fast"), k("make gate"));
        assert_ne!(job_key("a", "/repo", "make"), job_key("b", "/repo", "make"));
        assert_ne!(job_key("g", "/a", "make"), job_key("g", "/b", "make"));
    }

    #[test]
    fn job_key_maps_worktrees_to_their_main_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("repo");
        let wt = tmp.path().join("wt/feature");
        std::fs::create_dir_all(main.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(main.join("web")).unwrap();
        std::fs::create_dir_all(wt.join("web")).unwrap();
        let gitdir = main.join(".git/worktrees/feature");
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let k = |dir: &std::path::Path| job_key("g", dir.to_str().unwrap(), "make fast");
        assert_eq!(k(&main.join("web")), k(&wt.join("web")));
        assert_ne!(k(&main), k(&wt.join("web")));
    }

    #[test]
    fn concurrency_time_weights_overlaps_and_queue() {
        let me = Span {
            group: "g",
            enq: 0,
            start: Some(100),
            end: 200,
        };
        let spans = [
            me,
            // Same group, overlaps the second half of the run.
            Span {
                group: "g",
                enq: 90,
                start: Some(150),
                end: 400,
            },
            // Same group, waited for the whole run and was then cancelled.
            Span {
                group: "g",
                enq: 50,
                start: None,
                end: 250,
            },
            // Other group, fully overlapping.
            Span {
                group: "h",
                enq: 0,
                start: Some(0),
                end: 1000,
            },
            // Same group, entirely before the run.
            Span {
                group: "g",
                enq: 0,
                start: Some(10),
                end: 100,
            },
        ];
        let c = concurrency("g", 100, 200, spans).unwrap();
        // The second span waited 100..150 (50) and the third waited all 100.
        assert_eq!(
            c,
            Concurrency {
                grp: 1.5,
                all: 2.5,
                grp_waiting: 1.5,
            }
        );
        assert_eq!(concurrency("g", 5, 5, [me]), None);
    }
}
