use super::*;

fn attempt(profile: &str, generation: u64) -> Attempt {
    let (codes, _codes_in) = async_channel::bounded(1);
    Attempt {
        profile: PathBuf::from(profile), provider: "claude-code", generation, phase: Phase::Running,
        url: None, lines: Vec::new(), error: None, notice: None, cancel: CancellationToken::new(), codes,
    }
}

#[test]
fn an_attempt_answers_only_for_its_own_profile_and_generation() {
    let attempt = attempt("/srv/one", 7);
    assert!(attempt.owns(Path::new("/srv/one"), 7));
    assert!(!attempt.owns(Path::new("/srv/two"), 7), "another profile never inherits an attempt");
    assert!(!attempt.owns(Path::new("/srv/one"), 8), "a late reply from an older attempt is dropped");
    assert!(!attempt.owns(Path::new("/srv/one"), 0));
}

#[test]
fn a_new_attempt_stops_the_one_it_replaces() {
    let mut state = State::default();
    let (first, cancel, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    assert!(!cancel.is_cancelled());
    let (second, _, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    assert!(cancel.is_cancelled(), "the CLI of the replaced attempt is stopped");
    assert!(second > first, "each attempt takes a new owner token");
    assert_eq!(state.attempt.as_ref().unwrap().generation, second);
}

#[test]
fn ending_an_attempt_stops_its_cli_and_clears_it() {
    let mut state = State::default();
    let (_, cancel, _) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    stop(&mut state.attempt);
    assert!(cancel.is_cancelled());
    assert!(state.attempt.is_none());
    stop(&mut state.attempt);
    assert!(cancel.is_cancelled());
}

#[test]
fn a_replaced_attempt_gets_no_more_codes() {
    let mut state = State::default();
    let (_, _, old_codes) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    let (_, _, new_codes) = replace(&mut state, PathBuf::from("/srv/one"), "claude-code");
    state.attempt.as_mut().unwrap().codes.try_send("ABCD".into()).unwrap();
    assert!(old_codes.try_recv().is_err(), "the replaced attempt's channel is closed");
    assert_eq!(new_codes.try_recv().unwrap(), "ABCD");
}

#[test]
fn the_card_keeps_only_the_last_few_lines() {
    let mut lines = Vec::new();
    for n in 0..(LINES + 3) { keep_line(&mut lines, format!("line {n}")); }
    assert_eq!(lines.len(), LINES);
    assert_eq!(lines.first().unwrap(), "line 3");
    assert_eq!(lines.last().unwrap(), &format!("line {}", LINES + 2));
}
