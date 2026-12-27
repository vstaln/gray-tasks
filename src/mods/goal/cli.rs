//! The `/goal …` and `gray goal …` surface — one clap parser, one dispatch.
//! `run_at` returns a [`Reply`] so the wire can distinguish "say this" from
//! "run this prompt" (the `/goal <desc>` creation path feeds the session a
//! planning prompt — the checklist is drafted conversationally, not by us).

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use std::path::Path;

use anyhow::{Context, ensure};

use crate::goal::audit;
use crate::goal::{Audit, Status, Store};

#[derive(Args, Debug, Clone)]
pub struct GoalArgs {
    #[command(subcommand)]
    pub command: Option<GoalCommand>,
}

/// Words that start a real subcommand; anything else after `/goal` is the
/// objective shorthand (`/goal add CSV export` → `new "add CSV export"`).
pub const VERBS: &[&str] = &[
    "new",
    "list",
    "show",
    "done",
    "check",
    "drop",
    "pause",
    "resume",
    "wait",
    "audit",
    "audit-run",
    "help",
];

/// Route argv to a parse: bare → status; verb-first → clap; else the
/// creation shorthand. Shared by the wire (`command/run`) and the CLI.
pub fn args_for(argv: Vec<String>) -> Result<GoalArgs, clap::Error> {
    let verb = argv
        .first()
        .map(|a| a.starts_with('-') || VERBS.contains(&a.to_ascii_lowercase().as_str()))
        .unwrap_or(false);
    let flagged = argv.iter().any(|a| a.starts_with('-'));
    let prose = matches!(argv.first().map(String::as_str), Some("pause" | "resume"))
        && argv
            .get(1)
            .is_some_and(|a| !a.starts_with("g-") && !a.starts_with('-'));
    if !argv.is_empty() && (!verb || prose) {
        return Ok(GoalArgs {
            command: Some(GoalCommand::New { desc: argv }),
        });
    }
    #[derive(Parser)]
    struct Argv {
        #[command(flatten)]
        args: GoalArgs,
    }
    match Argv::try_parse_from(std::iter::once("goal".to_string()).chain(argv.iter().cloned())) {
        Ok(a) => Ok(a.args),
        Err(e)
            if !flagged
                && matches!(
                    e.kind(),
                    ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument
                ) =>
        {
            Ok(GoalArgs {
                command: Some(GoalCommand::New { desc: argv }),
            })
        }
        Err(e) => Err(e),
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum GoalCommand {
    /// Create a goal and hand the session a planning prompt
    New { desc: Vec<String> },
    /// List live goals; `list all` includes finished and dropped ones
    List { scope: Option<String> },
    /// Show one goal doc (default: the active goal)
    Show { id: Option<String> },
    /// Mark the goal done (`done <id>` for another goal)
    Done { arg: Option<String> },
    /// Check off item n
    Check { n: usize, id: Option<String> },
    /// Drop a goal (kept on disk, status=dropped)
    Drop { id: Option<String> },
    /// Stop auto-continuing the active goal
    Pause { id: Option<String> },
    /// Auto-continue the active goal in this session
    Resume { id: Option<String> },
    #[command(
        about = "Wait for something that will wake this session: no stall and no pause until the next input"
    )]
    Wait { reason: Vec<String> },
    /// Spawn the independent completion auditor
    Audit { id: Option<String> },
    /// `audit-run` — internal: the detached audit child
    #[command(hide = true)]
    AuditRun {
        id: String,
        #[arg(long)]
        cwd: Option<String>,
    },
}

/// What the wire returns: `text` renders inline; `prompt` becomes a session
/// prompt (creation path — the agent drafts the checklist via the tool).
pub struct Reply {
    pub text: String,
    pub prompt: Option<String>,
    pub card: Option<serde_json::Value>,
}

