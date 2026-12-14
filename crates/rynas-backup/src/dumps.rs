//! B2 database dumps and hooks without Docker calls (package B —
//! docs/backup/b2-work-packages.md): checks of the presets and hooks of an app, and the
//! commands a dump or a restore runs inside a container (argv, never a shell line built from
//! user text). rynasd runs them (`docker exec`) and writes their output into the run's
//! staging folder.

use rynas_api_types::backup::{AppHook, DbDump, DbEngine, DumpRecord, HOOK_TIMEOUT_MAX_S};

/// An identifier the presets accept (service, database, user names).
fn ident_ok(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// An environment variable name (`POSTGRES_PASSWORD`).
fn env_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether a dump preset may be saved.
pub fn validate_dump(d: &mut DbDump) -> Result<(), String> {
    d.service = d.service.trim().to_string();
    d.user = d.user.trim().to_string();
    d.password_env = d.password_env.trim().to_string();
    d.path = d.path.trim().to_string();
    if !ident_ok(&d.service, 64) {
        return Err(format!("invalid service {:?}", d.service));
    }
    if !d.user.is_empty() && !ident_ok(&d.user, 64) {
        return Err(format!("invalid database user {:?}", d.user));
    }
    if !d.password_env.is_empty() && !env_name_ok(&d.password_env) {
        return Err(format!("invalid variable name {:?}", d.password_env));
    }
    if d.databases.len() > 64 || d.databases.iter().any(|n| !ident_ok(n, 64)) {
        return Err("up to 64 database names of letters, digits, - _ .".into());
    }
    match d.engine {
        DbEngine::Sqlite => {
            let ok = d.path.starts_with('/')
                && d.path.len() <= 1024
                && !d.path.split('/').any(|c| c == "..")
                && !d.path.chars().any(char::is_control);
            if !ok {
                return Err(format!("SQLite: invalid database file {:?}", d.path));
            }
        }
        DbEngine::Postgres | DbEngine::Mariadb => d.path.clear(),
    }
    Ok(())
}

/// Whether a hook may be saved.
pub fn validate_hook(h: &mut AppHook) -> Result<(), String> {
    h.service = h.service.trim().to_string();
    if !ident_ok(&h.service, 64) {
        return Err(format!("hook: invalid service {:?}", h.service));
    }
    if h.command.is_empty()
        || h.command.len() > 64
        || h.command.iter().any(|a| a.len() > 1024 || a.contains('\0'))
        || h.command[0].trim().is_empty()
    {
        return Err("hook: a command of 1 to 64 arguments of up to 1024 bytes".into());
    }
    if h.timeout_s == 0 || h.timeout_s > HOOK_TIMEOUT_MAX_S {
        return Err(format!("hook: a time limit of 1 to {HOOK_TIMEOUT_MAX_S} seconds"));
    }
    Ok(())
}

/// First stderr line of every command rynasd runs in a container (`rynas-pid:<pid>`): the
/// command's process id inside the container, killed there when its time limit passes or
/// the task is cancelled (stopping the `docker exec` client does not stop it).
pub const PID_MARK: &str = "rynas-pid:";

/// The wrapper of a hook: prints its process id, then becomes the hook's own command
/// (`exec "$@"`: the argv is unchanged, no shell parses it).
pub const HOOK_SH: &str = r#"echo "rynas-pid:$$" >&2; exec "$@""#;

/// The wrapper of the PostgreSQL commands. `$1`: the name of the container's password
/// variable (empty: none; `…_FILE`: the file it names), `$2`: the user (empty: the image's
/// `POSTGRES_USER`, else `postgres`), then the command. The password reaches the client
/// only as `PGPASSWORD` inside the container; rynasd never sees it. Fixed text: no user
/// input is ever part of the script.
const PG_SH: &str = r#"echo "rynas-pid:$$" >&2; p="$1"; u="$2"; shift 2
if [ -n "$p" ]; then
  case "$p" in *_FILE) v="$(cat -- "$(printenv "$p")")" ;; *) v="$(printenv "$p")" ;; esac && export PGPASSWORD="$v"
fi
PGUSER="${u:-${POSTGRES_USER:-postgres}}"; export PGUSER
exec "$@""#;

