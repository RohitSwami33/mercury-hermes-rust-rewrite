//! Typed native command definitions and shared parsing.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Help,
    New,
    Version,
    Status,
    Usage,
    Context,
    Title,
    Model,
    Archive,
    Compress,
    Learn,
    Refine,
    Queue,
    Steer,
    Stop,
    Approve,
    Deny,
    ApprovalMode,
    ApprovalManual,
    ApprovalSmart,
    ApprovalOff,
    Config,
    Tools,
    Toolsets,
    CronList,
    CronAdd,
    CronRun,
    CronPause,
    CronResume,
    CronRemove,
    Loop,
    Goal,
    Subgoal,
    RollbackList,
    RollbackDiff,
    RollbackRestore,
    Cpa,
    CpaQuota,
    Identity,
    #[cfg(feature = "warlock")]
    Warlock,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Native,
    Private,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    Profile,
    Chat,
    LocalChat,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gate {
    Always,
    Cpa,
    Ego,
    Checkpoints,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Busy {
    Allow,
    Idle,
    Handler,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arguments {
    None,
    Optional,
    Required,
}

#[derive(Debug)]
pub(super) struct Definition {
    pub path: &'static str,
    pub aliases: &'static [&'static str],
    pub action: Action,
    pub access: Access,
    pub scope: Scope,
    pub gate: Gate,
    pub busy: Busy,
    pub arguments: Arguments,
    pub hint: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

macro_rules! def {
    ($path:literal, [$($alias:literal),*], $action:ident, $access:ident, $scope:ident, $gate:ident, $busy:ident, $args:ident, $hint:expr, $description:expr, $category:literal) => {
        Definition { path: $path, aliases: &[$($alias),*], action: Action::$action, access: Access::$access, scope: Scope::$scope, gate: Gate::$gate, busy: Busy::$busy, arguments: Arguments::$args, hint: $hint, description: $description, category: $category }
    };
}

pub(super) const DEFINITIONS: &[Definition] = &[
    #[cfg(feature = "warlock")]
    def!("warlock", [], Warlock, Native, Profile, Always, Allow, Optional,
        "[help [topic]]", "Read the Warlock manual or a tool reference", "Tools"),
    def!(
        "help",
        ["commands"],
        Help,
        Native,
        Profile,
        Always,
        Allow,
        Optional,
        "[command]",
        "Show available commands",
        "Info"
    ),
    def!(
        "new",
        ["reset"],
        New,
        Native,
        Profile,
        Always,
        Allow,
        Optional,
        "[name]",
        "Start a new conversation",
        "Session"
    ),
    def!(
        "version",
        ["v"],
        Version,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show the gateway version",
        "Info"
    ),
    def!(
        "status",
        [],
        Status,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation status",
        "Info"
    ),
    def!(
        "usage",
        [],
        Usage,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation usage",
        "Info"
    ),
    def!(
        "context",
        ["ctx"],
        Context,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation context",
        "Info"
    ),
    def!(
        "title",
        [],
        Title,
        Native,
        Chat,
        Always,
        Handler,
        Optional,
        "[title]",
        "Show or set the conversation title",
        "Session"
    ),
    def!(
        "model",
        [],
        Model,
        Native,
        Chat,
        Always,
        Handler,
        Optional,
        "[model] [--provider <provider>]",
        "Show or select the model",
        "Configuration"
    ),
    def!(
        "archive",
        [],
        Archive,
        Private,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Archive the conversation",
        "Session"
    ),
    def!(
        "compress",
        ["compact"],
        Compress,
        Native,
        Chat,
        Always,
        Idle,
        None,
        "",
        "Compress conversation history",
        "Context"
    ),
    def!(
        "learn",
        [],
        Learn,
        Private,
        LocalChat,
        Always,
        Handler,
        Required,
        "[--skill <name>] <material>",
        "Draft a managed skill from selected material",
        "Skills"
    ),
    def!(
        "refine",
        [],
        Refine,
        Private,
        LocalChat,
        Always,
        Handler,
        Optional,
        "[--skill <name>] [focus]",
        "Draft a skill lesson from completed work",
        "Skills"
    ),
    def!(
        "queue",
        ["q"],
        Queue,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[prompt]",
        "Inspect or queue a prompt",
        "Session"
    ),
    def!(
        "steer",
        ["s"],
        Steer,
        Native,
        Chat,
        Always,
        Allow,
        Required,
        "<prompt>",
        "Steer the active turn",
        "Session"
    ),
    def!(
        "stop",
        [],
        Stop,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Stop the active turn",
        "Session"
    ),
    def!(
        "approve",
        [],
        Approve,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[id]",
        "Approve the pending request",
        "Session"
    ),
    def!(
        "deny",
        [],
        Deny,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[id]",
        "Deny the pending request",
        "Session"
    ),
    def!(
        "approvals",
        ["approvals mode"],
        ApprovalMode,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show approval mode",
        "Configuration"
    ),
    def!(
        "approvals manual",
        [],
        ApprovalManual,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Set manual approvals",
        "Configuration"
    ),
    def!(
        "approvals smart",
        [],
        ApprovalSmart,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Set smart approvals",
        "Configuration"
    ),
    def!(
        "approvals off",
        [],
        ApprovalOff,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Disable approval prompts",
        "Configuration"
    ),
    def!(
        "config",
        ["config show"],
        Config,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show profile configuration",
        "Configuration"
    ),
    def!(
        "tools",
        [],
        Tools,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List tools",
        "Tools & Skills"
    ),
    def!(
        "toolsets",
        [],
        Toolsets,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List toolsets",
        "Tools & Skills"
    ),
    def!(
        "cron",
        ["cron list"],
        CronList,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List scheduled routines",
        "Background & Automation"
    ),
    def!(
        "loop",
        [],
        Loop,
        Private,
        Chat,
        Always,
        Allow,
        Optional,
        "[[every] <duration>] <prompt> | status | pause | resume | stop [--times <count> | --forever] [--until <condition>] [--later]",
        "Run a recurring prompt in this conversation",
        "Background & Automation"
    ),
    def!(
        "goal",
        [],
        Goal,
        Private,
        Chat,
        Always,
        Allow,
        Optional,
        "<objective> | -- <objective> | status | pause | resume | continue [N] | clear",
        "Keep working on a standing goal until every criterion has evidence",
        "Background & Automation"
    ),
    def!(
        "subgoal",
        [],
        Subgoal,
        Private,
        Chat,
        Always,
        Allow,
        Optional,
        "<criterion> | remove <number> | clear",
        "Add or remove acceptance criteria on the active goal",
        "Background & Automation"
    ),
    def!(
        "cron add",
        [],
        CronAdd,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<schedule> -- <prompt>",
        "Add a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron run",
        [],
        CronRun,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Run a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron pause",
        [],
        CronPause,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Pause a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron resume",
        [],
        CronResume,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Resume a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron remove",
        [],
        CronRemove,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Remove a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "rollback",
        ["rollback list"],
        RollbackList,
        Native,
        Chat,
        Checkpoints,
        Allow,
        None,
        "",
        "List conversation checkpoints",
        "Context"
    ),
    def!(
        "rollback diff",
        [],
        RollbackDiff,
        Private,
        Chat,
        Checkpoints,
        Allow,
        Required,
        "<checkpoint>",
        "Preview a checkpoint",
        "Context"
    ),
    def!(
        "rollback restore",
        [],
        RollbackRestore,
        Private,
        Chat,
        Checkpoints,
        Idle,
        Required,
        "<checkpoint>",
        "Restore a checkpoint",
        "Context"
    ),
    def!(
        "cpa",
        [],
        Cpa,
        Private,
        LocalChat,
        Cpa,
        Idle,
        Optional,
        super::cpa_status::USAGE,
        super::cpa_status::DESCRIPTION,
        "Plugin commands"
    ),
    def!(
        "cpa quota",
        [],
        CpaQuota,
        Private,
        LocalChat,
        Cpa,
        Idle,
        Optional,
        "[endpoint] [provider]",
        "Show CLIProxyAPI live quota",
        "Plugin commands"
    ),
    def!(
        "identity",
        [],
        Identity,
        Private,
        LocalChat,
        Ego,
        Handler,
        Optional,
        "[exact text]",
        "Review and approve the active Reliquary Ego Identity",
        "Plugin commands"
    ),
];

// Historical stock names remain protected even if no native implementation is active.
const RESERVED: &[&str] = &[
    "agents",
    "tasks",
    "approvals",
    "archive",
    "archive-tree",
    "battery",
    "bg",
    "background",
    "blueprint",
    "bp",
    "branch",
    "fork",
    "browser",
    "btw",
    "bundles",
    "codex-runtime",
    "compress",
    "compact",
    "config",
    "context",
    "ctx",
    "cpa",
    "debug",
    "diff",
    "egress",
    "export",
    "focus",
    "handoff",
    "hatch",
    "generate-pet",
    "heartbeat",
    "hb",
    "help",
    "commands",
    "import",
    "init",
    "journey",
    "learning",
    "memory-graph",
    "learn",
    "loop",
    "memory",
    "moa",
    "new",
    "reset",
    "palette",
    "pause",
    "personality",
    "pet",
    "plan",
    "platform",
    "profile",
    "prompt",
    "queue",
    "q",
    "reasoning",
    "refine",
    "resume",
    "sessions",
    "switch",
    "retry",
    "review",
    "rollback",
    "save",
    "skills",
    "skin",
    "start",
    "status",
    "steer",
    "s",
    "stop",
    "subscription",
    "suggestions",
    "timestamps",
    "ts",
    "title",
    "tools",
    "topic",
    "topup",
    "undo",
    "usage",
    "version",
    "v",
    "wake",
    "whoami",
    "model",
    "busy",
    "copy",
    "cron",
    "footer",
    "gateway",
    "image",
    "identity",
    "indicator",
    "paste",
    "platforms",
    "plugins",
    "redraw",
    "reload",
    "restart",
    "rewind",
    "sb",
    "set-home",
    "sethome",
    "snap",
    "snapshot",
    "statusbar",
    "toolsets",
    "verbose",
    "worktree",
    "yolo",
    "quit",
    "exit",
    "clear",
    "theme",
    "doctor",
    "update",
];

pub(super) const RETIRED_HINT: &str = "Use /loop … --later --forever.";

const LOOP_DEFAULT_LIMIT: u64 = 100;
const LOOP_MAX_PROMPT_BYTES: usize = 16 * 1024;
const LOOP_MAX_UNTIL_BYTES: usize = 512;

#[derive(Clone, Copy)]
struct LoopToken<'a> {
    value: &'a str,
    start: usize,
    end: usize,
}

fn loop_tokens(input: &str) -> Vec<LoopToken<'_>> {
    let mut cursor = 0;
    input
        .split_whitespace()
        .map(|value| {
            let start = cursor
                + input[cursor..]
                    .find(value)
                    .expect("split token is in input");
            let end = start + value.len();
            cursor = end;
            LoopToken { value, start, end }
        })
        .collect()
}

