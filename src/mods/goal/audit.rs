//! The independent completion auditor: `/goal audit` spawns a detached
//! `gray-goal audit-run` child so a `command/run` reply never waits on the
//! check. `audit-run` invokes the auditor — `GRAY_GOAL_AUDITOR` (a `sh -c`/`cmd /C`
//! command, test seam) or `gray --bare -p` (default: a fresh agent with
//! blocking bash, no plugins — the grader is not the executor) — captures
//! its output, parses the `VERDICT: PASS|FAIL` line, and writes the result
//! into the goal doc's frontmatter + `## Audit log`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::goal::{Audit, Goal, Status, Store, now_iso};

/// Kill the auditor after this; a wedged child must not pin the verdict.
pub const AUDIT_TIMEOUT: Duration = Duration::from_secs(600);
/// Auditor output kept in `<id>.audit.log` (tail, not head: the verdict
/// and its evidence sit at the end).
const LOG_KEEP: usize = 16 * 1024;

const MAX_FAILED_ROUNDS: usize = 3;
const MAX_NEW_ITEMS: usize = 5;

pub fn audit_prompt(goal: &Goal, cwd: &Path, prior: &[String]) -> String {
    let mut items = String::new();
    for (n, item) in goal.items.iter().enumerate() {
        items.push_str(&format!(
            "{}. [{}] {}\n",
            n + 1,
            if item.checked { "x" } else { " " },
            item.text
        ));
    }
    if items.is_empty() {
        items.push_str("(checklist is empty)\n");
    }
    let prior = if prior.is_empty() {
        "This is the first audit.".to_string()
    } else {
        format!(
            "The previous audit failed on these gaps. Check first that each one is really fixed:\n{}\n\
             The bar does not rise between rounds. Raise something new only if it is a defect you can demonstrate or a requirement of the objective that is not met, never a preference the last round let pass.",
            prior.join("\n")
        )
    };
    format!(
        "You are an adversarial verifier. You did not do this work. Your job is to refute the claim that the objective has been met. Passing broken work is far worse than asking for one more round, so if you cannot confirm that something required holds, it fails.\n\
        \n\
        Goal {id}: {title}\n\
        Started: {created}\n\
        Working directory: {cwd}\n\
        <objective>\n{desc}\n</objective>\n\
        \n\
        The executor's checklist (claims, not evidence):\n{items}\n\
        {prior}\n\
        \n\
        How to judge:\n\
        - The objective is the contract. List each thing it explicitly asks for and check every one. The checklist can clarify the objective but never narrow it: a requirement missing from the checklist still counts, and a checked item proves nothing.\n\
        - If the objective names an outside system, such as CI or a deployment, only that system's own fresh result counts. A local run does not stand in for it.\n\
        - Look at the current state. Read the changed files (git status, git log since the start time) and use the real entry point where that is cheap. Cite a path:line or a command and its output for every finding.\n\
        - Hunt for real defects: wrong results on empty, boundary or invalid input, swallowed errors, broken callers, placeholders, hardcoded answers, and things that exist but are wired to nothing.\n\
        - Tests count only if they would catch a broken implementation. Mocked logic, skipped tests and expectations edited to match bad output count against the work.\n\
        - Do not invent requirements. Missing extras, style, more robustness or more tests than the objective asks for are not gaps. When every requirement holds, pass it.\n\
        - Do not fix anything or change the workspace. Put scratch files in a temporary directory.\n\
        \n\
        Report one line per checklist item:\n\
        ITEM <n>: PASS|FAIL|OPEN — <evidence, or what is missing>\n\
        Then one line for each gap no item covers:\n\
        GAP: <path:line or place> — <what is wrong and what would fix it>\n\
        If only the user can settle it, because the objective contradicts itself or the evidence cannot exist here, add:\n\
        NEEDS USER: <the decision or access required>\n\
        Finish with exactly one line, FAIL if there is any failed item, open item or gap:\n\
        VERDICT: PASS\n\
        or\n\
        VERDICT: FAIL",
        id = goal.id,
        title = goal.title,
        created = goal.created,
        cwd = cwd.display(),
        desc = goal.desc,
    )
}

#[derive(Default)]
struct Findings {
    items: Vec<(usize, String)>,
    gaps: Vec<String>,
    needs_user: Vec<String>,
}