/// The wrapper of the MariaDB commands, as [`PG_SH`] (`MYSQL_PWD`, user `root` by default),
/// `$3` the tool: `mariadb-dump` / `mariadb`, or `mysqldump` / `mysql` in images without
/// them (older MariaDB, MySQL).
const MY_SH: &str = r#"echo "rynas-pid:$$" >&2; p="$1"; u="$2"; t="$3"; shift 3
if [ -n "$p" ]; then
  case "$p" in *_FILE) v="$(cat -- "$(printenv "$p")")" ;; *) v="$(printenv "$p")" ;; esac && export MYSQL_PWD="$v"
fi
if ! command -v "$t" >/dev/null 2>&1; then
  case "$t" in mariadb-dump) t=mysqldump ;; mariadb) t=mysql ;; esac
fi
exec "$t" --user="${u:-root}" "$@""#;

/// The databases a PostgreSQL "every database" preset dumps.
const PG_LIST_SQL: &str =
    "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY 1";
/// Bytes of the PostgreSQL server's databases (the free-space estimate).
const PG_SIZE_SQL: &str = "SELECT COALESCE(sum(pg_database_size(datname)), 0)::bigint FROM pg_database WHERE datallowconn AND NOT datistemplate";
/// Bytes of the MariaDB server's tables (the free-space estimate).
const MY_SIZE_SQL: &str =
    "SELECT COALESCE(SUM(data_length + index_length), 0) FROM information_schema.tables";

/// `tool args…` run through the engine's wrapper script (empty for SQLite).
fn wrap(d: &DbDump, tool: &str, args: &[&str]) -> Vec<String> {
    let script = match d.engine {
        DbEngine::Postgres => PG_SH,
        DbEngine::Mariadb => MY_SH,
        DbEngine::Sqlite => return Vec::new(),
    };
    let mut v: Vec<String> = vec!["sh".into(), "-c".into(), script.into(), "rynas".into()];
    v.push(d.password_env.clone());
    v.push(d.user.clone());
    v.push(tool.into());
    v.extend(args.iter().map(|a| a.to_string()));
    v
}

/// The command run inside the database container to dump `database`, its output written
/// to the dump file by rynasd. PostgreSQL: `Some(db)` → `pg_dump -Fc` of that database,
/// `None` → `pg_dumpall --globals-only` (roles, tablespaces: loaded first by a restore).
/// MariaDB: `Some(db)` → that database, `None` → `--all-databases`. SQLite: empty (made by
/// rynasd on the host). User and password go through the wrapper's variables; a database
/// name follows `--`, never read as an option.
pub fn dump_argv(d: &DbDump, database: Option<&str>) -> Vec<String> {
    match (d.engine, database) {
        (DbEngine::Postgres, Some(db)) => wrap(d, "pg_dump", &["-Fc", "-w", "--", db]),
        (DbEngine::Postgres, None) => wrap(d, "pg_dumpall", &["-w", "--globals-only"]),
        (DbEngine::Mariadb, db) => {
            let mut a = vec!["--single-transaction", "--routines", "--events"];
            match db {
                Some(db) => a.extend(["--databases", "--", db]),
                None => a.push("--all-databases"),
            }
            wrap(d, "mariadb-dump", &a)
        }
        (DbEngine::Sqlite, _) => Vec::new(),
    }
}

/// The command that lists a PostgreSQL server's databases (one per line), for a preset
/// with no databases named. `None` for the other engines (MariaDB dumps them in one file).
pub fn list_argv(d: &DbDump) -> Option<Vec<String>> {
    (d.engine == DbEngine::Postgres)
        .then(|| wrap(d, "psql", &["-X", "-w", "-A", "-t", "-d", "postgres", "-c", PG_LIST_SQL]))
}

/// The command that prints the server's data size in bytes (the free-space estimate).
pub fn size_argv(d: &DbDump) -> Option<Vec<String>> {
    match d.engine {
        DbEngine::Postgres => Some(wrap(d, "psql", &["-X", "-w", "-A", "-t", "-d", "postgres", "-c", PG_SIZE_SQL])),
        DbEngine::Mariadb => Some(wrap(d, "mariadb", &["-N", "-B", "-e", MY_SIZE_SQL])),
        DbEngine::Sqlite => None,
    }
}