impl Reply {
    fn text(s: impl Into<String>) -> Reply {
        Reply {
            text: s.into(),
            prompt: None,
            card: None,
        }
    }
    fn card(text: impl Into<String>, card: serde_json::Value) -> Reply {
        Reply {
            text: text.into(),
            prompt: None,
            card: Some(card),
        }
    }
    pub fn to_wire(&self) -> serde_json::Value {
        let mut v = serde_json::json!({ "text": self.text });
        if let Some(p) = &self.prompt {
            v["prompt"] = serde_json::json!(p);
        }
        if let Some(c) = &self.card {
            v["card"] = c.clone();
        }
        v
    }
}

pub fn run(args: &GoalArgs) -> anyhow::Result<Reply> {
    let home = crate::goal::gray_home()?;
    let cwd = std::env::current_dir()?;
    run_at(args, &home, &cwd, "")
}

/// Testable seam: dispatch against explicit home + session cwd.
pub fn run_at(args: &GoalArgs, home: &Path, cwd: &Path, session: &str) -> anyhow::Result<Reply> {
    let store = Store::new(home)?;
    match &args.command {
        // `/goal` bare — status of the active goal.
        None => Ok(status_reply(&store, session)),
        Some(GoalCommand::New { desc }) => {
            ensure!(!desc.is_empty(), "usage: /goal new <description>");
            create(&store, &desc.join(" "), cwd, session).map(|(_, r)| r)
        }
        Some(GoalCommand::List { scope }) => {
            Ok(list_reply(&store, scope.as_deref() == Some("all")))
        }
        Some(GoalCommand::Show { id }) => show(&store, id.as_deref(), session),
        Some(GoalCommand::Done { arg }) => done(&store, arg.as_deref(), session),
        Some(GoalCommand::Check { n, id }) => check_item(&store, *n, id.as_deref(), session),
        Some(GoalCommand::Drop { id }) => drop_goal(&store, id.as_deref(), session),
        Some(GoalCommand::Pause { id }) => pause(&store, id.as_deref(), session),
        Some(GoalCommand::Resume { id }) => resume(&store, id.as_deref(), session),
        Some(GoalCommand::Wait { reason }) => wait(&store, &reason.join(" "), session),
        Some(GoalCommand::Audit { id }) => kickoff(&store, id.as_deref(), cwd, session),
        Some(GoalCommand::AuditRun { id, cwd: c }) => {
            let dir = c
                .as_deref()
                .map(Path::new)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| cwd.to_path_buf());
            Ok(Reply::text(audit::audit_run(home, id, &dir)?))
        }
    }
}

fn status_word(g: &crate::goal::Goal) -> String {
    let mut s = if g.paused && g.status == Status::Active {
        "paused".to_string()
    } else {
        g.status.as_str().to_string()
    };
    if g.audit != Audit::None {
        s.push_str(&format!(" \u{b7} audit {}", g.audit.as_str()));
    }
    s
}

fn goal_card(g: &crate::goal::Goal, rows: Vec<serde_json::Value>) -> serde_json::Value {
    let (done, total) = g.progress();
    let mut card = serde_json::json!({
        "title": "Goal",
        "status": format!("{} \u{b7} {}", status_word(g), g.id),
        "rows": rows,
    });
    if total > 0 {
        card["meter"] = serde_json::json!([done, total]);
    }
    card
}

fn row(text: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "text": text.into() })
}

fn dim_row(text: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "text": text.into(), "dim": true })
}

fn mark_row(mark: &str, text: impl Into<String>) -> serde_json::Value {
    serde_json::json!({ "mark": mark, "text": text.into() })
}

fn note(g: &crate::goal::Goal, plain: String, shown: impl Into<String>) -> Reply {
    Reply::card(plain, goal_card(g, vec![row(shown)]))
}

fn item_text(text: &str) -> String {
    let t = text.trim_start();
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    match t[digits..].strip_prefix(". ") {
        Some(rest) if digits > 0 => rest.to_string(),
        _ => t.to_string(),
    }
}

fn headline(g: &crate::goal::Goal) -> String {
    if g.title.is_empty() {
        g.desc.lines().next().unwrap_or_default().to_string()
    } else {
        g.title.clone()
    }
}

