use serde_json::{Value, json};

use super::{Audit, Goal, Item, Status, Store, audit, cli, gray_home, placeholder_title};

const LISTED: usize = 30;

pub fn declared() -> Value {
    json!({
        "id": "goals",
        "title": "Goals",
        "description": "Goals Gray keeps working on until they are done",
        "icon": "target",
        "argv": ["goal", "page"],
        "command": "/goal",
        "chat": ["goal", "page", "chat"],
        "key": "goal",
    })
}

pub fn action() -> Value {
    json!({
        "id": "goal",
        "title": "Set a goal",
        "place": "command",
        "argv": ["goal", "page", "start"],
    })
}

fn title(goal: &Goal) -> String {
    let title = goal.title.trim();
    let cut: String = goal.desc.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        placeholder_title(&goal.desc)
    } else if title.chars().count() == 60 && cut.starts_with(title) {
        placeholder_title(&cut)
    } else {
        title.into()
    }
}

fn open(goal: &Goal) -> bool {
    goal.status == Status::Active || goal.audit == Audit::Running
}

fn state(goal: &Goal) -> String {
    if goal.audit == Audit::Running {
        return "Checking".into();
    }
    match goal.status {
        Status::Done => "Done".into(),
        Status::Dropped => "Dropped".into(),
        _ if goal.paused => "Paused".into(),
        _ if !goal.waiting.is_empty() => format!("Waiting for {}", goal.waiting),
        _ if goal.session.is_empty() => "Not started in a chat".into(),
        _ => "Working".into(),
    }
}

fn count(goal: &Goal) -> String {
    match goal.progress() {
        (_, 0) => "No steps yet".into(),
        (done, total) => format!("{done} of {total}"),
    }
}

fn words(goal: &Goal, verb: &str) -> Value {
    json!(["goal", "page", verb, goal.id])
}

fn open_chat(goal: &Goal) -> Option<Value> {
    (!goal.session.is_empty()).then(|| json!({"label": "Open chat", "session": goal.session}))
}

fn pause_or_resume(goal: &Goal) -> Option<Value> {
    if goal.status != Status::Active {
        return None;
    }
    if !goal.paused && goal.waiting.is_empty() {
        return Some(json!({"label": "Pause", "argv": words(goal, "pause")}));
    }
    let mut action = json!({"label": "Resume", "argv": words(goal, "resume")});
    if !goal.session.is_empty() {
        action["run"] = json!({"chat": goal.session, "line": format!("/goal resume {}", goal.id)});
    }
    Some(action)
}

fn row(goal: &Goal) -> Value {
    let (done, total) = goal.progress();
    let mut row = json!({
        "id": goal.id,
        "title": title(goal),
        "detail": format!("{}, {}", state(goal), count(goal)),
        "open": words(goal, "show"),
        "chat": goal.session,
        "tone": if matches!(goal.audit, Audit::Fail | Audit::Error) { "warn" } else { "" },
        "actions": open_chat(goal).into_iter().collect::<Vec<_>>(),
    });
    if total > 0 {
        row["meter"] = json!([done, total]);
    }
    row
}

fn list(store: &Store) -> Value {
    let goals = store.list();
    let rows = |pick: &dyn Fn(&Goal) -> bool| -> Vec<Value> {
        let picked = goals.iter().filter(|g| pick(g));
        picked.take(LISTED).map(row).collect()
    };
    let mut page = json!({
        "version": 1,
        "actions": [{
            "label": "New goal",
            "primary": true,
            "draft": "/goal ",
            "command": "/goal",
            "save": "Start",
        }],
        "sections": [
            {"title": "Active", "rows": rows(&open)},
            {
                "title": "Finished",
                "fold": true,
                "rows": rows(&|g| !open(g) && g.status == Status::Done),
            },
            {
                "title": "Dropped",
                "fold": true,
                "rows": rows(&|g| !open(g) && g.status == Status::Dropped),
            },
        ],
    });
    if !goals.iter().any(open) {
        page["about"] = json!(
            "Give Gray a goal and it keeps taking turns on it, step by step, until the work is done and checked."
        );
    }
    page
}

fn steps(goal: &Goal, editable: bool) -> Vec<Value> {
    let last = goal.items.len();
    let rows = goal.items.iter().enumerate().map(|(at, item)| {
        let n = (at + 1).to_string();
        let step = |verb: &str| json!(["goal", "page", verb, goal.id, n]);
        let mut row = json!({"id": n, "title": item.text, "checked": item.checked});
        if goal.status != Status::Dropped {
            row["toggle"] = step(if item.checked { "untick" } else { "tick" });
        }
        if editable {
            row["actions"] = json!([
                {"label": "Move up", "icon": "arrow-up", "argv": step("up"), "disabled": at == 0},
                {"label": "Move down", "icon": "arrow-down", "argv": step("down"), "disabled": at + 1 == last},
                {"label": "Edit", "icon": "compose", "argv": step("edit"), "edit": item.text},
                {"label": "Remove", "icon": "close", "argv": step("remove")},
            ]);
        }
        row
    });
    rows.collect()
}

fn check_said(store: &Store, goal: &Goal) -> Vec<Value> {
    let line = |text: String| json!({"title": text});
    match goal.audit {
        Audit::None => Vec::new(),
        Audit::Running => vec![line("The result is being checked now.".into())],
        Audit::Pass => vec![line("The check passed.".into())],
        Audit::Fail => {
            let mut said = vec![line("The check found problems.".into())];
            said.extend(audit::gaps(store, &goal.id).into_iter().map(line));
            said
        }
        Audit::Error => {
            let last = goal.audit_log.last().and_then(|l| l.split_once('\u{2014}'));
            let why = last.map_or("", |(_, why)| why.trim());
            vec![line(
                format!("The check could not run. {why}").trim().into(),
            )]
        }
    }
}

