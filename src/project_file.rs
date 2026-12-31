//! `freeway.toml`: a project's services in one file, to keep beside the code.
//! `config pull` writes it from what the server has, `config plan` says what
//! would change on the server to match it, and `config apply` does that.
//!
//! What the file leaves out of a service it names is set back to its default,
//! except where that loses something: variables, domains, schedules and the
//! volume's place stay unless `--remove` is given. Services the file does not
//! name are never touched, as deleting one deletes its data.

use crate::cli::{random_secret, watch, Ctx};
use crate::server::db::SHARED;
use crate::{model::*, say};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, path::Path};

pub const FILE: &str = "freeway.toml";

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct File {
    /// Variables that every service can refer to as ${{shared.KEY}}.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    shared: BTreeMap<String, Variable>,
    #[serde(default)]
    services: BTreeMap<String, Wanted>,
}

/// A service as the file has it. The settings are named as the flags of
/// `freeway set` are.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
#[serde(deny_unknown_fields, rename_all = "kebab-case", default)]
struct Wanted {
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dockerfile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    healthcheck: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpus: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replicas: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tcp_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sleep_after: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deploy_on_push: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    domains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<BackupTimes>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    variables: BTreeMap<String, Variable>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    crons: Vec<Timed>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct BackupTimes {
    schedule: String,
    #[serde(default = "a_week")]
    keep: u32,
}

fn a_week() -> u32 {
    7
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
struct Timed {
    schedule: String,
    command: String,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(untagged)]
enum Variable {
    Text(String),
    Kept(Kept),
}

/// A value that is on the server and not in the file.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
#[serde(rename_all = "lowercase")]
enum Kept {
    /// Set by someone with `freeway variables set`.
    Keep(bool),
    /// Made up if there is none yet: a password.
    Generate(bool),
}

/// What the server has for one service.
#[derive(Default)]
struct Now {
    service: Option<Service>,
    deployed: bool,
    variables: BTreeMap<String, String>,
    domains: Vec<Domain>,
    crons: Vec<Cron>,
    backup: Option<BackupSchedule>,
}

/// What to do to one service, and the same in words.
#[derive(Default, Debug)]
struct Plan {
    name: String,
    id: Option<String>,
    /// Settings, as the API takes them.
    settings: Map<String, Value>,
    set: BTreeMap<String, String>,
    unset: Vec<String>,
    /// API paths of what is deleted.
    drop: Vec<String>,
    domains: Vec<String>,
    crons: Vec<Timed>,
    backup: Option<BackupTimes>,
    drop_backup: bool,
    deploy: bool,
    changes: Vec<String>,
    /// What is left alone, or needs a person.
    notes: Vec<String>,
}

/// Each setting: its name in the file, its name in the API, and what the API
/// takes for "none".
const SETTINGS: [(&str, &str, Empty); 18] = [
    ("image", "image", Empty::Text),
    ("repo", "repo", Empty::Text),
    ("branch", "branch", Empty::Text),
    ("root", "root", Empty::Text),
    ("dockerfile", "dockerfile", Empty::Text),
    ("start", "start_command", Empty::Text),
    ("build", "build_command", Empty::Text),
    ("port", "port", Empty::Number),
    ("healthcheck", "healthcheck_path", Empty::Text),
    ("volume", "volume_path", Empty::Text),
    ("memory", "memory_mb", Empty::Number),
    ("cpus", "cpu_milli", Empty::Number),
    ("replicas", "replicas", Empty::Number),
    ("tcp-port", "tcp_port", Empty::Number),
    ("sleep-after", "sleep_after", Empty::Number),
    ("deploy-on-push", "deploy_on_push", Empty::True),
    ("worker", "worker", Empty::False),
    ("restart", "restart", Empty::Text),
];

#[derive(Clone, Copy)]
enum Empty {
    Text,
    Number,
    True,
    False,
}

impl Empty {
    fn value(self) -> Value {
        match self {
            Empty::Text => json!(""),
            Empty::Number => json!(0),
            Empty::True => json!(true),
            Empty::False => json!(false),
        }
    }
}

/// These work without a deploy.
const AT_ONCE: [&str; 3] = ["tcp-port", "sleep-after", "deploy-on-push"];

impl Wanted {
    /// A service's settings as the file would say them.
    fn of(svc: &Service) -> Self {
        Wanted {
            image: svc.image.clone(),
            repo: svc.repo.clone(),
            branch: svc.branch.clone(),
            root: svc.root.clone(),
            dockerfile: svc.dockerfile.clone(),
            start: svc.start_command.clone(),
            build: svc.build_command.clone(),
            port: svc.port,
            healthcheck: svc.healthcheck_path.clone(),
            volume: svc.volume_path.clone(),
            memory: svc.memory_mb,
            cpus: svc.cpu_milli.map(|m| f64::from(m) / 1000.0),
            replicas: svc.replicas,
            tcp_port: svc.tcp_port,
            sleep_after: svc.sleep_after,
            deploy_on_push: svc.deploy_on_push,
            worker: svc.worker,
            restart: svc.restart.clone(),
            ..Wanted::default()
        }
    }

    /// The settings that are not at their default, in the API's units.
    fn settings(&self) -> Map<String, Value> {
        let all = serde_json::to_value(self).unwrap_or_default();
        let mut found = Map::new();
        for (name, _, empty) in SETTINGS {
            let value = match name {
                "cpus" => json!(self
                    .cpus
                    .map(|c| (c.clamp(0.0, 4096.0) * 1000.0).round() as u32)),
                "replicas" => json!(self.replicas.filter(|n| *n > 1)),
                "restart" => json!(self.restart.as_ref().filter(|how| *how != "always")),
                // As the server keeps them.
                "root" => json!(self.root.as_ref().map(|p| p.trim_matches('/'))),
                "dockerfile" => json!(self.dockerfile.as_ref().map(|p| p.trim_matches('/'))),
                name => all[name].clone(),
            };
            if !value.is_null() && value != empty.value() {
                found.insert(name.into(), value);
            }
        }
        found
    }
}

fn plan(name: &str, wanted: &Wanted, now: &Now, remove: bool) -> Plan {
    let mut p = Plan {
        name: name.into(),
        id: now.service.as_ref().map(|s| s.id.clone()),
        ..Plan::default()
    };
    let asked = wanted.settings();
    let have = now.service.as_ref().map(Wanted::of).unwrap_or_default();
    let have = have.settings();
    let leftover = |p: &mut Plan, what: String| p.leftover(remove, what);

    for (setting, field, empty) in SETTINGS {
        let (old, new) = (have.get(setting), asked.get(setting));
        if old == new {
            continue;
        }
        if setting == "volume" && new.is_none() {
            // The data would seem gone, though it is kept.
            if !leftover(&mut p, "the volume".into()) {
                continue;
            }
        } else {
            let show = |v: Option<&Value>| match (v, setting) {
                (None, _) => "(none)".to_string(),
                (Some(v), "cpus") => (v.as_f64().unwrap_or(0.0) / 1000.0).to_string(),
                (Some(v), _) => v.to_string(),
            };
            p.changes.push(match p.id {
                Some(_) => format!("{setting}: {} -> {}", show(old), show(new)),
                None => format!("{setting}: {}", show(new)),
            });
        }
        p.settings
            .insert(field.into(), new.cloned().unwrap_or(empty.value()));
        p.deploy |= !AT_ONCE.contains(&setting);
    }

    let command = format!("freeway -s {name} variables");
    p.variables(&wanted.variables, &now.variables, remove, &command);
    p.deploy |= !p.set.is_empty() || !p.unset.is_empty();

    for host in &wanted.domains {
        if !now
            .domains
            .iter()
            .any(|d| d.host.eq_ignore_ascii_case(host))
        {
            p.changes.push(format!("domain {host}: new"));
            p.domains.push(host.clone());
        }
    }
    for d in &now.domains {
        if !wanted
            .domains
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&d.host))
            && leftover(&mut p, format!("domain {}", d.host))
        {
            p.drop.push(format!("/domains/{}", d.id));
        }
    }

