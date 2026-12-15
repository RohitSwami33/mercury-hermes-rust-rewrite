//! Fit one delegation response into the parent's remaining context.
//!
//! Every child's summary is already inside the profile's tool-output ceiling. The batch as a
//! whole still has to leave the parent room to keep working, so one allowance derived from the
//! parent's headroom is shared: a short summary stays whole and hands its unused share to a
//! longer sibling, which may grow up to the ceiling. Every figure is measured as the JSON the
//! parent actually receives, so escapes, ids, statuses and metadata are inside the allowance
//! too. A summary over its share becomes head + tail with a compact footer naming the complete
//! text, kept under the child's own session.
use crate::settings::ProfileSettings;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// No child summary drops below this while the batch can afford all of them, and a floor is
/// never lent away.
pub(crate) const MIN_SUMMARY_BYTES: usize = 2_000;
/// One batch may claim a quarter of what the parent still has left.
const HEADROOM_DIVISOR: usize = 4;
/// The estimate the conversation is measured with.
const BYTES_PER_TOKEN: usize = 4;
/// Where a trimmed child's complete summary is kept inside its own session.
const SUMMARY_FILE: &str = "summary.md";
const MARKER: &str = "\n\n[... middle omitted — see footer ...]\n\n";
const SHORT_MARKER: &str = "\n[…]\n";
/// The most a footer spends on naming the complete text.
const REFERENCE_BYTES: usize = 100;
/// Below this, a piece of text beside a marker is not worth keeping.
const MIN_BODY: usize = 32;

/// What one delegate_task response may serialize to.
#[derive(Clone, Copy)]
pub(crate) struct Batch {
    /// The profile's per-result ceiling (`tool_output_bytes`).
    ceiling: usize,
    /// The bytes this response may serialize to, when the parent's headroom is known.
    allowance: Option<usize>,
}

impl Batch {
    pub(crate) fn new(settings: &ProfileSettings, headroom_tokens: Option<usize>) -> Self {
        Self {
            ceiling: settings.tool_output_bytes,
            // The caller bounds every tool result at `tool_output_bytes` afterwards, so a batch
            // that stays inside that is delivered as assembled.
            allowance: headroom_tokens.map(|headroom| {
                (headroom / HEADROOM_DIVISOR * BYTES_PER_TOKEN).min(settings.tool_output_bytes)
            }),
        }
    }
}

/// Bound every summary in `payload["results"]` so the whole response fits the batch allowance.
///
/// `sessions[i]` is the session of `results[i]`: the complete text of a trimmed summary is kept
/// there and named in the footer of what the parent reads.
pub(crate) fn fit(payload: &mut Value, sessions: &[PathBuf], batch: &Batch) {
    let Some(allowance) = batch.allowance else { return };
    let rows: Vec<Value> = payload["results"].as_array().cloned().unwrap_or_default();
    let targets: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row["summary"].as_str().is_some_and(|text| !text.is_empty()))
        .map(|(index, _)| index)
        .collect();
    if targets.is_empty() { return; }
    let texts: Vec<String> = targets
        .iter()
        .map(|index| rows[*index]["summary"].as_str().unwrap_or_default().to_owned())
        .collect();
    let spills: Vec<Option<PathBuf>> = targets
        .iter()
        .map(|index| sessions.get(*index).map(|session| session.join(SUMMARY_FILE)))
        .collect();
    let ceilings: Vec<usize> = texts.iter().map(|text| text.len().min(batch.ceiling)).collect();
    // Fits as it stands. A summary past the ceiling cannot serialize inside the allowance
    // (which is never more than the ceiling), so no ceiling can bind here either.
    if serialized(payload, &targets, &texts) <= allowance {
        return;
    }
    // The response with every summary emptied: the bytes ids, status, metadata and JSON syntax
    // cost before any summary content. Each summary then adds exactly its escaped length.
    let envelope = serialized(payload, &targets, &vec![String::new(); texts.len()]);
    let wants: Vec<usize> = texts
        .iter()
        .enumerate()
        .map(|(slot, text)| escaped(&clipped(text, ceilings[slot], spills[slot].as_deref())))
        .collect();
    let floors: Vec<usize> = texts
        .iter()
        .enumerate()
        .map(|(slot, text)| {
            escaped(&clipped(text, MIN_SUMMARY_BYTES.min(ceilings[slot]), spills[slot].as_deref()))
        })
        .collect();
    let shares = allocate(
        &wants,
        &floors,
        allowance.saturating_sub(envelope),
        batch.ceiling.saturating_sub(envelope),
    );
    for (slot, index) in targets.iter().enumerate() {
        // allocate only tops a share up to what the child wants, so equality is the whole fit.
        if shares[slot] == wants[slot] {
            continue;
        }
        let text = &texts[slot];
        let saved = spills[slot].as_deref().filter(|path| std::fs::write(path, text).is_ok());
        let cap = cap_for(text, shares[slot], ceilings[slot], saved);
        payload["results"][*index]["summary"] = Value::String(clipped(text, cap, saved));
    }
}

