use serde_json::{Value, json};

use super::{Audit, Goal, Status, Store, gray_home};

const RECENT_DAYS: i64 = 14;
const LISTED: usize = 30;

pub fn declared() -> Value {
    json!({
        "id": "goals",
        "title": "Goals",
        "description": "Goals Gray keeps working on until they are done",
        "icon": "chart",
        "argv": ["goal", "page"],
    })
}

fn quiet_days(goal: &Goal) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&goal.updated)
        .map(|at| (chrono::Utc::now() - at.to_utc()).num_days())
        .unwrap_or(i64::MAX)
}

fn row(goal: &Goal) -> Value {
    let (done, total) = goal.progress();
    let mut detail = Vec::new();
    if total > 0 {
        detail.push(format!("{done} of {total} done"));
    }
    let active = goal.status == Status::Active;
    if active {
        if let Some((_, next)) = goal.next_open() {
            let next: String = next.chars().take(90).collect();
            detail.push(format!("next: {next}"));
        }
        if !goal.waiting.is_empty() {
            detail.push(format!("waiting on {}", goal.waiting));
        }
        if goal.paused {
            detail.push("paused".into());
        }
    }
    match goal.audit {
        Audit::Running => detail.push("being checked".into()),
        Audit::Fail => detail.push("did not pass its check".into()),
        Audit::Error => detail.push("its check could not run".into()),
        _ => {}
    }
    detail.push(match quiet_days(goal) {
        0 => "touched today".into(),
        1 => "touched yesterday".into(),
        i64::MAX => "never touched".into(),
        n => format!("touched {n} days ago"),
    });
    let mut actions = Vec::new();
    if !goal.session.is_empty() {
        actions.push(json!({"label": "Open chat", "session": goal.session}));
    }
    if active {
        actions.push(json!({
            "label": "Drop",
            "confirm": "Drop this goal",
            "argv": ["goal", "page", "drop", goal.id],
        }));
    }
    let title = match goal.title.trim() {
        "" => goal.id.as_str(),
        title => title,
    };
    json!({
        "id": goal.id,
        "title": title,
        "detail": detail.join(" · "),
        "tone": if matches!(goal.audit, Audit::Fail | Audit::Error) { "warn" } else { "" },
        "actions": actions,
    })
}

fn page(store: &Store) -> Value {
    let goals = store.list();
    let rows = |pick: &dyn Fn(&Goal) -> bool| -> Vec<Value> {
        let picked = goals.iter().filter(|g| pick(g));
        picked.take(LISTED).map(row).collect()
    };
    let active = |g: &Goal| g.status == Status::Active;
    let recent = |g: &Goal| quiet_days(g) <= RECENT_DAYS;
    json!({
        "version": 1,
        "about": "Gray keeps working on a goal until every step is done and checked.",
        "actions": [{"label": "New goal", "draft": "/goal "}],
        "sections": [
            {
                "title": "Active",
                "rows": rows(&|g| active(g) && recent(g)),
                "empty": "No goal has moved in the last two weeks.",
            },
            {"title": "Gone quiet", "rows": rows(&|g| active(g) && !recent(g))},
            {
                "title": "Finished lately",
                "rows": rows(&|g| g.status == Status::Done && recent(g)),
            },
        ],
    })
}

pub fn run(argv: &[String]) -> anyhow::Result<()> {
    let store = Store::new(&gray_home()?)?;
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    match words[..] {
        [] => println!("{}", page(&store)),
        ["drop", id] => {
            let goal = store.list().into_iter().find(|g| g.id == id);
            let Some(mut goal) = goal else {
                anyhow::bail!("That goal is gone");
            };
            store.update(&mut goal, |g| g.status = Status::Dropped)?;
        }
        _ => anyhow::bail!("usage: gray-tasks goal page [drop ID]"),
    }
    Ok(())
}