fn status_reply(store: &Store, session: &str) -> Reply {
    let Some(g) = store.active(session) else {
        return Reply::text(format!("{NO_GOAL}\n"));
    };
    let mut rows = vec![row(headline(&g))];
    if let Some((n, item)) = g.next_open() {
        rows.push(mark_row("next", format!("#{n} {}", item_text(item))));
    }
    rows.push(dim_row(
        "/goal show \u{b7} check <n> \u{b7} done \u{b7} drop \u{b7} audit \u{b7} list",
    ));
    Reply::card(status_line(store, session), goal_card(&g, rows))
}

fn list_reply(store: &Store, all: bool) -> Reply {
    let every = store.list();
    if every.is_empty() {
        return Reply::text(list(store));
    }
    let live = |g: &crate::goal::Goal| g.status == Status::Active;
    let goals: Vec<_> = every.iter().filter(|g| all || live(g)).collect();
    let hidden = every.len() - goals.len();
    let mut rows = Vec::new();
    for g in &goals {
        let (done, total) = g.progress();
        rows.push(mark_row(&format!("{done}/{total}"), headline(g)));
        rows.push(serde_json::json!({
            "mark": "",
            "text": format!("{} \u{b7} {}", g.id, status_word(g)),
            "dim": true,
        }));
    }
    if goals.is_empty() {
        rows.push(dim_row("No live goals. /goal <description> starts one."));
    }
    if hidden > 0 {
        rows.push(dim_row(format!(
            "{hidden} finished or dropped \u{b7} /goal list all"
        )));
    }
    let text: String = goals.iter().map(|g| format!("{}\n", g.summary())).collect();
    Reply::card(
        if text.is_empty() { list(store) } else { text },
        serde_json::json!({ "title": "Goals", "status": format!("{}", goals.len()), "rows": rows }),
    )
}

fn status_line(store: &Store, session: &str) -> String {
    match store.active(session) {
        Some(g) => {
            let mut s = format!("{}\n", g.summary());
            if let Some((n, item)) = g.next_open() {
                s.push_str(&format!("next: #{n} {item}\n"));
            }
            s.push_str("verbs: /goal show · check <n> · done · drop · audit · list\n");
            s
        }
        None => format!("{NO_GOAL}\n"),
    }
}

fn list(store: &Store) -> String {
    let goals = store.list();
    if goals.is_empty() {
        return "no goals — /goal <description> starts one\n".to_string();
    }
    let mut out = String::new();
    for g in &goals {
        let mark = if g.status == Status::Active { "*" } else { " " };
        out.push_str(&format!("{mark} {}\n", g.summary()));
    }
    out
}

fn missing(sel: &str) -> anyhow::Error {
    match sel {
        "" => anyhow::anyhow!(NO_GOAL),
        _ => anyhow::anyhow!("no goal matching '{sel}'"),
    }
}

fn show(store: &Store, id: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    let sel = id.unwrap_or("");
    let Some(g) = store.resolve(sel, session) else {
        return Err(missing(sel));
    };
    let path = g.path(&store.home);
    let mut out = format!("{}\n", g.summary());
    if !g.desc.is_empty() {
        out.push_str(&format!("{}\n", g.desc));
    }
    for (n, item) in g.items.iter().enumerate() {
        out.push_str(&format!(
            "  {}. [{}] {}\n",
            n + 1,
            if item.checked { "x" } else { " " },
            item.text
        ));
    }
    if !g.audit_log.is_empty() {
        out.push_str("audit log:\n");
        for line in g.audit_log.iter().rev().take(5).rev() {
            out.push_str(&format!("  - {line}\n"));
        }
    }
    out.push_str(&format!("doc: {}\n", path.display()));
    let mut rows = vec![row(headline(&g))];
    if !g.desc.is_empty()
        && !g
            .desc
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .starts_with(&headline(&g))
    {
        rows.push(dim_row(g.desc.clone()));
    }
    for (n, item) in g.items.iter().enumerate() {
        let mark = if item.checked { "\u{2713}" } else { "\u{25cb}" };
        rows.push(mark_row(&format!("{mark} {:>2}", n + 1), item.text.clone()));
    }
    for line in g.audit_log.iter().rev().take(5).rev() {
        rows.push(dim_row(format!("audit \u{b7} {line}")));
    }
    rows.push(dim_row(path.display().to_string()));
    Ok(Reply::card(out, goal_card(&g, rows)))
}

