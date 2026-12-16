use super::*;
use serde_json::json;
use std::{fs, io::Write};

fn record(turn: usize, input: u64, cache_read: u64) -> Record {
    Record {
        at_ms: 1_000 + turn as i64,
        turn,
        model: "fixture-model".into(),
        route: "fixture".into(),
        cache_ttl: None,
        keep_alive: false,
        prepared_summary_micros: None,
        usage: Usage {
            input,
            output: 5,
            cache_read,
            cache_write: 0,
        },
    }
}

#[test]
fn each_wire_reports_uncached_cached_and_written_prompt_tokens_apart() {
    let chat = json!({"prompt_tokens":100,"completion_tokens":7,
        "prompt_tokens_details":{"cached_tokens":60,"cache_write_tokens":10}});
    assert_eq!(
        Usage::chat(&chat),
        Some(Usage {
            input: 30,
            output: 7,
            cache_read: 60,
            cache_write: 10
        })
    );
    assert_eq!(
        Usage::chat(&json!({"completion_tokens":7})),
        None,
        "no prompt count is no usage"
    );

    let responses =
        json!({"input_tokens":80,"output_tokens":9,"input_tokens_details":{"cached_tokens":50}});
    assert_eq!(
        Usage::responses(&responses),
        Some(Usage {
            input: 30,
            output: 9,
            cache_read: 50,
            cache_write: 0
        })
    );
    assert_eq!(Usage::responses(&json!({"output_tokens":9})), None);

    let mut anthropic = Usage::default();
    anthropic.update_anthropic(&json!({"input_tokens":4,"output_tokens":1,
        "cache_read_input_tokens":900,"cache_creation_input_tokens":96}));
    anthropic.update_anthropic(&json!({"output_tokens":42}));
    assert_eq!(
        anthropic,
        Usage {
            input: 4,
            output: 42,
            cache_read: 900,
            cache_write: 96
        }
    );
    assert_eq!(anthropic.prompt(), 1_000);
    assert_eq!(anthropic.cache_hit_percent(), Some(90));
    assert_eq!(
        Usage {
            input: 10,
            ..Usage::default()
        }
        .cache_hit_percent(),
        None,
        "no reads, no figure"
    );
}

#[test]
fn the_ledger_keeps_each_request_and_drops_only_a_line_cut_off_mid_write() {
    let directory = tempfile::tempdir().unwrap();
    assert!(read(directory.path()).unwrap().is_empty());
    let (first, mut second) = (record(0, 100, 0), record(1, 10, 90));
    second.usage.cache_write = 7;
    append(directory.path(), &first).unwrap();
    append(directory.path(), &second).unwrap();
    assert_eq!(
        read(directory.path()).unwrap(),
        [first.clone(), second.clone()]
    );
    assert_eq!(
        total(&[first.clone(), second.clone()]),
        Usage {
            input: 110,
            output: 10,
            cache_read: 90,
            cache_write: 7
        }
    );

    let ledger = directory.path().join(LEDGER);
    let mut file = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
    file.write_all(br#"{"at_ms":3,"turn":2,"mod"#).unwrap();
    assert_eq!(read(directory.path()).unwrap(), [first.clone(), second]);

    fs::write(
        &ledger,
        format!("{}\nnot a record\n", serde_json::to_string(&first).unwrap()),
    )
    .unwrap();
    assert!(
        read(directory.path())
            .unwrap_err()
            .to_string()
            .contains("damaged")
    );
}

#[test]
fn a_new_request_replaces_only_the_incomplete_tail_even_inside_a_utf8_character() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join(LEDGER);
    let (first, next) = (record(0, 100, 0), record(1, 10, 90));
    fs::write(&ledger, b"{\"model\":\"\xc3").unwrap();
    assert!(read(dir.path()).unwrap().is_empty());
    append(dir.path(), &first).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&ledger)
        .unwrap()
        .write_all(&[0xc3; 20_000])
        .unwrap();
    append(dir.path(), &next).unwrap();
    // A reader ignores partial records. Inspect the bytes as well so a
    // shorter replacement cannot leave a hidden tail on disk.
    let expected = format!(
        "{}\n{}\n",
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&next).unwrap()
    );
    assert_eq!(fs::read(&ledger).unwrap(), expected.as_bytes());
    assert_eq!(read(dir.path()).unwrap(), [first, next]);
}

