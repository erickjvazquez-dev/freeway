//! SQLite storage. Every query is short, so one connection behind a mutex is enough.

use super::secrets::Cipher;
use crate::model::*;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Mutex, MutexGuard},
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

type R<T> = rusqlite::Result<T>;

pub struct Db(Mutex<Connection>, Cipher, StatusEvents);

/// The status of an event about a backup.
pub const BACKUP_FAILED: &str = "backup failed";

/// The statuses of events about a live deployment that went over one of its
/// project's limits.
pub const MEMORY_HIGH: &str = "memory high";
pub const CPU_HIGH: &str = "processor high";
pub const ERRORS_HIGH: &str = "errors high";
pub const SLOW: &str = "slow";

/// A deployment that has just failed or crashed: its id and the new status.
/// Or a backup that failed: its id and `BACKUP_FAILED`. Or a deployment over
/// a limit: its id, which limit, and how far; for the others that is stored.
pub type StatusEvent = (String, String, Option<String>);

/// Where those are sent. The receiving end waits here until someone takes it,
/// so what happens while the server is still starting is not lost.
struct StatusEvents {
    tx: UnboundedSender<StatusEvent>,
    rx: Mutex<Option<UnboundedReceiver<StatusEvent>>>,
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// What a token allows.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub role: String,
    /// The one project it is for; none means all.
    pub project: Option<String>,
    pub name: String,
    pub expires_at: Option<i64>,
}

impl Grant {
    pub fn ended(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }
}

/// How many of a project's activities are kept.
const ACTIVITY_KEPT: u32 = 5000;

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

const SCHEMA: &str = "
PRAGMA journal_mode=WAL;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS tokens(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL,
  role TEXT NOT NULL DEFAULT 'admin');