const NO_GOAL: &str = "this chat has no active goal \u{2014} /goal <description> starts one, \
    /goal list shows the others and /goal resume <id> moves one here";

fn target(store: &Store, id: Option<&str>, session: &str) -> anyhow::Result<crate::goal::Goal> {
    let found = match id {
        Some(id) => store.find(id).filter(|g| g.status == Status::Active),
        None => store.active(session),
    };
    found.context(NO_GOAL)
}

pub fn pause(store: &Store, id: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    let mut g = target(store, id, session)?;
    store.update(&mut g, |g| {
        g.paused = true;
        g.held = true;
    })?;
    Ok(note(
        &g,
        format!("goal {} paused \u{b7} /goal resume continues it\n", g.id),
        "Auto-continue is off. /goal resume continues it.",
    ))
}

fn wait(store: &Store, reason: &str, session: &str) -> anyhow::Result<Reply> {
    let mut g = store.active(session).context(NO_GOAL)?;
    let reason: String = reason
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    anyhow::ensure!(
        !reason.is_empty(),
        "wait needs a `reason`: what will wake this session"
    );
    store.update(&mut g, |g| {
        g.waiting = reason.clone();
        g.paused = false;
        g.held = false;
        g.stalls = 0;
    })?;
    Ok(note(
        &g,
        format!("goal {} waiting on {reason}\n", g.id),
        format!(
            "Waiting on {reason}. Nothing is queued until the next input reaches this session."
        ),
    ))
}

pub fn resume(store: &Store, id: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    let mut g = target(store, id, session)?;
    store.update(&mut g, |g| {
        g.paused = false;
        g.held = false;
        g.stalls = 0;
        g.waiting = String::new();
        g.seen = String::new();
        if !session.is_empty() {
            g.session = session.to_string();
        }
    })?;
    Ok(Reply {
        text: format!("goal {} resumed\n", g.id),
        card: Some(goal_card(&g, vec![row("Auto-continue is back on.")])),
        prompt: Some(format!(
            "Resume work on the active goal {}: \"{}\". Check its state with the goal tool and continue with the next unchecked item.",
            g.id, g.title
        )),
    })
}

fn create(
    store: &Store,
    desc: &str,
    cwd: &Path,
    session: &str,
) -> anyhow::Result<(crate::goal::Goal, Reply)> {
    let goal = store.create(desc, cwd, session)?;
    let id = goal.id.clone();
    let reply = Reply {
        text: format!("goal {id} created — {}\n", goal.title),
        card: Some(goal_card(
            &goal,
            vec![
                row(headline(&goal)),
                dim_row("Drafting the checklist\u{2026}"),
            ],
        )),
        prompt: Some(format!(
            "A persistent goal was just created (doc ~/.gray/goals/{id}.md):\n\
            \"{desc}\"\n\n\
            Turn it into an ordered checklist of concrete, verifiable steps with the `goal` tool \
            (action=set_items). Discuss the plan with the user only if the objective is genuinely \
            ambiguous; otherwise draft it and start work on the first item. \
            Check items off as you finish them (action=check_item). Completion is claimed with \
            action=complete and verified by an independent auditor via /goal audit — never self-grade."
        )),
    };
    Ok((goal, reply))
}

/// `/goal done` (mark whole goal), `/goal done <n>` (item n of the active
/// goal), `/goal done <id>` (that goal).
fn done(store: &Store, arg: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    done_inner(store, arg, None, session)
}

fn check_item(store: &Store, n: usize, id: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    done_inner(store, id, Some(n), session)
}