/// The command that prints the dump tool's version (`pg_dump (PostgreSQL) 16.4`).
pub fn version_argv(d: &DbDump) -> Option<Vec<String>> {
    match d.engine {
        DbEngine::Postgres => Some(wrap(d, "pg_dump", &["--version"])),
        DbEngine::Mariadb => Some(wrap(d, "mariadb-dump", &["--version"])),
        DbEngine::Sqlite => None,
    }
}

/// The command a restore runs in the database container with the dump file `rec` on its
/// standard input (package C). PostgreSQL: the roles with `psql` (an existing role is only
/// an error line, the load goes on), a database with `pg_restore --clean --if-exists
/// --create` from the `postgres` database (the `postgres` database itself without
/// `--create`); MariaDB: `mariadb` (the dump names its databases). SQLite: empty (the file
/// is put back on the host while the app is stopped).
pub fn restore_argv(d: &DbDump, rec: &DumpRecord) -> Vec<String> {
    match d.engine {
        DbEngine::Postgres if rec.globals => wrap(d, "psql", &["-X", "-w", "-q", "-d", "postgres"]),
        DbEngine::Postgres if rec.database.as_deref() == Some("postgres") => {
            wrap(d, "pg_restore", &["-w", "--clean", "--if-exists", "-d", "postgres"])
        }
        DbEngine::Postgres => wrap(d, "pg_restore", &["-w", "--clean", "--if-exists", "--create", "-d", "postgres"]),
        DbEngine::Mariadb => wrap(d, "mariadb", &[]),
        DbEngine::Sqlite => Vec::new(),
    }
}

/// The command that succeeds once the database server of `d` accepts connections over TCP
/// (an official image's first start runs a socket-only server while it initialises).
/// PostgreSQL: `pg_isready` through the wrapper, so an empty preset user becomes the
/// image's `POSTGRES_USER`, else `postgres` (under a uid without a passwd entry
/// `pg_isready` has no user name of its own and tries nothing). MariaDB: a ping with
/// either client's admin tool. SQLite: empty (no server).
pub fn ready_argv(d: &DbDump) -> Vec<String> {
    match d.engine {
        DbEngine::Postgres => wrap(d, "pg_isready", &["-q", "-h", "127.0.0.1"]),
        DbEngine::Mariadb => vec![
            "sh".into(),
            "-c".into(),
            "mariadb-admin ping -h 127.0.0.1 --silent >/dev/null 2>&1 || mysqladmin ping -h 127.0.0.1 --silent >/dev/null 2>&1".into(),
        ],
        DbEngine::Sqlite => Vec::new(),
    }
}

/// One file a dump preset writes, relative to `/rynas-apps/<stack>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpFile {
    /// `None`: the server-wide part (PostgreSQL roles, MariaDB `--all-databases`) or the
    /// SQLite file.
    pub database: Option<String>,
    /// `dumps/<service>/<database>.pgdump`, `…/globals.sql`, `…/all.sql`, `…/<file name>`.
    pub file: String,
    /// PostgreSQL `--globals-only` (loaded first).
    pub globals: bool,
}

/// The files of preset `d`. `listed`: the server's databases ([`list_argv`], PostgreSQL
/// without databases named). PostgreSQL: the roles first, then one `-Fc` file per
/// database; MariaDB: one file per database named, else `all.sql`; SQLite: the file under
/// its own name (a restore finds the preset by service and file name).
pub fn dump_files(d: &DbDump, listed: &[String]) -> Vec<DumpFile> {
    let dir = format!("dumps/{}", d.service);
    let one = |db: &String, ext: &str| DumpFile {
        database: Some(db.clone()),
        file: format!("{dir}/{db}.{ext}"),
        globals: false,
    };
    match d.engine {
        DbEngine::Postgres => {
            let dbs = if d.databases.is_empty() { listed } else { &d.databases[..] };
            let mut v = vec![DumpFile { database: None, file: format!("{dir}/globals.sql"), globals: true }];
            v.extend(dbs.iter().map(|db| one(db, "pgdump")));
            v
        }
        DbEngine::Mariadb if d.databases.is_empty() => {
            vec![DumpFile { database: None, file: format!("{dir}/all.sql"), globals: false }]
        }
        DbEngine::Mariadb => d.databases.iter().map(|db| one(db, "sql")).collect(),
        DbEngine::Sqlite => {
            let name = d.path.rsplit('/').next().unwrap_or_default();
            vec![DumpFile { database: None, file: format!("{dir}/{name}"), globals: false }]
        }
    }
}