    let same = |c: &Cron, t: &Timed| c.schedule == t.schedule && c.command == t.command;
    for t in &wanted.crons {
        if !now.crons.iter().any(|c| same(c, t)) {
            let line = format!("cron {} {}: new", t.schedule, t.command);
            p.changes.push(line);
            p.crons.push(t.clone());
        }
    }
    for c in &now.crons {
        if !wanted.crons.iter().any(|t| same(c, t))
            && leftover(&mut p, format!("cron {} {}", c.schedule, c.command))
        {
            p.drop.push(format!("/crons/{}", c.id));
        }
    }

    let have = now.backup.as_ref().map(|b| BackupTimes {
        schedule: b.schedule.clone(),
        keep: b.keep,
    });
    match &wanted.backup {
        Some(b) if have.as_ref() != Some(b) => {
            let line = format!("backup: {}, keeping {}", b.schedule, b.keep);
            p.changes.push(line);
            p.backup = Some(b.clone());
        }
        None if have.is_some() => {
            p.drop_backup = leftover(&mut p, "the backup schedule".into());
        }
        _ => {}
    }
    // Without code or an image there is nothing to deploy yet.
    p.deploy &= asked.contains_key("image") || asked.contains_key("repo") || now.deployed;
    p
}

/// What to do to the variables all services can refer to.
fn plan_shared(
    wanted: &BTreeMap<String, Variable>,
    now: &BTreeMap<String, String>,
    remove: bool,
) -> Plan {
    let mut p = Plan {
        name: "shared variables".into(),
        id: Some(String::new()),
        ..Plan::default()
    };
    p.variables(wanted, now, remove, "freeway variables --shared");
    p
}