impl Findings {
    fn lines(&self) -> Vec<String> {
        let items = self.items.iter().map(|(n, text)| format!("- #{n} {text}"));
        let gaps = self.gaps.iter().map(|text| format!("- {text}"));
        let user = self
            .needs_user
            .iter()
            .map(|text| format!("- needs the user: {text}"));
        items.chain(gaps).chain(user).collect()
    }
}

fn findings(output: &str) -> Findings {
    let mut found = Findings::default();
    for line in output.lines() {
        let line = line
            .trim()
            .trim_start_matches(['-', '*', ' '])
            .replace("**", "");
        let clipped = |text: &str| -> String {
            text.trim_start_matches([' ', '\u{2014}', '-', ':'])
                .chars()
                .take(400)
                .collect()
        };
        if let Some(rest) = line.strip_prefix("ITEM ")
            && let Some((n, verdict)) = rest.split_once(':')
            && let Ok(n) = n.trim().parse::<usize>()
        {
            let verdict = verdict.trim();
            if let Some(why) = verdict
                .strip_prefix("FAIL")
                .or_else(|| verdict.strip_prefix("OPEN"))
            {
                found.items.push((n, clipped(why)));
            }
        } else if let Some(gap) = line.strip_prefix("GAP:") {
            let gap = clipped(gap);
            if !gap.is_empty() && !gap.to_ascii_lowercase().starts_with("none") {
                found.gaps.push(gap);
            }
        } else if let Some(why) = line.strip_prefix("NEEDS USER:") {
            let why = clipped(why);
            if !why.is_empty() && !why.to_ascii_lowercase().starts_with("none") {
                found.needs_user.push(why);
            }
        }
    }
    found
}

pub fn gaps(store: &Store, id: &str) -> Vec<String> {
    let log = crate::goal::goals_dir(&store.home).join(format!("{id}.audit.log"));
    let found = findings(&std::fs::read_to_string(log).unwrap_or_default());
    let items = found.items.iter();
    let items = items.map(|(n, why)| format!("Step {n}: {why}"));
    let user = found.needs_user.iter();
    let user = user.map(|why| format!("Needs you: {why}"));
    items
        .chain(found.gaps.iter().cloned())
        .chain(user)
        .collect()
}

fn failed_rounds(goal: &Goal) -> usize {
    goal.audit_log
        .iter()
        .rev()
        .take_while(|line| line.contains("verdict=fail"))
        .count()
}

fn settle(
    store: &Store,
    id: &str,
    sid: &str,
    audit: Audit,
    line: String,
    found: &Findings,
) -> anyhow::Result<()> {
    let Some(mut goal) = store.find(id) else {
        bail!("goal {id} is gone");
    };
    let mut paused = false;
    store.update(&mut goal, |g| {
        g.audit = audit;
        g.claim_blocked = false;
        g.audit_log.push(line);
        if audit != Audit::Fail || g.status != Status::Done {
            return;
        }
        g.status = Status::Active;
        for (n, _) in &found.items {
            if let Some(item) = n.checked_sub(1).and_then(|n| g.items.get_mut(n)) {
                item.checked = false;
            }
        }
        for gap in found.gaps.iter().take(MAX_NEW_ITEMS) {
            let text = format!("Fix: {gap}");
            match g.items.iter_mut().find(|i| i.text == text) {
                Some(item) => item.checked = false,
                None => g.items.push(crate::goal::Item {
                    checked: false,
                    text,
                }),
            }
        }
        paused = !found.needs_user.is_empty() || failed_rounds(g).is_multiple_of(MAX_FAILED_ROUNDS);
        g.paused = paused;
        g.stalls = 0;
        g.waiting.clear();
    })?;
    let log = goal.path(&store.home).with_extension("audit.log");
    let lead = format!(
        "{} {} (\"{}\")",
        crate::goal::AUDIT_LEAD,
        goal.id,
        goal.title
    );
    let gaps = match found.lines() {
        lines if lines.is_empty() => format!("See {}.", log.display()),
        lines => lines.join("\n"),
    };
    let (word, prompt) = match audit {
        Audit::Pass => (
            "passed",
            format!(
                "{lead} passed. Tell the user the goal is done and checked, in a sentence or two."
            ),
        ),
        Audit::Fail if paused => (
            "needs you",
            format!(
                "{lead} failed and the goal is paused. Do not keep working on it. Tell the user what is unresolved and what you need from them:\n{gaps}"
            ),
        ),
        Audit::Fail => (
            "failed",
            format!(
                "{lead} failed. An independent checker found these gaps. Confirm each against the real state, fix it, and claim completion again with the goal tool. If one is wrong, say why with evidence instead of working around it:\n{gaps}"
            ),
        ),
        _ => (
            "did not finish",
            format!(
                "{lead} did not finish, so the result is unchecked. Tell the user that. The log is {}.",
                log.display()
            ),
        ),
    };
    let mut spec = crate::goal::continuation_spec(&goal);
    spec["title"] = serde_json::json!(format!("Goal audit {word}"));
    crate::goal::queue_entry(
        &store.home,
        sid,
        "audit",
        &format!("goal audit {word} \u{b7} {}", goal.title),
        &prompt,
        spec,
    );
    Ok(())
}