CREATE TABLE IF NOT EXISTS projects(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS environments(
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  name TEXT NOT NULL, UNIQUE(project_id, name));
CREATE TABLE IF NOT EXISTS services(
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  name TEXT NOT NULL, image TEXT, repo TEXT, branch TEXT, start_command TEXT, build_command TEXT,
  port INTEGER, healthcheck_path TEXT, volume_path TEXT, created_at INTEGER NOT NULL,
  UNIQUE(project_id, name));
CREATE TABLE IF NOT EXISTS variables(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  key TEXT NOT NULL, value TEXT NOT NULL, enc INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(service_id, environment_id, key));
CREATE TABLE IF NOT EXISTS shared_variables(
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  key TEXT NOT NULL, value TEXT NOT NULL,
  PRIMARY KEY(environment_id, key));
CREATE TABLE IF NOT EXISTS deployments(
  id TEXT PRIMARY KEY,
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  status TEXT NOT NULL, source TEXT NOT NULL, artifact TEXT, host_port INTEGER, error TEXT,
  created_at INTEGER NOT NULL, finished_at INTEGER);
CREATE INDEX IF NOT EXISTS deployments_by_service ON deployments(service_id, environment_id, created_at);
CREATE TABLE IF NOT EXISTS repo_heads(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  sha TEXT NOT NULL,
  PRIMARY KEY(service_id, environment_id));
CREATE TABLE IF NOT EXISTS env_branches(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  branch TEXT NOT NULL,
  PRIMARY KEY(service_id, environment_id));
CREATE TABLE IF NOT EXISTS usage(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, cpu REAL NOT NULL, memory INTEGER NOT NULL, memory_limit INTEGER NOT NULL,
  net_in INTEGER, net_out INTEGER, disk_read INTEGER, disk_write INTEGER);
CREATE INDEX IF NOT EXISTS usage_by_service ON usage(service_id, environment_id, at);
CREATE TABLE IF NOT EXISTS requests(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, requests INTEGER NOT NULL, client_errors INTEGER NOT NULL,
  server_errors INTEGER NOT NULL, total_us INTEGER NOT NULL, slowest_us INTEGER NOT NULL,
  times TEXT);
CREATE TABLE IF NOT EXISTS activity(
  id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, who TEXT NOT NULL,
  what TEXT NOT NULL, project_id TEXT, project TEXT, outcome TEXT);
CREATE INDEX IF NOT EXISTS activity_by_project ON activity(project_id, id);
CREATE INDEX IF NOT EXISTS requests_by_service ON requests(service_id, environment_id, at);
CREATE TABLE IF NOT EXISTS copies(
  deployment_id TEXT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
  n INTEGER NOT NULL, port INTEGER NOT NULL,
  PRIMARY KEY(deployment_id, n));
CREATE TABLE IF NOT EXISTS crons(
  id TEXT PRIMARY KEY,
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  schedule TEXT NOT NULL, command TEXT NOT NULL,
  last_run INTEGER, last_ok INTEGER, last_output TEXT);
CREATE TABLE IF NOT EXISTS backups(
  id TEXT PRIMARY KEY,
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL, size INTEGER NOT NULL DEFAULT 0,
  kind TEXT NOT NULL, state TEXT NOT NULL, error TEXT);
CREATE TABLE IF NOT EXISTS backup_schedules(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  schedule TEXT NOT NULL, keep INTEGER NOT NULL, last_run INTEGER NOT NULL,
  PRIMARY KEY(service_id, environment_id));
CREATE TABLE IF NOT EXISTS second_volumes(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  PRIMARY KEY(service_id, environment_id));
CREATE TABLE IF NOT EXISTS webhooks(
  service_id TEXT PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
  secret TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS previews(
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  branch TEXT NOT NULL, number INTEGER NOT NULL,
  PRIMARY KEY(service_id, environment_id));
CREATE TABLE IF NOT EXISTS domains(
  id TEXT PRIMARY KEY,
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  environment_id TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
  host TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS alerts(
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  url TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS alert_limits(
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  limits TEXT NOT NULL);
";

const SVC: &str = "id,project_id,name,image,repo,branch,start_command,build_command,port,healthcheck_path,volume_path,created_at,memory_mb,cpu_milli,replicas,tcp_port,sleep_after,deploy_on_push,root,dockerfile,worker,restart";
const BACKUP: &str = "id,service_id,environment_id,created_at,size,kind,state,error";
const DEP: &str =
    "id,service_id,environment_id,status,source,artifact,host_port,error,created_at,finished_at";

fn project_row(r: &Row) -> R<Project> {
    Ok(Project {
        id: r.get(0)?,
        name: r.get(1)?,
        created_at: r.get(2)?,
    })
}

fn env_row(r: &Row) -> R<Environment> {
    Ok(Environment {
        id: r.get(0)?,
        project_id: r.get(1)?,
        name: r.get(2)?,
    })
}

fn service_row(r: &Row) -> R<Service> {
    Ok(Service {
        id: r.get(0)?,
        project_id: r.get(1)?,
        name: r.get(2)?,
        image: r.get(3)?,
        repo: r.get(4)?,
        branch: r.get(5)?,
        start_command: r.get(6)?,
        build_command: r.get(7)?,
        port: r.get(8)?,
        healthcheck_path: r.get(9)?,
        volume_path: r.get(10)?,
        memory_mb: r.get(12)?,
        cpu_milli: r.get(13)?,
        replicas: r.get(14)?,
        tcp_port: r.get(15)?,
        sleep_after: r.get(16)?,
        deploy_on_push: r.get(17)?,
        root: r.get(18)?,
        dockerfile: r.get(19)?,
        worker: r.get(20)?,
        restart: r.get(21)?,
        created_at: r.get(11)?,
    })
}

fn deployment_row(r: &Row) -> R<Deployment> {
    Ok(Deployment {
        id: r.get(0)?,
        service_id: r.get(1)?,
        environment_id: r.get(2)?,
        status: r.get(3)?,
        source: r.get(4)?,
        artifact: r.get(5)?,
        host_port: r.get(6)?,
        error: r.get(7)?,
        created_at: r.get(8)?,
        finished_at: r.get(9)?,
    })
}

fn backup_row(r: &Row) -> R<Backup> {
    Ok(Backup {
        id: r.get(0)?,
        service_id: r.get(1)?,
        environment_id: r.get(2)?,
        created_at: r.get(3)?,
        size: r.get::<_, i64>(4)?.max(0) as u64,
        kind: r.get(5)?,
        state: r.get(6)?,
        error: r.get(7)?,
    })
}

fn cron_row(r: &Row) -> R<Cron> {
    Ok(Cron {
        id: r.get(0)?,
        service_id: r.get(1)?,
        environment_id: r.get(2)?,
        schedule: r.get(3)?,
        command: r.get(4)?,
        last_run: r.get(5)?,
        last_ok: r.get(6)?,
        last_output: r.get(7)?,
    })
}

fn domain_row(r: &Row) -> R<Domain> {
    Ok(Domain {
        id: r.get(0)?,
        service_id: r.get(1)?,
        environment_id: r.get(2)?,
        host: r.get(3)?,
        url: String::new(),
    })
}

/// The name shared variables are referred to by, in the place of a service's.
pub const SHARED: &str = "shared";

/// What a sealed variable is bound to: it only opens for this exact row.
fn var_context(service_id: &str, env_id: &str, key: &str) -> String {
    format!("{service_id}/{env_id}/{key}")
}

impl Db {
    pub fn open(path: &Path, cipher: Cipher) -> R<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        // Databases made before variables were encrypted lack the marker column.
        let has_marker = conn
            .prepare("SELECT 1 FROM pragma_table_info('variables') WHERE name='enc'")?
            .exists([])?;
        if !has_marker {
            conn.execute_batch("ALTER TABLE variables ADD COLUMN enc INTEGER NOT NULL DEFAULT 0")?;
        }
        // Databases made before previews lack the switch for them.
        let has_previews = conn
            .prepare("SELECT 1 FROM pragma_table_info('webhooks') WHERE name='previews'")?
            .exists([])?;
        if !has_previews {
            conn.execute_batch(
                "ALTER TABLE webhooks ADD COLUMN previews INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        // Databases made before network and disk traffic were kept lack the columns.
        for column in ["net_in", "net_out", "disk_read", "disk_write"] {
            let has = conn
                .prepare("SELECT 1 FROM pragma_table_info('usage') WHERE name=?")?
                .exists([column])?;
            if !has {
                // Left empty for the samples already there: not known.
                conn.execute_batch(&format!("ALTER TABLE usage ADD COLUMN {column} INTEGER"))?;
            }
        }
        // Databases made before answer times were kept apart lack the column.
        let has = conn
            .prepare("SELECT 1 FROM pragma_table_info('requests') WHERE name='times'")?
            .exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE requests ADD COLUMN times TEXT")?;
        }
        // Databases made before tokens had roles: every token there could do everything.
        let has = conn
            .prepare("SELECT 1 FROM pragma_table_info('tokens') WHERE name='role'")?
            .exists([])?;
        if !has {
            conn.execute_batch("ALTER TABLE tokens ADD COLUMN role TEXT NOT NULL DEFAULT 'admin'")?;
        }
        // And before a token could be for one project: those are for all.
        let has = conn
            .prepare("SELECT 1 FROM pragma_table_info('tokens') WHERE name='project_id'")?
            .exists([])?;
        if !has {
            conn.execute_batch(
                "ALTER TABLE tokens ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE CASCADE",
            )?;
        }
        // Nor did they end, or say when they were last used.
        for column in ["expires_at", "used_at"] {
            let has = conn
                .prepare("SELECT 1 FROM pragma_table_info('tokens') WHERE name=?")?
                .exists([column])?;
            if !has {
                // sql-ok: the column is one of the constants above
                conn.execute_batch(&format!("ALTER TABLE tokens ADD COLUMN {column} INTEGER"))?;
            }
        }
        // Databases made before resource limits lack their columns.
        for (column, kind) in [
            ("memory_mb", "INTEGER"),
            ("cpu_milli", "INTEGER"),
            ("replicas", "INTEGER"),
            ("tcp_port", "INTEGER"),
            ("sleep_after", "INTEGER"),
            ("deploy_on_push", "INTEGER"),
            ("root", "TEXT"),
            ("dockerfile", "TEXT"),
            ("worker", "INTEGER"),
            ("restart", "TEXT"),
        ] {
            let has = conn
                .prepare("SELECT 1 FROM pragma_table_info('services') WHERE name=?")?
                .exists([column])?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE services ADD COLUMN {column} {kind}"))?;
            }
        }
        // Databases made before watch paths lack their column.
        let has_watch = conn
            .prepare("SELECT 1 FROM pragma_table_info('repo_heads') WHERE name='watch'")?
            .exists([])?;
        if !has_watch {
            conn.execute_batch("ALTER TABLE repo_heads ADD COLUMN watch TEXT")?;
        }
        let (tx, rx) = unbounded_channel();
        let events = StatusEvents {
            tx,
            rx: Mutex::new(Some(rx)),
        };
        let db = Db(Mutex::new(conn), cipher, events);
        db.encrypt_plain_variables()?;
        Ok(db)
    }

    /// Encrypt any variable still stored as plain text (from an older version).
    fn encrypt_plain_variables(&self) -> R<()> {
        let plain = self.list(
            "SELECT service_id,environment_id,key,value FROM variables WHERE enc=0",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )?;
        if plain.is_empty() {
            return Ok(());
        }
        let mut c = self.c();
        let tx = c.transaction()?;
        for (service_id, env_id, key, value) in &plain {
            let sealed = self.1.seal(&var_context(service_id, env_id, key), value);
            tx.execute(
                "UPDATE variables SET value=?, enc=1 WHERE service_id=? AND environment_id=? AND key=?",
                params![sealed, service_id, env_id, key],
            )?;
        }
        tx.commit()?;
        drop(c);
        // The old text would otherwise stay readable in freed pages and the write-ahead log.
        self.c().execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )
    }

    fn c(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn list<T>(&self, sql: &str, p: impl rusqlite::Params, f: fn(&Row) -> R<T>) -> R<Vec<T>> {
        let c = self.c();
        let mut stmt = c.prepare(sql)?;
        let rows = stmt.query_map(p, f)?.collect();
        rows
    }

    fn one<T>(&self, sql: &str, p: impl rusqlite::Params, f: fn(&Row) -> R<T>) -> R<Option<T>> {
        self.c().query_row(sql, p, f).optional()
    }

    // Tokens. Only a SHA-256 hash of each token is stored.

    pub fn token_count(&self) -> R<i64> {
        self.c()
            .query_row("SELECT COUNT(*) FROM tokens", [], |r| r.get(0))
    }

    /// A token that may do everything.
    pub fn insert_token(&self, name: &str, hash: &str) -> R<String> {
        self.insert_token_as(name, hash, "admin")
    }

    pub fn insert_token_as(&self, name: &str, hash: &str, role: &str) -> R<String> {
        self.insert_token_for(name, hash, role, None, None)
    }

    /// A token with a role, for one project only when `project_id` is given,
    /// and until `expires_at` when that is.
    pub fn insert_token_for(
        &self,
        name: &str,
        hash: &str,
        role: &str,
        project_id: Option<&str>,
        expires_at: Option<i64>,
    ) -> R<String> {
        let id = new_id();
        self.c().execute(
            "INSERT INTO tokens(id,name,hash,created_at,role,project_id,expires_at)
             VALUES(?,?,?,?,?,?,?)",
            params![id, name, hash, now(), role, project_id, expires_at],
        )?;
        Ok(id)
    }

    pub fn tokens(&self) -> R<Vec<TokenInfo>> {
        self.list(
            "SELECT t.id, t.name, t.created_at, t.role, p.name, t.expires_at, t.used_at FROM tokens t
             LEFT JOIN projects p ON p.id = t.project_id ORDER BY t.created_at, t.id",
            [],
            |r| {
                Ok(TokenInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    created_at: r.get(2)?,
                    role: r.get(3)?,
                    project: r.get(4)?,
                    expires_at: r.get(5)?,
                    used_at: r.get(6)?,
                })
            },
        )
    }

    /// Remove a token. `Ok(false)` if it is the last one: the server must
    /// always keep a way in. `None` inside means there is no such token.
    pub fn revoke_token(&self, id: &str) -> R<Option<bool>> {
        let c = self.c();
        let exists = c
            .query_row("SELECT 1 FROM tokens WHERE id=?", [id], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Ok(None);
        }
        // One statement, so two revocations at once cannot remove the last two.
        // What must be left is a token that may do everything: one that can
        // only read, or is for one project, could never make another, and one
        // that ends would leave nobody a way in when it does.
        let removed = c.execute(
            "DELETE FROM tokens WHERE id=? AND (role != 'admin' OR project_id IS NOT NULL OR expires_at IS NOT NULL
               OR (SELECT COUNT(*) FROM tokens
                   WHERE role = 'admin' AND project_id IS NULL AND expires_at IS NULL) > 1)",
            [id],
        )?;
        Ok(Some(removed == 1))
    }

    pub fn token_valid(&self, hash: &str) -> bool {
        self.token_role(hash).is_some()
    }

    /// What the token with this hash allows, if there is such a token. It may
    /// have ended: that is for the caller to look at. Notes that it was used.
    pub fn token_grant(&self, hash: &str) -> Option<Grant> {
        let c = self.c();
        let (grant, used_at) = c
            .query_row(
                "SELECT role, project_id, name, expires_at, used_at FROM tokens WHERE hash=?",
                [hash],
                |r| {
                    let grant = Grant {
                        role: r.get(0)?,
                        project: r.get(1)?,
                        name: r.get(2)?,
                        expires_at: r.get(3)?,
                    };
                    Ok((grant, r.get::<_, Option<i64>>(4)?))
                },
            )
            .optional()
            .ok()
            .flatten()?;
        // To the minute, so that not every request is a write.
        let now = now();
        if !grant.ended(now) && used_at.is_none_or(|at| now - at >= 60) {
            let _ = c.execute(
                "UPDATE tokens SET used_at=? WHERE hash=?",
                params![now, hash],
            );
        }
        Some(grant)
    }

    /// Note something that was done. The project is kept by id and by name, so
    /// that this outlives it. Each project has its own share of the space: what
    /// is done in one cannot push out what is known of another.
    pub fn add_activity(&self, entry: &Activity, project_id: Option<&str>) -> R<()> {
        let c = self.c();
        c.execute(
            "INSERT INTO activity(at,who,what,project_id,project,outcome) VALUES(?,?,?,?,?,?)",
            params![
                entry.at,
                entry.who,
                entry.what,
                project_id,
                entry.project,
                entry.outcome
            ],
        )?;
        c.execute(
            "DELETE FROM activity WHERE project_id IS ?1 AND id <=
             (SELECT id FROM activity WHERE project_id IS ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
            params![project_id, ACTIVITY_KEPT],
        )?;
        Ok(())
    }

    /// What was done in one project, or everywhere, newest first.
    pub fn activity(&self, project_id: Option<&str>, limit: u32) -> R<Vec<Activity>> {
        self.list(
            "SELECT at,who,what,project,outcome FROM activity
             WHERE ?1 IS NULL OR project_id=?1 ORDER BY id DESC LIMIT ?2",
            params![project_id, limit],
            |r| {
                Ok(Activity {
                    at: r.get(0)?,
                    who: r.get(1)?,
                    what: r.get(2)?,
                    project: r.get(3)?,
                    outcome: r.get(4)?,
                })
            },
        )
    }

    /// The service a custom domain, a schedule or a backup belongs to.
    pub fn service_of(&self, table: &str, id: &str) -> Option<String> {
        let table = match table {
            "domains" => "domains",
            "crons" => "crons",
            "backups" => "backups",
            _ => return None,
        };
        self.c()
            .query_row(
                // sql-ok: the table is one of the constants above
                &format!("SELECT service_id FROM {table} WHERE id=?"),
                [id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// The project a custom domain or a schedule belongs to.
    pub fn project_of(&self, table: &str, id: &str) -> Option<String> {
        let table = match table {
            "domains" => "domains",
            "crons" => "crons",
            "backups" => "backups",
            _ => return None,
        };
        self.c()
            .query_row(
                // sql-ok: the table is one of the constants above
                &format!(
                    "SELECT s.project_id FROM {table} x JOIN services s ON s.id = x.service_id WHERE x.id=?"
                ),
                [id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// What the token with this hash may do, if there is such a token.
    pub fn token_role(&self, hash: &str) -> Option<String> {
        let grant = self.token_grant(hash)?;
        (!grant.ended(now())).then_some(grant.role)
    }

    // Projects and environments.

    pub fn create_project(&self, name: &str) -> R<Project> {
        let p = Project {
            id: new_id(),
            name: name.into(),
            created_at: now(),
        };
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO projects VALUES(?,?,?)",
            params![p.id, p.name, p.created_at],
        )?;
        tx.execute(
            "INSERT INTO environments VALUES(?,?,'production')",
            params![new_id(), p.id],
        )?;
        tx.commit()?;
        Ok(p)
    }

    pub fn projects(&self) -> R<Vec<Project>> {
        self.list(
            "SELECT id,name,created_at FROM projects ORDER BY name",
            [],
            project_row,
        )
    }

    /// Look a project up by id or by name.
    pub fn project(&self, key: &str) -> R<Option<Project>> {
        self.one(
            "SELECT id,name,created_at FROM projects WHERE id=?1 OR name=?1",
            [key],
            project_row,
        )
    }

    pub fn delete_project(&self, id: &str) -> R<()> {
        self.c()
            .execute("DELETE FROM projects WHERE id=?", [id])
            .map(|_| ())
    }

    pub fn environments(&self, project_id: &str) -> R<Vec<Environment>> {
        self.list(
            "SELECT id,project_id,name FROM environments WHERE project_id=? ORDER BY name",
            [project_id],
            env_row,
        )
    }

    pub fn environment(&self, project_id: &str, name: &str) -> R<Option<Environment>> {
        self.one(
            "SELECT id,project_id,name FROM environments WHERE project_id=? AND name=?",
            [project_id, name],
            env_row,
        )
    }

    pub fn environment_by_id(&self, id: &str) -> R<Option<Environment>> {
        self.one(
            "SELECT id,project_id,name FROM environments WHERE id=?",
            [id],
            env_row,
        )
    }

    pub fn create_environment(&self, project_id: &str, name: &str) -> R<Environment> {
        let e = Environment {
            id: new_id(),
            project_id: project_id.into(),
            name: name.into(),
        };
        self.c().execute(
            "INSERT INTO environments VALUES(?,?,?)",
            params![e.id, e.project_id, e.name],
        )?;
        Ok(e)
    }

    // Services.

    pub fn insert_service(&self, s: &Service) -> R<()> {
        self.c()
            .execute(
                &format!(
                    "INSERT INTO services({SVC}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                params![
                    s.id,
                    s.project_id,
                    s.name,
                    s.image,
                    s.repo,
                    s.branch,
                    s.start_command,
                    s.build_command,
                    s.port,
                    s.healthcheck_path,
                    s.volume_path,
                    s.created_at,
                    s.memory_mb,
                    s.cpu_milli,
                    s.replicas,
                    s.tcp_port,
                    s.sleep_after,
                    s.deploy_on_push,
                    s.root,
                    s.dockerfile,
                    s.worker,
                    s.restart
                ],
            )
            .map(|_| ())
    }

    pub fn update_service(&self, s: &Service) -> R<()> {
        self.c()
            .execute(
                "UPDATE services SET name=?,image=?,repo=?,branch=?,start_command=?,build_command=?,
                 port=?,healthcheck_path=?,volume_path=?,memory_mb=?,cpu_milli=?,replicas=?,tcp_port=?,sleep_after=?,deploy_on_push=?,root=?,dockerfile=?,worker=?,restart=? WHERE id=?",
                params![
                    s.name,
                    s.image,
                    s.repo,
                    s.branch,
                    s.start_command,
                    s.build_command,
                    s.port,
                    s.healthcheck_path,
                    s.volume_path,
                    s.memory_mb,
                    s.cpu_milli,
                    s.replicas,
                    s.tcp_port,
                    s.sleep_after,
                    s.deploy_on_push,
                    s.root,
                    s.dockerfile,
                    s.worker,
                    s.restart,
                    s.id
                ],
            )
            .map(|_| ())
    }

    /// The public ports services ask for, each with its service.
    pub fn tcp_ports(&self) -> R<Vec<(u16, String)>> {
        let c = self.c();
        let mut q = c.prepare("SELECT tcp_port,id FROM services WHERE tcp_port IS NOT NULL")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    pub fn services(&self, project_id: &str) -> R<Vec<Service>> {
        self.list(
            &format!("SELECT {SVC} FROM services WHERE project_id=? ORDER BY name"),
            [project_id],
            service_row,
        )
    }

    pub fn service(&self, id: &str) -> R<Option<Service>> {
        self.one(
            &format!("SELECT {SVC} FROM services WHERE id=?"),
            [id],
            service_row,
        )
    }

    pub fn delete_service(&self, id: &str) -> R<()> {
        self.c()
            .execute("DELETE FROM services WHERE id=?", [id])
            .map(|_| ())
    }

    // Variables.

    pub fn variables(&self, service_id: &str, env_id: &str) -> R<BTreeMap<String, String>> {
        let rows = self.list(
            "SELECT key,value FROM variables WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        self.unseal(service_id, env_id, rows)
    }

    fn unseal(
        &self,
        owner: &str,
        env_id: &str,
        rows: Vec<(String, String)>,
    ) -> R<BTreeMap<String, String>> {
        rows.into_iter()
            .map(|(key, sealed)| {
                let value = self
                    .1
                    .open(&var_context(owner, env_id, &key), &sealed)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
                Ok((key, value))
            })
            .collect()
    }

    /// The variables every service of an environment can refer to.
    pub fn shared_variables(&self, env_id: &str) -> R<BTreeMap<String, String>> {
        let rows = self.list(
            "SELECT key,value FROM shared_variables WHERE environment_id=?",
            [env_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        self.unseal(SHARED, env_id, rows)
    }

    pub fn update_shared_variables(&self, env_id: &str, u: &VariablesUpdate) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        for key in &u.unset {
            tx.execute(
                "DELETE FROM shared_variables WHERE environment_id=? AND key=?",
                params![env_id, key],
            )?;
        }
        for (key, value) in &u.set {
            tx.execute(
                "INSERT INTO shared_variables VALUES(?,?,?)
                 ON CONFLICT(environment_id,key) DO UPDATE SET value=excluded.value",
                params![
                    env_id,
                    key,
                    self.1.seal(&var_context(SHARED, env_id, key), value)
                ],
            )?;
        }
        tx.commit()
    }

    pub fn update_variables(&self, service_id: &str, env_id: &str, u: &VariablesUpdate) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        for key in &u.unset {
            tx.execute(
                "DELETE FROM variables WHERE service_id=? AND environment_id=? AND key=?",
                params![service_id, env_id, key],
            )?;
        }
        for (key, value) in &u.set {
            tx.execute(
                "INSERT INTO variables VALUES(?,?,?,?,1)
                 ON CONFLICT(service_id,environment_id,key) DO UPDATE SET value=excluded.value, enc=1",
                params![service_id, env_id, key, self.1.seal(&var_context(service_id, env_id, key), value)],
            )?;
        }
        tx.commit()
    }

    // Deployments.

    pub fn create_deployment(
        &self,
        service_id: &str,
        env_id: &str,
        source: &str,
        artifact: Option<&str>,
    ) -> R<Deployment> {
        let d = Deployment {
            id: new_id(),
            service_id: service_id.into(),
            environment_id: env_id.into(),
            status: "queued".into(),
            source: source.into(),
            artifact: artifact.map(str::to_string),
            host_port: None,
            error: None,
            created_at: now(),
            finished_at: None,
        };
        self.c().execute(
            &format!("INSERT INTO deployments({DEP}) VALUES(?,?,?,?,?,?,NULL,NULL,?,NULL)"),
            params![
                d.id,
                d.service_id,
                d.environment_id,
                d.status,
                d.source,
                d.artifact,
                d.created_at
            ],
        )?;
        Ok(d)
    }

    pub fn deployment(&self, id: &str) -> R<Option<Deployment>> {
        self.one(
            &format!("SELECT {DEP} FROM deployments WHERE id=?"),
            [id],
            deployment_row,
        )
    }

    /// Newest first.
    pub fn deployments(&self, service_id: &str, env_id: &str, limit: u32) -> R<Vec<Deployment>> {
        self.list(
            &format!(
                "SELECT {DEP} FROM deployments WHERE service_id=? AND environment_id=?
                 ORDER BY created_at DESC, rowid DESC LIMIT ?"
            ),
            params![service_id, env_id, limit],
            deployment_row,
        )
    }

    pub fn deployments_with_status(&self, statuses: &[&str]) -> R<Vec<Deployment>> {
        let marks = vec!["?"; statuses.len()].join(",");
        self.list(
            &format!("SELECT {DEP} FROM deployments WHERE status IN ({marks}) ORDER BY created_at"),
            rusqlite::params_from_iter(statuses.iter()),
            deployment_row,
        )
    }

    pub fn active_for_service(&self, service_id: &str, env_id: Option<&str>) -> R<Vec<Deployment>> {
        self.list(
            &format!(
                "SELECT {DEP} FROM deployments WHERE service_id=?1 AND status IN ('active','asleep')
                 AND (?2 IS NULL OR environment_id=?2)"
            ),
            params![service_id, env_id],
            deployment_row,
        )
    }

    /// Every change of status goes through here, so this is also where a
    /// failure or a crash is noticed.
    pub fn set_status(&self, id: &str, status: &str, error: Option<&str>) -> R<()> {
        let finished = matches!(
            status,
            "active" | "failed" | "removed" | "crashed" | "finished"
        )
        .then(now);
        // Held from the read to the write, so two callers cannot both report
        // the same change.
        let c = self.c();
        let before: Option<String> = if matches!(status, "failed" | "crashed") {
            c.query_row("SELECT status FROM deployments WHERE id=?", [id], |r| {
                r.get(0)
            })
            .optional()?
        } else {
            None
        };
        c.execute(
            "UPDATE deployments SET status=?, error=COALESCE(?,error), finished_at=COALESCE(?,finished_at) WHERE id=?",
            params![status, error, finished, id],
        )?;
        if before.is_some_and(|before| before != status) {
            // Nobody listening is no reason for the change to fail.
            let _ = self.2.tx.send((id.to_string(), status.to_string(), None));
        }
        Ok(())
    }

    /// The receiving end of the failures and crashes, for the one who takes
    /// it first.
    pub fn status_events(&self) -> Option<UnboundedReceiver<StatusEvent>> {
        self.2.rx.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    // Where a project's alerts are sent, stored encrypted: such an address
    // usually holds a secret.

    pub fn alert_url(&self, project_id: &str) -> R<Option<String>> {
        let sealed: Option<String> = self.one(
            "SELECT url FROM alerts WHERE project_id=?",
            [project_id],
            |r| r.get(0),
        )?;
        Ok(sealed.and_then(|s| self.1.open(&format!("alerts:{project_id}"), &s).ok()))
    }

    /// Every address alerts go to, each once.
    pub fn alert_urls(&self) -> R<std::collections::BTreeSet<String>> {
        let projects = self.list("SELECT project_id FROM alerts", [], |r| {
            r.get::<_, String>(0)
        })?;
        Ok(projects
            .iter()
            .filter_map(|id| self.alert_url(id).ok()?)
            .collect())
    }

    pub fn set_alert_url(&self, project_id: &str, url: &str) -> R<()> {
        self.c().execute(
            "INSERT INTO alerts(project_id,url) VALUES(?,?)
             ON CONFLICT(project_id) DO UPDATE SET url=excluded.url",
            params![
                project_id,
                self.1.seal(&format!("alerts:{project_id}"), url)
            ],
        )?;
        Ok(())
    }

    /// From where on the project's address is told about a service.
    pub fn alert_limits(&self, project_id: &str) -> R<AlertLimits> {
        let stored: Option<String> = self.one(
            "SELECT limits FROM alert_limits WHERE project_id=?",
            [project_id],
            |r| r.get(0),
        )?;
        Ok(stored
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    pub fn set_alert_limits(&self, project_id: &str, limits: &AlertLimits) -> R<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO alert_limits VALUES(?,?)",
            params![project_id, serde_json::to_string(limits).ok()],
        )?;
        Ok(())
    }

    pub fn remove_alert_url(&self, project_id: &str) -> R<bool> {
        Ok(self
            .c()
            .execute("DELETE FROM alerts WHERE project_id=?", [project_id])?
            > 0)
    }

    pub fn set_artifact(&self, id: &str, artifact: &str) -> R<()> {
        self.c()
            .execute(
                "UPDATE deployments SET artifact=? WHERE id=?",
                params![artifact, id],
            )
            .map(|_| ())
    }

    pub fn set_port(&self, id: &str, port: u16) -> R<()> {
        self.c()
            .execute(
                "UPDATE deployments SET host_port=? WHERE id=?",
                params![port, id],
            )
            .map(|_| ())
    }

    /// The builds of this service that must stay on disk: those a waiting,
    /// running or sleeping deployment uses, and the `keep_old` most recently replaced
    /// ones, so that a deployment can be rolled back.
    pub fn artifacts_to_keep(&self, service_id: &str, keep_old: usize) -> R<Vec<String>> {
        let mut keep: Vec<String> = self.list(
            "SELECT DISTINCT artifact FROM deployments WHERE service_id=? AND artifact IS NOT NULL
             AND status IN ('queued','building','deploying','active','asleep')",
            [service_id],
            |r| r.get(0),
        )?;
        // Only builds that went live count: a failed build is not worth going back to.
        let old: Vec<String> = self.list(
            "SELECT artifact FROM deployments WHERE service_id=? AND artifact IS NOT NULL
             AND status IN ('removed','finished','crashed') GROUP BY artifact ORDER BY MAX(rowid) DESC LIMIT ?",
            params![service_id, keep_old as i64],
            |r| r.get(0),
        )?;
        keep.extend(old);
        Ok(keep)
    }

    /// Deployments that are waiting or being built: for one service and
    /// environment, and on the whole server.
    pub fn in_flight(&self, service_id: &str, env_id: &str) -> R<(usize, usize)> {
        const MOVING: &str = "status IN ('queued','building','deploying')";
        let here: Vec<String> = self.list(
            &format!(
                "SELECT id FROM deployments WHERE service_id=? AND environment_id=? AND {MOVING}"
            ),
            [service_id, env_id],
            |r| r.get(0),
        )?;
        let all: Vec<String> = self.list(
            &format!("SELECT id FROM deployments WHERE {MOVING}"),
            [],
            |r| r.get(0),
        )?;
        Ok((here.len(), all.len()))
    }

    pub fn deployment_ids(&self, service_id: &str) -> R<Vec<String>> {
        self.list(
            "SELECT id FROM deployments WHERE service_id=?",
            [service_id],
            |r| r.get(0),
        )
    }

    // The commit a service was last deployed from, per environment.

    pub fn repo_head(&self, service_id: &str, env_id: &str) -> R<Option<String>> {
        Ok(self
            .list(
                "SELECT sha FROM repo_heads WHERE service_id=? AND environment_id=?",
                [service_id, env_id],
                |r| r.get(0),
            )?
            .into_iter()
            .next())
    }

    pub fn set_repo_head(&self, service_id: &str, env_id: &str, sha: &str) -> R<()> {
        self.c().execute(
            "INSERT INTO repo_heads(service_id, environment_id, sha) VALUES(?,?,?)
             ON CONFLICT(service_id, environment_id) DO UPDATE SET sha=excluded.sha",
            params![service_id, env_id, sha],
        )?;
        Ok(())
    }

    /// The branch set for a service in one environment, other than its own.
    pub fn env_branch(&self, service_id: &str, env_id: &str) -> R<Option<String>> {
        self.one(
            "SELECT branch FROM env_branches WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
            |r| r.get(0),
        )
    }

    pub fn set_env_branch(&self, service_id: &str, env_id: &str, branch: Option<&str>) -> R<()> {
        let c = self.c();
        match branch {
            Some(branch) => c.execute(
                "INSERT OR REPLACE INTO env_branches VALUES(?,?,?)",
                [service_id, env_id, branch],
            ),
            None => c.execute(
                "DELETE FROM env_branches WHERE service_id=? AND environment_id=?",
                [service_id, env_id],
            ),
        }
        .map(|_| ())
    }

    /// The watch patterns of the build a service was last deployed from.
    pub fn repo_watch(&self, service_id: &str, env_id: &str) -> R<Vec<String>> {
        let stored: Vec<Option<String>> = self.list(
            "SELECT watch FROM repo_heads WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
            |r| r.get(0),
        )?;
        Ok(stored
            .into_iter()
            .flatten()
            .next()
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default())
    }

    pub fn set_repo_watch(&self, service_id: &str, env_id: &str, patterns: &[String]) -> R<()> {
        let json = serde_json::to_string(patterns).unwrap_or_else(|_| "[]".into());
        self.c().execute(
            "UPDATE repo_heads SET watch=? WHERE service_id=? AND environment_id=?",
            params![json, service_id, env_id],
        )?;
        Ok(())
    }

    // What services were using, sampled over time.

    pub fn add_usage(&self, service_id: &str, env_id: &str, point: &UsagePoint) -> R<()> {
        self.c().execute(
            "INSERT INTO usage(service_id,environment_id,at,cpu,memory,memory_limit,net_in,net_out,disk_read,disk_write)
             VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                service_id,
                env_id,
                point.at,
                point.cpu_percent,
                point.memory_bytes as i64,
                point.memory_limit_bytes as i64,
                point.network_in_bytes.map(|n| n as i64),
                point.network_out_bytes.map(|n| n as i64),
                point.disk_read_bytes.map(|n| n as i64),
                point.disk_write_bytes.map(|n| n as i64)
            ],
        )?;
        Ok(())
    }

    /// A service's samples from `since` on, oldest first.
    pub fn usage_since(&self, service_id: &str, env_id: &str, since: i64) -> R<Vec<UsagePoint>> {
        self.c()
            .prepare(
                "SELECT at,cpu,memory,memory_limit,net_in,net_out,disk_read,disk_write FROM usage
                 WHERE service_id=? AND environment_id=? AND at>=? ORDER BY at",
            )?
            .query_map(params![service_id, env_id, since], |r| {
                Ok(UsagePoint {
                    at: r.get(0)?,
                    cpu_percent: r.get(1)?,
                    memory_bytes: r.get::<_, i64>(2)? as u64,
                    memory_limit_bytes: r.get::<_, i64>(3)? as u64,
                    network_in_bytes: r.get::<_, Option<i64>>(4)?.map(|n| n as u64),
                    network_out_bytes: r.get::<_, Option<i64>>(5)?.map(|n| n as u64),
                    disk_read_bytes: r.get::<_, Option<i64>>(6)?.map(|n| n as u64),
                    disk_write_bytes: r.get::<_, Option<i64>>(7)?.map(|n| n as u64),
                })
            })?
            .collect()
    }

    /// Forget samples older than `before`. Returns how many went.
    pub fn prune_usage(&self, before: i64) -> R<usize> {
        self.c().execute("DELETE FROM usage WHERE at<?", [before])
    }

    // What the proxy answered for services, a row for each busy minute.

    pub fn add_requests(&self, service_id: &str, env_id: &str, point: &RequestPoint) -> R<()> {
        self.c().execute(
            "INSERT INTO requests(service_id,environment_id,at,requests,client_errors,server_errors,total_us,slowest_us,times)
             VALUES(?,?,?,?,?,?,?,?,?)",
            params![
                service_id,
                env_id,
                point.at,
                point.requests as i64,
                point.client_errors as i64,
                point.server_errors as i64,
                point.total_us as i64,
                point.slowest_us as i64,
                serde_json::to_string(&point.times).ok()
            ],
        )?;
        Ok(())
    }

    /// A service's request counts from `since` on, oldest first.
    pub fn requests_since(
        &self,
        service_id: &str,
        env_id: &str,
        since: i64,
    ) -> R<Vec<RequestPoint>> {
        self.c()
            .prepare(
                "SELECT at,requests,client_errors,server_errors,total_us,slowest_us,times FROM requests
                 WHERE service_id=? AND environment_id=? AND at>=? ORDER BY at",
            )?
            .query_map(params![service_id, env_id, since], |r| {
                Ok(RequestPoint {
                    at: r.get(0)?,
                    requests: r.get::<_, i64>(1)? as u64,
                    client_errors: r.get::<_, i64>(2)? as u64,
                    server_errors: r.get::<_, i64>(3)? as u64,
                    total_us: r.get::<_, i64>(4)? as u64,
                    slowest_us: r.get::<_, i64>(5)? as u64,
                    times: r
                        .get::<_, Option<String>>(6)?
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default(),
                })
            })?
            .collect()
    }

    /// Forget request counts older than `before`. Returns how many rows went.
    pub fn prune_requests(&self, before: i64) -> R<usize> {
        self.c()
            .execute("DELETE FROM requests WHERE at<?", [before])
    }

    // The second and later copies of a deployment that runs as several.

    pub fn add_copy(&self, dep_id: &str, n: u32, port: u16) -> R<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO copies VALUES(?,?,?)",
            params![dep_id, n, port],
        )?;
        Ok(())
    }

    pub fn remove_copy(&self, dep_id: &str, n: u32) -> R<usize> {
        self.c().execute(
            "DELETE FROM copies WHERE deployment_id=? AND n=?",
            params![dep_id, n],
        )
    }

    /// The number and local port of each extra copy, in order.
    pub fn copies(&self, dep_id: &str) -> R<Vec<(u32, u16)>> {
        self.list(
            "SELECT n,port FROM copies WHERE deployment_id=? ORDER BY n",
            [dep_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    // Backups of volumes.

    /// Newest first.
    pub fn backups(&self, service_id: &str, env_id: &str) -> R<Vec<Backup>> {
        self.list(
            &format!(
                "SELECT {BACKUP} FROM backups WHERE service_id=? AND environment_id=?
                 ORDER BY created_at DESC, rowid DESC"
            ),
            [service_id, env_id],
            backup_row,
        )
    }

    /// Those that can be restored, oldest first.
    pub fn ready_backups(&self) -> R<Vec<Backup>> {
        self.list(
            &format!("SELECT {BACKUP} FROM backups WHERE state='ready' ORDER BY rowid"),
            [],
            backup_row,
        )
    }

    /// Write this database, which is the file `own`, to a new file as it is at
    /// one moment. Over a connection of its own, so nothing waits for it.
    pub fn snapshot(&self, own: &Path, to: &Path) -> R<()> {
        let reader = Connection::open_with_flags(own, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        reader.busy_timeout(std::time::Duration::from_secs(10))?;
        reader.execute("VACUUM INTO ?1", [to.to_string_lossy()])?;
        Ok(())
    }

    /// Those a server was working on.
    pub fn busy_backups(&self) -> R<Vec<Backup>> {
        self.list(
            &format!("SELECT {BACKUP} FROM backups WHERE state NOT IN ('ready','failed')"),
            [],
            backup_row,
        )
    }

    pub fn backup(&self, id: &str) -> R<Option<Backup>> {
        self.one(
            &format!("SELECT {BACKUP} FROM backups WHERE id=?"),
            [id],
            backup_row,
        )
    }

    pub fn add_backup(&self, service_id: &str, env_id: &str, kind: &str, state: &str) -> R<Backup> {
        let b = Backup {
            id: new_id(),
            service_id: service_id.into(),
            environment_id: env_id.into(),
            created_at: now(),
            size: 0,
            kind: kind.into(),
            state: state.into(),
            error: None,
        };
        self.c().execute(
            "INSERT INTO backups(id,service_id,environment_id,created_at,kind,state) VALUES(?,?,?,?,?,?)",
            params![b.id, b.service_id, b.environment_id, b.created_at, b.kind, b.state],
        )?;
        Ok(b)
    }

    /// Returns how many there were to change: none if it was deleted.
    pub fn set_backup(&self, id: &str, state: &str, error: Option<&str>) -> R<usize> {
        self.c().execute(
            "UPDATE backups SET state=?, error=? WHERE id=?",
            params![state, error, id],
        )
    }

    /// All of them, or the one of a service in an environment.
    pub fn backup_schedules(&self, of: Option<(&str, &str)>) -> R<Vec<BackupSchedule>> {
        let (service_id, env_id) = of.unzip();
        self.list(
            "SELECT service_id,environment_id,schedule,keep,last_run FROM backup_schedules
             WHERE ?1 IS NULL OR (service_id=?1 AND environment_id=?2)",
            params![service_id, env_id],
            |r| {
                Ok(BackupSchedule {
                    service_id: r.get(0)?,
                    environment_id: r.get(1)?,
                    schedule: r.get(2)?,
                    keep: r.get(3)?,
                    last_run: r.get(4)?,
                })
            },
        )
    }

    pub fn set_backup_schedule(&self, s: &BackupSchedule) -> R<()> {
        self.c().execute(
            "INSERT OR REPLACE INTO backup_schedules(service_id,environment_id,schedule,keep,last_run)
             VALUES(?,?,?,?,?)",
            params![s.service_id, s.environment_id, s.schedule, s.keep, s.last_run],
        )?;
        Ok(())
    }

    /// Note that a scheduled backup was started.
    pub fn backup_schedule_ran(&self, s: &BackupSchedule, when: i64) -> R<()> {
        self.c().execute(
            "UPDATE backup_schedules SET last_run=? WHERE service_id=? AND environment_id=?",
            params![when, s.service_id, s.environment_id],
        )?;
        Ok(())
    }

    pub fn delete_backup_schedule(&self, service_id: &str, env_id: &str) -> R<usize> {
        self.c().execute(
            "DELETE FROM backup_schedules WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
        )
    }

    /// Have an alert sent about a live deployment over one of the limits.
    pub fn report_over(&self, id: &str, status: &str, how: String) {
        let event = (id.to_string(), status.to_string(), Some(how));
        let _ = self.2.tx.send(event);
    }

    /// Have an alert sent about a backup that failed.
    pub fn report_backup(&self, id: &str) {
        let _ = self
            .2
            .tx
            .send((id.to_string(), BACKUP_FAILED.to_string(), None));
    }

    /// Whether a service uses its second volume: a restore fills the one that
    /// is not in use and then changes over.
    pub fn uses_second_volume(&self, service_id: &str, env_id: &str) -> R<bool> {
        self.c().query_row(
            "SELECT EXISTS(SELECT 1 FROM second_volumes WHERE service_id=? AND environment_id=?)",
            [service_id, env_id],
            |r| r.get(0),
        )
    }

    /// Change a service over to its other volume and note on the backup that
    /// this was done, both or neither. False if the backup is gone, with its
    /// service.
    pub fn change_volume(&self, b: &Backup) -> R<bool> {
        let mut c = self.c();
        let tx = c.transaction()?;
        if tx.execute("UPDATE backups SET state='starting' WHERE id=?", [&b.id])? == 0 {
            return Ok(false);
        }
        let key = [&b.service_id, &b.environment_id];
        let was_second = tx.execute(
            "DELETE FROM second_volumes WHERE service_id=? AND environment_id=?",
            key,
        )?;
        if was_second == 0 {
            tx.execute(
                "INSERT INTO second_volumes(service_id,environment_id) VALUES(?,?)",
                key,
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn set_backup_size(&self, id: &str, size: u64) -> R<()> {
        self.c()
            .execute(
                "UPDATE backups SET size=? WHERE id=?",
                params![size as i64, id],
            )
            .map(|_| ())
    }

    pub fn delete_backup(&self, id: &str) -> R<usize> {
        self.c().execute("DELETE FROM backups WHERE id=?", [id])
    }

    // Commands run on a schedule.

    pub fn crons(&self, service_id: &str, env_id: &str) -> R<Vec<Cron>> {
        self.list(
            "SELECT id,service_id,environment_id,schedule,command,last_run,last_ok,last_output
             FROM crons WHERE service_id=? AND environment_id=? ORDER BY rowid",
            [service_id, env_id],
            cron_row,
        )
    }

    pub fn all_crons(&self) -> R<Vec<Cron>> {
        self.list(
            "SELECT id,service_id,environment_id,schedule,command,last_run,last_ok,last_output
             FROM crons ORDER BY rowid",
            [],
            cron_row,
        )
    }

    pub fn add_cron(
        &self,
        service_id: &str,
        env_id: &str,
        schedule: &str,
        command: &str,
    ) -> R<Cron> {
        let cron = Cron {
            id: new_id(),
            service_id: service_id.into(),
            environment_id: env_id.into(),
            schedule: schedule.into(),
            command: command.into(),
            last_run: None,
            last_ok: None,
            last_output: None,
        };
        self.c().execute(
            "INSERT INTO crons(id,service_id,environment_id,schedule,command) VALUES(?,?,?,?,?)",
            params![
                cron.id,
                cron.service_id,
                cron.environment_id,
                cron.schedule,
                cron.command
            ],
        )?;
        Ok(cron)
    }

    pub fn delete_cron(&self, id: &str) -> R<usize> {
        self.c().execute("DELETE FROM crons WHERE id=?", [id])
    }

    /// Note that a run has started; its result is not known yet.
    pub fn cron_started(&self, id: &str, when: i64) -> R<()> {
        self.c().execute(
            "UPDATE crons SET last_run=?, last_ok=NULL, last_output=NULL WHERE id=?",
            params![when, id],
        )?;
        Ok(())
    }

    pub fn cron_finished(&self, id: &str, ok: bool, output: &str) -> R<()> {
        self.c().execute(
            "UPDATE crons SET last_ok=?, last_output=? WHERE id=?",
            params![ok, output, id],
        )?;
        Ok(())
    }

    // The secret a git host signs its push notices with, stored encrypted.

    pub fn webhook_secret(&self, service_id: &str) -> R<Option<String>> {
        let sealed: Vec<String> = self.list(
            "SELECT secret FROM webhooks WHERE service_id=?",
            [service_id],
            |r| r.get(0),
        )?;
        Ok(sealed
            .first()
            .and_then(|s| self.1.open(&format!("webhook:{service_id}"), s).ok()))
    }

    pub fn set_webhook_secret(&self, service_id: &str, secret: &str) -> R<()> {
        self.c().execute(
            "INSERT INTO webhooks(service_id,secret) VALUES(?,?)
             ON CONFLICT(service_id) DO UPDATE SET secret=excluded.secret",
            params![
                service_id,
                self.1.seal(&format!("webhook:{service_id}"), secret)
            ],
        )?;
        Ok(())
    }

    /// Whether pull requests on the service's repository get a preview.
    pub fn webhook_previews(&self, service_id: &str) -> bool {
        self.c()
            .query_row(
                "SELECT previews FROM webhooks WHERE service_id=?",
                [service_id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    pub fn set_webhook_previews(&self, service_id: &str, on: bool) -> R<()> {
        self.c().execute(
            "UPDATE webhooks SET previews=? WHERE service_id=?",
            params![on, service_id],
        )?;
        Ok(())
    }

    // Previews: an environment made for a pull request, and the branch a
    // service is built from there.

    pub fn set_preview(&self, service_id: &str, env_id: &str, branch: &str, number: u64) -> R<()> {
        self.c().execute(
            "INSERT INTO previews VALUES(?,?,?,?)
             ON CONFLICT(service_id,environment_id) DO UPDATE SET branch=excluded.branch",
            params![service_id, env_id, branch, number as i64],
        )?;
        Ok(())
    }

    pub fn preview_branch(&self, service_id: &str, env_id: &str) -> R<Option<String>> {
        self.c()
            .query_row(
                "SELECT branch FROM previews WHERE service_id=? AND environment_id=?",
                [service_id, env_id],
                |r| r.get(0),
            )
            .optional()
    }

    /// The services with a preview in an environment, each with the branch
    /// it is built from. A service that only came along, running the
    /// image it runs in production, has an empty one.
    pub fn previews_in(&self, env_id: &str) -> R<Vec<(String, String)>> {
        self.list(
            "SELECT service_id,branch FROM previews WHERE environment_id=? ORDER BY service_id",
            [env_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    /// Forget a service's preview in an environment. Returns how many
    /// previews of other services the environment still holds.
    pub fn remove_preview(&self, service_id: &str, env_id: &str) -> R<i64> {
        let c = self.c();
        c.execute(
            "DELETE FROM previews WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
        )?;
        c.query_row(
            "SELECT COUNT(*) FROM previews WHERE environment_id=?",
            [env_id],
            |r| r.get(0),
        )
    }

    pub fn deployment_ids_in(&self, service_id: &str, env_id: &str) -> R<Vec<String>> {
        self.list(
            "SELECT id FROM deployments WHERE service_id=? AND environment_id=?",
            [service_id, env_id],
            |r| r.get(0),
        )
    }

    /// Delete a service's deployments in one environment, and its variables there.
    pub fn forget_service_in(&self, service_id: &str, env_id: &str) -> R<()> {
        let c = self.c();
        for table in [
            "deployments",
            "variables",
            "repo_heads",
            "env_branches",
            "usage",
            "requests",
            "crons",
            "domains",
            "backups",
            "second_volumes",
            "backup_schedules",
        ] {
            c.execute(
                // sql-ok: the table is one of the constants above
                &format!("DELETE FROM {table} WHERE service_id=? AND environment_id=?"),
                [service_id, env_id],
            )?;
        }
        Ok(())
    }

    pub fn delete_environment(&self, id: &str) -> R<usize> {
        self.c()
            .execute("DELETE FROM environments WHERE id=?", [id])
    }

    pub fn remove_webhook(&self, service_id: &str) -> R<bool> {
        Ok(self
            .c()
            .execute("DELETE FROM webhooks WHERE service_id=?", [service_id])?
            > 0)
    }

    // Domains.

    pub fn domains(&self, service_id: &str, env_id: &str) -> R<Vec<Domain>> {
        self.list(
            "SELECT id,service_id,environment_id,host FROM domains WHERE service_id=? AND environment_id=? ORDER BY host",
            [service_id, env_id],
            domain_row,
        )
    }

    pub fn add_domain(&self, service_id: &str, env_id: &str, host: &str) -> R<Domain> {
        let d = Domain {
            id: new_id(),
            service_id: service_id.into(),
            environment_id: env_id.into(),
            host: host.into(),
            url: String::new(),
        };
        self.c().execute(
            "INSERT INTO domains VALUES(?,?,?,?)",
            params![d.id, d.service_id, d.environment_id, d.host],
        )?;
        Ok(d)
    }

    pub fn delete_domain(&self, id: &str) -> R<usize> {
        self.c().execute("DELETE FROM domains WHERE id=?", [id])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cipher(byte: u8) -> Cipher {
        Cipher::from_key(&[byte; 32]).unwrap()
    }

    fn set(pairs: &[(&str, &str)]) -> VariablesUpdate {
        VariablesUpdate {
            set: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            unset: vec![],
        }
    }

    /// A database with one project, its production environment and one service.
    fn seeded(path: &Path, key: u8) -> (Db, String, String) {
        let db = Db::open(path, cipher(key)).unwrap();
        let project = db.create_project("p").unwrap();
        let env = db.environment(&project.id, "production").unwrap().unwrap();
        let svc = Service {
            id: new_id(),
            project_id: project.id,
            name: "web".into(),
            image: None,
            repo: None,
            branch: None,
            start_command: None,
            build_command: None,
            port: None,
            healthcheck_path: None,
            volume_path: None,
            memory_mb: None,
            cpu_milli: None,
            replicas: None,
            tcp_port: None,
            sleep_after: None,
            deploy_on_push: None,
            root: None,
            dockerfile: None,
            worker: None,
            restart: None,
            created_at: now(),
        };
        db.insert_service(&svc).unwrap();
        (db, svc.id, env.id)
    }

    /// Every byte SQLite has on disk for this database.
    fn on_disk(path: &Path) -> Vec<u8> {
        let mut all = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            all.extend(std::fs::read(name).unwrap_or_default());
        }
        all
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    #[test]
    fn tokens_from_before_roles_may_do_everything_and_one_such_always_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        // A database as it was before tokens had roles.
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE tokens(id TEXT PRIMARY KEY, name TEXT NOT NULL,
                   hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL);
                 INSERT INTO tokens VALUES('old1','admin','hash-old',1);",
            )
            .unwrap();
        }
        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(db.token_role("hash-old").as_deref(), Some("admin"));
        assert_eq!(db.token_role("hash-nobody"), None);
        assert!(db.token_valid("hash-old") && !db.token_valid("hash-nobody"));

        let reader = db.insert_token_as("viewer", "hash-read", "read").unwrap();
        assert_eq!(db.token_role("hash-read").as_deref(), Some("read"));
        let listed = db.tokens().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|t| t.id == reader && t.role == "read"));
        // The only token that may do everything stays, though it is not the only token.
        assert_eq!(db.revoke_token("old1").unwrap(), Some(false));
        let second = db.insert_token("laptop", "hash-two").unwrap();
        assert_eq!(db.revoke_token("old1").unwrap(), Some(true));
        assert_eq!(db.revoke_token(&second).unwrap(), Some(false));
        assert_eq!(db.revoke_token(&reader).unwrap(), Some(true));
        assert_eq!(db.revoke_token("nosuch").unwrap(), None);
        // A token for one project: it is no way in to the whole server, so
        // it does not count as the last one, and it goes with its project.
        let proj = db.create_project("shop").unwrap();
        let scoped = db
            .insert_token_for("shop-admin", "hash-shop", "admin", Some(&proj.id), None)
            .unwrap();
        let grant = |project: Option<&str>, name: &str| Grant {
            role: "admin".into(),
            project: project.map(str::to_string),
            name: name.into(),
            expires_at: None,
        };
        assert_eq!(
            db.token_grant("hash-shop"),
            Some(grant(Some(&proj.id), "shop-admin"))
        );
        assert_eq!(db.token_grant("hash-two"), Some(grant(None, "laptop")));
        assert_eq!(db.token_grant("hash-nobody"), None);
        let listed = db.tokens().unwrap();
        let shown = listed.iter().find(|t| t.id == scoped).unwrap();
        assert_eq!(shown.project.as_deref(), Some("shop"));
        assert_eq!(db.revoke_token(&second).unwrap(), Some(false));
        db.delete_project(&proj.id).unwrap();
        assert_eq!(db.token_grant("hash-shop"), None);
        let again = db
            .insert_token_for("shop-admin", "hash-shop", "admin", None, None)
            .unwrap();
        assert_eq!(db.revoke_token(&again).unwrap(), Some(true));
        // One that ends is no lasting way in either: it does not count, and
        // may always be revoked. Looking a token up notes that it was used,
        // but not once it has ended.
        let left = db.tokens().unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        let (soon, past) = (now() + 1000, now() - 1);
        let brief = db
            .insert_token_for("brief", "hash-brief", "admin", None, Some(soon))
            .unwrap();
        db.insert_token_for("ended", "hash-ended", "admin", None, Some(past))
            .unwrap();
        assert_eq!(db.revoke_token(&left[0].id).unwrap(), Some(false));
        assert!(!db.token_grant("hash-brief").unwrap().ended(now()));
        assert!(db.token_grant("hash-ended").unwrap().ended(now()));
        let used = |name: &str| {
            let all = db.tokens().unwrap();
            all.into_iter().find(|t| t.name == name).unwrap().used_at
        };
        assert!(used("brief").is_some_and(|at| now() - at < 5));
        assert_eq!(used("ended"), None);
        let set = |at: i64| {
            db.c()
                .execute("UPDATE tokens SET used_at=? WHERE id=?", params![at, brief])
                .unwrap();
            db.token_grant("hash-brief").unwrap();
            used("brief").unwrap()
        };
        let recent = now() - 30;
        assert_eq!(set(recent), recent, "not written again within the minute");
        assert!(set(now() - 61) > recent);
        assert_eq!(db.revoke_token(&brief).unwrap(), Some(true));

        // What was done in a project outlives it, and one project's activity
        // pushes out only its own.
        let note = |what: &str, project: Option<&str>| {
            let entry = Activity {
                at: 1,
                who: "laptop".into(),
                what: what.into(),
                project: project.map(str::to_string),
                outcome: None,
            };
            db.add_activity(&entry, project).unwrap();
        };
        note("first", Some("gone"));
        note("server", None);
        db.c().execute_batch("BEGIN").unwrap();
        for n in 0..=ACTIVITY_KEPT {
            note(&n.to_string(), Some("busy"));
        }
        db.c().execute_batch("COMMIT").unwrap();
        let busy = db.activity(Some("busy"), u32::MAX).unwrap();
        assert_eq!(busy.len() as u32, ACTIVITY_KEPT);
        assert_eq!(busy[0].what, ACTIVITY_KEPT.to_string());
        assert_eq!(busy.last().unwrap().what, "1");
        assert_eq!(db.activity(Some("gone"), 9).unwrap().len(), 1);
        let all = db.activity(None, u32::MAX).unwrap();
        assert_eq!(all.len() as u32, ACTIVITY_KEPT + 2);
        assert_eq!(all.last().unwrap().what, "first");
        // Opened again: the column is there and is not added twice.
        drop(db);
        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(db.token_role("hash-two").as_deref(), Some("admin"));
    }

    #[test]
    fn a_failure_or_a_crash_is_reported_once_and_nothing_else_is() {
        let dir = tempfile::tempdir().unwrap();
        let (db, svc, env) = seeded(&dir.path().join("t.db"), 1);
        let new = || db.create_deployment(&svc, &env, "upload", None).unwrap().id;
        // Before anyone listens: kept, not lost.
        let early = new();
        db.set_status(&early, "failed", Some("no")).unwrap();
        let mut events = db.status_events().unwrap();
        assert!(db.status_events().is_none(), "there is one receiver");
        assert_eq!(
            events.try_recv().unwrap(),
            (early.clone(), "failed".into(), None)
        );

        let dep = new();
        for quiet in ["building", "deploying", "active", "asleep", "removed"] {
            db.set_status(&dep, quiet, None).unwrap();
        }
        assert!(events.try_recv().is_err());
        db.set_status(&dep, "crashed", Some("gone")).unwrap();
        db.set_status(&dep, "crashed", Some("gone again")).unwrap();
        assert_eq!(
            events.try_recv().unwrap(),
            (dep.clone(), "crashed".into(), None)
        );
        assert!(events.try_recv().is_err(), "a repeat is not news");
        // A deployment that does not exist changed nothing.
        db.set_status("nosuch", "failed", None).unwrap();
        assert!(events.try_recv().is_err());
        // Nobody listening any more: the status still changes.
        drop(events);
        db.set_status(&dep, "failed", None).unwrap();
        assert_eq!(db.deployment(&dep).unwrap().unwrap().status, "failed");
    }

    #[test]
    fn an_alerts_address_is_sealed_and_goes_with_its_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, _) = seeded(&path, 1);
        let project = db.service(&svc).unwrap().unwrap().project_id;
        assert_eq!(db.alert_url(&project).unwrap(), None);
        assert!(!db.remove_alert_url(&project).unwrap());
        db.set_alert_url(&project, "https://hooks.example.com/first")
            .unwrap();
        db.set_alert_url(&project, "https://hooks.example.com/T0K3N-in-path")
            .unwrap();
        assert_eq!(
            db.alert_url(&project).unwrap().as_deref(),
            Some("https://hooks.example.com/T0K3N-in-path")
        );
        let raw: String = db
            .c()
            .query_row("SELECT url FROM alerts", [], |r| r.get(0))
            .unwrap();
        assert!(!raw.contains("hooks.example.com"), "{raw}");
        assert!(!contains(&on_disk(&path), "T0K3N-in-path"));
        db.delete_project(&project).unwrap();
        let left: i64 = db
            .c()
            .query_row("SELECT COUNT(*) FROM alerts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn shared_variables_belong_to_one_environment() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _, env) = seeded(&dir.path().join("t.db"), 1);
        let project = db.projects().unwrap().remove(0);
        let staging = db.create_environment(&project.id, "staging").unwrap();
        db.update_shared_variables(&env, &set(&[("KEY", "s3cr3t-value-51"), ("GONE", "x")]))
            .unwrap();
        db.update_shared_variables(&staging.id, &set(&[("KEY", "other")]))
            .unwrap();
        let change = VariablesUpdate {
            unset: vec!["GONE".into()],
            ..set(&[("KEY", "s3cr3t-value-52")])
        };
        db.update_shared_variables(&env, &change).unwrap();
        let now = db.shared_variables(&env).unwrap();
        assert_eq!(now, set(&[("KEY", "s3cr3t-value-52")]).set);
        assert_eq!(db.shared_variables(&staging.id).unwrap()["KEY"], "other");
        let stored: String = db
            .c()
            .query_row(
                "SELECT group_concat(value) FROM shared_variables",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!stored.contains("s3cr3t") && !stored.contains("other"));
        // They go with their environment.
        db.delete_environment(&staging.id).unwrap();
        assert!(db.shared_variables(&staging.id).unwrap().is_empty());
    }

    #[test]
    fn variables_are_not_readable_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, env) = seeded(&path, 1);
        db.update_variables(
            &svc,
            &env,
            &set(&[("API_KEY", "s3cr3t-value-42"), ("B", "two")]),
        )
        .unwrap();
        db.update_variables(&svc, &env, &set(&[("API_KEY", "s3cr3t-value-43")]))
            .unwrap();
        let vars = db.variables(&svc, &env).unwrap();
        assert_eq!(vars["API_KEY"], "s3cr3t-value-43");
        assert_eq!(vars["B"], "two");
        let disk = on_disk(&path);
        assert!(
            contains(&disk, "API_KEY"),
            "names stay readable so they can be listed"
        );
        assert!(
            !contains(&disk, "s3cr3t-value-4"),
            "values must not be stored as plain text"
        );
    }

    #[test]
    fn unset_removes_and_values_are_per_environment() {
        let dir = tempfile::tempdir().unwrap();
        let (db, svc, env) = seeded(&dir.path().join("t.db"), 1);
        let project = db.service(&svc).unwrap().unwrap().project_id;
        let staging = db.create_environment(&project, "staging").unwrap();
        db.update_variables(&svc, &env, &set(&[("A", "prod"), ("GONE", "x")]))
            .unwrap();
        db.update_variables(&svc, &staging.id, &set(&[("A", "staging")]))
            .unwrap();
        db.update_variables(
            &svc,
            &env,
            &VariablesUpdate {
                set: Default::default(),
                unset: vec!["GONE".into(), "NEVER".into()],
            },
        )
        .unwrap();
        assert_eq!(
            db.variables(&svc, &env)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            [("A".to_string(), "prod".to_string())]
        );
        assert_eq!(db.variables(&svc, &staging.id).unwrap()["A"], "staging");
    }

    #[test]
    fn a_different_key_file_cannot_read_the_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, env) = seeded(&path, 1);
        db.update_variables(&svc, &env, &set(&[("A", "1")]))
            .unwrap();
        drop(db);
        let other = Db::open(&path, cipher(2)).unwrap();
        assert!(other.variables(&svc, &env).is_err());
        let same = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(same.variables(&svc, &env).unwrap()["A"], "1");
    }

    #[test]
    fn a_sealed_value_copied_to_another_row_does_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let (db, svc, env) = seeded(&dir.path().join("t.db"), 1);
        db.update_variables(
            &svc,
            &env,
            &set(&[("ADMIN_PASSWORD", "hunter2"), ("PUBLIC_NOTE", "hello")]),
        )
        .unwrap();
        // Someone who can write the database, but has no key, swaps two values.
        db.c()
            .execute(
                "UPDATE variables SET value=(SELECT value FROM variables WHERE key='ADMIN_PASSWORD') WHERE key='PUBLIC_NOTE'",
                [],
            )
            .unwrap();
        assert!(db.variables(&svc, &env).is_err());
    }

    #[test]
    fn samples_from_before_traffic_was_kept_are_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, env) = seeded(&path, 1);
        drop(db);
        // The table as it was first made, with one sample in it.
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "DROP TABLE usage;
             CREATE TABLE usage(service_id TEXT NOT NULL, environment_id TEXT NOT NULL,
               at INTEGER NOT NULL, cpu REAL NOT NULL, memory INTEGER NOT NULL, memory_limit INTEGER NOT NULL);",
        )
        .unwrap();
        raw.execute(
            "INSERT INTO usage VALUES(?,?,10,1.5,7,9)",
            params![svc, env],
        )
        .unwrap();
        drop(raw);

        let db = Db::open(&path, cipher(1)).unwrap();
        let new = UsagePoint {
            at: 20,
            cpu_percent: 2.0,
            memory_bytes: 8,
            memory_limit_bytes: 9,
            network_in_bytes: Some(1_000),
            network_out_bytes: Some(3_000),
            disk_read_bytes: Some(5_000),
            disk_write_bytes: Some(7_000),
        };
        db.add_usage(&svc, &env, &new).unwrap();
        let old = UsagePoint {
            at: 10,
            cpu_percent: 1.5,
            memory_bytes: 7,
            memory_limit_bytes: 9,
            ..Default::default()
        };
        assert_eq!(db.usage_since(&svc, &env, 0).unwrap(), [old, new]);
        // Opening it again changes nothing.
        drop(db);
        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(db.usage_since(&svc, &env, 0).unwrap().len(), 2);
    }

    #[test]
    fn requests_from_before_answer_times_were_kept_are_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, env) = seeded(&path, 1);
        let mut point = RequestPoint {
            at: 5,
            requests: 2,
            slowest_us: 9,
            ..Default::default()
        };
        db.add_requests(&svc, &env, &point).unwrap();
        drop(db);
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch("ALTER TABLE requests DROP COLUMN times")
            .unwrap();
        drop(raw);

        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(db.requests_since(&svc, &env, 0).unwrap(), [point.clone()]);
        point.at = 6;
        point.times = vec![(9, 2)];
        db.add_requests(&svc, &env, &point).unwrap();
        assert_eq!(db.requests_since(&svc, &env, 6).unwrap(), [point]);
    }

    #[test]
    fn plain_text_from_an_older_database_is_encrypted_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let (db, svc, env) = seeded(&path, 1);
        drop(db);
        // Rebuild the table the way the first version made it, holding plain text.
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "DROP TABLE variables;
             CREATE TABLE variables(service_id TEXT NOT NULL, environment_id TEXT NOT NULL,
               key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(service_id, environment_id, key));",
        )
        .unwrap();
        raw.execute(
            "INSERT INTO variables VALUES(?,?,'OLD','legacy-plain-value-7')",
            params![svc, env],
        )
        .unwrap();
        drop(raw);
        assert!(contains(&on_disk(&path), "legacy-plain-value-7"));

        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(
            db.variables(&svc, &env).unwrap()["OLD"],
            "legacy-plain-value-7"
        );
        drop(db);
        assert!(
            !contains(&on_disk(&path), "legacy-plain-value-7"),
            "no plain copy may be left behind"
        );
        // Opening again changes nothing.
        let db = Db::open(&path, cipher(1)).unwrap();
        assert_eq!(
            db.variables(&svc, &env).unwrap()["OLD"],
            "legacy-plain-value-7"
        );
    }
}