impl Plan {
    /// Something the server has and the file does not. Says so, and returns
    /// whether it is to go.
    fn leftover(&mut self, remove: bool, what: String) -> bool {
        if remove {
            self.changes.push(format!("{what}: removed"));
        } else {
            self.notes.push(format!(
                "{what} is not in the file and stays; --remove removes it"
            ));
        }
        remove
    }

    /// `command` is what sets such a variable by hand.
    fn variables(
        &mut self,
        wanted: &BTreeMap<String, Variable>,
        now: &BTreeMap<String, String>,
        remove: bool,
        command: &str,
    ) {
        for (key, value) in wanted {
            let old = now.get(key);
            let new = match (value, old) {
                (Variable::Text(new), old) if old != Some(new) => new.clone(),
                (Variable::Kept(Kept::Generate(true)), None) => random_secret(),
                (Variable::Kept(_), None) => {
                    self.notes.push(format!(
                        "variable {key} has no value yet: {command} set {key}=..."
                    ));
                    continue;
                }
                _ => continue,
            };
            // Never the value: a plan is read in terminals and in CI logs.
            let how = if old.is_some() { "changed" } else { "new" };
            self.changes.push(format!("variable {key}: {how}"));
            self.set.insert(key.clone(), new);
        }
        for key in now.keys() {
            if !wanted.contains_key(key) && self.leftover(remove, format!("variable {key}")) {
                self.unset.push(key.clone());
            }
        }
    }