/// Last `VERDICT: PASS|FAIL` in the output (case-insensitive). None when the
/// auditor never reached one — that maps to `Audit::Error`, not a guess.
pub fn parse_verdict(output: &str) -> Option<bool> {
    let mut verdict = None;
    for line in output.lines() {
        let t = line.trim();
        let upper = t.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("VERDICT:") {
            let word = rest.trim();
            if word.starts_with("PASS") {
                verdict = Some(true);
            } else if word.starts_with("FAIL") {
                verdict = Some(false);
            }
        }
    }
    verdict
}

/// One-line audit summary for the goal's log: per-item tallies when present,
/// else a clipped tail line of the auditor output.
fn verdict_summary(output: &str) -> String {
    let pass = output.matches("ITEM ").count(); // total graded lines
    let fails = output
        .lines()
        .filter(|l| {
            let u = l.trim().to_ascii_uppercase();
            u.starts_with("ITEM") && u.contains(": FAIL")
        })
        .count();
    if pass > 0 {
        return format!("{}/{pass} item lines passed", pass - fails);
    }
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("(no output)")
        .chars()
        .take(120)
        .collect()
}

/// `gray-goal audit-run <id> --cwd <dir>`: blocking child of `/goal audit`.
/// Pipes the auditor, then commits the verdict into the goal doc.
pub fn audit_run(home: &Path, id: &str, cwd: &Path) -> anyhow::Result<String> {
    let store = Store::new(home)?;
    let Some(goal) = store.find(id) else {
        bail!("no goal matching '{id}'");
    };
    let log_path = goal.path(home).with_extension("audit.log");
    let prior = if failed_rounds(&goal) > 0 {
        findings(&std::fs::read_to_string(&log_path).unwrap_or_default()).lines()
    } else {
        Vec::new()
    };
    let prompt = audit_prompt(&goal, cwd, &prior);
    let sid = std::env::var("GRAY_GOAL_NOTIFY").unwrap_or_default();

    let mut cmd = auditor_command(&prompt);
    cmd.current_dir(cwd)
        .env("GRAY_GOAL_ID", &goal.id)
        .env("GRAY_GOAL_FILE", goal.path(home))
        .env("GRAY_GOAL_CWD", cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let line = format!(
                "{} verdict=error \u{2014} could not start the auditor: {e}",
                now_iso()
            );
            settle(
                &store,
                &goal.id,
                &sid,
                Audit::Error,
                line,
                &Findings::default(),
            )?;
            bail!("spawn auditor: {e}");
        }
    };

    // Drain pipes on threads so a chatty auditor can't deadlock on a full
    // stderr buffer while we wait on a timeout.
    let mut out_pipe = child.stdout.take().expect("piped");
    let mut err_pipe = child.stderr.take().expect("piped");
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait()? {
            Some(s) => break Some(s),
            None if start.elapsed() > AUDIT_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let mut output = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    if !err.trim().is_empty() {
        output.push_str("\n--- stderr ---\n");
        output.push_str(&err);
    }
    let tail: String = output
        .chars()
        .rev()
        .take(LOG_KEEP)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let _ = std::fs::write(&log_path, &tail);

    let found = findings(&output);
    let verdict = match (status, parse_verdict(&output)) {
        (None, _) => ("timeout", Audit::Error),
        (Some(s), _) if !s.success() => ("error", Audit::Error),
        (Some(_), Some(true)) if found.lines().is_empty() => ("pass", Audit::Pass),
        (Some(_), Some(true)) => ("fail", Audit::Fail),
        (Some(_), Some(false)) => ("fail", Audit::Fail),
        (Some(_), None) => ("error", Audit::Error),
    };
    let note = match status {
        None => "auditor exceeded 600s".to_string(),
        Some(s) if !s.success() => format!("auditor exited {s}"),
        _ if verdict.1 == Audit::Error => "auditor produced no VERDICT line".to_string(),
        _ if verdict.1 == Audit::Fail => match found.lines().len() {
            0 => "no gap named".to_string(),
            1 => "1 gap".to_string(),
            n => format!("{n} gaps"),
        },
        _ => verdict_summary(&output),
    };
    settle(
        &store,
        &goal.id,
        &sid,
        verdict.1,
        format!("{} verdict={} — {note}", now_iso(), verdict.0),
        &found,
    )?;
    Ok(format!(
        "goal {} audit: {} ({note}) — log {}",
        goal.id,
        verdict.1.as_str(),
        log_path.display()
    ))
}