/// Split `budget` escaped bytes between the children. Each child keeps its floor while the
/// batch can afford all of them inside the caller's tool limit; the shortest results are
/// satisfied first, and the leftover flows to the longer ones up to what each wants (its whole
/// text, or its ceiling).
fn allocate(wants: &[usize], floors: &[usize], budget: usize, room: usize) -> Vec<usize> {
    // A floor never pushes the response past the caller's tool limit: when the floors do not
    // fit there, they share the room the limit leaves instead.
    let mut shares = if floors.iter().sum::<usize>() <= room {
        floors.to_vec()
    } else {
        spread(floors, room)
    };
    let reserved: usize = shares.iter().sum();
    let mut remaining = budget.saturating_sub(reserved);
    let mut order: Vec<usize> = (0..wants.len()).collect();
    order.sort_by_key(|&slot| wants[slot].saturating_sub(shares[slot]));
    for (position, &slot) in order.iter().enumerate() {
        let waiting = order.len() - position;
        let need = wants[slot].saturating_sub(shares[slot]);
        let extra = need.min(remaining / waiting);
        shares[slot] += extra;
        remaining -= extra;
    }
    shares
}

/// Water-fill `budget` between the wants: the smallest wants are satisfied first, the rest
/// split what is left.
fn spread(wants: &[usize], budget: usize) -> Vec<usize> {
    let mut shares = vec![0usize; wants.len()];
    let mut order: Vec<usize> = (0..wants.len()).collect();
    order.sort_by_key(|&slot| wants[slot]);
    let mut remaining = budget;
    for (position, &slot) in order.iter().enumerate() {
        let waiting = order.len() - position;
        let given = wants[slot].min(remaining / waiting);
        shares[slot] = given;
        remaining -= given;
    }
    shares
}

/// The largest raw size, at most the ceiling, whose trimmed form still serializes inside
/// `share`. `clipped`, `trim` and `escaped` are the same functions the response is assembled
/// with, so a cap accepted here cannot reach the parent longer than it measured.
fn cap_for(text: &str, share: usize, ceiling: usize, spill: Option<&Path>) -> usize {
    let high = text.len().min(ceiling);
    if escaped(&clipped(text, high, spill)) <= share {
        return high;
    }
    // An empty trim costs nothing, so the low end always fits. A fixed number of bisection
    // steps cannot loop forever, and a cap is only ever taken from a size that was measured
    // to fit.
    let (mut low, mut high) = (0usize, high);
    for _ in 0..usize::BITS {
        let middle = low + (high - low).div_ceil(2);
        if escaped(&clipped(text, middle, spill)) <= share {
            low = middle;
        } else {
            high = middle.saturating_sub(1);
        }
    }
    low
}