const GOAL_MAX_OBJECTIVE_BYTES: usize = 16 * 1024;
const GOAL_MAX_CRITERION_BYTES: usize = 2048;
/// Most turns one `/goal continue <N>` round may grant.
const GOAL_MAX_CONTINUE_TURNS: u64 = 1000;

/// One parsed `/goal` line: the command plus the note a control verb owes the
/// operator when it ignored trailing words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GoalInvocation {
    pub command: super::session_loop::LoopCommand,
    pub note: Option<String>,
}

impl GoalInvocation {
    fn command(command: super::session_loop::LoopCommand) -> Self {
        Self {
            command,
            note: None,
        }
    }
}

/// `[+-]?digits` is a turn count, signed or not: `continue -1` is refused,
/// never read as a bare resume.
fn turn_count(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn ignored_note(rest: &str) -> String {
    format!(
        "(ignored '{rest}': a control command never sets goal text - use /goal -- <text> when the goal really starts with a control word.)"
    )
}

/// `/goal`. Control words run only when they are the whole argument; `--`
/// sets an objective that starts with one. A non-destructive control verb
/// with trailing words still wins (so `status please` reports status), but
/// `continue` and `resume` accept only an optional signed-integer turn count;
/// any other trailing text is rejected. `continue 5` grants five more turns.
pub(super) fn parse_goal_command(args: &str) -> Result<GoalInvocation, String> {
    use super::session_loop::{LoopCommand, LoopSpec};

    let args = args.trim();
    let control = [
        ("", LoopCommand::Status),
        ("status", LoopCommand::Status),
        ("show", LoopCommand::Status),
        ("pause", LoopCommand::Pause),
        ("resume", LoopCommand::Continue(None)),
        ("continue", LoopCommand::Continue(None)),
        ("clear", LoopCommand::Stop),
        ("stop", LoopCommand::Stop),
        ("done", LoopCommand::Stop),
    ];
    if let Some((_, command)) = control
        .iter()
        .find(|(word, _)| args.eq_ignore_ascii_case(word))
    {
        return Ok(GoalInvocation::command(command.clone()));
    }
    let (verb, rest) = args
        .split_once(char::is_whitespace)
        .map_or((args, ""), |(verb, rest)| (verb, rest.trim()));
    let resume = verb.eq_ignore_ascii_case("resume") || verb.eq_ignore_ascii_case("continue");
    if resume {
        if rest.is_empty() {
            return Ok(GoalInvocation::command(LoopCommand::Continue(None)));
        }
        if turn_count(rest) {
            let turns = rest.parse::<i64>().unwrap_or(i64::MAX);
            let max = i64::try_from(GOAL_MAX_CONTINUE_TURNS).unwrap_or(i64::MAX);
            if !(1..=max).contains(&turns) {
                return Err(format!(
                    "/goal continue: N must be 1-{GOAL_MAX_CONTINUE_TURNS} turns"
                ));
            }
            return Ok(GoalInvocation::command(LoopCommand::Continue(Some(
                turns as u64,
            ))));
        }
        return Err(format!(
            "/goal continue: '{rest}' is not a valid turn count - use a number 1-{GOAL_MAX_CONTINUE_TURNS}"
        ));
    }
    // Exact control words already returned, so a verb reaching here has
    // trailing words. Destructive verbs stay out: guessing wrong would end a
    // goal the operator meant to keep, so `clear everything` sets an objective.
    if let Some((_, command)) = control
        .iter()
        .find(|(word, _)| !word.is_empty() && verb.eq_ignore_ascii_case(word))
        && !matches!(command, LoopCommand::Stop)
    {
        return Ok(GoalInvocation {
            command: command.clone(),
            note: Some(ignored_note(rest)),
        });
    }
    let objective = args.strip_prefix("--").map_or(args, str::trim);
    if objective.is_empty() || objective.len() > GOAL_MAX_OBJECTIVE_BYTES {
        return Err(format!(
            "/goal needs an objective of 1-{GOAL_MAX_OBJECTIVE_BYTES} bytes"
        ));
    }
    Ok(GoalInvocation::command(LoopCommand::Start(LoopSpec::goal(
        objective.to_owned(),
    ))))
}

/// `/subgoal`.
pub(super) fn parse_subgoal_command(
    args: &str,
) -> Result<super::session_loop::LoopCommand, String> {
    use super::session_loop::LoopCommand;

    let args = args.trim();
    if args.is_empty() {
        return Ok(LoopCommand::Status);
    }
    if args.eq_ignore_ascii_case("clear") {
        return Ok(LoopCommand::ClearCriteria);
    }
    if let Some((word, number)) = args.split_once(char::is_whitespace)
        && word.eq_ignore_ascii_case("remove")
    {
        let number = number
            .trim()
            .parse::<usize>()
            .map_err(|_| "Use /subgoal remove <number>")?;
        return Ok(LoopCommand::RemoveCriterion(number));
    }
    if args.len() > GOAL_MAX_CRITERION_BYTES {
        return Err(format!(
            "A criterion is limited to {GOAL_MAX_CRITERION_BYTES} bytes"
        ));
    }
    Ok(LoopCommand::AddCriterion(args.to_owned()))
}

pub(super) fn parse_loop_command(args: &str) -> Result<super::session_loop::LoopCommand, String> {
    use super::session_loop::{LoopCommand, LoopSpec};

    let args = args.trim();
    if args.is_empty() || args.eq_ignore_ascii_case("status") {
        return Ok(LoopCommand::Status);
    }
    for (word, command) in [
        ("pause", LoopCommand::Pause),
        ("resume", LoopCommand::Resume),
        ("stop", LoopCommand::Stop),
        ("off", LoopCommand::Stop),
    ] {
        if args.eq_ignore_ascii_case(word) {
            return Ok(command);
        }
    }

    let tokens = loop_tokens(args);
    let mut prompt_tokens = Vec::new();
    let mut interval_ms = None;
    let mut run_limit = None;
    let mut pause_at_limit = true;
    let mut until = None;
    let mut later = false;
    let mut forever = false;
    let mut explicit_limit = false;
    let mut i = 0;
    if tokens
        .first()
        .is_some_and(|token| token.value.eq_ignore_ascii_case("every"))
    {
        i = 1;
        interval_ms = Some(parse_loop_duration(&consume_loop_duration(
            &tokens, &mut i,
        )?)?);
    } else if !tokens.is_empty() {
        let mut duration_end = 0;
        if let Ok(duration) = consume_loop_duration(&tokens, &mut duration_end)
            && let Ok(parsed) = parse_loop_duration(&duration)
        {
            interval_ms = Some(parsed);
            i = duration_end;
        }
    }
    while i < tokens.len() {
        match tokens[i].value {
            "--later" => later = true,
            "--forever" => forever = true,
            "--every" => {
                if interval_ms.is_some() {
                    return Err("Set the loop cadence only once".into());
                }
                i += 1;
                let duration = consume_loop_duration(&tokens, &mut i)?;
                interval_ms = Some(parse_loop_duration(&duration)?);
                continue;
            }
            "--times" => {
                if explicit_limit {
                    return Err("Set the run limit only once".into());
                }
                i += 1;
                let value = tokens.get(i).ok_or("Use --times <positive count>")?.value;
                let count = value
                    .parse::<u64>()
                    .map_err(|_| "--times must be a positive whole number")?;
                if count == 0 {
                    return Err("--times must be a positive whole number".into());
                }
                run_limit = Some(count);
                explicit_limit = true;
            }
            "--until" => {
                if until.is_some() {
                    return Err("Set the stop condition only once".into());
                }
                i += 1;
                let start = i;
                while i < tokens.len() && !tokens[i].value.starts_with("--") {
                    i += 1;
                }
                if start == i {
                    return Err("Use --until <condition>".into());
                }
                let condition = args[tokens[start].start..tokens[i - 1].end].trim();
                if condition.len() > LOOP_MAX_UNTIL_BYTES {
                    return Err("--until is limited to 512 bytes".into());
                }
                until = Some(condition.to_owned());
                i -= 1;
            }
            token if token.starts_with("--") => {
                return Err(format!("Unknown /loop option {token}"));
            }
            _ => prompt_tokens.push((tokens[i].start, tokens[i].end)),
        }
        i += 1;
    }
    let mut prompt = String::new();
    let mut previous_end = None;
    for (start, end) in prompt_tokens {
        if let Some(previous_end) = previous_end {
            let gap = &args[previous_end..start];
            if gap.chars().all(char::is_whitespace) {
                prompt.push_str(gap);
            } else {
                prompt.push(if gap.contains('\n') { '\n' } else { ' ' });
            }
        }
        prompt.push_str(&args[start..end]);
        previous_end = Some(end);
    }
    if prompt.is_empty() || prompt.len() > LOOP_MAX_PROMPT_BYTES {
        return Err(format!(
            "/loop needs a prompt of 1-{LOOP_MAX_PROMPT_BYTES} bytes"
        ));
    }
    if explicit_limit {
        pause_at_limit = false;
    } else if forever {
        run_limit = None;
        pause_at_limit = false;
    } else {
        run_limit = Some(LOOP_DEFAULT_LIMIT);
    }
    Ok(LoopCommand::Start(LoopSpec {
        prompt,
        interval_ms,
        run_limit,
        pause_at_limit,
        until,
        later,
        goal: false,
    }))
}

fn consume_loop_duration(tokens: &[LoopToken<'_>], index: &mut usize) -> Result<String, String> {
    if tokens
        .get(*index)
        .is_some_and(|value| value.value.eq_ignore_ascii_case("every"))
    {
        *index += 1;
    }
    let first = tokens
        .get(*index)
        .ok_or("Use a duration such as 30s, 2m, 1.5h, or 1h30m")?
        .value;
    if first.starts_with("--") {
        return Err("Use a duration such as 30s, 2m, 1.5h, or 1h30m".into());
    }
    let mut duration = first.to_owned();
    *index += 1;
    if tokens
        .get(*index)
        .is_some_and(|unit| is_loop_duration_unit(unit.value))
    {
        duration.push(' ');
        duration.push_str(tokens[*index].value);
        *index += 1;
    }
    while *index < tokens.len() && !tokens[*index].value.starts_with("--") {
        let next = tokens[*index].value;
        if parse_loop_duration(next).is_ok() {
            duration.push(' ');
            duration.push_str(next);
            *index += 1;
            continue;
        }
        if tokens
            .get(*index + 1)
            .is_some_and(|unit| is_loop_duration_unit(unit.value))
            && next.parse::<u64>().is_ok()
        {
            duration.push(' ');
            duration.push(' ');
            duration.push_str(next);
            duration.push(' ');
            duration.push_str(tokens[*index + 1].value);
            *index += 2;
        } else {
            break;
        }
    }
    Ok(duration)
}

fn is_loop_duration_unit(unit: &str) -> bool {
    matches!(
        unit.to_ascii_lowercase().as_str(),
        "s" | "sec"
            | "secs"
            | "second"
            | "seconds"
            | "m"
            | "min"
            | "mins"
            | "minute"
            | "minutes"
            | "h"
            | "hr"
            | "hrs"
            | "hour"
            | "hours"
            | "d"
            | "day"
            | "days"
    )
}

fn parse_loop_duration(input: &str) -> Result<u64, String> {
    let input = input.trim().strip_prefix("every ").unwrap_or(input.trim());
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut total_ms = 0.0_f64;
    let mut parts = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        let mut dot = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.' && !dot) {
            dot |= bytes[i] == b'.';
            i += 1;
        }
        if start == i {
            return Err("Use a duration with units, such as 30s, 2m, 1.5h, or 1h30m".into());
        }
        let amount = input[start..i]
            .parse::<f64>()
            .map_err(|_| "Invalid duration")?;
        if !amount.is_finite() || amount <= 0.0 {
            return Err("Duration must be positive and finite".into());
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = input[unit_start..i].to_ascii_lowercase();
        let multiplier = match unit.as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            _ => return Err("Duration units are seconds, minutes, hours, or days".into()),
        };
        total_ms += amount * multiplier;
        if !total_ms.is_finite() || total_ms > u64::MAX as f64 {
            return Err("Duration is too large".into());
        }
        parts += 1;
    }
    let rounded = total_ms.round();
    if parts == 0 || rounded < 1.0 || rounded > u64::MAX as f64 {
        return Err("Duration must be at least one millisecond".into());
    }
    Ok(rounded as u64)
}