#[test]
fn large_counts_do_not_overflow_usage_totals_or_hit_rates() {
    let mut usage = Usage::chat(
        &json!({"prompt_tokens":u64::MAX, "completion_tokens":u64::MAX,
        "prompt_tokens_details":{"cached_tokens":u64::MAX, "cache_write_tokens":u64::MAX}}),
    )
    .unwrap();
    assert_eq!(usage.input, 0);
    assert_eq!(usage.prompt(), u64::MAX);
    assert_eq!(usage.cache_hit_percent(), Some(50));
    usage.add(&Usage {
        input: u64::MAX,
        output: 1,
        cache_read: 1,
        cache_write: 1,
    });
    usage.add(&Usage {
        input: 1,
        ..Default::default()
    });
    assert_eq!(
        usage,
        Usage {
            input: u64::MAX,
            output: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX
        }
    );
    assert_eq!(usage.cache_hit_percent(), Some(33));
}

#[test]
fn a_ledger_that_cannot_be_read_is_an_error_not_an_empty_history() {
    let directory = tempfile::tempdir().unwrap();
    // On Unix opening a directory succeeds. Exercise a failure at open on every platform.
    let invalid = directory.path().join("invalid\0path");
    let error = read(&invalid).unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    fs::create_dir(directory.path().join(LEDGER)).unwrap();
    assert!(
        read(directory.path())
            .unwrap_err()
            .to_string()
            .contains("Could not read token usage")
    );
}

#[test]
fn summaries_stream_once_and_apply_local_appends_without_redecoding_the_ledger() {
    use crate::prompt_cache::Tier;
    let dir = tempfile::tempdir().unwrap();
    let mut history = Vec::new();
    let path = dir.path().join(LEDGER);
    let mut file = fs::File::create(&path).unwrap();
    for i in 0..4000 {
        let mut row = record(i, 300, 70);
        if i == 100 {
            row.cache_ttl = Some(Tier::OneHour);
        }
        serde_json::to_writer(&mut file, &row).unwrap();
        file.write_all(b"\n").unwrap();
        history.push(row);
    }
    drop(file);
    let decoded = || ledger::DECODED.with(|c| c.get());
    let start = decoded();
    let first = summary(dir.path()).unwrap();
    assert_eq!(first.total, total(&history));
    assert_eq!(decoded() - start, history.len());
    assert_eq!(first.latest_mark, Some(Tier::OneHour));
    assert!(first.used_hour);
    let mut next = record(4000, 40, 60);
    next.cache_ttl = Some(Tier::FiveMinutes);
    append(dir.path(), &next).unwrap();
    history.push(next);
    append(dir.path(), &record(4001, 30, 70)).unwrap();
    history.push(record(4001, 30, 70));
    let now = summary(dir.path()).unwrap();
    assert_eq!(now.total, total(&history));
    assert_eq!(now.last_at_ms, Some(5001));
    assert_eq!(now.latest_mark, Some(Tier::FiveMinutes));
    assert_eq!(Tier::from_summary("auto", false, &now, 5100), Tier::OneHour);
    assert_eq!(summary(dir.path()).unwrap(), now);
    // A platform without stable file stamps can always use the streaming fallback.
    #[cfg(unix)]
    assert_eq!(decoded() - start, 4000);
    assert_eq!(read(dir.path()).unwrap(), history);
}