/// The databases [`list_argv`] printed. A name rynas cannot use as a file name and an
/// argument fails the dump (name the databases in the preset instead).
pub fn parse_databases(out: &str) -> Result<Vec<String>, String> {
    let mut v = Vec::new();
    for l in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !ident_ok(l, 63) {
            return Err(format!(
                "database {l:?} has a name rynas cannot store: name the databases to dump in the preset"
            ));
        }
        v.push(l.to_string());
    }
    Ok(v)
}

/// The byte count [`size_argv`] printed.
pub fn parse_size(out: &str) -> Option<u64> {
    out.lines().map(str::trim).find(|l| !l.is_empty())?.parse().ok()
}

/// The first line [`version_argv`] printed (at most 200 bytes).
pub fn parse_version(out: &str) -> String {
    let l = out.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut end = l.len().min(200);
    while !l.is_char_boundary(end) {
        end -= 1;
    }
    l[..end].to_string()
}

/// The host path of `path` as the container sees it, through the container's mounts
/// (`(source on the host, destination in the container)`): the deepest mount holding it.
/// `None`: no mount holds it (the file is inside the image, gone with the container).
pub fn host_path(path: &str, mounts: &[(String, String)]) -> Option<String> {
    let comps = |p: &str| p.split('/').filter(|c| !c.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let want = comps(path);
    if want.iter().any(|c| c == "..") {
        return None;
    }
    let (src, depth) = mounts
        .iter()
        .filter_map(|(src, dst)| {
            let d = comps(dst);
            (want.len() > d.len() && want.starts_with(&d)).then_some((src, d.len()))
        })
        .max_by_key(|(_, n)| *n)?;
    let mut out = src.trim_end_matches('/').to_string();
    for c in &want[depth..] {
        out.push('/');
        out.push_str(c);
    }
    Some(out)
}

/// A line of a hook's output for the task log, with values that look like secrets hidden
/// (`password=…`, `token: …`, `Authorization: Bearer …`).
pub fn redact(line: &str) -> String {
    const WORDS: [&str; 7] = ["pass", "pwd", "secret", "token", "apikey", "api_key", "authorization"];
    let mut out = String::with_capacity(line.len());
    let mut hide_next = false;
    for (i, word) in line.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if hide_next && !word.is_empty() {
            // `Authorization: Bearer xyz`: the scheme stays, the credential after it goes
            hide_next = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
            out.push_str(if hide_next { word } else { "***" });
            continue;
        }
        let lower = word.to_ascii_lowercase();
        let secretish = WORDS.iter().any(|w| lower.contains(w));
        match word.find(['=', ':']) {
            Some(at) if secretish && lower[..at].contains(|c: char| c.is_ascii_alphabetic()) => {
                let (k, v) = word.split_at(at + 1);
                out.push_str(k);
                if v.is_empty() {
                    hide_next = true;
                } else {
                    out.push_str("***");
                }
            }
            _ => out.push_str(word),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::backup::{HookCondition, HookMode, HookPoint};

    fn pg() -> DbDump {
        DbDump {
            engine: DbEngine::Postgres,
            service: "database".into(),
            databases: vec![],
            user: "immich".into(),
            password_env: "POSTGRES_PASSWORD".into(),
            path: String::new(),
        }
    }

    fn maria() -> DbDump {
        DbDump {
            engine: DbEngine::Mariadb,
            service: "db".into(),
            databases: vec![],
            user: String::new(),
            password_env: "MARIADB_ROOT_PASSWORD".into(),
            path: String::new(),
        }
    }

    #[test]
    fn presets_are_checked() {
        assert!(validate_dump(&mut pg()).is_ok());
        assert!(validate_dump(&mut DbDump { user: "-x".into(), ..pg() }).is_err());
        assert!(validate_dump(&mut DbDump { password_env: "A B".into(), ..pg() }).is_err());
        assert!(validate_dump(&mut DbDump { password_env: "$(id)".into(), ..pg() }).is_err());
        assert!(validate_dump(&mut DbDump { databases: vec!["--all".into()], ..pg() }).is_err());
        let mut lite = DbDump { engine: DbEngine::Sqlite, path: "/config/app.db".into(), ..pg() };
        assert!(validate_dump(&mut lite).is_ok());
        assert!(validate_dump(&mut DbDump { path: "/config/../etc".into(), ..lite.clone() }).is_err());
        assert!(validate_dump(&mut DbDump { path: "config/app.db".into(), ..lite }).is_err());
    }

    #[test]
    fn hooks_are_checked() {
        let mut h = AppHook {
            point: HookPoint::BeforeBackup,
            service: "app".into(),
            command: vec!["occ".into(), "maintenance:mode".into(), "--on".into()],
            mode: HookMode::Essential,
            condition: HookCondition::SuccessOnly,
            timeout_s: 300,
        };
        assert!(validate_hook(&mut h).is_ok());
        assert!(validate_hook(&mut AppHook { command: vec![], ..h.clone() }).is_err());
        assert!(validate_hook(&mut AppHook { timeout_s: 0, ..h.clone() }).is_err());
        assert!(validate_hook(&mut AppHook { timeout_s: HOOK_TIMEOUT_MAX_S + 1, ..h.clone() }).is_err());
        assert!(validate_hook(&mut AppHook { service: "-it".into(), ..h }).is_err());
    }

    /// The fixed head every wrapped command starts with, and what follows it.
    fn split(v: &[String]) -> (&str, &[String]) {
        assert_eq!(&v[..2], ["sh", "-c"]);
        assert_eq!(v[3], "rynas");
        (&v[2], &v[4..])
    }

    #[test]
    fn a_database_name_is_never_an_option() {
        let v = dump_argv(&pg(), Some("immich"));
        let (script, rest) = split(&v);
        assert_eq!(script, PG_SH);
        assert_eq!(rest, ["POSTGRES_PASSWORD", "immich", "pg_dump", "-Fc", "-w", "--", "immich"]);
        let v = dump_argv(&DbDump { databases: vec!["nc".into()], ..maria() }, Some("nc"));
        let (script, rest) = split(&v);
        assert_eq!(script, MY_SH);
        assert_eq!(
            rest,
            ["MARIADB_ROOT_PASSWORD", "", "mariadb-dump", "--single-transaction", "--routines", "--events", "--databases", "--", "nc"]
        );
        let v = dump_argv(&maria(), None);
        assert_eq!(v.last().unwrap(), "--all-databases");
        assert_eq!(&split(&dump_argv(&pg(), None)).1[2..], ["pg_dumpall", "-w", "--globals-only"]);
        assert!(dump_argv(&DbDump { engine: DbEngine::Sqlite, ..pg() }, None).is_empty());
    }

    /// The readiness check of a preset without a user never passes an empty `-U`: the
    /// wrapper picks `POSTGRES_USER`, else `postgres`, inside the container.
    #[test]
    fn the_readiness_check_without_a_user_goes_through_the_wrapper() {
        let v = ready_argv(&DbDump { user: String::new(), ..pg() });
        let (script, rest) = split(&v);
        assert_eq!(script, PG_SH);
        assert_eq!(rest, ["POSTGRES_PASSWORD", "", "pg_isready", "-q", "-h", "127.0.0.1"]);
        assert!(!v.iter().any(|a| a == "-U"), "{v:?}");
        assert!(PG_SH.contains(r#"PGUSER="${u:-${POSTGRES_USER:-postgres}}""#));
        assert_eq!(&split(&ready_argv(&pg())).1[1..3], ["immich", "pg_isready"]);
        assert!(ready_argv(&maria())[2].contains("ping"));
        assert!(ready_argv(&DbDump { engine: DbEngine::Sqlite, ..pg() }).is_empty());
    }

    #[test]
    fn user_text_is_never_in_a_script_and_the_password_never_in_an_argv() {
        // the scripts are constants; user text only ever arrives as positional parameters
        for d in [pg(), maria()] {
            for v in [dump_argv(&d, Some("x")), dump_argv(&d, None), size_argv(&d).unwrap(), version_argv(&d).unwrap()] {
                assert!(v[2] == PG_SH || v[2] == MY_SH);
                assert_eq!(v[4], d.password_env, "the variable's name, never a value");
            }
        }
        assert!(!PG_SH.contains("eval") && !MY_SH.contains("eval"));
    }

    #[test]
    fn listing_size_version_and_restore() {
        let l = list_argv(&pg()).unwrap();
        assert_eq!(&l[6..], ["psql", "-X", "-w", "-A", "-t", "-d", "postgres", "-c", PG_LIST_SQL]);
        assert!(list_argv(&maria()).is_none());
        assert_eq!(&split(&version_argv(&maria()).unwrap()).1[2..], ["mariadb-dump", "--version"]);
        let rec = |database: Option<&str>, globals| DumpRecord {
            engine: DbEngine::Postgres,
            service: "database".into(),
            database: database.map(str::to_string),
            file: String::new(),
            bytes: 0,
            tool_version: String::new(),
            globals,
        };
        assert_eq!(split(&restore_argv(&pg(), &rec(None, true))).1[2], "psql");
        let r = restore_argv(&pg(), &rec(Some("immich"), false));
        assert_eq!(&split(&r).1[2..], ["pg_restore", "-w", "--clean", "--if-exists", "--create", "-d", "postgres"]);
        let r = restore_argv(&pg(), &rec(Some("postgres"), false));
        assert!(!r.contains(&"--create".to_string()));
        assert_eq!(&split(&restore_argv(&maria(), &rec(None, false))).1[2..], ["mariadb"]);
    }

    #[test]
    fn files_of_a_preset() {
        let f = dump_files(&pg(), &["immich".into(), "postgres".into()]);
        let names: Vec<&str> = f.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(names, ["dumps/database/globals.sql", "dumps/database/immich.pgdump", "dumps/database/postgres.pgdump"]);
        assert!(f[0].globals && f[0].database.is_none());
        let named = DbDump { databases: vec!["a".into()], ..pg() };
        assert_eq!(dump_files(&named, &["ignored".into()]).len(), 2);
        assert_eq!(dump_files(&maria(), &[])[0].file, "dumps/db/all.sql");
        let lite = DbDump { engine: DbEngine::Sqlite, service: "app".into(), path: "/config/app.db".into(), ..pg() };
        assert_eq!(dump_files(&lite, &[])[0].file, "dumps/app/app.db");
    }

    #[test]
    fn outputs_are_parsed() {
        assert_eq!(parse_databases("immich\npostgres\n\n").unwrap(), ["immich", "postgres"]);
        assert!(parse_databases("ok\nbad name\n").is_err());
        assert!(parse_databases("-x\n").is_err());
        assert_eq!(parse_size(" 12345\n"), Some(12345));
        assert_eq!(parse_size("ERROR"), None);
        assert_eq!(parse_version("\npg_dump (PostgreSQL) 16.4\n"), "pg_dump (PostgreSQL) 16.4");
    }

    #[test]
    fn container_paths_map_to_the_host() {
        let m = vec![
            ("/vol1/docker/stacks/app/config".to_string(), "/config".to_string()),
            ("/vol2/appdata/db".to_string(), "/config/db/".to_string()),
        ];
        assert_eq!(host_path("/config/app.db", &m).as_deref(), Some("/vol1/docker/stacks/app/config/app.db"));
        assert_eq!(host_path("/config/db/x.sqlite", &m).as_deref(), Some("/vol2/appdata/db/x.sqlite"));
        assert_eq!(host_path("/data/app.db", &m), None);
        assert_eq!(host_path("/config", &m), None, "a mount itself is not a file");
        assert_eq!(host_path("/config/../etc/shadow", &m), None);
    }

    #[test]
    fn secrets_are_hidden_in_hook_output() {
        assert_eq!(redact("login password=hunter2 ok"), "login password=*** ok");
        assert_eq!(redact("DB_PASSWORD: s3cret"), "DB_PASSWORD: ***");
        assert_eq!(redact("Authorization: Bearer abc.def"), "Authorization: Bearer ***");
        assert_eq!(redact("token=abc"), "token=***");
        assert_eq!(redact("maintenance mode enabled"), "maintenance mode enabled");
        assert_eq!(redact("time 12:30 passed"), "time 12:30 passed");
    }
}