fn done_inner(
    store: &Store,
    sel: Option<&str>,
    n: Option<usize>,
    session: &str,
) -> anyhow::Result<Reply> {
    // A bare `done N` reads as an item number; anything else as a goal id.
    let (sel, n) = match (sel, n) {
        (Some(a), None) => match a.parse::<usize>() {
            Ok(n) => (None, Some(n)),
            Err(_) => (Some(a), None),
        },
        (s, n) => (s, n),
    };
    let sel = sel.unwrap_or("");
    let Some(mut g) = store.resolve(sel, session) else {
        return Err(missing(sel));
    };
    if let Some(n) = n {
        ensure!(
            n >= 1 && n <= g.items.len(),
            "item {n} out of range (goal has {} items)",
            g.items.len()
        );
        let was = g.items[n - 1].checked;
        store.update(&mut g, |g| {
            g.items[n - 1].checked = true;
            g.claim_blocked = false;
        })?;
        let (plain, shown) = if was {
            (
                format!("item {n} was already checked\n"),
                format!("Item {n} was already checked."),
            )
        } else {
            (
                format!("checked item {n}: {}\n", g.items[n - 1].text),
                format!("\u{2713} {n}  {}", g.items[n - 1].text),
            )
        };
        return Ok(note(&g, plain, shown));
    }
    // Whole-goal done: the user's authority — warn on open items but allow.
    let open = g.open();
    store.update(&mut g, |g| {
        g.status = Status::Done;
        g.claim_blocked = false;
    })?;
    let (plain, shown) = if open.is_empty() {
        let (tail, shown) = match g.audit {
            Audit::Pass => (" (audit: pass)", "Marked done \u{b7} audit pass"),
            Audit::Fail => (
                " (audit: FAIL \u{2014} rerun /goal audit after fixes)",
                "Marked done \u{b7} audit FAIL, rerun /goal audit after fixes",
            ),
            _ => (
                " \u{2014} /goal audit verifies it independently",
                "Marked done. /goal audit verifies it independently.",
            ),
        };
        (
            format!("goal {} marked done{tail}.\n", g.id),
            shown.to_string(),
        )
    } else {
        let list = open
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        (
            format!(
                "goal {} marked done with {} item(s) still open: {list}\n",
                g.id,
                open.len()
            ),
            format!("Marked done with {} item(s) still open: {list}", open.len()),
        )
    };
    Ok(note(&g, plain, shown))
}

fn drop_goal(store: &Store, id: Option<&str>, session: &str) -> anyhow::Result<Reply> {
    let sel = id.unwrap_or("");
    let Some(mut g) = store.resolve(sel, session) else {
        return Err(missing(sel));
    };
    store.update(&mut g, |g| g.status = Status::Dropped)?;
    let path = g.path(&store.home).display().to_string();
    Ok(note(
        &g,
        format!(
            "goal {} dropped (kept at {path} — delete the file to forget it)\n",
            g.id
        ),
        format!("Dropped. Kept at {path}."),
    ))
}

fn kickoff(store: &Store, id: Option<&str>, cwd: &Path, session: &str) -> anyhow::Result<Reply> {
    let sel = id.unwrap_or("");
    let goal = store.resolve(sel, session).context("no goal to audit")?;
    Ok(Reply::text(audit::kickoff(store, &goal, cwd, session)?))
}

pub fn usage() -> String {
    "/goal — persistent goals + independent completion audit\n\
     /goal <desc>   create a goal (the agent drafts the ordered checklist)\n\
     /goal list [all]  live goals (all: include finished)\n\
     /goal show [id] goal doc summary + path\n\
     /goal check <n> check off item n\n\
     /goal done     mark the goal done\n\
     /goal drop [id] drop a goal (file kept, status=dropped)\n\
     /goal pause    stop auto-continuing the active goal\n\
     /goal resume   auto-continue the active goal in this session\n\
     /goal audit [id] independent audit of checked items → pass/fail verdict\n"
        .to_string()
}