    /// Deploy a service whose variables refer to a shared one that changes.
    fn follow_shared(&mut self, shared: &Plan, wanted: &Wanted, now: &Now) {
        let changed = shared.set.keys().chain(&shared.unset);
        let texts = wanted.variables.values().filter_map(|v| match v {
            Variable::Text(t) => Some(t),
            Variable::Kept(_) => None,
        });
        let texts: Vec<_> = texts.chain(now.variables.values()).collect();
        for key in changed {
            // As the server finds them: with or without spaces.
            let at = |t: &&String| {
                t.split("${{").skip(1).any(|r| {
                    let name = r.split("}}").next().and_then(|r| r.split_once('.'));
                    name.is_some_and(|(s, k)| s.trim() == SHARED && k.trim() == key)
                })
            };
            if now.deployed && texts.iter().any(at) {
                self.changes.push(format!("shared variable {key} changes"));
                self.deploy = true;
            }
        }
    }

    fn changes_nothing(&self) -> bool {
        self.id.is_some() && self.changes.is_empty()
    }

    fn lines(&self) -> Vec<String> {
        let mut lines = vec![match (&self.id, self.changes.is_empty()) {
            (None, _) => format!("+ {} (new)", self.name),
            (_, true) => format!("  {} (no change)", self.name),
            _ => format!("~ {}", self.name),
        }];
        lines.extend(self.changes.iter().map(|c| format!("    {c}")));
        lines.extend(self.notes.iter().map(|n| format!("  ! {n}")));
        lines
    }
}

fn read(path: &Path) -> Result<File> {
    let shown = path.display();
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {shown}: `freeway config pull` writes one"))?;
    toml::from_str(&text).with_context(|| format!("{shown} is not right"))
}

fn now(ctx: &Ctx, status: ServiceStatus) -> Result<Now> {
    let base = format!("/services/{}", status.service.id);
    let q = ctx.q();
    Ok(Now {
        deployed: status.active.is_some(),
        variables: ctx.client.get(&format!("{base}/variables{q}"))?,
        crons: ctx.client.get(&format!("{base}/crons{q}"))?,
        backup: ctx.client.get(&format!("{base}/backups/schedule{q}"))?,
        domains: status.domains,
        service: Some(status.service),
    })
}

fn services(ctx: &Ctx) -> Result<Vec<ServiceStatus>> {
    let path = format!("/projects/{}{}", ctx.link.project, ctx.q());
    let detail: ProjectDetail = ctx.client.get(&path)?;
    Ok(detail.services)
}

fn shared_path(ctx: &Ctx) -> String {
    format!("/projects/{}/variables{}", ctx.link.project, ctx.q())
}

/// Compare the file with the server and say what differs.
fn compare(ctx: &Ctx, file: &File, remove: bool) -> Result<(Plan, Vec<Plan>)> {
    let mut have = services(ctx)?;
    let shared = plan_shared(&file.shared, &ctx.client.get(&shared_path(ctx))?, remove);
    let mut plans = Vec::new();
    for (name, wanted) in &file.services {
        let found = have.iter().position(|s| s.service.name == *name);
        let now = match found {
            Some(at) => now(ctx, have.swap_remove(at))?,
            None => Now::default(),
        };
        let mut p = plan(name, wanted, &now, remove);
        p.follow_shared(&shared, wanted, &now);
        plans.push(p);
    }
    say!("Environment {}", ctx.env);
    let any = !shared.changes_nothing() || !shared.notes.is_empty() || !file.shared.is_empty();
    for p in any.then_some(&shared).into_iter().chain(&plans) {
        for line in p.lines() {
            say!("{line}");
        }
    }
    have.sort_by(|a, b| a.service.name.cmp(&b.service.name));
    for s in have {
        say!("  {} (not in the file, left alone)", s.service.name);
    }
    Ok((shared, plans))
}

/// Show what `apply` would do. Returns whether that is anything.
pub fn show(ctx: &Ctx, path: &Path, remove: bool) -> Result<bool> {
    let (shared, plans) = compare(ctx, &read(path)?, remove)?;
    let changes = !plans.iter().chain([&shared]).all(Plan::changes_nothing);
    if changes {
        say!("Nothing was changed. `freeway config apply --yes` does this.");
    } else {
        say!("The server matches the file.");
    }
    Ok(changes)
}