fn show(store: &Store, goal: &Goal) -> Value {
    let (done, total) = goal.progress();
    let kept = goal.status != Status::Dropped;
    let mut actions = Vec::new();
    if kept {
        actions.push(json!({
            "label": "Rename",
            "argv": words(goal, "rename"),
            "edit": title(goal),
        }));
        actions.extend(pause_or_resume(goal));
        if goal.audit != Audit::Running {
            actions.push(json!({"label": "Check now", "argv": words(goal, "audit")}));
        }
    }
    if goal.status == Status::Active {
        actions.push(json!({
            "label": "Drop",
            "confirm": "Drop this goal",
            "argv": words(goal, "drop"),
        }));
    }
    actions.extend(open_chat(goal));
    let add = json!([{"label": "Add step", "argv": words(goal, "add"), "edit": ""}]);
    let mut page = json!({
        "version": 1,
        "title": title(goal),
        "about": format!("{}, {}", state(goal), count(goal)),
        "chat": goal.session,
        "actions": actions,
        "sections": [
            {"title": "Description", "text": goal.desc.replace('\n', "  \n")},
            {
                "title": "Steps",
                "rows": steps(goal, kept),
                "empty": "Gray has not written the steps yet.",
                "actions": if kept { add } else { json!([]) },
            },
            {"title": "Last check", "rows": check_said(store, goal)},
        ],
    });
    if total > 0 {
        page["meter"] = json!([done, total]);
    }
    page
}

fn chat(store: &Store, session: &str) -> Value {
    let owned = |g: &Goal| !session.is_empty() && g.session == session && open(g);
    let Some(goal) = store.list().into_iter().find(owned) else {
        return json!({"version": 1, "strip": null});
    };
    let now = state(&goal);
    let step = match goal.next_open() {
        Some((_, step)) if now == "Working" => step.to_string(),
        _ => now,
    };
    let mut actions: Vec<Value> = pause_or_resume(&goal).into_iter().collect();
    actions.push(json!({"label": "Open goal", "page": words(&goal, "show")}));
    let (done, total) = goal.progress();
    let mut strip = json!({
        "icon": "target",
        "title": title(&goal),
        "count": count(&goal),
        "step": step,
        "actions": actions,
        "rows": steps(&goal, false),
    });
    if total > 0 {
        strip["meter"] = json!([done, total]);
    }
    json!({"version": 1, "strip": strip})
}

fn find(store: &Store, id: &str) -> anyhow::Result<Goal> {
    let found = store.list().into_iter().find(|g| g.id == id);
    found.ok_or_else(|| anyhow::anyhow!("That goal is gone"))
}

fn change(store: &Store, id: &str, to: impl FnOnce(&mut Goal)) -> anyhow::Result<()> {
    let mut goal = find(store, id)?;
    anyhow::ensure!(goal.status != Status::Dropped, "That goal was dropped");
    store.update(&mut goal, |g| {
        to(g);
        g.claim_blocked = false;
        if g.status == Status::Done && !g.open().is_empty() {
            g.status = Status::Active;
            g.audit = Audit::None;
        }
        let (done, total) = g.progress();
        g.seen = format!("{done}/{total}");
    })
}

fn step(goal: &Goal, n: &str) -> anyhow::Result<usize> {
    n.parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .filter(|at| *at < goal.items.len())
        .ok_or_else(|| anyhow::anyhow!("That step is gone"))
}

fn line(text: &str) -> anyhow::Result<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    anyhow::ensure!(!text.is_empty(), "Write something first");
    Ok(text)
}

pub fn run(argv: &[String]) -> anyhow::Result<()> {
    let store = Store::new(&gray_home()?)?;
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    match words[..] {
        [] => println!("{}", list(&store)),
        ["start"] => println!("/goal"),
        ["show", id] => println!("{}", show(&store, &find(&store, id)?)),
        ["chat"] => {
            let session = std::env::var("GRAY_SESSION_ID").unwrap_or_default();
            println!("{}", chat(&store, &session));
        }
        ["drop", id] => {
            let mut goal = find(&store, id)?;
            store.update(&mut goal, |g| g.status = Status::Dropped)?;
        }
        ["pause", id] => {
            cli::pause(&store, Some(id), "")?;
        }
        ["resume", id] => {
            cli::resume(&store, Some(id), "")?;
        }
        ["audit", id] => {
            let goal = find(&store, id)?;
            let cwd = match goal.cwd.as_str() {
                "" => std::env::current_dir()?,
                cwd => cwd.into(),
            };
            audit::kickoff(&store, &goal, &cwd, &goal.session)?;
        }
        ["rename", id, text] => {
            let text = line(text)?;
            change(&store, id, |g| g.title = text)?;
        }
        ["add", id, text] => {
            let text = line(text)?;
            change(&store, id, |g| {
                g.items.push(Item {
                    checked: false,
                    text,
                })
            })?;
        }
        ["edit", id, n, text] => {
            let (at, text) = (step(&find(&store, id)?, n)?, line(text)?);
            change(&store, id, |g| g.items[at].text = text)?;
        }
        [verb @ ("tick" | "untick" | "remove" | "up" | "down"), id, n] => {
            let goal = find(&store, id)?;
            let at = step(&goal, n)?;
            let last = goal.items.len() - 1;
            change(&store, id, |g| match verb {
                "tick" => g.items[at].checked = true,
                "untick" => g.items[at].checked = false,
                "remove" => {
                    g.items.remove(at);
                }
                "up" => g.items.swap(at, at.saturating_sub(1)),
                _ => g.items.swap(at, (at + 1).min(last)),
            })?;
        }
        _ => anyhow::bail!("unknown goal page command"),
    }
    Ok(())
}