pub(super) fn canonical_word(name: &str) -> String {
    name.trim()
        .trim_start_matches('/')
        .to_ascii_lowercase()
        .replace('_', "-")
}

pub(super) fn is_reserved(name: &str) -> bool {
    let name = canonical_word(name);
    RESERVED.contains(&name.as_str())
        || DEFINITIONS.iter().any(|d| {
            std::iter::once(d.path)
                .chain(d.aliases.iter().copied())
                .any(|path| path.split_whitespace().next() == Some(name.as_str()))
        })
}

#[derive(Debug)]
pub(super) enum Parsed<'a> {
    Builtin {
        definition: &'static Definition,
        args: &'a str,
    },
    Retired {
        name: String,
    },
    Reserved {
        name: String,
    },
    Plugin {
        name: String,
        args: &'a str,
    },
    Invalid,
}

/// Match complete words, favoring folded definitions over their parent command.
pub(super) fn parse(raw: &str) -> Parsed<'_> {
    let input = raw.trim_start().trim_start_matches('/').trim_start();
    let Some(first) = input.split_whitespace().next() else {
        return Parsed::Invalid;
    };
    let root = canonical_word(first);
    if root.is_empty() {
        return Parsed::Invalid;
    }
    if matches!(root.as_str(), "heartbeat" | "hb") {
        return Parsed::Retired { name: root };
    }
    let mut best: Option<(&Definition, usize, &str)> = None;
    for definition in DEFINITIONS {
        for path in std::iter::once(definition.path).chain(definition.aliases.iter().copied()) {
            let mut remaining = input;
            let mut matched = true;
            let mut count = 0;
            for expected in path.split_whitespace() {
                remaining = remaining.trim_start();
                let end = remaining
                    .find(char::is_whitespace)
                    .unwrap_or(remaining.len());
                if end == 0 || canonical_word(&remaining[..end]) != expected {
                    matched = false;
                    break;
                }
                remaining = &remaining[end..];
                count += 1;
            }
            if matched && best.as_ref().is_none_or(|(_, n, _)| count > *n) {
                best = Some((definition, count, remaining.trim_start()));
            }
        }
    }
    if let Some((definition, _, args)) = best {
        return Parsed::Builtin { definition, args };
    }
    if is_reserved(&root) {
        return Parsed::Reserved { name: root };
    }
    // Keep the plugin worker protocol's original single-delimiter split.
    let args = input
        .trim_end()
        .split_once(char::is_whitespace)
        .map_or("", |(_, args)| args);
    Parsed::Plugin { name: root, args }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_folded_paths_and_arguments() {
        match parse(" /CRON   PAUSE  task  one ") {
            Parsed::Builtin { definition, args } => {
                assert_eq!(definition.action, Action::CronPause);
                assert_eq!(args, "task  one ");
            }
            other => panic!("{other:?}"),
        }
        for (text, action) in [
            ("/CTX", Action::Context),
            ("/cron list", Action::CronList),
            ("/reset", Action::New),
            ("/approvals mode", Action::ApprovalMode),
        ] {
            assert!(
                matches!(parse(text), Parsed::Builtin { definition, .. } if definition.action == action)
            );
        }
        assert!(
            matches!(parse("/my_plugin  a  b "), Parsed::Plugin { name, args } if name == "my-plugin" && args == " a  b")
        );
    }
    #[test]
    fn reserved_and_retired_names_cannot_be_claimed() {
        for name in [
            "/HB",
            "heartbeat",
            "codex_runtime",
            "cron",
            "approvals",
            "approve",
            "identity",
        ] {
            assert!(is_reserved(name));
        }
        for name in ["/hb", "/heartbeat"] {
            assert!(matches!(parse(name), Parsed::Retired { .. }));
        }
        assert!(matches!(parse(" /  "), Parsed::Invalid));
    }
    #[test]
    fn normalized_paths_are_unique() {
        let mut names = std::collections::HashSet::new();
        for def in DEFINITIONS {
            for path in std::iter::once(def.path).chain(def.aliases.iter().copied()) {
                let normalized = path
                    .split_whitespace()
                    .map(canonical_word)
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    names.insert(normalized.clone()),
                    "duplicate path {normalized}"
                );
            }
        }
    }

    #[test]
    fn loop_is_a_private_attached_chat_command() {
        let definition = DEFINITIONS
            .iter()
            .find(|definition| definition.path == "loop")
            .unwrap();
        assert_eq!(definition.action, Action::Loop);
        assert_eq!(definition.access, Access::Private);
        assert_eq!(definition.scope, Scope::Chat);
        assert_eq!(definition.busy, Busy::Allow);
        assert_eq!(definition.arguments, Arguments::Optional);
        assert!(is_reserved("/loop"));
        assert!(
            matches!(parse("/loop"), Parsed::Builtin { definition: found, args: "" } if found.action == Action::Loop)
        );
    }

    #[test]
    fn loop_command_parses_controls_options_and_defaults() {
        use super::super::session_loop::{LoopCommand, LoopSpec};
        assert_eq!(parse_loop_command("").unwrap(), LoopCommand::Status);
        assert_eq!(parse_loop_command("pause").unwrap(), LoopCommand::Pause);
        assert_eq!(parse_loop_command("off").unwrap(), LoopCommand::Stop);
        assert_eq!(
            parse_loop_command(
                "Summarize changes --every 1h30m --times 4 --until 2030-01-01 --later"
            )
            .unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Summarize changes".into(),
                interval_ms: Some(5_400_000),
                run_limit: Some(4),
                pause_at_limit: false,
                until: Some("2030-01-01".into()),
                later: true,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("Check the build --forever").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check the build".into(),
                interval_ms: None,
                run_limit: None,
                pause_at_limit: false,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("every 5m Check the build").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check the build".into(),
                interval_ms: Some(300_000),
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("Check this --every 1 hour 30 minutes").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check this".into(),
                interval_ms: Some(5_400_000),
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("check --times 2 --forever").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "check".into(),
                interval_ms: None,
                run_limit: Some(2),
                pause_at_limit: false,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert!(parse_loop_command("check --every 10").is_err());
    }

    #[test]
    fn loop_duration_requires_explicit_units_and_is_positive_finite() {
        assert_eq!(parse_loop_duration("every 1.5 hours").unwrap(), 5_400_000);
        assert_eq!(parse_loop_duration("1h 30m").unwrap(), 5_400_000);
        assert_eq!(
            parse_loop_duration("250ms"),
            Err("Duration units are seconds, minutes, hours, or days".into())
        );
        assert!(parse_loop_duration("10").is_err());
        assert!(parse_loop_duration("0s").is_err());
        assert!(parse_loop_duration("NaN days").is_err());
    }

    #[test]
    fn loop_command_accepts_standard_leading_cadence_and_preserves_prompt() {
        use super::super::session_loop::{LoopCommand, LoopSpec};
        for input in ["1s Check status", "every 1 second Check status"] {
            assert_eq!(
                parse_loop_command(input).unwrap(),
                LoopCommand::Start(LoopSpec {
                    prompt: "Check status".into(),
                    interval_ms: Some(1_000),
                    run_limit: Some(LOOP_DEFAULT_LIMIT),
                    pause_at_limit: true,
                    until: None,
                    later: false,
                    goal: false,
                })
            );
        }
        assert_eq!(
            parse_loop_command("1.5h Check status now").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check status now".into(),
                interval_ms: Some(5_400_000),
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("1h 30m Check status").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check status".into(),
                interval_ms: Some(5_400_000),
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("3 things to check").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "3 things to check".into(),
                interval_ms: None,
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("1s 3things to check").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "3things to check".into(),
                interval_ms: Some(1_000),
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: false,
                goal: false,
            })
        );
        assert_eq!(
            parse_loop_command("Check status\nthen report --later").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check status\nthen report".into(),
                interval_ms: None,
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: None,
                later: true,
                goal: false,
            })
        );
    }

    #[test]
    fn loop_until_collects_a_phrase_without_making_it_part_of_the_prompt() {
        use super::super::session_loop::{LoopCommand, LoopSpec};
        assert_eq!(
            parse_loop_command("Check status --until all blockers are resolved --later").unwrap(),
            LoopCommand::Start(LoopSpec {
                prompt: "Check status".into(),
                interval_ms: None,
                run_limit: Some(LOOP_DEFAULT_LIMIT),
                pause_at_limit: true,
                until: Some("all blockers are resolved".into()),
                later: true,
                goal: false,
            })
        );
    }

    #[test]
    fn goal_commands_parse_controls_objectives_and_criteria() {
        use super::super::session_loop::{LoopCommand, LoopSpec};
        let goal = |command| GoalInvocation {
            command,
            note: None,
        };
        assert_eq!(parse_goal_command("").unwrap(), goal(LoopCommand::Status));
        assert_eq!(parse_goal_command("Show").unwrap(), goal(LoopCommand::Status));
        assert_eq!(parse_goal_command("pause").unwrap(), goal(LoopCommand::Pause));
        assert_eq!(
            parse_goal_command("resume").unwrap(),
            goal(LoopCommand::Continue(None))
        );
        assert_eq!(
            parse_goal_command("continue").unwrap(),
            goal(LoopCommand::Continue(None))
        );
        assert_eq!(parse_goal_command("clear").unwrap(), goal(LoopCommand::Stop));
        assert_eq!(parse_goal_command("done").unwrap(), goal(LoopCommand::Stop));
        assert_eq!(
            parse_goal_command("fix the parser").unwrap(),
            goal(LoopCommand::Start(LoopSpec::goal("fix the parser".into())))
        );
        assert_eq!(
            parse_goal_command("-- pause").unwrap(),
            goal(LoopCommand::Start(LoopSpec::goal("pause".into())))
        );
        // A control verb with trailing words wins; only -- sets goal text.
        let ignored = parse_goal_command("pause the nightly cron").unwrap();
        assert_eq!(ignored.command, LoopCommand::Pause);
        assert!(ignored.note.unwrap().contains("ignored 'the nightly cron'"));
        assert_eq!(
            parse_goal_command("-- pause the nightly cron").unwrap(),
            goal(LoopCommand::Start(LoopSpec::goal(
                "pause the nightly cron".into()
            )))
        );
        assert_eq!(
            parse_goal_command("clear everything").unwrap().command,
            LoopCommand::Start(LoopSpec::goal("clear everything".into())),
            "a destructive verb with words sets an objective"
        );
        // Continuation forms: continue|resume [N].
        assert_eq!(
            parse_goal_command("continue 5").unwrap(),
            goal(LoopCommand::Continue(Some(5)))
        );
        assert_eq!(
            parse_goal_command("resume 5").unwrap(),
            goal(LoopCommand::Continue(Some(5)))
        );
        for invalid in [
            "continue 0",
            "continue -1",
            "resume +5000",
            "continue 1001",
            "continue 1.5",
            "resume 5x",
            "resume 5 extra",
            "continue the work",
        ] {
            assert!(parse_goal_command(invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            parse_goal_command("status please").unwrap().command,
            LoopCommand::Status
        );
        assert!(parse_goal_command("--").is_err());
        assert!(parse_goal_command(&"x".repeat(GOAL_MAX_OBJECTIVE_BYTES + 1)).is_err());
        assert!(parse_goal_command(&"x".repeat(GOAL_MAX_OBJECTIVE_BYTES)).is_ok());

        assert_eq!(parse_subgoal_command(" ").unwrap(), LoopCommand::Status);
        assert_eq!(parse_subgoal_command("Clear").unwrap(), LoopCommand::ClearCriteria);
        assert_eq!(
            parse_subgoal_command("remove 2").unwrap(),
            LoopCommand::RemoveCriterion(2)
        );
        assert!(parse_subgoal_command("remove two").is_err());
        assert_eq!(
            parse_subgoal_command("removed docs pass").unwrap(),
            LoopCommand::AddCriterion("removed docs pass".into())
        );
        assert!(parse_subgoal_command(&"x".repeat(GOAL_MAX_CRITERION_BYTES + 1)).is_err());
        assert!(parse_subgoal_command(&"x".repeat(GOAL_MAX_CRITERION_BYTES)).is_ok());
    }

    #[test]
    fn a_signed_number_is_a_turn_count() {
        for text in ["5", "+5", "-5", "0"] {
            assert!(turn_count(text), "{text}");
        }
        for text in ["", "+", "-", "5x", "x5", "1 2"] {
            assert!(!turn_count(text), "{text}");
        }
    }
}