pub fn apply(ctx: &Ctx, path: &Path, remove: bool, yes: bool, no_deploy: bool) -> Result<()> {
    if !yes {
        show(ctx, path, remove)?;
        return Ok(());
    }
    let file = read(path)?;
    let (shared, plans) = compare(ctx, &file, remove)?;
    if !shared.changes_nothing() {
        let body = json!({ "set": shared.set, "unset": shared.unset });
        let _: Value = ctx.client.put(&shared_path(ctx), &body)?;
        say!("The shared variables are saved.");
    }
    let order = in_order(&file.services);
    let mut to_deploy = Vec::new();
    for p in plans.iter().filter(|p| !p.changes_nothing()) {
        let id = carry_out(ctx, p).with_context(|| {
            format!(
                "{} is only partly changed; what was done stays, and applying again does the rest",
                p.name
            )
        })?;
        say!("{} is saved.", p.name);
        if p.deploy {
            to_deploy.push((p.name.as_str(), id));
        }
    }
    // Once all are saved, as one can refer to another's variables.
    to_deploy.sort_by_key(|(name, _)| order.iter().position(|n| n == name));
    for (name, id) in to_deploy {
        if no_deploy {
            say!("{name} takes this up on its next deploy: freeway -s {name} deploy");
            continue;
        }
        say!("Deploying {name}");
        let path = format!("/services/{id}/deploy{}", ctx.q());
        let dep: Deployment = ctx.client.post(&path, &json!({}))?;
        watch(ctx, &dep, false).with_context(|| format!("{name} was not deployed"))?;
    }
    say!("The server matches the file.");
    Ok(())
}

/// The services in the order to deploy them: one that another's variables
/// refer to comes before it, as a database does before the app that opens it.
fn in_order<'a>(services: &'a BTreeMap<String, Wanted>) -> Vec<&'a str> {
    let refers = |w: &Wanted, to: &str| {
        let start = format!("${{{{{to}.");
        w.variables
            .values()
            .any(|v| matches!(v, Variable::Text(t) if t.contains(&start)))
    };
    let mut left: Vec<&'a str> = services.keys().map(String::as_str).collect();
    let mut order = Vec::new();
    while !left.is_empty() {
        let free = left.iter().position(|name| {
            let waits_for = |other: &&str| other != name && refers(&services[*name], other);
            !left.iter().any(waits_for)
        });
        // Two that refer to each other: either can be first.
        order.push(left.remove(free.unwrap_or(0)));
    }
    order
}

fn carry_out(ctx: &Ctx, p: &Plan) -> Result<String> {
    let (c, q) = (&ctx.client, ctx.q());
    let mut settings = p.settings.clone();
    let id = match &p.id {
        Some(id) => {
            if !settings.is_empty() {
                let _: Service = c.patch(&format!("/services/{id}"), &json!(settings))?;
            }
            id.clone()
        }
        None => {
            settings.insert("name".into(), json!(p.name));
            let path = format!("/projects/{}/services", ctx.link.project);
            let made: Service = c.post(&path, &json!(settings))?;
            made.id
        }
    };
    let base = format!("/services/{id}");
    if !p.set.is_empty() || !p.unset.is_empty() {
        let body = json!({ "set": p.set, "unset": p.unset });
        let _: Value = c.put(&format!("{base}/variables{q}"), &body)?;
    }
    for path in &p.drop {
        let _: Value = c.delete(path)?;
    }
    for host in &p.domains {
        let _: Domain = c.post(&format!("{base}/domains{q}"), &json!({ "host": host }))?;
    }
    for timed in &p.crons {
        let _: Cron = c.post(&format!("{base}/crons{q}"), &json!(timed))?;
    }
    let backups = format!("{base}/backups/schedule{q}");
    if let Some(times) = &p.backup {
        let _: BackupSchedule = c.put(&backups, &json!(times))?;
    } else if p.drop_backup {
        let _: Value = c.delete(&backups)?;
    }
    Ok(id)
}