const ITEM_MAX: usize = 90;

fn clip(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= ITEM_MAX {
        return flat;
    }
    let mut out: String = flat.chars().take(ITEM_MAX - 1).collect();
    out.push('\u{2026}');
    out
}

fn item_row(n: usize, item: &crate::goal::Item) -> String {
    format!(
        "{} {n}  {}\n",
        if item.checked { "\u{2713}" } else { "\u{25cb}" },
        clip(&item.text)
    )
}

fn progress_line(g: &crate::goal::Goal) -> String {
    let (done, total) = g.progress();
    format!("   {done}/{total} done\n")
}

fn rows(g: &crate::goal::Goal) -> String {
    let mut out = String::new();
    for (n, item) in g.items.iter().enumerate() {
        out.push_str(&item_row(n + 1, item));
    }
    out
}

fn string_array(v: Option<&serde_json::Value>) -> Vec<String> {
    v.and_then(|i| i.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn reopen(g: &mut crate::goal::Goal) {
    if g.status == Status::Done {
        g.status = Status::Active;
    }
}

fn set_goal_items(
    store: &Store,
    goal: &mut crate::goal::Goal,
    items: &[String],
) -> anyhow::Result<()> {
    store.update(goal, |g| {
        g.items = items
            .iter()
            .map(|t| crate::goal::Item {
                checked: false,
                text: t.clone(),
            })
            .collect();
        g.claim_blocked = false;
        reopen(g);
    })
}

fn reply_result(r: anyhow::Result<Reply>) -> (String, bool) {
    match r {
        Ok(reply) => (reply.text, false),
        Err(e) => (format!("goal: {e:#}"), true),
    }
}

/// Dispatch for the model-facing `goal` tool. Returns `(content, is_error)`.
pub fn tool_call(
    store: &Store,
    args: &serde_json::Value,
    cwd: &Path,
    session: &str,
) -> (String, bool) {
    let action = args
        .get("action")
        .and_then(|a| a.as_str())
        .unwrap_or("status");
    let sel = args.get("goal_id").and_then(|g| g.as_str()).unwrap_or("");
    let sel_opt = (!sel.is_empty()).then_some(sel);
    match action {
        "new" => {
            let desc = args
                .get("title")
                .or_else(|| args.get("description"))
                .and_then(|t| t.as_str())
                .map(str::trim)
                .unwrap_or("");
            if desc.is_empty() {
                return ("new needs a non-empty `title`".into(), true);
            }
            let items = string_array(args.get("items"));
            return match create(store, desc, cwd, session) {
                Ok((mut g, reply)) => {
                    if items.is_empty() {
                        return (reply.text, false);
                    }
                    match set_goal_items(store, &mut g, &items) {
                        Ok(()) => {
                            let mut out = reply.text;
                            out.push_str(&rows(&g));
                            out.push_str(&progress_line(&g));
                            (out, false)
                        }
                        Err(e) => (format!("goal: {e:#}"), true),
                    }
                }
                Err(e) => (format!("goal: {e:#}"), true),
            };
        }
        "list" => {
            let all = args.get("all").and_then(|a| a.as_bool()).unwrap_or(false);
            return (list_reply(store, all).text, false);
        }
        "show" => return reply_result(show(store, sel_opt, session)),
        "pause" => return reply_result(pause(store, sel_opt, session)),
        "resume" => return reply_result(resume(store, sel_opt, session)),
        "wait" => {
            return reply_result(wait(
                store,
                args.get("reason").and_then(|r| r.as_str()).unwrap_or(""),
                session,
            ));
        }
        "drop" => return reply_result(drop_goal(store, sel_opt, session)),
        _ => {}
    }
    let mut goal = match store.resolve(sel, session) {
        Some(g) => g,
        None => {
            return (
                "this chat has no active goal \u{2014} start one with action=new, or pass the `goal_id` of another from action=list".to_string(),
                true,
            );
        }
    };
    if goal.session.is_empty() && !session.is_empty() && goal.status == Status::Active {
        let _ = store.update(&mut goal, |g| g.session = session.to_string());
    }
    match action {
        "status" => {
            let head = goal
                .title
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(clip)
                .unwrap_or_default();
            let mut out = String::new();
            if !head.is_empty() {
                out.push_str(&head);
                out.push('\n');
            }
            out.push_str(&rows(&goal));
            out.push_str(&progress_line(&goal));
            if !goal.waiting.is_empty() {
                out.push_str(&format!("waiting on: {}\n", goal.waiting));
            }
            (out, false)
        }
        "set_items" => {
            let items = string_array(args.get("items"));
            if items.is_empty() {
                return ("set_items needs a non-empty `items` array".into(), true);
            }
            let mut g = goal;
            let r = set_goal_items(store, &mut g, &items);
            match r {
                Ok(()) => {
                    let mut out = rows(&g);
                    out.push_str(&progress_line(&g));
                    (out, false)
                }
                Err(e) => (format!("goal: {e:#}"), true),
            }
        }
        "set_title" => {
            let title = args
                .get("title")
                .and_then(|t| t.as_str())
                .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            if title.is_empty() {
                return ("set_title needs a non-empty `title`".into(), true);
            }
            let title: String = title.chars().take(80).collect();
            let mut g = goal;
            match store.update(&mut g, |g| g.title = title.clone()) {
                Ok(()) => (format!("title: {title}"), false),
                Err(e) => (format!("goal: {e:#}"), true),
            }
        }
        "add_item" => {
            let item = args.get("item").and_then(|i| i.as_str()).unwrap_or("");
            if item.trim().is_empty() {
                return ("add_item needs `item` text".into(), true);
            }
            let mut g = goal;
            let r = store.update(&mut g, |g| {
                g.items.push(crate::goal::Item {
                    checked: false,
                    text: item.trim().to_string(),
                });
                g.claim_blocked = false;
                reopen(g);
            });
            match r {
                Ok(()) => {
                    let n = g.items.len();
                    (
                        format!(
                            "+ {n}  {}\n{}",
                            clip(&g.items[n - 1].text),
                            progress_line(&g)
                        ),
                        false,
                    )
                }
                Err(e) => (format!("goal: {e:#}"), true),
            }
        }
        "check_item" | "uncheck_item" => {
            let n = args.get("n").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
            if n == 0 || n > goal.items.len() {
                return (format!("n must be 1..={}", goal.items.len()), true);
            }
            let check = action == "check_item";
            let mut g = goal;
            let r = store.update(&mut g, |g| {
                g.items[n - 1].checked = check;
                if check {
                    g.claim_blocked = false;
                }
                reopen(g);
            });
            match r {
                Ok(()) => {
                    let mut out = item_row(n, &g.items[n - 1]);
                    out.push_str(&progress_line(&g));
                    (out, false)
                }
                Err(e) => (format!("goal: {e:#}"), true),
            }
        }
        // The completion claim: refused while items stay open — this is the
        // nudge; `claim_blocked` arms `agent/before_start` for one reminder.
        "complete" => {
            let open = goal.open();
            if !open.is_empty() {
                let mut g = goal;
                let _ = store.update(&mut g, |g| g.claim_blocked = true);
                let nums = open
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return (
                    format!(
                        "complete refused \u{b7} {} item(s) still open: {nums}\n",
                        open.len()
                    ),
                    true,
                );
            }
            let mut g = goal;
            let r = store.update(&mut g, |g| {
                g.status = Status::Done;
                g.claim_blocked = false;
            });
            match r {
                Ok(()) => (
                    "complete \u{b7} waiting for /goal audit\n".to_string(),
                    false,
                ),
                Err(e) => (format!("goal: {e:#}"), true),
            }
        }
        other => (
            format!(
                "unknown goal action '{other}' — use status|new|list|show|set_title|set_items|add_item|check_item|uncheck_item|pause|resume|drop|complete"
            ),
            true,
        ),
    }
}