#[test]
fn a_second_writer_replacement_torn_tail_and_corruption_never_reuse_stale_totals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER);
    let first = record(0, 12, 4);
    append(dir.path(), &first).unwrap();
    assert_eq!(summary(dir.path()).unwrap().total.input, 12);
    let second = record(1, 15, 9);
    let mut other = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(other, "{}", serde_json::to_string(&second).unwrap()).unwrap();
    other.write_all(&vec![0xC3; 20000]).unwrap();
    drop(other);
    assert_eq!(summary(dir.path()).unwrap().total.input, 27);
    append(dir.path(), &record(2, 2, 3)).unwrap();
    assert_eq!(summary(dir.path()).unwrap().total.input, 29);
    assert_eq!(read(dir.path()).unwrap().len(), 3);
    fs::write(&path, b"bad row\n").unwrap();
    assert!(summary(dir.path()).is_err());
    fs::write(&path, b"").unwrap();
    assert_eq!(summary(dir.path()).unwrap(), Summary::default());
    append(dir.path(), &first).unwrap();
    let replacement = dir.path().join("replacement");
    fs::write(
        &replacement,
        format!("{}\n", serde_json::to_string(&second).unwrap()),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&replacement).unwrap().len(),
        fs::metadata(&path).unwrap().len()
    );
    // Reproduce filesystems where a fast replacement has identical timestamps.
    let original = fs::metadata(&path).unwrap();
    let times = fs::FileTimes::new().set_modified(original.modified().unwrap());
    #[cfg(windows)]
    let times = {
        use std::os::windows::fs::FileTimesExt;
        times.set_created(original.created().unwrap())
    };
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(times)
        .unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(summary(dir.path()).unwrap().total, second.usage);
    fs::remove_file(&path).unwrap();
    assert_eq!(summary(dir.path()).unwrap(), Summary::default());
}

#[test]
fn concurrent_profiles_keep_independent_usage_without_lost_appends() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    std::thread::scope(|scope| {
        for (dir, tokens) in [(a.path(), 2), (b.path(), 9), (a.path(), 3)] {
            scope.spawn(move || {
                for i in 0..36 {
                    append(dir, &record(i, tokens, i as u64)).unwrap();
                    assert!(summary(dir).unwrap().total.input >= tokens);
                }
            });
        }
    });
    assert_eq!(summary(a.path()).unwrap().total.input, 180);
    assert_eq!(summary(b.path()).unwrap().total.input, 324);
    assert_eq!(
        summary(a.path()).unwrap().total,
        total(&read(a.path()).unwrap())
    );
}

#[test]
fn rewriting_the_last_timestamp_in_place_invalidates_idle_time_at_the_same_file_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut row = record(1, 73, 0);
    row.at_ms = 1_777_777_777_777;
    append(dir.path(), &row).unwrap();
    assert_eq!(summary(dir.path()).unwrap().last_at_ms, Some(row.at_ms));
    let path = dir.path().join(LEDGER);
    let previous = fs::metadata(&path).unwrap();
    row.at_ms -= 600_000;
    let mut file = fs::File::create(&path).unwrap();
    writeln!(&mut file, "{}", serde_json::to_string(&row).unwrap()).unwrap();
    assert_eq!(file.metadata().unwrap().len(), previous.len());
    file.set_modified(previous.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(summary(dir.path()).unwrap().last_at_ms, Some(row.at_ms));
}

#[test]
fn editing_the_prefix_with_the_original_timestamp_invalidates_totals_before_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(LEDGER);
    for turn in 0..80 {
        append(dir.path(), &record(turn, 1, 0)).unwrap();
    }
    assert_eq!(summary(dir.path()).unwrap().total.input, 80);
    let original = fs::metadata(&path).unwrap();
    let first = serde_json::to_string(&record(0, 7, 0)).unwrap();
    assert!(original.len() > first.len() as u64 + 4096);
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    writeln!(file, "{first}").unwrap();
    file.set_modified(original.modified().unwrap()).unwrap();
    drop(file);
    assert_eq!(summary(dir.path()).unwrap().total.input, 86);
    append(dir.path(), &record(80, 3, 0)).unwrap();
    assert_eq!(summary(dir.path()).unwrap().total.input, 89);
    assert_eq!(read(dir.path()).unwrap()[0].usage.input, 7);
}