/// A value that only points at another variable gives nothing away.
fn only_a_reference(value: &str) -> bool {
    let inside = value.strip_prefix("${{").and_then(|v| v.strip_suffix("}}"));
    inside.is_some_and(|v| !v.contains(['{', '}']))
}

fn as_file(now: &Now) -> Wanted {
    let mut w = now.service.as_ref().map(Wanted::of).unwrap_or_default();
    w.domains = now.domains.iter().map(|d| d.host.clone()).collect();
    w.crons = now
        .crons
        .iter()
        .map(|c| Timed {
            schedule: c.schedule.clone(),
            command: c.command.clone(),
        })
        .collect();
    w.backup = now.backup.as_ref().map(|b| BackupTimes {
        schedule: b.schedule.clone(),
        keep: b.keep,
    });
    w.variables = without_values(&now.variables);
    w
}

fn without_values(variables: &BTreeMap<String, String>) -> BTreeMap<String, Variable> {
    let shown = |value: &String| match only_a_reference(value) {
        true => Variable::Text(value.clone()),
        false => Variable::Kept(Kept::Keep(true)),
    };
    let each = variables.iter().map(|(k, v)| (k.clone(), shown(v)));
    each.collect()
}

const HEADER: &str = "\
# The services of this project. `freeway config plan` shows what would change on
# the server to match this file, and `freeway config apply --yes` changes it.
# Settings are named as the flags of `freeway set` are.
# A variable is a text, or { keep = true } for a value that is only on the
# server, or { generate = true } for a password made up when there is none.
# Those under [shared] are for all services, which refer to them as
# ${{shared.KEY}}.
";