/// What the parent reads for one child: the summary whole while it fits `cap`, trimmed to it
/// otherwise. The probe that sizes a batch and the response the parent gets use this one rule.
fn clipped(text: &str, cap: usize, spill: Option<&Path>) -> String {
    if text.len() <= cap {
        return text.to_owned();
    }
    trim(text, cap, spill)
}

/// The response with the same rows and the given summaries in place of the targeted ones.
fn serialized(payload: &Value, targets: &[usize], summaries: &[String]) -> usize {
    let mut shell = payload.clone();
    for (index, summary) in targets.iter().zip(summaries) {
        shell["results"][*index]["summary"] = Value::String(summary.clone());
    }
    serde_json::to_string(&shell).map_or(usize::MAX, |text| text.len())
}

/// The bytes a string costs inside JSON, quotes aside: escapes and UTF-8 included.
fn escaped(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |encoded| encoded.len().saturating_sub(2))
}

/// Head and tail of an over-cap summary, cut on character boundaries, with a compact footer
/// naming the complete text. The footer is reserved first and the marker and tail shrink around
/// it, so head, marker, tail and footer never exceed `cap` — a cap too small for the footer
/// alone keeps the head of the text instead.
fn trim(text: &str, cap: usize, spill: Option<&Path>) -> String {
    let footer = footer(spill);
    if cap < footer.len() {
        return start(text, cap).to_owned();
    }
    let rest = cap - footer.len();
    let (marker, body) = if rest >= MARKER.len() + MIN_BODY {
        (MARKER, rest - MARKER.len())
    } else if rest >= SHORT_MARKER.len() + MIN_BODY {
        (SHORT_MARKER, rest - SHORT_MARKER.len())
    } else {
        ("", rest)
    };
    let tail = if body >= 2 * MIN_BODY { body / 4 } else { 0 };
    // Give any bytes left by the tail's UTF-8 boundary back to the head.
    let tail = end(text, tail);
    let head = start(text, body - tail.len());
    format!("{head}{marker}{tail}{footer}")
}

/// The first `budget` bytes of `text`.
fn start(text: &str, budget: usize) -> &str {
    &text[..text.floor_char_boundary(budget.min(text.len()))]
}

/// The last `budget` bytes of `text`.
fn end(text: &str, budget: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(budget))..]
}

fn footer(spill: Option<&Path>) -> String {
    match spill {
        Some(path) => format!("\n[Summary truncated — full text: {}]\n", reference(path)),
        None => "\n[Summary truncated — the complete text could not be saved]\n".to_owned(),
    }
}