/// Platform shell for the `GRAY_GOAL_AUDITOR` spec: `sh -c` on unix,
/// `cmd /C` on windows.
#[cfg(windows)]
fn shell_command(spec: &str) -> Command {
    let mut c = Command::new("cmd");
    c.args(["/C", spec]);
    c
}

/// Platform shell for the `GRAY_GOAL_AUDITOR` spec: `sh -c` on unix,
/// `cmd /C` on windows.
#[cfg(not(windows))]
fn shell_command(spec: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", spec]);
    c
}

/// The auditor invocation. `GRAY_GOAL_AUDITOR` wins (tests, custom runners);
/// otherwise a bare `gray -p` — no plugins, so the plugin can't grade itself.
fn auditor_command(prompt: &str) -> Command {
    if let Ok(spec) = std::env::var("GRAY_GOAL_AUDITOR") {
        return shell_command(&spec);
    }
    let gray = std::env::var("GRAY_BIN").unwrap_or_else(|_| "gray".to_string());
    let mut c = Command::new(gray);
    c.args(["--bare", "-p", prompt]);
    c
}

/// `/goal audit` (wire path): mark the goal `audit: running`, spawn a
/// detached `audit-run`, return immediately — `command/run` has a 30s host
/// TTL and a real audit never fits it.
pub fn kickoff(store: &Store, goal: &Goal, cwd: &Path, sid: &str) -> anyhow::Result<String> {
    if goal.status == Status::Dropped {
        bail!("goal {} is dropped", goal.id);
    }
    if goal.audit == Audit::Running && !stale(goal) {
        bail!("goal {} already has an audit running", goal.id);
    }
    let mut g = goal.clone();
    store.update(&mut g, |g| {
        g.audit = Audit::Running;
        g.claim_blocked = false;
    })?;
    let exe = std::env::current_exe().context("current_exe")?;
    let log = goals_log(store, &g.id);
    let out = std::fs::File::create(&log).unwrap_or_else(|_| {
        std::fs::File::create(std::env::temp_dir().join("gray-goal-audit.log")).expect("audit log")
    });
    let err = out.try_clone().context("clone log fd")?;
    Command::new(exe)
        .args(["audit-run", &g.id, "--cwd"])
        .arg(cwd)
        .env("GRAY_GOAL_NOTIFY", sid)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .context("spawn audit-run")?;
    Ok(format!(
        "audit started for {}. An independent checker is testing the result in {}, and its verdict arrives as a message.",
        g.id,
        cwd.display(),
    ))
}

fn stale(goal: &Goal) -> bool {
    chrono::DateTime::parse_from_rfc3339(&goal.updated).is_ok_and(|at| {
        (chrono::Utc::now() - at.to_utc())
            .to_std()
            .is_ok_and(|age| age > AUDIT_TIMEOUT + Duration::from_secs(60))
    })
}

fn goals_log(store: &Store, id: &str) -> PathBuf {
    crate::goal::goals_dir(&store.home).join(format!("{id}.audit-run.log"))
}