pub fn pull(ctx: &Ctx, path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} is already there: --force writes over it",
            path.display()
        );
    }
    let shared: BTreeMap<String, String> = ctx.client.get(&shared_path(ctx))?;
    let mut file = File {
        // A reference in one of these is not looked up: it is a text like any.
        shared: shared
            .into_keys()
            .map(|key| (key, Variable::Kept(Kept::Keep(true))))
            .collect(),
        ..File::default()
    };
    for status in services(ctx)? {
        let name = status.service.name.clone();
        file.services.insert(name, as_file(&now(ctx, status)?));
    }
    let text = format!("{HEADER}\n{}", toml::to_string(&file)?);
    std::fs::write(path, text).with_context(|| format!("could not write {}", path.display()))?;
    say!(
        "Wrote {} services to {}. Values of variables are not in it.",
        file.services.len(),
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(text: &str) -> Wanted {
        toml::from_str(text).unwrap()
    }

    fn service(settings: Value) -> Service {
        let mut all = json!({ "id": "s1", "project_id": "p", "name": "web", "created_at": 0 });
        for (k, v) in settings.as_object().unwrap() {
            all[k] = v.clone();
        }
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn a_shared_variable_that_changes_deploys_who_refers_to_it() {
        let file: File = toml::from_str(
            "[shared]\nKEY = 'new'\nSAME = 'x'\nPW = { generate = true }\n[services.web]\n",
        )
        .unwrap();
        let have = [("KEY", "old"), ("SAME", "x"), ("OLD", "y")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        let shared = plan_shared(&file.shared, &have, false);
        assert_eq!(shared.set["KEY"], "new");
        assert!(shared.set["PW"].len() >= 32 && !shared.set.contains_key("SAME"));
        assert!(shared.unset.is_empty() && shared.notes[0].contains("OLD"));
        assert!(!shared.lines().concat().contains("new\""));
        assert_eq!(plan_shared(&file.shared, &have, true).unset, ["OLD"]);

        let deploys = |value: &str, deployed: bool| {
            let mut now = full();
            now.deployed = deployed;
            now.variables = [("K".to_string(), value.to_string())].into();
            let wanted = as_file(&now);
            let mut p = plan("web", &wanted, &now, false);
            assert!(p.changes_nothing(), "{:?}", p.changes);
            p.follow_shared(&shared, &wanted, &now);
            p.deploy && !p.changes_nothing()
        };
        assert!(deploys("a ${{ shared.KEY }} b", true));
        assert!(!deploys("${{shared.KEY}}", false), "nothing runs yet");
        for other in [
            "${{shared.SAME}}",
            "${{db.KEY}}",
            "shared.KEY",
            "${{shared.KEYS}}",
        ] {
            assert!(!deploys(other, true), "{other}");
        }
    }

    fn full() -> Now {
        let cron = json!({ "id": "c1", "service_id": "s1", "environment_id": "e",
            "schedule": "0 3 * * *", "command": "clean", "last_run": null, "last_ok": null });
        let domain =
            json!({ "id": "d1", "service_id": "s1", "environment_id": "e", "host": "a.example" });
        let backup = json!({ "service_id": "s1", "environment_id": "e",
            "schedule": "0 4 * * *", "keep": 3, "last_run": 0 });
        Now {
            service: Some(service(json!({
                "image": "app:1", "start_command": "run", "port": 80, "volume_path": "/data",
                "cpu_milli": 500, "memory_mb": 256, "tcp_port": 5432, "deploy_on_push": false
            }))),
            deployed: true,
            variables: [("KEY", "hidden"), ("DB", "${{db.URL}}")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
            domains: vec![serde_json::from_value(domain).unwrap()],
            crons: vec![serde_json::from_value(cron).unwrap()],
            backup: Some(serde_json::from_value(backup).unwrap()),
        }
    }

    #[test]
    fn what_was_pulled_changes_nothing_and_holds_no_secret() {
        let now = full();
        let file = File {
            services: [("web".to_string(), as_file(&now))].into(),
            ..File::default()
        };
        let text = toml::to_string(&file).unwrap();
        assert!(!text.contains("hidden"), "{text}");
        assert!(text.contains("DB = \"${{db.URL}}\""), "{text}");
        assert!(text.contains("cpus = 0.5"), "{text}");
        let back: File = toml::from_str(&text).unwrap();
        assert_eq!(back, file);
        for remove in [false, true] {
            let p = plan("web", &back.services["web"], &now, remove);
            assert!(p.changes_nothing() && !p.deploy, "{p:?}");
            assert_eq!(p.lines(), ["  web (no change)"]);
        }
        for secret in ["x${{db.URL}}", "${{a.B}}:pw@${{c.D}}", "${{a.B}", "pw"] {
            assert!(!only_a_reference(secret), "{secret}");
        }
    }

    #[test]
    fn what_the_file_leaves_out_is_only_removed_when_asked() {
        let now = full();
        let file = wanted("image = \"app:1\"");
        let p = plan("web", &file, &now, false);
        // Plain settings go back to their defaults.
        assert_eq!(p.settings["start_command"], "");
        assert_eq!(p.settings["cpu_milli"], 0);
        assert_eq!(p.settings["deploy_on_push"], true);
        assert!(!p.settings.contains_key("volume_path"));
        assert!(p.unset.is_empty() && p.drop.is_empty() && !p.drop_backup);
        assert_eq!(p.notes.len(), 6, "{:?}", p.notes);
        assert!(p.lines().contains(&"    cpus: 0.5 -> (none)".to_string()));

        let p = plan("web", &file, &now, true);
        assert_eq!(p.settings["volume_path"], "");
        assert_eq!(p.unset, ["DB", "KEY"]);
        assert_eq!(p.drop, ["/domains/d1", "/crons/c1"]);
        assert!(p.drop_backup && p.deploy && p.notes.is_empty());
    }

    #[test]
    fn a_plan_never_shows_a_variables_value() {
        let file = wanted(
            "image = \"app:1\"\n[variables]\nKEY = \"s3cret\"\nNEW = \"s3cret\"\n\
             PW = { generate = true }\nTOKEN = { keep = true }\nDB = { generate = true }",
        );
        let p = plan("web", &file, &full(), false);
        assert_eq!(p.set["KEY"], "s3cret");
        assert_eq!(p.set["PW"].len(), 32);
        assert!(!p.set.contains_key("DB"), "what is there is kept");
        let said = p.lines().join("\n");
        assert!(said.contains("variable KEY: changed"), "{said}");
        assert!(said.contains("variable NEW: new"), "{said}");
        assert!(said.contains("TOKEN has no value yet"), "{said}");
        assert!(!said.contains("s3cret") && !said.contains(&p.set["PW"]));
    }

    #[test]
    fn a_new_service_and_what_needs_a_deploy() {
        let file = wanted(
            "image = \"db:1\"\nreplicas = 1\ndomains = [\"b.example\"]\n\
             backup = { schedule = \"0 1 * * *\" }\n\
             crons = [{ schedule = \"0 2 * * *\", command = \"x\" }]",
        );
        let p = plan("db", &file, &Now::default(), false);
        assert!(!p.changes_nothing() && p.deploy);
        assert_eq!(p.lines()[0], "+ db (new)");
        assert_eq!(p.lines()[1], "    image: \"db:1\"");
        assert!(
            !p.settings.contains_key("replicas"),
            "one copy is the default"
        );
        assert_eq!(p.domains, ["b.example"]);
        let slashed = wanted("root = \"/apps/web\"\ndockerfile = \"/docker/api\"").settings();
        assert_eq!(slashed["root"], "apps/web");
        assert_eq!(slashed["dockerfile"], "docker/api");
        assert_eq!(p.crons.len(), 1);
        assert_eq!(p.backup.unwrap().keep, 7);
        // One with nothing in it is still made, and cannot be deployed yet.
        let p = plan("web", &Wanted::default(), &Now::default(), false);
        assert!(!p.changes_nothing() && !p.deploy);

        // A public port works without a deploy.
        let mut now = full();
        let mut file = as_file(&now);
        file.tcp_port = Some(6000);
        let p = plan("web", &file, &now, false);
        assert!(!p.changes_nothing() && !p.deploy, "{p:?}");
        // Code sent from a folder is deployed again only if it was once.
        now.service = Some(service(json!({ "port": 80 })));
        file = as_file(&now);
        file.port = Some(81);
        assert!(plan("web", &file, &now, false).deploy);
        now.deployed = false;
        assert!(!plan("web", &file, &now, false).deploy);
    }

    #[test]
    fn what_others_refer_to_is_deployed_first() {
        let order = |text: &str| {
            let file: File = toml::from_str(text).unwrap();
            let names = in_order(&file.services);
            names.iter().map(|n| n.to_string()).collect::<Vec<_>>()
        };
        let text = "[services.api.variables]\nA = \"x${{db.URL}}\"\nB = \"${{api.C}}\"\n\
                    [services.app.variables]\nA = \"${{api.URL}}\"\n\
                    [services.db]\n[services.d]\n";
        assert_eq!(order(text), ["d", "db", "api", "app"]);
        let circle = "[services.a.variables]\nX = \"${{b.X}}\"\n\
                      [services.b.variables]\nX = \"${{a.X}}\"\n";
        assert_eq!(order(circle), ["a", "b"]);
    }

    #[test]
    fn a_mistake_in_the_file_is_an_error() {
        for wrong in [
            "imag = \"x\"",
            "port = \"80\"",
            "[variables]\nA = { kep = true }",
            "[variables]\nA = 5",
            "crons = [{ schedule = \"x\" }]",
        ] {
            assert!(toml::from_str::<Wanted>(wrong).is_err(), "{wrong}");
        }
        assert!(toml::from_str::<File>("[service.web]").is_err());
        let gone = read(Path::new("no-such-folder/freeway.toml"));
        assert!(format!("{:#}", gone.unwrap_err()).contains("config pull"));
    }
}