/// A compact name for the complete text: the path itself while it is short, otherwise the part
/// a parent finds under its profile directory. It never grows past `REFERENCE_BYTES` (plus the
/// hint), so the footer can be reserved inside even the smallest cap.
fn reference(path: &Path) -> String {
    let full = path.display().to_string();
    if full.len() <= REFERENCE_BYTES {
        return full;
    }
    let tail: Vec<String> = path
        .components()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    format!("{} (under the profile directory)", tail.join("/"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(ceiling: usize) -> ProfileSettings {
        ProfileSettings { tool_output_bytes: ceiling, ..Default::default() }
    }

    fn row(index: usize, status: &str, summary: &str) -> Value {
        json!({"id":format!("delegation-{index}"),"delegation_id":"delegation",
            "task_index":index,"task_count":3,"goal":"A goal","status":status,"summary":summary})
    }

    fn payload(rows: Vec<Value>) -> Value {
        json!({"delegation_id":"delegation","results":rows})
    }

    fn sessions(count: usize) -> (tempfile::TempDir, Vec<PathBuf>) {
        let root = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (0..count)
            .map(|index| {
                let path = root.path().join("subagents").join(format!("child-{index}"));
                std::fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        (root, paths)
    }

    /// Prose with a line break, the shape a child summary actually has, and a unique last line.
    fn prose(tag: &str, bytes: usize) -> String {
        let line = format!("{tag} keeps the finding, the path and the number 42.\n");
        let mut text = line.repeat(bytes.div_ceil(line.len()));
        text.push_str(&format!("{tag} ends with its own last line.\n"));
        text
    }

    fn summary(bound: &Value, index: usize) -> &str {
        bound["results"][index]["summary"].as_str().unwrap()
    }

    fn encoded(bound: &Value) -> String {
        serde_json::to_string(bound).unwrap()
    }

    /// The name a footer gives for the complete text.
    fn reference(fitted: &str) -> &str {
        let start = fitted.find("full text: ").expect("a spill reference") + "full text: ".len();
        let rest = &fitted[start..];
        &rest[..rest.find(']').unwrap_or(rest.len())]
    }

    /// The file a footer names, absolute or relative to the profile directory.
    fn referenced(root: &Path, fitted: &str) -> PathBuf {
        let name = reference(fitted);
        let name = name.strip_suffix(" (under the profile directory)").unwrap_or(name);
        let path = Path::new(name);
        if path.is_absolute() { path.to_owned() } else { root.join(path) }
    }

    #[test]
    fn a_batch_may_spend_a_quarter_of_the_parents_headroom_up_to_the_tool_limit() {
        assert_eq!(Batch::new(&settings(50_000), Some(4_000)).allowance, Some(4_000));
        assert_eq!(Batch::new(&settings(50_000), Some(90_001)).allowance, Some(50_000),
            "the tool limit still bounds a response when the parent has room to spare");
        assert_eq!(Batch::new(&settings(50_000), Some(0)).allowance, Some(0));
        assert_eq!(Batch::new(&settings(50_000), None).allowance, None);
        assert_eq!(Batch::new(&settings(4_000), Some(40_000)).ceiling, 4_000);
        assert_eq!(Batch::new(&settings(4_000), Some(40_000)).allowance, Some(4_000));
    }

    #[test]
    fn a_short_summary_stays_whole_and_lends_its_share_to_a_long_one() {
        let long = prose("long", 40_000);
        let short = prose("short", 300);
        let (root, paths) = sessions(3);
        let mut bound = payload(vec![
            row(0, "completed", &short),
            row(1, "failed", "The child exhausted its provider credentials."),
            row(2, "completed", &long),
        ]);
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(15_000)));
        assert_eq!(summary(&bound, 0), short, "a short summary is returned intact");
        assert_eq!(summary(&bound, 1), "The child exhausted its provider credentials.");
        assert_eq!(bound["results"][1]["status"], "failed");
        let fitted = summary(&bound, 2);
        assert!(fitted.starts_with("long keeps the finding"), "the head is the real start: {fitted:.60}");
        assert!(fitted.contains("long ends with its own last line."), "the tail is the real end");
        assert!(fitted.contains(MARKER));
        assert!(fitted.len() > 12_000, "the short siblings handed it their unused share: {}", fitted.len());
        assert_eq!(std::fs::read_to_string(paths[2].join(SUMMARY_FILE)).unwrap(), long,
            "the complete summary is kept under the child's session");
        assert_eq!(referenced(root.path(), fitted), paths[2].join(SUMMARY_FILE),
            "the footer names the file that holds it");
        let out = encoded(&bound);
        assert!(out.len() <= 15_000, "{} bytes exceeds the batch allowance", out.len());
        assert!(out.len() > 14_800, "the batch uses the allowance it was given: {}", out.len());
        assert_eq!(settings(50_000).bound_tool_result(out.clone()), out,
            "the generic limiter leaves a bounded batch alone");
    }

    #[test]
    fn a_result_is_measured_by_the_json_it_serializes_to() {
        // 20 000 bytes of text, 30 000 once JSON escapes every line break.
        let text = "a\n".repeat(10_000);
        let (root, paths) = sessions(1);
        let mut bound = payload(vec![row(0, "completed", &text)]);
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(12_000)));
        let out = encoded(&bound);
        assert!(out.len() <= 12_000, "{} bytes exceeds the 12 000-byte allowance", out.len());
        let fitted = summary(&bound, 0);
        assert!(fitted.len() >= MIN_SUMMARY_BYTES, "the floor still fits: {}", fitted.len());
        assert!(fitted.len() < 12_000, "raw bytes are not the measure: {}", fitted.len());
        assert!(fitted.starts_with("a\na\n"), "the head is the real start");
        assert!(fitted.contains(MARKER));
        assert_eq!(referenced(root.path(), fitted), paths[0].join(SUMMARY_FILE));
        assert_eq!(std::fs::read_to_string(paths[0].join(SUMMARY_FILE)).unwrap(), text,
            "the complete text is kept under the child's session");
    }

    #[test]
    fn every_child_keeps_its_floor_when_the_batch_can_afford_it() {
        let unicode = "見出し: 結果は保存されました。\n".repeat(300);
        let summaries = [prose("first", 5_000), unicode, prose("third", 9_000)];
        let (root, paths) = sessions(3);
        let mut bound = payload(summaries.iter().enumerate().map(|(index, text)| {
            row(index, "completed", text)
        }).collect());
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(8_000)));
        let out = encoded(&bound);
        assert!(out.len() <= 8_000, "{} bytes exceeds the batch allowance", out.len());
        for (index, text) in summaries.iter().enumerate() {
            assert_eq!(bound["results"][index]["id"], format!("delegation-{index}"), "the order holds");
            assert_eq!(bound["results"][index]["status"], "completed");
            let fitted = summary(&bound, index);
            assert!(fitted.len() >= MIN_SUMMARY_BYTES - 3, "the floor is never lent away: {}", fitted.len());
            assert!(fitted.len() <= MIN_SUMMARY_BYTES + 1_000, "the share beyond the floor is even: {}", fitted.len());
            assert!(text.starts_with(&fitted[..fitted.find(MARKER).unwrap()]),
                "the head is cut on a character boundary");
            assert!(fitted.contains("Summary truncated — full text: "));
            let saved = referenced(root.path(), fitted);
            assert_eq!(std::fs::read_to_string(saved).unwrap(), *text);
        }
        assert!(summary(&bound, 1).contains("結果"), "the unicode head survives");
    }

    #[test]
    fn a_multibyte_tail_returns_spare_bytes_to_the_head() {
        let text = "見出し: 結果は保存されました。\n".repeat(300);
        // A 58-byte reference used to leave two incomplete characters at the cuts.
        for len in 1..=REFERENCE_BYTES {
            let name = "x".repeat(len);
            let path = Some(Path::new(&name));
            let floor = trim(&text, MIN_SUMMARY_BYTES, path);
            assert!((MIN_SUMMARY_BYTES - 3..=MIN_SUMMARY_BYTES).contains(&floor.len()),
                "reference length {len} clipped to {} bytes", floor.len());
            let share = escaped(&floor);
            let cap = cap_for(&text, share, text.len(), path);
            let fitted = clipped(&text, cap, path);
            assert!(fitted.len() >= MIN_SUMMARY_BYTES - 3,
                "reference length {len} returned {} bytes", fitted.len());
            assert!(escaped(&fitted) <= share);
            assert!(fitted.ends_with(&footer(path)));
        }
    }

    #[test]
    fn a_nearly_full_parent_never_drops_a_summary_below_the_floor() {
        let unicode = "見出し: 結果は保存されました。\n".repeat(300);
        let summaries = [prose("first", 5_000), unicode, prose("third", 9_000)];
        let (_root, paths) = sessions(3);
        let mut bound = payload(summaries.iter().enumerate().map(|(index, text)| {
            row(index, "completed", text)
        }).collect());
        // No headroom left: every child falls back to its own floor, never further.
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(0)));
        for (index, text) in summaries.iter().enumerate() {
            assert_eq!(bound["results"][index]["id"], format!("delegation-{index}"), "the order holds");
            assert_eq!(bound["results"][index]["status"], "completed");
            let fitted = summary(&bound, index);
            if index == 1 {
                // Only the final incomplete character can go unused.
                assert!((MIN_SUMMARY_BYTES - 3..=MIN_SUMMARY_BYTES).contains(&fitted.len()));
            } else {
                assert_eq!(fitted.len(), MIN_SUMMARY_BYTES, "the trimmed summary is exactly the floor");
            }
            assert!(text.starts_with(&fitted[..fitted.find(MARKER).unwrap()]),
                "the head is cut on a character boundary");
            assert!(fitted.contains("Summary truncated — full text: "));
        }
        assert!(summary(&bound, 1).contains("結果"), "the unicode head survives");
        assert_eq!(std::fs::read_to_string(paths[1].join(SUMMARY_FILE)).unwrap(), summaries[1]);
        assert!(encoded(&bound).len() <= settings(50_000).tool_output_bytes);
    }

    #[test]
    fn a_single_child_uses_the_share_a_whole_batch_would_have_had() {
        let long = prose("only", 30_000);
        let (root, paths) = sessions(1);
        let mut bound = payload(vec![row(0, "completed", &long)]);
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(9_000)));
        let out = encoded(&bound);
        assert!(out.len() <= 9_000, "{} bytes exceeds the batch allowance", out.len());
        assert!(out.len() > 8_700, "one child uses its whole share, not a third of it: {}", out.len());
        let fitted = summary(&bound, 0);
        assert!(fitted.len() > 8_000, "one child's cap is nearly the whole allowance: {}", fitted.len());
        assert_eq!(referenced(root.path(), fitted), paths[0].join(SUMMARY_FILE));
        assert_eq!(std::fs::read_to_string(paths[0].join(SUMMARY_FILE)).unwrap(), long);
    }

    #[test]
    fn an_unknown_window_keeps_the_profile_ceiling_only() {
        let long = prose("unknown", 30_000);
        let (_root, paths) = sessions(2);
        let mut bound = payload(vec![row(0, "completed", &long), row(1, "completed", &long)]);
        let before = serde_json::to_string(&bound).unwrap();
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), None));
        assert_eq!(serde_json::to_string(&bound).unwrap(), before,
            "an unmeasured window never shortens a result");
        assert!(!paths[0].join(SUMMARY_FILE).exists());
    }

    #[test]
    fn a_batch_inside_its_share_is_left_byte_for_byte() {
        let summaries = [prose("fits", 5_000), prose("short", 300)];
        let (_root, paths) = sessions(2);
        let mut bound = payload(summaries.iter().enumerate().map(|(index, text)| {
            row(index, "completed", text)
        }).collect());
        let before = serde_json::to_string(&bound).unwrap();
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(30_000)));
        assert_eq!(serde_json::to_string(&bound).unwrap(), before);
        assert!(!paths[0].join(SUMMARY_FILE).exists(), "an intact batch spills nothing");
    }

    #[test]
    fn a_child_without_a_summary_never_takes_a_share() {
        let long = prose("target", 20_000);
        let (_root, paths) = sessions(2);
        let mut bound = payload(vec![row(0, "completed", &long), row(1, "queued", "")]);
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(4_000)));
        assert!(summary(&bound, 0).len() <= 4_000, "the only summary is still bounded");
        assert!(summary(&bound, 0).len() >= MIN_SUMMARY_BYTES);
        assert_eq!(summary(&bound, 1), "");
        assert!(!paths[1].join(SUMMARY_FILE).exists());
    }

    #[test]
    fn a_response_without_results_is_untouched() {
        for mut bound in [json!({"results":[]}), json!({"delegation_id":"delegation"})] {
            let before = serde_json::to_string(&bound).unwrap();
            fit(&mut bound, &[], &Batch::new(&settings(50_000), Some(0)));
            assert_eq!(serde_json::to_string(&bound).unwrap(), before);
        }
    }

    #[test]
    fn an_interrupted_child_keeps_its_id_status_and_error() {
        let error = prose("Error: the child exhausted its provider credentials.", 6_000);
        let (root, paths) = sessions(2);
        let mut bound = payload(vec![
            row(0, "completed", &prose("done", 6_000)),
            row(1, "interrupted", &error),
        ]);
        fit(&mut bound, &paths, &Batch::new(&settings(50_000), Some(5_000)));
        assert_eq!(bound["results"][1]["id"], "delegation-1");
        assert_eq!(bound["results"][1]["status"], "interrupted");
        let fitted = summary(&bound, 1);
        assert!(fitted.starts_with("Error: the child exhausted"),
            "the terminal error stays the first thing the parent reads");
        assert!(fitted.len() >= MIN_SUMMARY_BYTES, "two children split their floor and slack: {}", fitted.len());
        assert_eq!(referenced(root.path(), fitted), paths[1].join(SUMMARY_FILE));
        assert_eq!(std::fs::read_to_string(paths[1].join(SUMMARY_FILE)).unwrap(), error);
        assert!(encoded(&bound).len() <= 5_000);
    }

    #[test]
    fn the_smallest_allowed_ceiling_still_bounds_every_summary() {
        let long = prose("tiny", 20_000);
        let (root, paths) = sessions(1);
        let mut bound = payload(vec![row(0, "completed", &long)]);
        fit(&mut bound, &paths, &Batch::new(&settings(512), Some(0)));
        let fitted = summary(&bound, 0);
        assert!(fitted.len() <= 512, "{} bytes exceeds the 512-byte ceiling", fitted.len());
        assert!(fitted.starts_with("tiny keeps"));
        assert!(fitted.contains("tiny ends with its own last line."));
        assert_eq!(referenced(root.path(), fitted), paths[0].join(SUMMARY_FILE),
            "the footer still names the file inside the smallest cap");
        let out = encoded(&bound);
        assert!(out.len() <= 512, "{} bytes exceeds the caller's 512-byte tool limit", out.len());
        assert_eq!(settings(512).bound_tool_result(out.clone()), out,
            "the caller's outer tool limit leaves the bounded batch alone");
    }

    #[test]
    fn a_long_session_path_keeps_a_compact_reference_inside_the_cap() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("Profiles")
            .join("a-shared-family-profile-with-a-name-long-enough-for-windows-paths");
        let id = "0123456789abcdef0123456789abcdef";
        let session = profile.join("subagents").join(id);
        std::fs::create_dir_all(&session).unwrap();
        let text = prose("windows", 20_000);
        let mut bound = payload(vec![row(0, "completed", &text)]);
        let batch = Batch::new(&settings(512), Some(4_000));
        assert_eq!(batch.allowance, Some(512));
        fit(&mut bound, &[session.clone()], &batch);
        let out = encoded(&bound);
        assert!(out.len() <= 512, "{} bytes exceeds the caller's 512-byte tool limit", out.len());
        let fitted = summary(&bound, 0);
        assert!(fitted.contains(&format!("subagents/{id}/summary.md (under the profile directory)")),
            "a long path is named compactly: {fitted}");
        assert!(fitted.len() <= 512);
        assert_eq!(referenced(&profile, fitted), session.join(SUMMARY_FILE),
            "the compact reference still resolves to the child's file");
        assert_eq!(std::fs::read_to_string(session.join(SUMMARY_FILE)).unwrap(), text);
        assert_eq!(settings(512).bound_tool_result(out.clone()), out,
            "the caller's outer tool limit leaves the rows and the reference alone");
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["results"][0]["id"], "delegation-0");
        assert_eq!(parsed["results"][0]["status"], "completed");
        assert_eq!(parsed["results"][0]["goal"], "A goal");
    }

    #[test]
    fn a_small_tool_limit_is_split_between_the_children_without_dropping_one() {
        let texts = [prose("first", 3_000), prose("second", 3_000), prose("third", 3_000)];
        let (root, paths) = sessions(3);
        let mut bound = payload(texts.iter().enumerate().map(|(index, text)| {
            row(index, "completed", text)
        }).collect());
        fit(&mut bound, &paths, &Batch::new(&settings(1_024), Some(0)));
        let out = encoded(&bound);
        assert!(out.len() <= 1_024, "{} bytes exceeds the tool limit", out.len());
        assert!(out.len() > 960, "the room the limit leaves is used: {}", out.len());
        for (index, text) in texts.iter().enumerate() {
            let fitted = summary(&bound, index);
            assert!(fitted.contains("Summary truncated — full text: "),
                "child {index} keeps its reference: {fitted:.80}");
            assert_eq!(referenced(root.path(), fitted), paths[index].join(SUMMARY_FILE));
            assert_eq!(std::fs::read_to_string(&paths[index].join(SUMMARY_FILE)).unwrap(), *text);
        }
    }

    #[test]
    fn cap_for_never_passes_its_share_or_stops_before_it() {
        let text = prose("cap", 4_000);
        let spill = Path::new("profile/subagents/child-0/summary.md");
        for share in (1..=1_500).step_by(7) {
            let found = cap_for(&text, share, 50_000, Some(spill));
            assert!(escaped(&clipped(&text, found, Some(spill))) <= share,
                "share {share} overshot at {found}");
            if found < text.len() {
                assert!(escaped(&clipped(&text, found + 1, Some(spill))) > share,
                    "share {share} stopped early at {found}");
            }
        }
        // Text that escapes steeply can drop under the footer's own cost; whatever cap comes
        // back still fits the share.
        for text in ["\n".repeat(400), "a\n".repeat(400), "\"".repeat(400),
                     "見出し: 結果\n".repeat(80)] {
            for share in (1..=800).step_by(3) {
                let found = cap_for(&text, share, 50_000, None);
                assert!(escaped(&clipped(&text, found, None)) <= share,
                    "share {share} overshot at {found}");
            }
        }
    }

    #[test]
    fn a_trim_keeps_its_footer_and_never_exceeds_its_cap() {
        let text = prose("sweep", 6_000);
        let spill = Path::new("profile/subagents/child-0/summary.md");
        for spill in [Some(spill), None] {
            let footer = footer(spill);
            for cap in 0..=600 {
                let trimmed = trim(&text, cap, spill);
                assert!(trimmed.len() <= cap, "cap {cap} returned {} bytes", trimmed.len());
                if cap < footer.len() {
                    assert_eq!(trimmed, start(&text, cap), "cap {cap} keeps the head only");
                    continue;
                }
                // 43 bytes of marker, 7 for the short one, 32 of text before a marker is
                // worth placing, and a tail only once 64 bytes are left to split.
                let rest = cap - footer.len();
                let (marker, body) = if rest >= 43 + 32 {
                    (MARKER, rest - 43)
                } else if rest >= 7 + 32 {
                    (SHORT_MARKER, rest - 7)
                } else {
                    ("", rest)
                };
                let tail = if body >= 64 { body / 4 } else { 0 };
                assert_eq!(trimmed,
                    format!("{}{}{}{}", start(&text, body - tail), marker, end(&text, tail), footer),
                    "cap {cap} composes head, marker, tail and footer");
            }
        }
    }

    #[test]
    fn a_summary_whose_session_cannot_hold_it_says_so_instead_of_pointing_nowhere() {
        let long = prose("homeless", 20_000);
        let mut bound = payload(vec![row(0, "completed", &long)]);
        fit(&mut bound, &[], &Batch::new(&settings(50_000), Some(3_000)));
        let fitted = summary(&bound, 0);
        assert!(fitted.contains("could not be saved"));
        assert!(!fitted.contains(SUMMARY_FILE));
        assert!(fitted.len() >= MIN_SUMMARY_BYTES);
        assert!(encoded(&bound).len() <= 3_000);
    }
}
